use super::exchange;
use super::wire;
use super::*;

/// The pool's free slots, and how many requests are owed one.
///
/// The two live under one mutex because they have to be read together: a slot on the list that
/// a waiter has already been woken for is not available to a request arriving now, and that is
/// only knowable if the count and the list are consistent.
#[derive(Debug, Default)]
pub(super) struct FreeSlots {
    pub(super) ids: Vec<usize>,
    /// Requests parked waiting for a slot.
    ///
    /// Counted so an arriving request can tell whether the next release is already owed to
    /// someone. Waking a waiter and that waiter re-acquiring the mutex are not atomic, so
    /// without this a later request can barge into the gap and take the slot the woken waiter
    /// was told about — the classic barging problem, and under sustained load it is what would
    /// preserve a tail: the requests that queue would be the ones repeatedly overtaken, which
    /// is the unfairness this change exists to remove.
    pub(super) waiters: usize,
}

impl FreeSlots {
    /// The slot a request arriving now may take.
    ///
    /// `None` while any request is parked: the next release is owed to one of them, and giving
    /// it to a newcomer instead would leave the parked request waiting for a slot that has
    /// already been handed out.
    fn take_available(&mut self) -> Option<usize> {
        if self.waiters > 0 {
            return None;
        }
        self.ids.pop()
    }

    /// The slot a parked request takes when it is woken.
    ///
    /// Identical to [`FreeSlots::take_available`] except that it does not check the waiter
    /// count — a parked request *is* the waiter that count is about. Keeping them separate is
    /// what makes the barging rule legible: the only thing distinguishing a newcomer from a
    /// request that has been waiting is which of these two it is allowed to call.
    fn take_woken(&mut self) -> Option<usize> {
        self.ids.pop()
    }

    /// Whether `index` is on the list.
    pub(super) fn contains(&self, index: usize) -> bool {
        self.ids.contains(&index)
    }
}

/// Returns a queued waiter's count when it leaves the queue for any reason, including a cancelled
/// future (a client that disconnected while waiting). Without this, each cancellation left
/// `waiters` higher forever and permanently forced every request onto the slow path.
struct WaiterGuard<'a> {
    pool: &'a WorkerPool,
    active: bool,
}

impl WaiterGuard<'_> {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut free = self
            .pool
            .free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        free.waiters = free.waiters.saturating_sub(1);
        drop(free);
        // A slot released for this waiter while it was being dropped is handed on.
        self.pool.released.notify_one();
        self.pool.slot_freed.notify_one();
    }
}

/// A slot handed to one request for as long as it serves it.
/// The fairness mechanism, and therefore the reason a request cannot be served on a slot
/// another request is using: a lease can only be obtained for a slot sitting in the pool's
/// free list, and holding it is what keeps it out of that list. No request has to be
/// *told* a slot is free, which was the old scan's job and its defect — it asked whether a
/// worker was healthy, took the mutex to find out, and left a window in which two requests
/// could both be told the same slot was theirs.
///
/// `Drop` is what returns the slot, and that is deliberate: the request path has several
/// early returns — a protocol error, a worker that died mid-request — and a release that
/// had to be written at each of them is a release that will eventually be missed. A leaked
/// slot is not a lost request, it is a pool that silently shrinks.
///
/// The queue is fair, and it is bounded by [`WorkerPool::max_wait`]: a request that waits
/// longer than the bound is refused with `503` rather than parked indefinitely, because an
/// unbounded wait is what made the p99 grow without limit in the first place.
pub(super) struct Lease<'a> {
    pool: &'a WorkerPool,
    index: usize,
}

impl<'a> Lease<'a> {
    pub(super) fn index(&self) -> usize {
        self.index
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.pool.release(self.index);
    }
}

/// Invalidate an awaited connection if the request it belongs to is abandoned.
///
/// **A cancelled future releases its slot but leaves the wire mid-exchange.** Every awaited path
/// holds its [`OwnedLease`] inside a local, and a dropped future drops that local — so the slot goes
/// back on the free list while the connection still holds whatever half of an exchange was in
/// flight. The next request to lease the slot then reads the abandoned answer as its own, which is
/// the frame-desynchronisation failure the whole pool exists to avoid, and it presents as a
/// mysterious wrong response rather than as an error.
///
/// Armed *after* the exchange has been posted and disarmed only on the paths that know the
/// connection's position: a completed exchange, or a failure the caller has already decided to
/// repair. Everything else — a client that went away, a `select!` that chose another branch, a
/// shutdown — leaves it armed and the worker is replaced rather than trusted.
pub(super) struct InvalidateOnDrop {
    connection: Arc<wire::AsyncExchange>,
    armed: bool,
}

impl InvalidateOnDrop {
    pub(super) fn new(connection: Arc<wire::AsyncExchange>) -> Self {
        InvalidateOnDrop {
            connection,
            armed: true,
        }
    }

