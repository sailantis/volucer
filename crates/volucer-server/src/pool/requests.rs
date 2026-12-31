use std::sync::atomic::Ordering;
use std::sync::Arc;

use volucer_fcgi::{Client, Request, Response};

use crate::error::{Result, ServerError};

use super::exchange::exchange;
#[cfg(unix)]
use super::exchange::{connect_awaited, exchange_async, retryable};
use super::permits::PermitGuard;
use super::slot::{Mode, Slot, WarmClient};
use super::*;

impl CgiPool {
    /// Number of live slots.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// The slots as a shared, `'static` handle for work that outlives a borrowed request.
    ///
    /// **A streamed response ends after the request that opened it has returned**, on a reader
    /// thread or a pump task, and that ending has to reach the slot its connection belongs to. The
    /// alternatives are both wrong: capturing `&self` is impossible (the relay may outlive any borrow
    /// the caller has), and cloning a `LifecycleGuard` is exactly what its own doc comment forbids —
    /// a second handle to a Windows job object can be closed while the first is still adopting
    /// children. A shared `Arc` around the slot list is the smallest thing that is neither.
    ///
    /// `Arc` rather than the pool itself, so the handle cannot be mistaken for ownership of the
    /// processes: dropping the pool still stops every slot, and a relay that ends afterwards finds a
    /// replaced (or emptied) list and simply does not return its connection.
    fn shared(&self) -> Arc<Vec<Mutex<Slot>>> {
        Arc::clone(&self.slots)
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Whether this pool's connections are ones a runtime drives, rather than ones a thread holds.
    /// Asked by the front-end before it decides to `await` a request, and answered from the pool
    /// rather than from the configuration: on Unix every address a slot can have — a loopback port or
    /// a unix socket — is one [`volucer_fcgi::adopt`] can hand to a runtime, so the runtime's own
    /// presence is the whole answer. On Windows it is `false` whenever an address may be a named
    /// pipe, which no runtime can drive; see [`volucer_fcgi::AsyncClient::connect`], which refuses
    /// the same case from the other side.
    ///
    /// A property of the pool, so constant for its life, which is why it can be asked per request
    /// without touching a slot.
    pub fn drives_connections(&self) -> bool {
        #[cfg(unix)]
        {
            // A pool cannot outlive its runtime: the `Option` is emptied only by `Drop`, which runs
            // after every slot has been stopped.
            self.runtime.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Send a request through the pool.
    ///
    /// Takes `&self`. Admission is per slot and *outside* the slot's lock: a request first
    /// waits for a place in a slot (`children` places, or one when prefork is off), and only
    /// then takes the lock to borrow a connection. That is what lets `children = n` serve `n`
    /// requests at once from one address while still leaving the pool able to recycle, count
    /// and kill the slot as one unit.
    ///
    /// Replacing the child process is `restart`'s job.
    pub fn request(&self, request: &Request) -> Result<Response> {
        if self.slots.is_empty() {
            return Err(ServerError::NoWorker {
                backend: self.name.clone(),
            });
        }

        let index = self.next_slot_index();
        let permits = Arc::clone(&self.permits[index]);

        // Blocking rather than refusing: the front-end's own connection limit is where a
        // request is refused, and turning a full slot into an error here would make a pool
        // that is merely busy into a source of 502s. With `children = 0` the concurrency is one,
        // so this is a mutex by another name — exactly what it replaces.
        permits.enter();
        // Given back on every path out, including the `?` below. A `Drop` guard is the only
        // way to get that right without a `catch_unwind`, and a leaked permit would shrink
        // the slot for the life of the process.
        let _permit = PermitGuard(permits);

        // The lock covers *bookkeeping only* — take a warm connection, note the endpoint —
        // and is released before any I/O. Holding it across the request is what used to make
        // a slot strictly one request at a time; with `children > 0` that would throw away
        // the whole point, because the far side can answer several at once.
        let (endpoint, taken, generation) = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let taken = match slot.take_warm(Mode::Blocking) {
                Some(WarmClient::Blocking(client)) => Some(client),
                _ => None,
            };
            (slot.endpoint.clone(), taken, Arc::clone(&slot.served))
        };

        let (response, client) =
            exchange(&endpoint, request, taken, &self.name, self.request_timeout)?;

        let served = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // A graceful replacement may have swapped the slot while this request was in flight;
            // never hand the retired generation's connection to the successor or count it there.
            if !Arc::ptr_eq(&slot.served, &generation) {
                return Ok(response);
            }
            // The connection goes back so the next request to this slot is warm. Retention is
            // per slot and bounded by concurrency, which *is* the number of processes behind the
            // address — so a warm connection is one warm child and cannot starve a sibling.
            slot.clients.push(WarmClient::Blocking(client));
            slot.served.fetch_add(1, Ordering::Relaxed) + 1
        };
        self.recycle_if_needed(index, served)?;
        Ok(response)
    }

    /// [`Self::request`], without parking the calling thread while the slot's process thinks.
    ///
    /// The awaited twin, and it exists for the reason the front-end's gate exists: on a runtime
    /// thread, `permits.enter()` parks a thread the runtime needs to keep serving. Twelve parked
    /// threads out of twelve is the stall `WorkerPool::acquire_owned_async` documents — measured
    /// there as 35–50 rps with `too many connections`, which is what a self-inflicted deadlock
    /// looks like from outside.
    ///
    /// Every *rule* is the same as the blocking path's, deliberately, because a difference between
    /// them would be a correctness bug on one:
    ///
    /// - admission is per slot and outside the slot's lock, so `children = n` still serves `n` at
    ///   once from one address;
    /// - the lock covers bookkeeping only and is released before any I/O;
    /// - the connection goes back to the slot it came from, so the next request to that slot is warm;
    /// - the permit is given back on every path out, including the `?`s below.
    ///
    /// What differs is only *which* connection and *how the place is waited for*: both paths take from
    /// the same one list, and a connection is only reused by the mode that can drive it — a mode
    /// mismatch closes it rather than opening a second, because `php-cgi` serves one *connection* at a
    /// time per child and a second would wait for the first child to finish (see [`Slot::take_warm`]).
    /// The place is taken with [`SlotPermits::enter_async`] rather than on the `Condvar` the blocking
    /// path uses.
    ///
    /// Returns `WrongProtocol` rather than falling back when the address is one this path cannot
    /// drive, because a caller that asked for an awaited exchange has already told its front-end it
    /// may `await`; answering it synchronously anyway would be the silent stall
    /// `Backend::request_async` was written to remove.
    #[cfg(unix)]
    pub async fn request_async(&self, request: &Request) -> Result<Response> {
        if self.slots.is_empty() {
            return Err(ServerError::NoWorker {
                backend: self.name.clone(),
            });
        }
        let Some(runtime) = &self.runtime else {
            return Err(ServerError::WrongProtocol {
                backend: self.name.clone(),
            });
        };

        let index = self.next_slot_index();
        let permits = Arc::clone(&self.permits[index]);
        // Awaited rather than entered: the wait yields the runtime thread instead of consuming it,
        // on the *same* count the blocking path uses.
        permits.enter_async().await;
        let _permit = PermitGuard(permits);

        // Bookkeeping only, and released before any I/O — the same critical section the blocking
        // path takes.
        let (endpoint, taken, generation) = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let taken = match slot.take_warm(Mode::Awaited) {
                Some(WarmClient::Awaited(client)) => Some(client),
                _ => None,
            };
            (slot.endpoint.clone(), taken, Arc::clone(&slot.served))
        };

        // **Every socket on this path is opened by `exchange_async`, inside the pool's runtime, and
        // never across an `await`.** See `connect_awaited`: a connection's driver is resolved when it
        // is constructed and must outlive it, so it cannot be registered on whichever runtime happens
        // to poll the future.
        let (response, client) = exchange_async(
            runtime,
            &endpoint,
            request,
            taken,
            &self.name,
            self.request_timeout,
        )
        .await?;

        let served = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !Arc::ptr_eq(&slot.served, &generation) {
                return Ok(response);
            }
            slot.clients.push(WarmClient::Awaited(client));
            slot.served.fetch_add(1, Ordering::Relaxed) + 1
        };
        self.recycle_if_needed(index, served)?;
        Ok(response)
    }

    /// Replace a slot's process when it has reached `max_requests`.
    ///
    /// Recycle on the request count, mirroring `pm.max_requests`: this is what bounds the effect of
    /// any leak in the application. `0` means never, as it does for php-fpm — see
    /// `WorkerConfig::max_requests`.
    ///
    /// Slot-wide, and deliberately: with children each counts its own requests and php-cgi offers no
    /// way to read those from outside, so the only count that exists is the one this slot has
    /// served. Replacing the slot replaces the group, which is the unit `killpg` can express anyway.
    ///
    /// `served` is the value the caller observed *before* this check, so a concurrent request that
    /// also crossed the threshold does not replace a slot the first one has already replaced — that
    /// would kill a group that has served nothing.
    ///
    /// **The buffered paths call this directly; a streamed response cannot, and does not need to.**
    /// It ends on a reader thread or a pump task, which may not stop a process tree mid-response, so
    /// [`Slot::returned`] sets `recycle_due` instead and [`Self::next_slot_index`] replaces the slot
    /// before lending it out again. Both routes read the same `max_requests` and the same counter, so
    /// a deployment cannot get one behaviour for small responses and another for large ones.
    fn recycle_if_needed(&self, index: usize, served: u64) -> Result<()> {
        let Some(max) = self.max_requests.filter(|max| *max > 0) else {
            return Ok(());
        };
        if served < max {
            return Ok(());
        }
        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.served.load(Ordering::Relaxed) >= max {
            // Recycling is a roll of one slot, so it takes the graceful path when it can: a pool at
            // `max_requests` is under load by definition, and a kill-then-bind window there would be a
            // 502 on the next request this very slot is about to serve.
            self.replace_locked(&mut slot, true)?;
        }
        Ok(())
    }

    /// Pick a slot, preferring a live one.
    ///
    /// A slot that died is restarted in place so the pool keeps its size; the
    /// alternative is a pool that silently shrinks under repeated crashes.
    ///
    /// **A slot whose `max_requests` was crossed while a streamed response was ending is replaced
    /// here**, before it is lent out again. That is the earliest safe moment: the flag is set by the
    /// reader thread or the pump task (see [`Slot::returned`]), which cannot stop a process tree
    /// while it is still unwinding a response. The permit for that request has already been released,
    /// so the replacement is not racing the body it was serving.
    fn next_slot_index(&self) -> usize {
        let count = self.slots.len();
        let base = self.cursor.fetch_add(1, Ordering::Relaxed);
        for offset in 0..count {
            let index = (base + offset) % count;
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // **A slot mid-replacement is not handed out**, and it is checked before anything
            // else for the reason the flag exists: the in-place path stops the process before it
            // binds the successor, so a request admitted here would be answered 502 by the
            // application's absence rather than by its failure. The caller then tries the next
            // slot, which is the same thing it does for a slot that died.
            if slot.replacing {
                tracing::debug!(
                    backend = %self.name,
                    slot = index,
                    "a slot is being replaced; trying the next one"
                );
                continue;
            }
            // **A predecessor that finished draining is stopped here**, on the admission path, because
            // this is the moment the pool learns that a slot became free — the same moment a retired
            // generation may be killed without truncating a response. A hand-over under continuous
            // traffic reaps itself within one request; one on an idle pool is reaped by the next sweep
            // or by shutdown, and its deadline is what bounds the wait.
            if !slot.retiring.is_empty() {
                self.retire_drained_locked(&mut slot);
            }
            if slot.recycle_due {
                slot.recycle_due = false;
                tracing::debug!(
                    backend = %self.name,
                    slot = index,
                    "a slot reached max_requests while relaying; replacing it before it serves again"
                );
                if let Err(err) = self.replace_locked(&mut slot, false) {
                    tracing::warn!(backend = %self.name, %err, "could not recycle a slot");
                    continue;
                }
                return index;
            }
            if slot.is_alive() {
                return index;
            }
            // Give up on restart here rather than in a dispatch path: if this
            // fails the slot is replaced lazily on the next tick.
            tracing::warn!(
                backend = %self.name,
                address = %slot.endpoint,
                "a FastCGI slot died; restarting"
            );
            if let Err(err) = self.replace_locked(&mut slot, false) {
                tracing::warn!(backend = %self.name, %err, "could not restart a slot");
                continue;
            }
            return index;
        }
        // Every slot is gone; the first one will be replaced on the next request.
        0
    }

    /// Send a request through the pool, relaying the body instead of buffering it.
    ///
    /// The same admission, the same slot choice and the same permit accounting as [`Self::request`],
    /// with one difference at the end: when the response does not fit in `buffer` bytes the body is
    /// pumped by a thread of its own into a bounded channel, and the caller gets the header block
    /// immediately.
    ///
    /// # Why the permit is released by the reader thread
    ///
    /// The slot is *still serving this request* while its body is being relayed — a streamed response
    /// has not finished when its head arrives. So the permit has to live until `END_REQUEST`, which
    /// happens on the reader thread. Releasing it at return time would let the pool admit `children`
    /// more requests than there are processes and queue them invisibly inside the backend.
    ///
    /// # The connection goes back, and the request is counted, on that same thread
    ///
    /// A streamed response used to drop both: the client was owned by the reader thread until the
    /// response ended and simply died there, so the next request paid for a reconnect, and `served`
    /// was incremented without anything acting on it, so `max_requests` never recycled a slot that
    /// only served large responses. Both are the buffered arm's two steps, moved to where they
    /// belong — see [`Slot::returned`]. Because a replacement cannot be made from a reader thread,
    /// crossing `max_requests` there only *marks* the slot, and [`Self::next_slot_index`] replaces it
    /// before it is lent out again.
    pub fn request_relayed(
        &self,
        request: &Request,
        buffer: usize,
        relay: volucer_fcgi::Relay,
    ) -> Result<Delivery> {
        if self.slots.is_empty() {
            return Err(ServerError::NoWorker {
                backend: self.name.clone(),
            });
        }

        let index = self.next_slot_index();
        let permits = Arc::clone(&self.permits[index]);
        permits.enter();
        // Moved into the reader thread when the response is streamed, and dropped here otherwise.
        // Either way it is released exactly once, which is why it is a guard rather than a call.
        let permit = PermitGuard(permits);

        let (endpoint, taken, generation) = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let taken = match slot.take_warm(Mode::Blocking) {
                Some(WarmClient::Blocking(client)) => Some(client),
                _ => None,
            };
            (slot.endpoint.clone(), taken, Arc::clone(&slot.served))
        };

        let mut client = match taken {
            Some(client) if client.is_reusable() => client,
            _ => Client::connect(&endpoint, Some(self.request_timeout)).map_err(|source| {
                ServerError::Worker {
                    backend: self.name.clone(),
                    source,
                }
            })?,
        };

        let delivery = client
            .request_streaming(request, buffer, relay)
            .map_err(|source| {
                // The slot's connection is mid-response or dead; nothing goes back.
                ServerError::Worker {
                    backend: self.name.clone(),
                    source,
                }
            })?;

        match delivery {
            volucer_fcgi::Delivery::Buffered(response) => {
                let served = {
                    let mut slot = self.slots[index]
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if !Arc::ptr_eq(&slot.served, &generation) {
                        return Ok(Delivery::Buffered(response));
                    }
                    slot.clients.push(WarmClient::Blocking(client));
                    slot.served.fetch_add(1, Ordering::Relaxed) + 1
                };
                self.recycle_if_needed(index, served)?;
                Ok(Delivery::Buffered(response))
            }
            volucer_fcgi::Delivery::Streamed(stream) => {
                let served = generation;
                let slots = self.shared();
                let max_requests = self.max_requests;
                // **Both the permit and the count are released on the reader thread**, and the
                // connection goes back to the slot: a streamed response ends on that thread, so it
                // is the only place that knows the slot is free again. See [`Slot::returned`].
                let report = crate::relay::spawn_reader(
                    self.name.clone(),
                    client,
                    stream,
                    move |client, stream| {
                        // Only a stream that reached `END_REQUEST` leaves a connection worth
                        // keeping; a truncated or failed one is dropped here, which closes it and
                        // hands the child back.
                        let warm = (stream.is_finished() && client.is_reusable())
                            .then(|| WarmClient::Blocking(client));
                        {
                            let mut slot = slots[index]
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            slot.returned(&served, max_requests, warm);
                        }
                        drop(permit);
                    },
                )
                .map_err(|source| ServerError::Spawn {
                    binary: std::path::PathBuf::from("volucer-relay"),
                    source,
                })?;
                Ok(Delivery::Relayed(report))
            }
        }
    }

    /// [`Self::request_relayed`], without parking the calling thread while the slot's process thinks.
    ///
    /// The awaited twin, and the rules are the blocking one's unchanged: the permit is held until
    /// `END_REQUEST` because the slot is still serving the request while its body is being relayed,
    /// and the connection, the served count and `max_requests` are settled by whatever finishes the
    /// body — see [`Slot::returned`]. The head read and every body chunk are bounded by
    /// `request_timeout_ms`, exactly as the buffered path is.
    ///
    /// What differs is what pumps the body and where the endpoint comes from — see
    /// [`Self::request_async`] for both, and [`crate::backend`]'s `external_relayed_async` for the
    /// same shape on the `external` backend.
    #[cfg(unix)]
    pub async fn request_relayed_async(
        &self,
        request: &Request,
        buffer: usize,
        relay: volucer_fcgi::Relay,
    ) -> Result<Delivery> {
        if self.slots.is_empty() {
            return Err(ServerError::NoWorker {
                backend: self.name.clone(),
            });
        }
        let Some(runtime) = &self.runtime else {
            return Err(ServerError::WrongProtocol {
                backend: self.name.clone(),
            });
        };

        let index = self.next_slot_index();
        let permits = Arc::clone(&self.permits[index]);
        permits.enter_async().await;
        // Moved into the pump task when the response is streamed, and dropped here otherwise.
        // Either way it is released exactly once, which is why it is a guard rather than a call.
        let permit = PermitGuard(permits);

        let (endpoint, taken, generation) = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let taken = match slot.take_warm(Mode::Awaited) {
                Some(WarmClient::Awaited(client)) => Some(client),
                _ => None,
            };
            (slot.endpoint.clone(), taken, Arc::clone(&slot.served))
        };

        // One retry on a transport error, on the same terms as the blocking path: a slot may have
        // recycled between requests without the address changing, and `php-cgi` closes the
        // connection even when keep-alive was requested. Never on a deadline — see
        // `backend::is_deadline_expired`, which is the same predicate the blocking path consults.
        //
        // The connection is opened by `connect_awaited`, on the pool's runtime — see there for why it
        // cannot be an `await` on this path.
        let mut client = match taken {
            Some(client) if client.is_reusable() => client,
            _ => connect_awaited(runtime, &endpoint, &self.name, self.request_timeout)?,
        };
        let mut attempt = 0;
        // **Bounded, like the buffered exchange.** The head read is where a backend that accepts the
        // request and then says nothing would park this future — and the slot's permit with it — for
        // ever, because the awaited socket has no `SO_RCVTIMEO` to stop it (`prepare_for_async`
        // clears it). The body is bounded per chunk below, for the same reason.
        let delivery = loop {
            match tokio::time::timeout(
                self.request_timeout,
                client.request_streaming(request, buffer, relay),
            )
            .await
            {
                Ok(Ok(delivery)) => break delivery,
                Ok(Err(err))
                    if attempt == 0
                        && retryable(&err)
                        && crate::backend::request_is_idempotent(request)
                        && !crate::backend::is_deadline_expired(&err) =>
                {
                    attempt += 1;
                    client = connect_awaited(runtime, &endpoint, &self.name, self.request_timeout)?;
                }
                Ok(Err(source)) => {
                    // **Named as the deadline it is**, exactly as the blocking path does: the
                    // operator configured `request_timeout_ms`, and a message that says "socket
                    // timeout" sends them looking for a network problem that does not exist.
                    return Err(crate::backend::deadline_or_worker(
                        &self.name,
                        self.request_timeout,
                        source,
                    ));
                }
                Err(_) => {
                    return Err(crate::backend::deadline_expired(
                        &self.name,
                        self.request_timeout,
                    ));
                }
            }
        };

        match delivery {
            volucer_fcgi::Delivery::Buffered(response) => {
                let served = {
                    let mut slot = self.slots[index]
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if !Arc::ptr_eq(&slot.served, &generation) {
                        return Ok(Delivery::Buffered(response));
                    }
                    slot.clients.push(WarmClient::Awaited(client));
                    slot.served.fetch_add(1, Ordering::Relaxed) + 1
                };
                self.recycle_if_needed(index, served)?;
                Ok(Delivery::Buffered(response))
            }
            volucer_fcgi::Delivery::Streamed(stream) => {
                let served = generation;
                let slots = self.shared();
                let max_requests = self.max_requests;
                let timeout = self.request_timeout;
                let head = stream.head().to_vec();
                let head_duration = stream.head_duration();
                let verdict = crate::relay::Verdict::new();
                // The pump publishes through its own clone of the handles. `Verdict` clones the two
                // `Arc`s and never the answer, so there is one verdict either way.
                let published = verdict.clone();
                let (sender, receiver) = crate::relay::channel();
                let backend = self.name.clone();

                // **A task, not a thread** — the difference between this and
                // `crate::relay::spawn_reader`. The blocking client must be pumped by a thread
                // because `blocking_send` on a runtime worker would consume the thread the receiver
                // needs to drain the channel; an awaited client has no such problem, because
                // `send` is a future. That is the whole of what this path buys on a large response.
                tokio::spawn(async move {
                    let mut stream = stream;
                    let mut failed = false;
                    loop {
                        // **Every chunk is bounded by the same deadline as the head.**
                        // `SO_RCVTIMEO` is cleared on an adopted socket, so without this a backend
                        // that stalls half way through a body would park this task — and the slot's
                        // permit — for ever. A per-chunk budget rather than a whole-body one,
                        // because a large response legitimately takes longer than
                        // `request_timeout_ms`; what the deadline means here is "the backend stopped
                        // answering", which is exactly one read.
                        match tokio::time::timeout(timeout, client.next_chunk(&mut stream)).await {
                            Ok(Ok(Some(chunk))) => {
                                if sender.send(bytes::Bytes::from(chunk)).await.is_err() {
                                    // The client went away: drain rather than abandon, so the
                                    // slot's connection is not left half-read.
                                    while let Ok(Ok(Some(_))) = tokio::time::timeout(
                                        timeout,
                                        client.next_chunk(&mut stream),
                                    )
                                    .await
                                    {}
                                    break;
                                }
                            }
                            Ok(Ok(None)) => break,
                            Ok(Err(err)) => {
                                tracing::warn!(
                                    backend = %backend,
                                    %err,
                                    "a streamed response failed part way through"
                                );
                                failed = true;
                                break;
                            }
                            Err(_) => {
                                tracing::warn!(
                                    backend = %backend,
                                    timeout_ms = timeout.as_millis() as u64,
                                    "a streamed response stalled past `request_timeout_ms`; \
                                     abandoning the connection"
                                );
                                failed = true;
                                break;
                            }
                        }
                    }
                    let complete = stream.is_finished() && !failed;
                    published.publish(stream.stderr(), complete);
                    // **The connection goes back to the slot it came from**, exactly as the
                    // buffered arm above does, so a streamed response does not force the next
                    // request to reconnect. Only when it is genuinely reusable: a truncated or
                    // stalled stream leaves a connection mid-response, and `take_warm`'s `retain`
                    // would drop it there anyway — dropping it here closes the child sooner.
                    let warm = client.is_reusable().then_some(WarmClient::Awaited(client));
                    // The slot serves this request until its last byte, so the count — and
                    // `max_requests`, which the flag defers to the next slot hand-out — are
                    // recorded here and nowhere earlier. The permit follows, last, so a request
                    // admitted in this window cannot see a slot that has not been counted.
                    {
                        let mut slot = slots[index]
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        slot.returned(&served, max_requests, warm);
                    }
                    drop(permit);
                });

                Ok(Delivery::Relayed(crate::relay::Relayed::new(
                    head,
                    receiver,
                    head_duration,
                    verdict,
                )))
            }
        }
    }
}
