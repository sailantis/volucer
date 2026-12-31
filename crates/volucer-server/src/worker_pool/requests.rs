use super::respawn::{replace, respawn};
use super::retry::{may_retry, AttemptError, FailedAttempt};
use super::slots::{InvalidateOnDrop, OwnedLease, Slot, SlotExchange};
use super::*;

/// What a streamed response owes the pool once its body has ended.
///
/// Runs on the worker's exchange thread, which is the only thread allowed to touch that worker's
/// pipe and the only one that knows the body is over. Two jobs, in this order:
///
/// 1. **Release the slot**, so the worker can serve again. A slot is not idle until its last
///    response byte has been read, which is exactly why this cannot happen at return time.
/// 2. **Decide whether the worker may be reused**, using the same three rules as
///    [`WorkerPool::after_response`]: the worker asked to be recycled, a count was reached, memory
///    went over a limit. Written as a second copy on purpose — an `END` is not a
///    [`WorkerResponse`](volucer_worker::codec::WorkerResponse), and inventing an empty one would
///    make [`WorkerPool::after_response`] read `keep_alive: false` from a default and recycle every
///    worker after every streamed response.
///
/// The spec is **its own shared handle**, cloned out of the pool rather than borrowed: a streamed
/// response outlives the call that started it, and its ending runs on the exchange thread after the
/// caller has returned. A borrow would tie that ending to a stack frame; a deep clone would be a
/// second owner of the attached pool's master. `Arc::clone` is the only one of the three that lives
/// as long as the response and still owns one process.
struct PoolEnding {
    pool: Arc<WorkerPool>,
    spec: Arc<Spec>,
    call_handler: Option<Arc<MethodRegistry>>,
    lease: OwnedLease,
    started: Instant,
}

impl PoolEnding {
    fn finish(self, mut done: crate::worker_pool::exchange::StreamDone) {
        let PoolEnding {
            pool,
            spec,
            call_handler,
            lease,
            started,
        } = self;
        let index = lease.index;

        // **The records a rendered answer would otherwise lose.** A buffered answer that reaches this
        // path — a relay the policy refused, or a body the worker measured — is rendered by the
        // caller, and rendering drops `WorkerResponse::metrics`. Taken here, before the slot is
        // handed back, so a refused relay is not silently metricless.
        if !done.metrics.is_empty() {
            pool.stash_metrics(std::mem::take(&mut done.metrics));
        }

        // **`lock`, not `try_lock`, and the difference matters.** The stream can finish before the
        // caller has returned from `request_streamed` — a one-chunk body does — and the caller still
        // holds this slot's lock at that moment. Treating that as "unobservable, leave it alone"
        // would leave a worker whose stream never ended *unreplaced*, which is the one case where
        // reusing the slot desynchronises the pipe. Waiting is safe in both directions: the only
        // lock holder is that caller, which is on its way out, and a `CALL` cannot arrive while this
        // runs because it is this same thread that would have to serve it.
        let mut slot = pool.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if !done.complete {
            // **An incomplete body means the worker's pipes are in an unknown position on the wire.**
            // Replaced rather than trusted: the next request through this slot would otherwise read
            // the rest of *this* body as its own response, which is the frame-desynchronisation
            // failure the whole pool is arranged to avoid.
            let why = done
                .failure
                .clone()
                .unwrap_or_else(|| "the worker did not end a streamed response".to_string());
            tracing::warn!(
                backend = %pool.name,
                slot = index,
                reason = %why,
                "a response did not complete; replacing the worker"
            );
            replace(
                &pool.name,
                &spec,
                &pool.guard,
                call_handler.as_ref(),
                &mut slot,
            );
            drop(slot);
            drop(lease);
            pool.refresh_stream_capability(None);
            return;
        }

        // Complete, so the worker may serve again. The count and the recycle thresholds are applied
        // only when there is a terminal frame to read them from: a **buffered** answer arrives here
        // with `end == None`, and it has already been through `after_response` on the caller's
        // thread — counting it twice would make `max_requests` fire at half the configured value.
        if let Some(end) = done.end {
            slot.served += 1;
            slot.peak_memory_bytes = end.peak_memory_bytes;
            let mut recycle = if end.keep_alive {
                None
            } else {
                Some("the worker asked to be recycled")
            };
            if recycle.is_none() {
                if let Some(max) = pool.max_requests {
                    if max > 0 && slot.served >= max {
                        recycle = Some("max_requests");
                    }
                }
            }
            if recycle.is_none() {
                if let Some(limit) = pool.memory_limit_bytes {
                    if slot.peak_memory_bytes > limit {
                        recycle = Some("memory_limit_mb");
                    }
                }
            }
            if let Some(reason) = recycle {
                tracing::debug!(
                    backend = %pool.name,
                    pid = slot.link.id(),
                    reason,
                    "recycling a worker after a streamed response"
                );
                replace(
                    &pool.name,
                    &spec,
                    &pool.guard,
                    call_handler.as_ref(),
                    &mut slot,
                );
                pool.refresh_stream_capability(Some((slot.index as usize, &slot)));
            }
        }

        drop(slot);
        // **Last, and after the lock.** A release notifies a waiter, and a waiter that woke to a
        // worker mid-respawn would be handed a slot whose process is being replaced.
        drop(lease);

        tracing::debug!(
            backend = %pool.name,
            slot = index,
            duration_us = started.elapsed().as_micros() as u64,
            "a streamed response ended"
        );
    }
}

/// Encode the request head for [`WorkerPool::attempt_relayed`].
///
/// Deliberately the same three statements as the inline version in [`invoke`], and kept as a
/// function because the *order* matters: the head borrows the CGI environment, so it must be encoded
/// while that environment is alive, and a caller that held a borrow across the send would not
/// compile. Two copies of three lines is the price of not threading a lifetime through a callback.
fn encode_relayed_head(request: &Request) -> Vec<u8> {
    let translated = borrowed_request(request);
    let draft = translated.draft(Some(request.body.len() as u64));
    encode_head(&draft)
}