    /// The exchange ended where the caller can see it, so the connection's position is known.
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InvalidateOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.connection.poison();
        }
    }
}

/// A slot released from wherever an async request finished, rather than borrowed from the caller.
///
/// # Why the ordinary lease cannot do this
///
/// A streamed response keeps its slot until the last byte of its body, and that byte is read on the
/// worker's **exchange thread** — created when the worker boots, outliving every request. So the
/// thing that releases the slot cannot borrow the pool: the borrow ends when `request_relayed`
/// returns, and the body outlives that.
///
/// `request_relayed` therefore takes `&Arc<Self>` and hands out this instead, which is the same
/// release through a different owner. One `release`, so the free list cannot drift; the only
/// difference is where the reference count came from.
pub(super) struct OwnedLease {
    pool: Arc<WorkerPool>,
    pub(super) index: usize,
}

impl Drop for OwnedLease {
    fn drop(&mut self) {
        self.pool.release(self.index);
    }
}

/// Mark a slot as having served a request, the way [`WorkerPool::release`] does.
///
/// `true` is what makes the *next* sweep leave this slot alone: the worker's read has only now
/// returned to waiting, and a `PING` written immediately after a response is a frame the worker may
/// still be parsing its own answer around. Named rather than inlined so the direction is stated once
/// and a test can drive it — see `a_released_slot_is_used_until_a_sweep_clears_it`, which exists
/// because the store was `false` and the flag therefore never became `true` at all.
fn mark_used(flags: &[AtomicBool], index: usize) {
    if let Some(used) = flags.get(index) {
        used.store(true, Ordering::Relaxed);
    }
}

/// Claim a slot for this sweep: `true` means it was used since the last one, so leave it alone.
///
/// A `swap`, so the claim and the clear are one operation and a slot that served a request between
/// two sweeps is skipped exactly once. An index with no flag — a pool that never pings — answers
/// `true`, because a slot nothing tracks has no evidence of being idle.
pub(super) fn claim_idle(flags: &[AtomicBool], index: usize) -> bool {
    flags
        .get(index)
        .map(|used| used.swap(false, Ordering::Relaxed))
        .unwrap_or(true)
}

/// Whether a slot is **leased right now**, which is the only honest idleness test for a sweep.
///
/// The slot's `Mutex` cannot answer this for an awaited request: `attempt_async` and the relayed
/// paths post the exchange and then *release* the guard before awaiting it, so the mutex is
/// unlocked for the entire time a worker is thinking. A sweep that used `try_lock` as its busiest
/// test would therefore find an awaited slot "idle" mid-request, take the lock, and write a `PING`
/// into the connection while the request's own answer is still on it.
///
/// The free list is the pool's existing answer to "may a request be given this slot", written under
/// the same lock at the same moment it is taken and returned, so it is the answer that cannot drift.
pub(super) fn is_leased(leased: &[AtomicBool], index: usize) -> bool {
    leased
        .get(index)
        .map(|leased| leased.load(Ordering::Acquire))
        // No bookkeeping, so no evidence — treat it as leased and leave it alone.
        .unwrap_or(true)
}

/// One worker process and the pipes to talk to it on.
///
/// `exchange` is `None` whenever the worker must not be used: after a fatal
/// protocol failure, and after the worker has been stopped. A request in flight
/// leaves it `Some` — the exchange thread stays alive across requests, and the
/// slot's lock is what keeps two requests off one worker.
#[derive(Debug)]
pub(super) struct Slot {
    /// This slot's position in the pool.
    ///
    /// Kept on the slot rather than passed to every replacement, because a replacement has to
    /// reach the *same* address: on a unix socket the index is part of the path, so a
    /// `respawn` that did not know it would bind a second socket and leave the pool dialling
    /// the first.
    pub(super) index: u32,
    pub(super) link: Link,
    pub(super) exchange: Option<SlotExchange>,
    /// The handshake answer, kept so a diagnostic can say which PHP and SAPI the
    /// slot is actually running.
    pub(super) hello: HelloAck,
    /// Requests this worker has served, for `max_requests`.
    pub(super) served: u64,
    /// The peak resident set the worker last reported, in bytes.
    ///
    /// The peak, not the current usage, because a high-water mark is what a leak
    /// threshold wants: a transient spike during one request is the interesting
    /// event, and it is exactly what a spot check between requests would miss.
    ///
    /// `memory_get_peak_usage(true)` is itself monotonic from process start, so on
    /// its own it would make this a "has this worker *ever* peaked" flag — a worker
    /// that legitimately peaked once would be recycled after every subsequent
    /// request, one application boot per request. The SDK avoids that by calling
    /// `memory_reset_peak_usage()` after reading the figure (present from PHP 8.2,
    /// which is the SDK's floor; a version below it leaves the report monotonic
    /// rather than failing), so the number in `END` measures the request that just
    /// finished. Verified in the PHP source: `zend_memory_reset_peak_usage` sets
    /// `real_peak = real_size`.
    ///
    /// A worker that does not use the SDK, or speaks an older protocol revision,
    /// may still report a cumulative figure. The pool acts on what it is told.
    pub(super) peak_memory_bytes: u64,
}

