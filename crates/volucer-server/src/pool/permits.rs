use std::sync::{Arc, Condvar, Mutex};

/// Gives a slot's place back on drop, on every path out of a request.
///
/// A guard rather than a call before each `return`: `?` accounts for three of the exits, and
/// a missed release shrinks the slot permanently — a failure that only shows up as a pool
/// that gets slower and never recovers.
#[derive(Debug)]
pub(super) struct PermitGuard(pub(super) Arc<SlotPermits>);

impl Drop for PermitGuard {
    fn drop(&mut self) {
        self.0.leave();
    }
}

/// How many requests one slot may serve at once.
///
/// A counter with **two ways to wait on it**, because the same count has two kinds of caller.
/// A synchronous request (the FastCGI front-end, the control plane, a test) has to *block* —
/// blocking is the feature, since the alternative is opening a connection no child is there to
/// accept, which queues in the listen backlog where nothing counts it. An awaited request on the
/// HTTP front-end must **not** park its thread: at `c=100` with twelve slots, a hundred requests
/// park twelve runtime threads and nothing is left running to release one. So there is one number
/// and two wake-ups, and which one a request uses is a property of the path it took — never of the
/// limit, which would be a second limit.
///
/// **One counter rather than one per kind, and that is a correctness requirement.** With two, a slot
/// whose concurrency is 1 would admit a blocking request and an awaited one simultaneously — two
/// requests inside an address `php-cgi` serves strictly one at a time. Worse, [`CgiPool::respawn_idle`]
/// reads this count to decide whether a slot is serving, so a request counted in a list it did not
/// read would be replaced mid-response.
///
/// The concurrency is `children.max(1)` for `binary` and `concurrency.max(1)` for `command`.
/// With `children = 0` it is 1, so the observable behaviour of an existing configuration is
/// exactly what it was.
#[derive(Debug)]
pub(super) struct SlotPermits {
    state: Mutex<usize>,
    /// Blocking waiters. Signalled on every release, whether or not one is waiting.
    released: Condvar,
    /// Awaited waiters. Signalled on every release for the same reason, and the cost of a signal
    /// nobody is waiting for is a lock-free no-op — the same trade
    /// [`WorkerPool::release`](crate::WorkerPool) makes for its two kinds.
    released_async: tokio::sync::Notify,
    pub(super) concurrency: usize,
}

impl SlotPermits {
    pub(super) fn new(concurrency: usize) -> Self {
        SlotPermits {
            state: Mutex::new(0),
            released: Condvar::new(),
            released_async: tokio::sync::Notify::new(),
            concurrency,
        }
    }

    /// Wait until the slot is below its concurrency, then count the request.
    ///
    /// A poisoned lock is recovered rather than propagated: a panic in one request must not
    /// wedge every later one behind a condvar nobody will signal again.
    pub(super) fn enter(&self) {
        let mut in_flight = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while *in_flight >= self.concurrency {
            in_flight = self
                .released
                .wait(in_flight)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *in_flight += 1;
    }

    /// [`Self::enter`], without parking the calling thread.
    ///
    /// The notification is registered **before** the check, so a `leave` that lands between the two
    /// cannot be lost: `enable()` arms it and the loop re-tests after every wake. That ordering is
    /// load-bearing rather than stylistic — a request that missed the wake would wait for a release
    /// that has already happened, for the rest of the slot's life.
    ///
    /// `#[cfg(unix)]` because its only callers are, and not as a convenience: a Windows slot address
    /// may be a named pipe, which no runtime can drive, so on that platform every request takes
    /// [`Self::enter`] and this would be dead code rather than a second path.
    #[cfg(unix)]
    pub(super) async fn enter_async(&self) {
        loop {
            let released = self.released_async.notified();
            tokio::pin!(released);
            released.as_mut().enable();

            {
                let mut in_flight = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if *in_flight < self.concurrency {
                    *in_flight += 1;
                    return;
                }
            }

            released.await;
        }
    }

    /// Give the place back, which is what wakes a waiting request — of either kind.
    pub(super) fn leave(&self) {
        {
            let mut in_flight = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *in_flight = in_flight.saturating_sub(1);
        }
        // Both signals for one release, and that is how a pool with two kinds of waiter works:
        // whichever kind is queued takes the place, and the other kind's signal finds nobody
        // waiting. Signalled outside the lock so the woken request does not immediately contend
        // with the releaser for the value it was just told had changed.
        self.released.notify_one();
        self.released_async.notify_one();
    }

    /// How many requests the slot is serving right now, or `None` if even reading that would
    /// block.
    ///
    /// `try_lock`, because the answer is only wanted by a rolling restart, and a sweep that
    /// waited here would be waiting for the requests it is supposed to leave alone. `None` means
    /// "not knowable from here", which the caller treats as busy — the conservative direction.
    ///
    /// Counts both kinds of request, because there is one count: see the type's own note on why a
    /// second counter would be a second limit.
    pub(super) fn in_flight(&self) -> Option<usize> {
        self.state.try_lock().ok().map(|in_flight| *in_flight)
    }
}