/// Run one request on a worker, putting the slot back into rotation if the pipes
/// survived.
///
/// `timeout` is the pool's own `request_timeout_ms`, passed rather than read from the constant: the
/// deadline a pool enforces is a property of the pool this process built, and reading the
/// configuration here would let a reload change the deadline of workers that were started under the
/// old one.
fn invoke(
    slot: &mut Slot,
    request: &Request,
    timeout: Duration,
) -> std::result::Result<WorkerResponse, AttemptError> {
    let result = match slot.exchange.as_mut() {
        // The head is serialized here, while the CGI environment it borrows is alive: the exchange
        // thread cannot borrow it, because on a timeout that thread outlives this call. Encoding it
        // first is what lets the translation stay borrowed — nine `String`s became one buffer.
        //
        // The body length is stamped in here because the channel no longer sees the body before the
        // head: it takes bytes that are already framed, so the declared length and the bytes sent
        // are reconciled at the one place that holds both.
        Some(SlotExchange::Threaded(exchange)) => {
            // The head is encoded first, while the CGI environment it borrows is still alive.
            let head = {
                let translated = borrowed_request(request);
                let draft = translated.draft(Some(request.body.len() as u64));
                encode_head(&draft)
            };
            exchange.request(head, &request.body, timeout)
        }
        // The same exchange on an awaited connection, bridged to the pool's runtime: this function
        // is synchronous and is where the FastCGI front-end and the control plane arrive.
        Some(SlotExchange::Awaited(exchange)) => {
            let head = {
                let translated = borrowed_request(request);
                let draft = translated.draft(Some(request.body.len() as u64));
                encode_head(&draft)
            };
            let connection = Arc::clone(exchange);
            let waiting = Arc::clone(&connection);
            connection.block_on(async move {
                let mut track = |_stage| {};
                // **The deadline the threaded arm has and this one did not.** `request_encoded_tracked`
                // performs an unbounded read: a connected but silent worker would hold this slot for
                // the life of the process, whereas `ChannelExchange::request` is given `timeout` and
                // reports `WorkerError::Timeout` so the fatal-error handling above can replace it.
                // Applied here rather than inside the transport because the transport is shared with
                // the awaited request path, whose caller supplies its own bound.
                match tokio::time::timeout(
                    timeout,
                    waiting.request_encoded_tracked(head, &request.body, &mut track),
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => Err((RequestStage::Reading, WorkerError::Timeout(timeout))),
                }
            })
        }
        // A slot is only chosen while it has an exchange, so this cannot happen;
        // it is reported rather than panicked because a panic here would take the
        // whole server down for one request.
        None => Err((
            RequestStage::Sending,
            WorkerError::Closed("the worker has no exchange".to_string()),
        )),
    };

    match result {
        Ok(response) => Ok(response),
        Err((stage, source)) => {
            if source.is_fatal() {
                // The stream has desynchronised, or the worker is gone. Either
                // way this slot must not serve again until it is replaced, and
                // `Slot::exchange` is what `pick_slot` and `request` read to
                // decide that.
                slot.terminate();
            }
            // Whether the request may be replayed is decided where both the
            // failure and the request are known: the stage says whether it was
            // delivered, the verb says whether delivering it twice would matter,
            // and neither alone is enough. See `may_retry`.
            Err(AttemptError {
                retryable: may_retry(stage, request),
                source,
            })
        }
    }
}

impl WorkerPool {
    /// Serve one request whose body is still arriving, forwarding it as it comes.
    ///
    /// Returns only when the **response** is complete, exactly like [`Self::request`]: the request
    /// body is what is streamed, not the response — that is [`Self::request_relayed`]'s job, and
    /// conflating the two would make `max_body_bytes` and `stream_threshold_bytes` describe the same
    /// request in opposite directions.
    ///
    /// # Why this takes a closure rather than a buffer
    ///
    /// The body crosses a thread boundary here: this function runs on the exchange thread's
    /// caller, and the bytes arrive on a runtime thread reading the client's socket. A closure that
    /// **pulls** is what avoids a second thread: the exchange thread calls it and blocks until the
    /// next piece is ready, so the HTTP front-end's bounded channel is the backpressure and the
    /// client feels it. A `Vec` would put the whole upload in memory, which is the bug this exists
    /// to remove.
    ///
    /// # Preconditions
    ///
    /// The caller must have checked [`Self::streams_request_bodies`] and must pass a head with no
    /// `body_len` and with `flags::STREAMED` set. Both are the front-end's responsibility because it
    /// is the only place that knows the request will not have to be retried: a streamed body cannot
    /// be replayed, since its bytes were consumed from a socket that is now empty.
    pub fn request_streaming(
        &self,
        request: &Request,
        chunks: Box<
            dyn FnMut() -> std::result::Result<Option<Vec<u8>>, volucer_worker::WorkerError> + Send,
        >,
    ) -> Result<Response> {
        self.attempt_streaming(request, chunks)
            .map_err(|failure| failure.source)
    }

    /// One try at a streamed request.
    ///
    /// **Deliberately no retry**, unlike [`Self::attempt`]'s caller. A buffered body can be sent a
    /// second time because the pool still holds it; a streamed one was consumed from the client's
    /// socket frame by frame and there is nothing left to send. A retry here would deliver a
    /// truncated body and claim success.
    fn attempt_streaming(
        &self,
        request: &Request,
        chunks: Box<
            dyn FnMut() -> std::result::Result<Option<Vec<u8>>, volucer_worker::WorkerError> + Send,
        >,
    ) -> std::result::Result<Response, FailedAttempt> {
        let queued_at = self.measure_wait.then(Instant::now);
        let lease = self.acquire().map_err(|source| FailedAttempt {
            source,
            retryable: false,
        })?;
        let index = lease.index();
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);

        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Checked *before* the head goes out, and this is the one place it matters most: a worker
        // that cannot read a streamed body would either refuse the frame (and the sender would then
        // block forever on a body nobody drains) or, if it silently read `body_len` as absent, treat
        // the first `BODY` frame as the answer to its request. So a slot that is not capable is
        // reported rather than used, and the front-end only calls this when the whole pool is.
        if !slot.hello.stream_request_body {
            return Err(FailedAttempt {
                source: ServerError::NoWorker {
                    backend: self.name.clone(),
                },
                retryable: false,
            });
        }

        if !slot.is_available() {
            tracing::warn!(backend = %self.name, slot = index, "a worker died; replacing it");
            let outcome = respawn(
                &self.name,
                &self.spec,
                index as u32,
                &self.guard,
                self.call_handler.as_ref(),
                &mut slot,
            );
            drop(slot);
            self.refresh_stream_capability(None);
            return Err(FailedAttempt {
                source: match outcome {
                    Ok(()) => ServerError::NoWorker {
                        backend: self.name.clone(),
                    },
                    Err(source) => source,
                },
                retryable: false,
            });
        }

        let head = {
            let translated = borrowed_request(request);
            let draft = translated.draft(None);
            encode_head(&draft)
        };