/// Where a slot gets a request, which is a property of *how the worker was reached* rather than of
/// the protocol.
///
/// Both variants speak the same wire format and obey the same one-request-at-a-time rule; what
/// differs is which thread owns the connection. A spawned worker's pipes are blocking and have no
/// portable read timeout, so a thread parks on them and can be given up on — the process is the
/// cancellation token. An attached worker's socket is awaitable, so the front-end's runtime drives
/// it and there is nothing to park.
///
/// **This is the whole of the optimisation.** Measured before it existed, an attach request cost
/// two cross-thread wakeups and ~13 µs of CPU per request in thread bookkeeping, while an
/// `upstream` backend — which awaits hyper's pooled client inline — cost none. The transport was
/// never the difference; the thread was.
#[derive(Debug)]
pub(super) enum SlotExchange {
    /// A spawned worker's pipes, and the thread that owns them for the worker's whole life.
    Threaded(exchange::ChannelExchange),
    /// An attached worker's connection, driven by a runtime.
    Awaited(Arc<wire::AsyncExchange>),
}

impl SlotExchange {
    /// The awaited connection, when this slot has one.
    pub(super) fn awaited(&self) -> Option<&Arc<wire::AsyncExchange>> {
        match self {
            SlotExchange::Awaited(exchange) => Some(exchange),
            SlotExchange::Threaded(_) => None,
        }
    }

    /// Ask this slot's worker for a `PONG`, whatever thread or runtime owns the connection.
    ///
    /// The one operation the pool performs on a slot it does not intend to serve a request with,
    /// so it is the one place the two variants are dispatched rather than chosen between. Both
    /// paths end in the same protocol exchange; only who is allowed to touch the connection
    /// differs, which is the whole content of [`SlotExchange`].
    ///
    /// `&mut self` for the threaded arm, which posts through a `&mut self` sender, and borrowed
    /// rather than taken so the caller keeps the slot it holds the lock for — moving the exchange
    /// out would make the slot look dead to [`Slot::is_available`].
    pub(super) fn ping(
        &mut self,
        timeout: Duration,
    ) -> std::result::Result<(), (RequestStage, WorkerError)> {
        match self {
            SlotExchange::Threaded(exchange) => exchange.ping(timeout),
            // Bridged on the pool's own runtime, which is the runtime that owns the connection's
            // waker and therefore the only one that may poll it. Called from the keepalive thread,
            // which is not inside a runtime, so this takes `block_on`'s out-of-runtime path and
            // parks only itself for the length of one round trip.
            SlotExchange::Awaited(exchange) => {
                let connection = Arc::clone(exchange);
                exchange.block_on(async move {
                    match tokio::time::timeout(timeout, connection.ping()).await {
                        // A `PONG` that does not arrive is reported as a timeout and nothing more:
                        // whether it means "busy", "slow" or "gone" is the caller's decision, and the
                        // pool makes it from the worker's own advertised capability.
                        Err(_) => Err((RequestStage::Reading, WorkerError::Timeout(timeout))),
                        // Nothing was sent that could fail in the send phase, so every failure here
                        // belongs to the read — the same attribution `Exchange::Ping` makes on the
                        // threaded path.
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(source)) => Err((RequestStage::Reading, source)),
                    }
                })
            }
        }
    }
}

impl Slot {
    pub(super) fn from_boot(ready: Ready, index: u32) -> Self {
        Slot {
            index,
            link: ready.link,
            exchange: Some(ready.exchange),
            hello: ready.ack,
            served: 0,
            peak_memory_bytes: 0,
        }
    }

    /// Whether this worker can be handed a request.
    ///
    /// Two independent conditions: the pipes are still attached (a worker that
    /// failed to boot or was discarded has none) and the process has not exited.
    /// `try_wait` is the only portable way to ask the second question, and it
    /// matters: a worker that died leaves its pipes at end-of-file, so without it
    /// the pool would confidently hand out a worker that is already gone.
    ///
    /// An attached slot has no `try_wait`: see [`Link::is_alive`] for why the honest answer
    /// there is "the connection is still open", and why that is the same window a spawned
    /// worker has.
    ///
    /// **A connection whose exchange has ended is not available either**, and that is a third
    /// condition rather than a refinement of the first. [`wire::AsyncExchange::poison`] marks a
    /// connection whose position on the wire is unknown — an abandoned exchange — and `is_ended` is
    /// also set once a fatal read failure closes it. Both mean the *next* request cannot be served
    /// here, so treating the slot as available would answer that request with a protocol error and
    /// only then replace the worker: a client's failed `POST` in exchange for cleanup this could do
    /// first. Asked here so every caller — `attempt`, `attempt_async`, both relayed paths — repairs
    /// the slot before handing it out.
    pub(super) fn is_available(&mut self) -> bool {
        self.exchange.is_some() && self.link.is_alive() && !self.connection_ended()
    }