        let outcome = match slot.exchange.as_mut() {
            Some(SlotExchange::Threaded(exchange)) => {
                exchange.request_streaming(head, chunks, self.spec.request_timeout)
            }
            // **An attached slot answers this on the blocking bridge.** A streamed *request* body
            // arrives from the client through a closure that blocks, so this path is already one
            // thread per upload and gains nothing from being a future. The frame ownership and the
            // deadline are the same either way, and the front-end takes this path only when the
            // worker advertised `stream_request_body` and the body has no declared length.
            Some(SlotExchange::Awaited(exchange)) => {
                let connection = Arc::clone(exchange);
                let waiting = Arc::clone(&connection);
                let timeout = self.spec.request_timeout;
                connection.block_on(async move {
                    let mut stage = RequestStage::Sending;
                    let mut track = |reported: RequestStage| stage = reported;
                    match waiting
                        .request_streaming(head, chunks, &mut track, timeout)
                        .await
                    {
                        Ok(response) => Ok(response),
                        Err(source) => Err((stage, source)),
                    }
                })
            }
            None => Err((
                RequestStage::Sending,
                WorkerError::Closed("the worker has no exchange".to_string()),
            )),
        };

        match outcome {
            Ok(response) => {
                // The worker has read this body to `LAST` and written its whole answer, so its pipes
                // are at a frame boundary and the slot goes back into rotation exactly as a buffered
                // request leaves it. `after_response` is the same recycling decision — a worker past
                // `max_requests` or over its memory ceiling is replaced here, not later.
                if !response.metrics.is_empty() {
                    self.stash_metrics(response.metrics.to_vec());
                }
                self.after_response(&mut slot, &response);
                drop(slot);
                drop(lease);
                Ok(render(response))
            }
            Err((stage, source)) => {
                if source.is_fatal() {
                    slot.terminate();
                }
                // `may_retry` is not consulted, and `stage` is kept only so a log line can say where
                // it broke: a streamed request body has been consumed from the client's socket, so
                // there is nothing left to replay. `retryable: false` is the honest answer whatever
                // the verb is.
                let _ = stage;
                drop(slot);
                Err(FailedAttempt {
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source,
                    },
                    retryable: false,
                })
            }
        }
    }

    /// Serve one request on the next worker in rotation.
    ///
    /// Takes `&self`, so the same pool can be serving other requests on other
    /// threads at the same time; each one holds only its own slot's lock, and
    /// only for as long as its worker needs.
    pub fn request(&self, request: &Request) -> Result<Response> {
        match self.attempt(request) {
            Err(failure) if failure.retryable => {
                // The worker died while this request was in flight, and the pool
                // has already replaced it. `invoke` decided a replay is sound: the
                // stage says whether the request could have been delivered, and the
                // verb says whether delivering it twice would matter. Without this
                // a recycled worker answers the request that landed during the
                // restart with a 502, which is a routine event rather than a fault:
                // `max_requests` recycling, a memory-limit recycle and a worker that
                // crashed and was restarted all land here.
                self.attempt(request).map_err(|failure| failure.source)
            }
            outcome => outcome.map_err(|failure| failure.source),
        }
    }

    /// Serve one request, relaying its body when the worker streams one.
    ///
    /// # Why this is a second entry point rather than a mode of [`Self::request`]
    ///
    /// The two differ in *when they answer*, not in what they answer with. `request` returns when
    /// the response is complete and owns nothing afterwards. This returns when the head is known
    /// and keeps the slot until the last byte, which is the only way a 1 GB generated download does
    /// not have to be held in memory — and it is the difference the front-ends already model as
    /// `Delivery`.
    ///
    /// # The three answers it can give, and why none of them is a fourth shape
    ///
    /// - `Buffered` — the worker measured its response, or `relay` refuses to relay it (an error
    ///   page, an `X-Sendfile` instruction). Byte-identical to what `request` would have returned.
    /// - `Relayed` — the head arrived and the body is arriving. The deployment's own policy decided
    ///   this, not the pool; a pool that guessed would make `stream_threshold_bytes` mean two things.
    /// - `Err` — nothing was opened, and the retry rule is the ordinary one.
    ///
    /// # The lease is released on the exchange thread
    ///
    /// **This is the part that must not be got wrong.** A worker's exchange thread is already
    /// running when a streamed body starts, and it is the only thread that may touch that worker's
    /// pipe. So the slot is handed to it, not held here: `on_end` releases the slot and takes the
    /// recycling decision after the last frame. Releasing at return time would let the pool hand the
    /// same worker a second request while the first response's body was still on its pipe — which
    /// interleaves two responses' frames, and a rolling restart would then kill a stream that looked
    /// idle.
    pub fn request_relayed(
        self: &Arc<Self>,
        request: &Request,
        relay: volucer_fcgi::Relay,
    ) -> Result<crate::pool::Delivery> {
        match self.attempt_relayed(request, relay) {
            Err(failure) if failure.retryable => self
                .attempt_relayed(request, relay)
                .map_err(|failure| failure.source),
            outcome => outcome.map_err(|failure| failure.source),
        }
    }

    /// [`Self::request_relayed`], without parking the calling thread while the worker thinks.
    ///
    /// The async counterpart of the streamed path, and it exists for the same reason
    /// [`Self::request_async`] does: the exchange is unchanged, only the waiting moves. The body
    /// still travels on `crate::relay`'s bounded channel from the worker's exchange thread to the
    /// front-end, so back-pressure and truncation behave exactly as they did.
    ///
    /// The lease is released by the exchange thread when the last frame is read — that is what
    /// `on_end` is for, and it is why this takes `&Arc<Self>` — so a relayed body outliving this
    /// call is the ordinary case, not a leak.
    pub async fn request_relayed_async(
        self: &Arc<Self>,
        request: &Request,
        relay: volucer_fcgi::Relay,
    ) -> Result<crate::pool::Delivery> {
        match self.attempt_relayed_async(request, relay).await {
            Err(failure) if failure.retryable => self
                .attempt_relayed_async(request, relay)
                .await
                .map_err(|failure| failure.source),
            outcome => outcome.map_err(|failure| failure.source),
        }
    }

    /// One try at an async relayed request, choosing the attempt that suits the pool's transport.
    ///
    /// Two attempts exist and the choice is a property of the *pool*, not of the request. A spawned
    /// worker's pipes are blocking, so its exchange runs on the worker's own thread and only the
    /// wait is awaited. An attached worker's connection is a socket the runtime drives, so its whole
    /// exchange — **including the slot acquisition** — is awaited inline. The acquisition is the
    /// part that had to differ: parking a runtime thread for a slot, a hundred times at `c=100`,
    /// consumes all twelve and leaves nothing running to release one.
    async fn attempt_relayed_async(
        self: &Arc<Self>,
        request: &Request,
        relay: volucer_fcgi::Relay,
    ) -> std::result::Result<Delivery, FailedAttempt> {
        if self.drives_connections() {
            return self.attempt_relayed_awaited(request, relay).await;
        }
        self.attempt_relayed_async_threaded(request, relay).await
    }

    /// Whether this pool's slots are connections a runtime drives, rather than threads.
    ///
    /// A property of the spec, so constant for the pool's life — which is why it can be asked per
    /// request without touching a slot, let alone locking one.
    ///
    /// **One question, not two.** It used to be `Launch::Attach(_) && runtime.is_some()`, which
    /// conflated *who started the process* with *who drives the connection*. Those are genuinely
    /// different: a `worker` on the socket transport is spawned by this server and its connection is
    /// still adoptable, so it should be awaited too. What actually decides it is the exchange the
    /// slot holds, and asking the spec's runtime is the cheap proxy for that (a slot's exchange can
    /// only be `Awaited` when a runtime exists to drive it).
    fn drives_connections(&self) -> bool {
        self.spec.runtime.is_some()
    }

    /// One try at an async relayed request on an attached worker's connection.
    ///
    /// Every wait here is a future: the lease (via [`Self::acquire_owned_async`]), the exchange, and
    /// the body's pump task. Nothing parks a thread, which is the whole reason this path exists.
    ///
    /// Everything *after* the acquisition — the slot lock, the liveness check, the respawn, the
    /// ending, the recycling decision — is deliberately the same code in the same order as
    /// [`Self::attempt_relayed`], because none of it differs for an awaited exchange. Only the wait
    /// moved.
    async fn attempt_relayed_awaited(
        self: &Arc<Self>,
        request: &Request,
        relay: volucer_fcgi::Relay,
    ) -> std::result::Result<Delivery, FailedAttempt> {
        let queued_at = self.measure_wait.then(Instant::now);
        let lease = self
            .acquire_owned_async()
            .await
            .map_err(|source| FailedAttempt {
                source,
                retryable: false,
            })?;
        let index = lease.index;
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);

        // One critical section for everything that needs the slot, and the wait is `await`ed
        // outside it: a `MutexGuard` across an `await` would make this future `!Send`, and the
        // front-end spawns it.
        let (connection, head) = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            if !slot.is_available() {
                tracing::warn!(backend = %self.name, slot = index, "a worker died; replacing it");
                let outcome = respawn(
                    &self.name,
                    &self.spec,
                    index as u32,
                    &self.guard,
                    self.call_handler.as_ref(),
                    &mut slot,
                );
                drop(slot);
                self.refresh_stream_capability(None);
                return Err(FailedAttempt {
                    source: match outcome {
                        Ok(()) => ServerError::NoWorker {
                            backend: self.name.clone(),
                        },
                        Err(source) => source,
                    },
                    retryable: true,
                });
            }

            let Some(connection) = slot.exchange.as_ref().and_then(SlotExchange::awaited) else {
                drop(slot);
                return Err(FailedAttempt {
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source: WorkerError::Closed(
                            "the worker has no awaited exchange".to_string(),
                        ),
                    },
                    retryable: true,
                });
            };
            (Arc::clone(connection), encode_relayed_head(request))
        };

        // The ending owns the lease, so the slot comes back when the body does — the same contract
        // the blocking path has.
        let started = Instant::now();
        let ending = PoolEnding {
            pool: Arc::clone(self),
            spec: Arc::clone(&self.spec),
            call_handler: self.call_handler.clone(),
            lease,
            started,
        };
        let ended = Arc::new(std::sync::Mutex::new(Some(ending)));
        let finished = Arc::clone(&ended);
        let callback = Box::new(move |done| {
            if let Some(ending) = finished.lock().ok().and_then(|mut held| held.take()) {
                ending.finish(done);
            }
        });

        // The connection is poisoned if this future is dropped before the exchange has finished.
        // See [`InvalidateOnDrop`]: the lease is released by `Drop`, so without this a cancelled
        // request hands the next one a connection holding half of its own exchange.
        let mut guard_connection = InvalidateOnDrop::new(Arc::clone(&connection));

        // **The opening is awaited under the request deadline.** A connected worker that accepts the
        // head and then never answers leaves this future pending for ever, and with it the lease —
        // the slot is never released and the pool shrinks by one per silent worker. The threaded
        // arm has always bounded this; `post_streamed_async` has no timer of its own, so the bound
        // has to be here.
        //
        // A timeout is `Reading` and therefore *not* retryable for a non-idempotent verb, which is
        // the same rule the threaded path's timeout follows: the bytes reached the worker, so a
        // replay could run the application twice.
        let opening = tokio::time::timeout(
            self.spec.request_timeout,
            connection.post_streamed_async(
                head,
                &request.body,
                relay,
                self.spec.request_timeout,
                callback,
            ),
        )
        .await;
        let opening = match opening {
            Ok(opening) => opening,
            Err(_) => {
                // The worker is silent, which is exactly the condition `is_fatal` covers for a
                // read: it must not serve again. The lease is still inside `ended` at this point —
                // the callback has not run — so dropping `ended` here returns the slot as well.
                self.repair_streamed_slot(index, &ended);
                drop(ended);
                return Err(FailedAttempt {
                    retryable: may_retry(RequestStage::Reading, request),
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source: WorkerError::Timeout(self.spec.request_timeout),
                    },
                });
            }
        };

        // The call returned, so the wire's position is known and the failure branch below repairs
        // the worker on its own terms.
        guard_connection.disarm();

        match opening {
            Ok(crate::pool::Opened::Buffered(response)) => Ok(Delivery::Buffered(response)),
            Ok(crate::pool::Opened::Relayed(opening)) => {
                Ok(crate::pool::Delivery::Relayed(opening.relayed))
            }
            Err((stage, source)) => {
                if source.is_fatal() {
                    self.repair_streamed_slot(index, &ended);
                }
                Err(FailedAttempt {
                    retryable: may_retry(stage, request),
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source,
                    },
                })
            }
        }
    }

    /// Terminate a worker whose streamed response has produced no chunk for `timeout`, so the
    /// blocking pipe read unblocks and the ending replaces the slot instead of holding it forever.
    fn watch_stream(
        self: &Arc<Self>,
        index: usize,
        activity: Arc<super::exchange::StreamActivity>,
        timeout: Duration,
    ) {
        let pool = Arc::clone(self);
        std::thread::spawn(move || loop {
            let interval = (timeout / 4).max(Duration::from_millis(25));
            std::thread::sleep(interval);
            if activity.is_finished() {
                return;
            }
            if activity.stalled_for(timeout) {
                tracing::warn!(
                    backend = %pool.name,
                    slot = index,
                    timeout_ms = timeout.as_millis() as u64,
                    "a streamed worker response stalled; terminating the worker"
                );
                if let Ok(mut slot) = pool.slots[index].lock() {
                    slot.terminate();
                }
                return;
            }
        });
    }

    /// Replace the worker behind a streamed exchange that failed, **unless its ending already did**.
    ///
    /// A streamed response reports its own ending through `on_end`, which is
    /// [`PoolEnding::finish`] — and `finish` replaces the worker whenever `complete` is `false`,
    /// which is every fatal failure. So the caller that observes the failure must not replace it a
    /// second time: the slot it would grab already holds the *replacement*, and killing that one
    /// costs a healthy worker and a respawn for every streamed error.
    ///
    /// `ending` is the `Arc` the callback consumes, and taking the option is the ownership test. If
    /// it is already `None` the ending ran and cleaned up; if it is still `Some` the ending has not
    /// run — `post_streamed_async` returns before `on_end` on a connection that was already ended —
    /// and this caller is the only owner left.
    ///
    /// # Why not "is the exchange still the one that failed"
    ///
    /// That is the obvious alternative and it is a race: `finish` holds the slot lock only while it
    /// decides, so a comparison made here could see a replacement that `finish` installed and then
    /// be pre-empted by *another* request leasing that slot. The `Option` is set exactly once, by
    /// whoever reaches it first, so it cannot be misread.
    fn repair_streamed_slot(&self, index: usize, ending: &std::sync::Mutex<Option<PoolEnding>>) {
        // `None` is the proof that an ending already took the ending and ran `finish`, which is
        // what replaces the worker when the body did not complete. Replacing again here would kill
        // the replacement it just installed. A poisoned lock means the callback panicked inside
        // `finish`, so whether it replaced anything is unknown; repairing is the safe choice there.
        let (ending_ran, ending) = match ending.lock() {
            Ok(mut held) => (held.is_none(), held.take()),
            Err(mut poisoned) => (false, poisoned.get_mut().take()),
        };
        if ending_ran {
            return;
        }

        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.exchange.is_some() {
            replace(
                &self.name,
                &self.spec,
                &self.guard,
                self.call_handler.as_ref(),
                &mut slot,
            );
        }
        drop(slot);
        // Taken out of the shared slot above, so a late callback finds `None` and does not replace
        // the worker a second time. Dropping it here releases the lease after the replacement.
        drop(ending);
        self.refresh_stream_capability(None);
    }

    /// One try at an async relayed request on a spawned worker's exchange thread.
    async fn attempt_relayed_async_threaded(
        self: &Arc<Self>,
        request: &Request,
        relay: volucer_fcgi::Relay,
    ) -> std::result::Result<Delivery, FailedAttempt> {
        let queued_at = self.measure_wait.then(Instant::now);
        // The awaited acquisition, for the reason `attempt_async` gives: this is reached from
        // `request_relayed_async`, which the front-end awaits, so the thread waiting here is a new
        // runtime one. A pipe worker's *exchange* stays on its own thread — that is what this
        // attempt is for — but the *wait for a slot* has nothing to do with which thread owns a
        // pipe, and parking a runtime thread for it is the same stall either way.
        let lease = self
            .acquire_owned_async()
            .await
            .map_err(|source| FailedAttempt {
                source,
                retryable: false,
            })?;
        let index = lease.index;
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);

        let head = {
            let translated = borrowed_request(request);
            let draft = translated.draft(Some(request.body.len() as u64));
            encode_head(&draft)
        };
        let timeout = self.spec.request_timeout;

        // The ending, built while the slot is held: it needs the pool's own state, and it runs on the
        // exchange thread once the last frame is read. Exactly the synchronous path's ending. Shared
        // with `repair_streamed_slot` so a fatal opening failure replaces the worker only once.
        let ended = Arc::new(std::sync::Mutex::new(None));
        let activity = super::exchange::StreamActivity::new();
        let waiting = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            if !slot.is_available() {
                tracing::warn!(backend = %self.name, slot = index, "a worker died; replacing it");
                let outcome = respawn(
                    &self.name,
                    &self.spec,
                    index as u32,
                    &self.guard,
                    self.call_handler.as_ref(),
                    &mut slot,
                );
                drop(slot);
                self.refresh_stream_capability(None);
                return Err(FailedAttempt {
                    source: match outcome {
                        Ok(()) => ServerError::NoWorker {
                            backend: self.name.clone(),
                        },
                        Err(source) => source,
                    },
                    retryable: true,
                });
            }

            let started = Instant::now();
            let ending = PoolEnding {
                pool: Arc::clone(self),
                spec: Arc::clone(&self.spec),
                call_handler: self.call_handler.clone(),
                lease,
                started,
            };
            *ended.lock().unwrap_or_else(|p| p.into_inner()) = Some(ending);
            let finished = Arc::clone(&ended);
            // Posted under the lock and awaited outside it, and the exchange stays in the slot — see
            // `attempt_async` for what moving it out cost.
            match slot.exchange.as_ref() {
                Some(SlotExchange::Threaded(exchange)) => {
                    match exchange.post_streamed_async(
                        head,
                        &request.body,
                        relay,
                        Arc::clone(&activity),
                        Box::new(move |done| {
                            if let Some(ending) =
                                finished.lock().ok().and_then(|mut held| held.take())
                            {
                                ending.finish(done);
                            }
                        }),
                    ) {
                        Ok(waiting) => waiting,
                        Err((stage, source)) => {
                            drop(slot);
                            return Err(FailedAttempt {
                                source: ServerError::WorkerProtocol {
                                    backend: self.name.clone(),
                                    source,
                                },
                                retryable: may_retry(stage, request),
                            });
                        }
                    }
                }
                // An awaited slot never reaches here: `attempt_relayed_async` routes it to
                // `attempt_relayed_awaited` before the lease is taken. Reported rather than
                // panicked, because a panic would take the server down for one request.
                Some(SlotExchange::Awaited(_)) => {
                    drop(slot);
                    return Err(FailedAttempt {
                        source: ServerError::WorkerProtocol {
                            backend: self.name.clone(),
                            source: WorkerError::Closed(
                                "an awaited exchange reached the threaded attempt".to_string(),
                            ),
                        },
                        retryable: false,
                    });
                }
                None => {
                    drop(slot);
                    return Err(FailedAttempt {
                        source: ServerError::WorkerProtocol {
                            backend: self.name.clone(),
                            source: WorkerError::Closed("the worker has no exchange".to_string()),
                        },
                        // The ending was consumed by the match above; the lease it holds is dropped
                        // with it, which returns the slot.
                        retryable: false,
                    });
                }
            }
        };

        let outcome = match tokio::time::timeout(timeout, waiting).await {
            Ok(outcome) => outcome,
            Err(_) => Err((RequestStage::Reading, WorkerError::Timeout(timeout))),
        };

        // A fatal failure leaves the slot unusable, so it is replaced exactly as the synchronous
        // relayed path does. `repair_streamed_slot` replaces only if the ending did not already —
        // a second replace would kill the healthy worker it just installed. The lease is *not*
        // released here on the success paths: the ending owns it, and releases the slot after the
        // last body frame.
        if matches!(&outcome, Err((_, source)) if source.is_fatal()) {
            self.repair_streamed_slot(index, &ended);
        }

        match outcome {
            Ok(crate::pool::Opened::Buffered(response)) => Ok(Delivery::Buffered(response)),
            Ok(crate::pool::Opened::Relayed(opened)) => {
                self.watch_stream(index, activity, self.spec.request_timeout);
                Ok(Delivery::Relayed(opened.relayed))
            }
            Err((stage, source)) => Err(FailedAttempt {
                source: ServerError::WorkerProtocol {
                    backend: self.name.clone(),
                    source,
                },
                retryable: may_retry(stage, request),
            }),
        }
    }

    /// Serve one request without parking the calling thread while the worker thinks.
    ///
    /// # Why this exists beside [`Self::request`]
    ///
    /// `request` is correct and is what the FastCGI front-end and every synchronous caller use. Its
    /// cost is not the work — a worker reads a request and writes a response, and that is the job —
    /// but *waiting*: it blocks the thread that called it for the whole exchange. On the HTTP
    /// front-end that thread is a `tokio` runtime thread, and measured on this codebase the
    /// consequence was severe: a `c=100` run carried **150 threads** for 12 workers, throughput went
    /// flat at the thread count, and 31 µs of every request went on thread hand-offs.
    ///
    /// The exchange itself does not move — [`exchange::ChannelExchange`] is still the one thread allowed to
    /// touch a worker's pipe — so this saves no hops. What it saves is *parking*: the caller awaits a
    /// `oneshot`, so one runtime thread can hold many requests in flight instead of one.
    ///
    /// # The slot lock is not held while the worker thinks
    ///
    /// It does not have to be. The [`OwnedLease`] already grants this request this slot exclusively —
    /// no other request can be *given* it — so the lock only ever guards a mutation, and every
    /// mutation below happens in one short critical section. Holding it across the `await` would be
    /// both unnecessary and a deadlock waiting to happen: a `std::sync::MutexGuard` held across an
    /// `await` makes the future `!Send`, and the front-end spawns it.
    pub async fn request_async(self: &Arc<Self>, request: &Request) -> Result<Response> {
        match self.attempt_async(request).await {
            Err(failure) if failure.retryable => {
                // The same replay rule `request` applies, for the same reason: `invoke`'s failure
                // says whether the request could have been delivered and the verb says whether a
                // second delivery would matter. Doing it twice is what `request` does.
                self.attempt_async(request)
                    .await
                    .map_err(|failure| failure.source)
            }
            outcome => outcome.map_err(|failure| failure.source),
        }
    }

    /// One try at an async request. The counterpart of [`Self::attempt`].
    async fn attempt_async(
        self: &Arc<Self>,
        request: &Request,
    ) -> std::result::Result<Response, FailedAttempt> {
        let queued_at = self.measure_wait.then(Instant::now);
        // **The awaited acquisition, not `acquire`.** `acquire` parks the calling thread on a
        // `Condvar` when the pool is full, and the caller here is a task on the HTTP front-end's
        // runtime: at `c=100` with twelve workers a hundred of these park every runtime thread and
        // nothing is left to run the code that releases a slot. `acquire_owned_async` waits on a
        // `tokio` notification instead and keeps the same fairness rule — see its own docs — and
        // that is why it exists.
        let lease = self
            .acquire_owned_async()
            .await
            .map_err(|source| FailedAttempt {
                source,
                retryable: false,
            })?;
        let index = lease.index;
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);

        // The head is encoded here, while the CGI environment it borrows is alive — the exchange
        // thread cannot borrow it, for the reason `invoke` documents.
        let head = {
            let translated = borrowed_request(request);
            let draft = translated.draft(Some(request.body.len() as u64));
            encode_head(&draft)
        };
        let timeout = self.spec.request_timeout;

        // Everything that needs the slot is done in one critical section, and the answer is awaited
        // *outside* it. The guard is a plain `MutexGuard`, so it must not cross an `await`; a block is
        // what enforces that, rather than a comment saying so.
        //
        // The third element is the connection an awaited arm is about to use, when there is one, so
        // the wait below can poison it if this future is dropped mid-exchange. See
        // [`InvalidateOnDrop`].
        let posted = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            if !slot.is_available() {
                tracing::warn!(backend = %self.name, slot = index, "a worker died; replacing it");
                let outcome = respawn(
                    &self.name,
                    &self.spec,
                    index as u32,
                    &self.guard,
                    self.call_handler.as_ref(),
                    &mut slot,
                );
                drop(slot);
                self.refresh_stream_capability(None);
                return Err(FailedAttempt {
                    source: match outcome {
                        Ok(()) => ServerError::NoWorker {
                            backend: self.name.clone(),
                        },
                        Err(source) => source,
                    },
                    retryable: true,
                });
            }

            // Posted **under the slot lock**, which is then released before the wait. The exchange
            // never leaves the slot, and that is not tidiness: `is_available` reads whether it is
            // `Some`, so moving it out would make this slot look like a dead worker to the next
            // request and the pool would respawn it — a respawn loop, measured at 2.4k rps before it
            // was fixed.
            match slot.exchange.as_ref() {
                Some(SlotExchange::Threaded(exchange)) => {
                    match exchange.post_request_async(head, &request.body) {
                        Ok(waiting) => Ok((
                            Box::pin(waiting)
                                as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>,
                            None,
                        )),
                        Err((stage, source)) => Err((stage, source)),
                    }
                }
                // The same exchange on an awaited connection, and the wait is a future either way.
                // The connection is held in an `Arc`, so the future owns a clone and needs no borrow
                // of the slot — which is what lets the caller release the lock before awaiting it.
                Some(SlotExchange::Awaited(exchange)) => {
                    let connection = Arc::clone(exchange);
                    let awaited = Arc::clone(&connection);
                    Ok((
                        Box::pin(
                            async move { awaited.post_request_async(head, &request.body).await },
                        )
                            as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>,
                        Some(connection),
                    ))
                }
                // A slot is only chosen while it has an exchange, so this cannot happen; reported
                // rather than panicked, because a panic here would take the server down for one
                // request.
                None => {
                    drop(slot);
                    return Err(FailedAttempt {
                        source: ServerError::WorkerProtocol {
                            backend: self.name.clone(),
                            source: WorkerError::Closed("the worker has no exchange".to_string()),
                        },
                        retryable: false,
                    });
                }
            }
        };

        // The third element is the connection an awaited arm is about to use, when there is one, so
        // the wait below can poison it if this future is dropped mid-exchange. See
        // [`InvalidateOnDrop`].
        let (waiting, awaited_connection) = match posted {
            Ok(posted) => posted,
            Err((stage, source)) => {
                return Err(FailedAttempt {
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source,
                    },
                    retryable: may_retry(stage, request),
                });
            }
        };

        // Armed for an awaited connection only: a threaded exchange's cancellation is already
        // handled by the exchange thread, which owns the pipe and reports through its own channel.
        let mut invalidate = awaited_connection
            .as_ref()
            .map(|connection| InvalidateOnDrop::new(Arc::clone(connection)));

        let outcome = match tokio::time::timeout(timeout, waiting).await {
            Ok(outcome) => outcome,
            // The exchange is still blocked in a read on this worker, so the caller kills it — the
            // same contract `round_trip`'s timeout has, and `is_fatal` is what tells it to.
            Err(_) => Err((RequestStage::Reading, WorkerError::Timeout(timeout))),
        };

        // The exchange has returned, so the connection's position is known, and the failure branch
        // below is responsible for repairing the worker on its own terms.
        if let Some(guard) = invalidate.as_mut() {
            guard.disarm();
        }

        // Its fate is decided exactly as `invoke` decides it.
        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let response: WorkerResponse = match outcome {
            Ok(response) => response,
            Err((stage, source)) => {
                if source.is_fatal() {
                    slot.terminate();
                }
                // A slot without an exchange needs a replacement, exactly as in `attempt`.
                if slot.exchange.is_none() {
                    replace(
                        &self.name,
                        &self.spec,
                        &self.guard,
                        self.call_handler.as_ref(),
                        &mut slot,
                    );
                    self.refresh_stream_capability(Some((index, &slot)));
                }
                return Err(FailedAttempt {
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source,
                    },
                    // The same rule the synchronous path uses, from the same two facts.
                    retryable: may_retry(stage, request),
                });
            }
        };

        if !response.metrics.is_empty() {
            self.stash_metrics(response.metrics.to_vec());
        }
        self.after_response(&mut slot, &response);
        Ok(render(response))
    }

    /// One try at a relayed request. The counterpart of [`Self::attempt`].
    fn attempt_relayed(
        self: &Arc<Self>,
        request: &Request,
        relay: volucer_fcgi::Relay,
    ) -> std::result::Result<Delivery, FailedAttempt> {
        let queued_at = self.measure_wait.then(Instant::now);
        let lease = self.acquire_owned().map_err(|source| FailedAttempt {
            source,
            retryable: false,
        })?;
        let index = lease.index;
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);

        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if !slot.is_available() {
            tracing::warn!(backend = %self.name, slot = index, "a worker died; replacing it");
            let outcome = respawn(
                &self.name,
                &self.spec,
                index as u32,
                &self.guard,
                self.call_handler.as_ref(),
                &mut slot,
            );
            drop(slot);
            self.refresh_stream_capability(None);
            return Err(FailedAttempt {
                source: match outcome {
                    Ok(()) => ServerError::NoWorker {
                        backend: self.name.clone(),
                    },
                    Err(source) => source,
                },
                retryable: true,
            });
        }

        let Some(head) = slot.exchange.as_ref().map(|_| encode_relayed_head(request)) else {
            drop(slot);
            return Err(FailedAttempt {
                source: ServerError::WorkerProtocol {
                    backend: self.name.clone(),
                    source: volucer_worker::WorkerError::Closed(
                        "the worker has no exchange".to_string(),
                    ),
                },
                retryable: true,
            });
        };

        // The ending: release the slot, then decide whether the worker may serve again. Built here
        // because it needs the pool's own state, and moved to the exchange thread because that is
        // where the last frame is read. It holds the pool rather than the pool's fields, so the
        // lifecycle guard is still reached through the one handle that owns it.
        let started = Instant::now();
        let ending = PoolEnding {
            pool: Arc::clone(self),
            spec: Arc::clone(&self.spec),
            call_handler: self.call_handler.clone(),
            lease,
            started,
        };

        // Shared so `repair_streamed_slot` can tell whether the ending already ran: `finish`
        // replaces the worker, and replacing again here would kill the healthy replacement.
        let ended = Arc::new(std::sync::Mutex::new(Some(ending)));
        let finished = Arc::clone(&ended);
        let activity = super::exchange::StreamActivity::new();
        let outcome = match slot.exchange.as_mut() {
            Some(SlotExchange::Threaded(exchange)) => exchange.request_streamed(
                head,
                &request.body,
                self.spec.request_timeout,
                relay,
                Arc::clone(&activity),
                Box::new(move |done| {
                    if let Some(ending) = finished.lock().ok().and_then(|mut held| held.take()) {
                        ending.finish(done);
                    }
                }),
            ),
            // **An attached slot, reached from a synchronous caller.** The FastCGI front-end and the
            // control plane arrive here, and they have no runtime to lend the connection, so the
            // wait is bridged onto the pool's own — which is safe because these callers are not the
            // HTTP front-end and cannot park twelve runtime threads between them.
            //
            // The slot lock is released first: `on_end` takes it, and on a buffered answer it runs
            // inside `post_streamed_async` on this thread, so holding the guard is a self-deadlock.
            // Observed as `too many connections` at 50 rps before this was fixed.
            Some(SlotExchange::Awaited(connection)) => {
                let connection = Arc::clone(connection);
                let finished = Arc::clone(&ended);
                drop(slot);
                let opened = connection.block_on(async {
                    // The same deadline the awaited arm applies, for the same reason: a worker that
                    // accepts the head and then says nothing holds this slot for ever. Bridging
                    // through `block_on` does not make the wait bounded on its own.
                    match tokio::time::timeout(
                        self.spec.request_timeout,
                        connection.post_streamed_async(
                            head,
                            &request.body,
                            relay,
                            self.spec.request_timeout,
                            Box::new(move |done| {
                                if let Some(ending) =
                                    finished.lock().ok().and_then(|mut held| held.take())
                                {
                                    ending.finish(done);
                                }
                            }),
                        ),
                    )
                    .await
                    {
                        Ok(opened) => opened,
                        Err(_) => Err((
                            RequestStage::Reading,
                            WorkerError::Timeout(self.spec.request_timeout),
                        )),
                    }
                });
                return match opened {
                    Ok(crate::pool::Opened::Buffered(response)) => Ok(Delivery::Buffered(response)),
                    Ok(crate::pool::Opened::Relayed(opened)) => {
                        Ok(crate::pool::Delivery::Relayed(opened.relayed))
                    }
                    Err((stage, source)) => {
                        if source.is_fatal() {
                            self.repair_streamed_slot(index, &ended);
                        }
                        Err(FailedAttempt {
                            retryable: may_retry(stage, request),
                            source: ServerError::WorkerProtocol {
                                backend: self.name.clone(),
                                source,
                            },
                        })
                    }
                };
            }
            None => unreachable!("the exchange was checked immediately above"),
        };

        // The slot lock is released on **every** path before this returns: the ending re-acquires
        // it to make the recycling decision, and holding it across the body would deadlock against
        // its own callback the moment a call arrived on the exchange thread.
        drop(slot);

        match outcome {
            Ok(Ok(response)) => {
                if !response.metrics.is_empty() {
                    self.stash_metrics(response.metrics.to_vec());
                }
                Ok(Delivery::Buffered(render(response)))
            }
            // A streamed response. Its ending has already been reported to the pool on the exchange
            // thread, so there is nothing left to decide here.
            Ok(Err(opening)) => {
                self.watch_stream(index, activity, self.spec.request_timeout);
                Ok(crate::pool::Delivery::Relayed(opening.relayed))
            }
            Err((stage, source)) => {
                // `owned` was moved into the ending, which has already run — `pump_streamed` calls
                // it on every path before returning — so the slot is back in the free list.
                if source.is_fatal() {
                    // The stream desynchronised, so the worker must not serve again until it is
                    // replaced. `repair_streamed_slot` replaces only if the ending did not already.
                    self.repair_streamed_slot(index, &ended);
                }
                Err(FailedAttempt {
                    retryable: may_retry(stage, request),
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source,
                    },
                })
            }
        }
    }

    /// One try at a request, with the slot chosen here so a retry can pick a
    /// different one.
    fn attempt(&self, request: &Request) -> std::result::Result<Response, FailedAttempt> {
        // Timed from asking for a slot to holding one, which is now a single operation:
        // the lease is *taken* if a slot is free and *waited for* if the pool is full, so
        // this measures queueing and nothing else. There is no second acquisition to fold
        // in any more — the old path locked a slot in the scan and then locked the same
        // slot again to serve, and the wait lived in whichever of the two happened to
        // block.
        let queued_at = self.measure_wait.then(Instant::now);
        let lease = self.acquire().map_err(|source| FailedAttempt {
            source,
            // Nothing was sent, so nothing can be repeated: a full pool is a capacity
            // condition, not a lost request.
            retryable: false,
        })?;
        let index = lease.index();
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);

        // The lease is held for everything below and released when it drops, so this slot
        // cannot be handed to another request until this one is finished with it.
        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // A leased slot can still hold a dead worker: one that exited since its last
        // request, or that was killed, leaves its pipes at end-of-file and would look
        // healthy to anything that only inspected the exchange. The process is the only
        // thing that answers the question, which is why `is_available` asks it. The check
        // lives here rather than in the slot search now — the search is about *which* slot
        // to use, and whether its worker is alive is not something the caller can act on by
        // choosing a different one.
        if !slot.is_available() {
            tracing::warn!(backend = %self.name, slot = index, "a worker died; replacing it");
            let outcome = respawn(
                &self.name,
                &self.spec,
                index as u32,
                &self.guard,
                self.call_handler.as_ref(),
                &mut slot,
            );
            drop(slot);
            self.refresh_stream_capability(None);
            // Always retryable, and for a different reason than `invoke`'s failures are:
            // nothing was sent to this worker, so a replay cannot run anything twice whatever
            // the method is. The request simply has to be offered to a slot with a live
            // worker in it, which is what the retry does. A `respawn` that failed is retried
            // for the same reason and may land on a slot that is healthy.
            return Err(FailedAttempt {
                source: match outcome {
                    Ok(()) => ServerError::NoWorker {
                        backend: self.name.clone(),
                    },
                    Err(source) => source,
                },
                retryable: true,
            });
        }

        let response = match invoke(&mut slot, request, self.spec.request_timeout) {
            Ok(response) => response,
            Err(AttemptError { source, retryable }) => {
                // `invoke` has already decided the worker's fate: a fatal
                // failure dropped its exchange, a recoverable one put it back. So
                // a slot without an exchange is a slot that needs a replacement.
                if slot.exchange.is_none() {
                    replace(
                        &self.name,
                        &self.spec,
                        &self.guard,
                        self.call_handler.as_ref(),
                        &mut slot,
                    );
                    self.refresh_stream_capability(Some((index, &slot)));
                }
                return Err(FailedAttempt {
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source,
                    },
                    retryable,
                });
            }
        };

        // Whatever the worker said about itself on the way to answering, kept for the next scrape.
        // Taken here rather than at the scrape, because the response is about to be consumed by
        // `render` and the records live on it — and because a worker that is recycled before the next
        // scrape would otherwise take its samples with it, which is precisely when they are
        // interesting.
        if !response.metrics.is_empty() {
            self.stash_metrics(response.metrics.to_vec());
        }
        self.after_response(&mut slot, &response);
        Ok(render(response))
    }
}