    /// Whether this slot's awaited connection has been closed or abandoned.
    fn connection_ended(&self) -> bool {
        match &self.exchange {
            Some(SlotExchange::Awaited(exchange)) => exchange.is_ended(),
            // A threaded exchange has no such flag: its thread reports through the channel, and a
            // dead worker is what `link.is_alive` already covers.
            Some(SlotExchange::Threaded(_)) | None => false,
        }
    }
    /// Kill the worker and drop its pipes.
    pub(super) fn terminate(&mut self) {
        // The exchange thread goes first, so nothing can read or write a
        // half-written frame while the process is being reaped.
        self.exchange = None;
        // The *group*, not the pid: a worker that forked children of its own — a prefork
        // supervisor — would otherwise leave them running with no configuration and no way to
        // be reached again. See `lifecycle::kill`. An attached worker has no process to kill,
        // and closing its connection here is the whole of that teardown.
        let _ = self.link.kill();
        let _ = self.link.wait();
    }

    /// Ask the worker to stop, and make sure that it does.
    ///
    /// Two signals go out, in this order: a `CONTROL drain` frame so the worker
    /// can flush and clean up, then the close of the connection, which is the
    /// shutdown mechanism that cannot fail — the worker's read loop returns and
    /// the process exits on its own. On the default transport the close is
    /// end-of-file on the worker's stdin; on the socket transport it is the socket
    /// closing, which the worker's read sees the same way. The frame is queued ahead
    /// of the close, so the worker sees both signals in order. Waiting for the
    /// acknowledgement would need a deadline for no gain. Killing is only the
    /// fallback for a worker that ignores both.
    pub(super) fn stop(&mut self) {
        if let Some(exchange) = self.exchange.take() {
            match exchange {
                SlotExchange::Threaded(mut exchange) => {
                    // The control frame is unsolicited — no request id — and the exchange thread
                    // will not return an answer, because nothing reads it: the next thing to happen
                    // is the close below.
                    let payload =
                        <volucer_worker::Json as volucer_worker::Codec>::encode(&Control::Drain)
                            .expect("a unit enum serializes");
                    let _ = exchange.send(MessageType::Control, UNSOLICITED, &payload, 0);
                    exchange.close();
                }
                // The same frame and then the same close, on the connection's own runtime because
                // nobody else may poll it.
                SlotExchange::Awaited(exchange) => exchange.block_on(exchange.drain_and_close()),
            }
        }
        self.wait_or_kill(EXIT_TIMEOUT);
    }

    /// Wait for the process to exit, killing it if it does not.
    ///
    /// **An attached worker is not waited for at all**, and the skip is not an optimisation: there
    /// is nothing this process could observe. `waitpid` only works on a child, and `Link::is_alive`
    /// answers `true` for an attached slot by design, so entering the loop below could not
    /// terminate on the event it waits for — it would spend the whole `EXIT_TIMEOUT` per slot, in
    /// series. Sixteen attached slots therefore cost thirty-two seconds of shutdown, which is
    /// longer than the default `shutdown_timeout_ms`; the server's own drain expiry then abandoned
    /// in-flight requests and logged the count, which is precisely the truncation the drain exists
    /// to prevent. `Link::is_waitable` is the question, asked once, and the connection close in
    /// `stop` is already the whole of an attached slot's teardown.
    fn wait_or_kill(&mut self, timeout: Duration) {
        if !self.link.is_waitable() {
            return;
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !self.link.is_alive() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.link.kill();
        let _ = self.link.wait();
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // The safety net for the paths that return early: a worker whose slot is
        // dropped must not survive, whatever happened before.
        self.terminate();
    }
}

impl WorkerPool {
    /// Take a slot, or refuse the request once `max_wait` is up.
    ///
    /// This is the whole slot-assignment mechanism, and it is a fair queue over a free list
    /// rather than a scan. The difference is not stylistic: the old scan asked each candidate
    /// slot whether its worker was *healthy*, which is not the same question as whether the
    /// slot was *free*, and it released the mutex before the caller took it again — so under
    /// load several threads were told the same slot was theirs and then raced for it,
    /// queueing behind one worker while others sat idle. A slot only leaves the free list
    /// when it is leased and only returns when that lease drops, so two requests cannot be
    /// given the same one, and a request waits for the slot it was given rather than for
    /// whichever worker the cursor happened to point at.
    ///
    /// The waiter's own lock is held across the whole wait loop, which is what makes a
    /// release and a wake-up one step rather than two: `release` cannot take the free list to
    /// push a slot until this thread is parked, so a slot cannot be pushed while the waiter is
    /// between checking and waiting, and no wake-up can be lost.
    pub(super) fn acquire(&self) -> Result<Lease<'_>> {
        let index = self.acquire_index()?;
        Ok(Lease { pool: self, index })
    }

    /// How many requests are parked waiting for a slot right now.
    pub(crate) fn waiters(&self) -> usize {
        self.free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .waiters
    }

    /// Take a slot for a *streamed* request, as something that can outlive this call.
    ///
    /// Same acquisition as [`Self::acquire`] and deliberately not a second implementation: a streamed
    /// response keeps its slot until its last byte, which is read on the worker's exchange thread, so
    /// the token has to own a share of the pool. What must **not** happen is what a borrow-then-convert
    /// would do — dropping the borrowed lease to create the owned one releases the slot immediately,
    /// letting another request onto a worker that is mid-response.
    pub(super) fn acquire_owned(self: &Arc<Self>) -> Result<OwnedLease> {
        let index = self.acquire_index()?;
        Ok(OwnedLease {
            pool: Arc::clone(self),
            index,
        })
    }

    /// Take a slot for an **awaited** request, without parking a runtime thread.
    ///
    /// The waiting counterpart of [`Self::acquire_index`], and it exists because the two waits are
    /// not interchangeable. `acquire_index` parks the calling thread on a `Condvar` when the pool is
    /// full, and on the HTTP front-end that thread is a runtime thread: at `c=100` with twelve
    /// workers, a hundred requests park twelve runtime threads and **nothing is left to run the code
    /// that releases a slot**. Measured as a hard stall — 35–50 rps with `too many connections`.
    ///
    /// The fairness rule is the same one, deliberately: `take_available` refuses while a waiter is
    /// counted, so a newcomer cannot barge into the gap between a release and a woken waiter
    /// re-acquiring. What differs is only how this request waits — a `tokio` notification rather
    /// than a parked thread — so the count is incremented before the first check and decremented on
    /// every exit.
    pub(super) async fn acquire_owned_async(self: &Arc<Self>) -> Result<OwnedLease> {
        if let Some(index) = self.take_free() {
            return Ok(OwnedLease {
                pool: Arc::clone(self),
                index,
            });
        }
        if self.slots.is_empty() {
            return Err(ServerError::NoWorker {
                backend: self.name.clone(),
            });
        }
        let Some(limit) = self.max_wait else {
            return Err(ServerError::AllBusy {
                backend: self.name.clone(),
            });
        };

        self.no_free_workers.fetch_add(1, Ordering::Relaxed);
        let deadline = tokio::time::Instant::now() + limit;
        {
            let mut free = self
                .free
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            free.waiters += 1;
            if let Some(index) = free.take_woken() {
                free.waiters -= 1;
                // Under the lock, so the keepalive cannot see this slot as free in the window
                // between the free list dropping it and the lease recording that it was taken.
                self.mark_leased(index);
                drop(free);
                return Ok(OwnedLease {
                    pool: Arc::clone(self),
                    index,
                });
            }
        }

        let mut waiter = WaiterGuard {
            pool: self.as_ref(),
            active: true,
        };
        loop {
            // **Registered before the check**, which is what makes a release between the check and
            // the wait impossible to lose: `enable()` arms the notification, and the loop re-checks
            // after every wake, so a permit is never dropped on the floor.
            let notified = self.slot_freed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut free = self
                    .free
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(index) = free.take_woken() {
                    free.waiters -= 1;
                    waiter.disarm();
                    // Under the lock, like every other take site: the keepalive must not be able to
                    // observe this slot as free between the free list dropping it and the lease
                    // recording the take. This is the path *every* queued awaited request takes when
                    // a release wakes it, so omitting it here left the flag false for the whole
                    // request — including the await on the worker, when the slot mutex is unlocked
                    // and the keepalive's only other test cannot see the request at all.
                    self.mark_leased(index);
                    drop(free);
                    return Ok(OwnedLease {
                        pool: Arc::clone(self),
                        index,
                    });
                }
            }

            match tokio::time::timeout_at(deadline, notified).await {
                Ok(()) => continue,
                Err(_) => {
                    let mut free = self
                        .free
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    // The deadline can race a release, so the slot is taken if one appeared: a 503
                    // for a slot that was handed back is the one outcome worth avoiding here.
                    let index = free.take_woken();
                    free.waiters -= 1;
                    waiter.disarm();
                    if let Some(index) = index {
                        self.mark_leased(index);
                    }
                    drop(free);
                    return match index {
                        Some(index) => Ok(OwnedLease {
                            pool: Arc::clone(self),
                            index,
                        }),
                        None => Err(ServerError::AllBusy {
                            backend: self.name.clone(),
                        }),
                    };
                }
            }
        }
    }

    /// The acquisition every lease form shares.
    pub(super) fn acquire_index(&self) -> Result<usize> {
        if self.slots.is_empty() {
            return Err(ServerError::NoWorker {
                backend: self.name.clone(),
            });
        }

        // Fast path: take what is free, but only if no parked request is already owed it.
        // Without that condition a constant trickle of new arrivals would take every released
        // slot before a woken waiter could re-acquire the mutex, and the requests that queued
        // would be the ones starved — a tail kept alive by the fix itself.
        if let Some(index) = self.take_free() {
            return Ok(index);
        }

        // No slot is free, so this request is about to be charged for someone else's work.
        // That is unavoidable — twelve workers cannot serve thirty-two clients — and the only
        // question is how long it is allowed to be charged for.
        let Some(limit) = self.max_wait else {
            return Err(ServerError::AllBusy {
                backend: self.name.clone(),
            });
        };

        self.no_free_workers.fetch_add(1, Ordering::Relaxed);
        let deadline = Instant::now() + limit;
        let mut free = self
            .free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        free.waiters += 1;
        loop {
            if let Some(index) = free.take_woken() {
                free.waiters -= 1;
                // Under the lock: the keepalive must not see this slot as free between the free list
                // dropping it and the lease recording the take.
                self.mark_leased(index);
                drop(free);
                return Ok(index);
            }
            let now = Instant::now();
            if now >= deadline {
                // Waiting has stopped being queueing and started being a leak. A 503 is the
                // honest answer, and it is what bounds the tail.
                free.waiters -= 1;
                return Err(ServerError::AllBusy {
                    backend: self.name.clone(),
                });
            }
            let (guard, _timeout) = self
                .released
                .wait_timeout(free, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            free = guard;
        }
    }

    /// Mark a slot leased, under the free list's lock so the two cannot be observed disagreeing.
    pub(super) fn mark_leased(&self, index: usize) {
        if let Some(leased) = self.leased.get(index) {
            leased.store(true, Ordering::Release);
        }
    }

    /// Mark a slot free again, under the free list's lock.
    pub(super) fn mark_free(&self, index: usize) {
        if let Some(leased) = self.leased.get(index) {
            leased.store(false, Ordering::Release);
        }
    }

    /// Take a free slot, if one is free *and* not already owed to a parked request.
    pub(super) fn take_free(&self) -> Option<usize> {
        let mut free = self
            .free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let index = free.take_available()?;
        // Under the lock, so the keepalive cannot observe the slot as free in the window between
        // removing it and recording that it was taken.
        self.mark_leased(index);
        Some(index)
    }

    /// Take `index` if it is free, for [`WorkerPool::restart`].
    pub(super) fn take_specific(&self, index: usize) -> Option<usize> {
        let mut free = self
            .free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let at = free.ids.iter().position(|free| *free == index)?;
        let index = free.ids.swap_remove(at);
        self.mark_leased(index);
        Some(index)
    }

    /// Take `index` for a **sweep**, waiting for the request on it to finish rather than giving up.
    ///
    /// The difference from [`Self::take_specific`] is the whole reason a rolling restart can finish on
    /// a saturated pool. A sweep behind real traffic finds every slot busy almost every time it looks,
    /// so a sweep that gave up on the first miss would report `0 replaced; 8 busy` pass after pass and
    /// never converge: measured on an eight-slot pool behind sixteen connections, it made *no*
    /// progress in thirty of forty passes and stalled at `2 replaced; 6 busy`.
    ///
    /// That is not a throughput problem, it is a correctness one. The hand-over is a state machine —
    /// the predecessor is retired only when every slot has migrated — so a sweep that cannot finish
    /// leaves two masters running for ever, and every later sweep inherits the same unfinished state.
    ///
    /// Waiting is safe here in a way it is not on the request path: a sweep is started by an operator or
    /// a deploy script, it runs off the request path, and the slot it is waiting for *is* being used
    /// productively. The bound is what keeps a wedged worker from holding it: a request that never
    /// finishes is a slot the pool has already given up on, and it is reported busy rather than waited
    /// for past the deadline.
    pub(super) fn take_for_sweep(&self, index: usize) -> bool {
        let deadline = Instant::now() + SWEEP_SLOT_WAIT;
        loop {
            if self.take_specific(index).is_some() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(SWEEP_SLOT_POLL);
        }
    }

    /// How long a request may wait for a slot, or `None` for "refuse at once".
    pub fn max_wait(&self) -> Option<Duration> {
        self.max_wait
    }

    /// How long a request may wait for a slot before it is refused, or `None` to refuse as
    /// soon as none is free.
    ///
    /// The queue is fair whatever this is set to; this decides only how deep it may get.
    /// `None` is the strict policy — a request that cannot be served now is answered `503`
    /// rather than made to wait — and a duration caps how much queueing latency a client can
    /// be charged for.
    pub fn set_max_wait(&mut self, limit: Option<Duration>) -> &mut Self {
        self.max_wait = limit;
        self
    }

    /// How many slots are free right now.
    ///
    /// For tests and diagnostics: it is the one number that says the free list agrees with
    /// reality, which is the invariant a leak would break.
    pub fn free_slots(&self) -> usize {
        self.free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ids
            .len()
    }

    /// Put a slot back, and wake one request waiting for one.
    ///
    /// Called from [`Lease::drop`] and from [`WorkerPool::restart`], and from nowhere else: the
    /// free list is the pool's invariant, and every path that returns a slot goes through here
    /// so the list cannot drift out of step with the slots that exist.
    ///
    /// The wake-up is unconditional once a slot is on the list, including when one *already*
    /// was — a released slot means any parked request can now be satisfied, and the one that
    /// wakes will find the list non-empty whether or not this release is the one it takes.
    pub(super) fn release(&self, index: usize) {
        {
            let mut free = self
                .free
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if free.contains(index) {
                // A slot released twice would be handed to two requests at once, which is the
                // exact failure this whole mechanism exists to prevent. Reported loudly rather
                // than silently doubled: it is a bug in the caller, not a condition to
                // tolerate.
                tracing::error!(backend = %self.name, slot = index, "a slot was released twice");
                return;
            }
            free.ids.push(index);
        }
        // Marked here rather than at the lease sites: this is the one function every path returns a
        // slot through, so the keepalive's "this slot has been used" and the free list's "may be
        // taken" are written at the same moment. A slot released twice returned above, so a double
        // release cannot be mistaken for a fresh use. `mark_used` states the direction and says why.
        mark_used(&self.used_since_sweep, index);
        // And the free-list mirror the keepalive reads instead of `try_lock`, for the reason
        // `is_leased` gives: an awaited slot is unlocked for the whole time its worker thinks.
        self.mark_free(index);
        self.released.notify_one();
        // And the awaited waiters, which are not parked on that `Condvar`. Both signals for one
        // release is deliberate: whichever kind of request is queued takes the slot, and the other
        // kind's `notify_one` finds nobody waiting and costs a lock-free no-op.
        self.slot_freed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::super::wire;
    use super::*;

    /// **A released slot is marked used, and the sweep is what clears it.**
    ///
    /// `release` stored `false` and the sweep skipped on `if used`. The flag therefore *never*
    /// became `true`, so "has this slot been quiet since I last looked" answered "yes" for a slot
    /// that had just finished a request — and the sweep pinged a worker whose read had only now
    /// returned to waiting. That is the exact case the flag was added for, inverted.
    ///
    /// The two halves are asserted together because either alone passes against the bug: a test that
    /// only checked `release` writes `true` would pass with the sweep skipping on `false`, and vice
    /// versa. What matters is that the pair composes into "one sweep, one ping per quiet slot".
    #[test]
    fn a_released_slot_is_used_until_a_sweep_clears_it() {
        // A pool that never pings holds no flags at all, and every slot then answers "not idle" —
        // there is nothing to decide.
        assert!(
            claim_idle(&[], 0),
            "an untracked slot has no evidence of idleness"
        );

        let flags: Vec<AtomicBool> = (0..2).map(|_| AtomicBool::new(false)).collect();

        // Seeded `false`, so a pool that has just booted is pinged by the first sweep — the case
        // the keepalive most needs to cover, because a server started and then left quiet is how
        // the pool lost every child in the measurement this feature came from.
        assert!(
            !claim_idle(&flags, 0),
            "a freshly booted pool is pinged on the first sweep"
        );

        // A release marks it used, and the next sweep leaves it alone.
        mark_used(&flags, 0);
        assert!(
            claim_idle(&flags, 0),
            "a slot that served a request must not be pinged by the very next sweep"
        );

        // And it is now quiet, so the following sweep pings it — exactly once.
        assert!(
            !claim_idle(&flags, 0),
            "a slot that has been quiet for a whole period is pinged exactly once"
        );

        // A slot used repeatedly is never pinged: the flag is set again before every sweep.
        for _ in 0..3 {
            mark_used(&flags, 0);
            assert!(claim_idle(&flags, 0), "a busy slot is never pinged");
        }

        // The flags are per slot, so one slot's traffic does not shelter its neighbour — which is
        // the whole reason this is a flag each rather than a counter on the pool.
        mark_used(&flags, 0);
        assert!(claim_idle(&flags, 0), "slot 0 is busy");
        assert!(
            !claim_idle(&flags, 1),
            "slot 1 is quiet and must still be pinged"
        );
    }

    /// **A lease, not a locked mutex, is what makes a slot busy.**
    ///
    /// `attempt_async` and the relayed paths post their exchange and then *release* the slot's
    /// `MutexGuard` before awaiting it — deliberately, because a `MutexGuard` across an `await` is
    /// `!Send` — so an awaited slot is unlocked for the entire time its worker is thinking. A sweep
    /// that used `try_lock` as its busy test would find such a slot "idle", take the lock, and write
    /// a `PING` into a connection whose request is still in flight, interleaving a health check with
    /// an answer the front-end is reading.
    ///
    /// That is not a theory about ordering: it is the difference between the two sources of truth,
    /// and this test pins it. `is_leased` is what the sweep now consults, and the mutex check stays
    /// only as a narrower check for the window a reservation cannot cover.
    #[test]
    fn a_lease_rather_than_a_locked_mutex_is_what_makes_a_slot_busy() {
        // A pool with no bookkeeping has no evidence, so the sweep leaves it alone. Answering "idle"
        // there would be a guess in the direction that corrupts a connection.
        assert!(
            is_leased(&[], 0),
            "an untracked slot must be treated as busy"
        );

        let leased: Vec<AtomicBool> = (0..2).map(|_| AtomicBool::new(false)).collect();

        // Freshly free: a sweep may ping it.
        assert!(!is_leased(&leased, 0));

        // Taken: a request holds it, whether or not that request still holds the slot's mutex. This
        // is the case `try_lock` got wrong — the guard is released across the await, so the mutex
        // says "free" while this says "busy", and this is the one that is right.
        leased[0].store(true, Ordering::Release);
        assert!(
            is_leased(&leased, 0),
            "a leased slot is busy even though its mutex is unlocked: pinging it would put a PING \
             into a connection whose answer is still being read"
        );

        // Returned: pingable again.
        leased[0].store(false, Ordering::Release);
        assert!(!is_leased(&leased, 0));

        // Per slot, so one request does not shelter its neighbour.
        leased[0].store(true, Ordering::Release);
        assert!(is_leased(&leased, 0));
        assert!(!is_leased(&leased, 1));
    }

    /// **An abandoned connection must not be handed to the next request.**
    ///
    /// `poison` marks a connection whose position on the wire is unknown — the request that owned it
    /// was cancelled between the request frame and the answer. The exchange is still `Some`, so
    /// without a third condition in `is_available` the slot would go to the next request, which would
    /// fail with a `Closed` protocol error and only *then* trigger the replacement: a client's failed
    /// `POST` in exchange for cleanup the pool could have done first. A `GET` would be retried and
    /// hide it; a `POST` would not.
    #[tokio::test]
    async fn an_abandoned_connection_reports_itself_ended() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback listener");
        let address = listener.local_addr().expect("an address");
        let accepted = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("a connection");
            let _ = stream.write_all(b"hello").await;
            stream
        });
        let client = tokio::net::TcpStream::connect(address)
            .await
            .expect("a connection to the listener");
        let server = accepted.await.expect("the accepted half");

        let exchange = std::sync::Arc::new(wire::AsyncExchange::start_for_test(
            wire::AsyncStream::Tcp(client),
            wire::AsyncStream::Tcp(server),
        ));
        assert!(
            !exchange.is_ended(),
            "a fresh connection has not ended, so its slot is available"
        );

        // What a cancelled request does to its connection.
        exchange.poison();
        assert!(
            exchange.is_ended(),
            "an abandoned exchange must report itself ended, because that is what makes \
             `is_available` refuse the slot and the pool replace the worker *before* the next \
             request is answered with a protocol error"
        );
    }

    /// The free list's two rules, which is where a fair queue is won or lost.
    #[test]
    fn a_free_slot_is_not_taken_from_a_request_that_is_waiting_for_it() {
        let mut free = FreeSlots {
            ids: vec![3, 2, 1, 0],
            waiters: 0,
        };

        // An idle pool with no waiters: a new request takes a slot.
        assert_eq!(free.take_available(), Some(0));
        assert_eq!(free.ids, vec![3, 2, 1]);

        // With a request parked, a newcomer gets nothing even though slots *are* free. This is the
        // barging rule: the parked request was woken for the next release, and handing that slot to
        // an arrival instead would leave the parked one waiting for a slot it was already promised.
        free.waiters = 1;
        assert_eq!(free.take_available(), None);
        assert_eq!(free.ids, vec![3, 2, 1], "nothing was taken");

        // The parked request takes it, and the rule lifts for the next arrival.
        assert_eq!(free.take_woken(), Some(1));
        free.waiters -= 1;
        assert_eq!(free.take_available(), Some(2));

        // A woken request can still find nothing, if the slot it was woken for went to another
        // waiter first. That is why the queue loop re-checks rather than assuming a wake-up means a
        // slot, and the last line is the state it must handle.
        free.waiters = 2;
        assert_eq!(free.take_woken(), Some(3));
        assert_eq!(free.take_woken(), None);
    }
}
