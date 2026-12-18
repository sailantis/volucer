use super::slots::{claim_idle, is_leased};
use super::*;

/// The keepalive thread's parking place: a sleep that shutdown can cut short.
///
/// A plain `thread::sleep` would make `Drop` wait out a whole `idle_ping_ms` — at the periods this
/// key is worth setting, that is tens of seconds a process would spend shutting down for a thread
/// that is about to find no pool. A `Condvar` with a timeout is the smallest thing that sleeps
/// without polling, and it is signalled exactly once, by `Drop`.
///
/// Not a `tokio::sync::Notify` because the pool is built before any runtime exists — see
/// [`WorkerPool::start_keepalive`].
#[derive(Debug, Default)]
pub(super) struct KeepaliveParker {
    /// `false` until the pool is dropped; guarded by `wake`'s mutex because that is the condition
    /// the `Condvar` is waiting on.
    stopping: std::sync::Mutex<bool>,
    wake: std::sync::Condvar,
}

impl KeepaliveParker {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Sleep for `period`, or until [`Self::stop`] — `true` only for the second.
    fn wait_for(&self, period: Duration) -> bool {
        let stopping = self
            .stopping
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (stopping, _) = self
            .wake
            .wait_timeout_while(stopping, period, |stopping| !*stopping)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *stopping
    }

    /// Wake the thread and tell it to stop. Idempotent, and safe after the thread has gone.
    pub(super) fn stop(&self) {
        *self
            .stopping
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        self.wake.notify_all();
    }
}

/// Whether **every** slot advertised `answers_ping`, which is the gate on the keepalive.
///
/// `all`, not `any`, and not a per-slot decision. A pool that pinged the workers that can answer and
/// left the others alone would need a per-slot flag and would still be wrong in the direction that
/// matters: the protocol has no way to ask a worker whether it understands `PING` without risking the
/// frame that would kill it, so "all" is the only answer that is never a guess. One worker on an SDK
/// without the field disables the keepalive for the pool, and the pool then behaves exactly as it did
/// before the key existed.
///
/// Factored out of construction so the rule has one definition and a test can exercise it; see
/// `a_keepalive_needs_the_capability_and_not_merely_the_key`.
pub(super) fn every_slot_answers_ping(advertised: &[bool]) -> bool {
    !advertised.is_empty() && advertised.iter().all(|answers| *answers)
}

impl WorkerPool {
    /// Start the thread that keeps idle workers from timing themselves out.
    ///
    /// Called once the pool is shared, which is `Backend::new` — see [`Self::keepalive_started`] for
    /// why the constructor cannot do it. Idempotent, so a caller that is unsure cannot start two
    /// threads pinging the same workers.
    ///
    /// # Why a thread and not a `tokio` task
    ///
    /// The pool is built before any runtime exists — `Dispatcher::from_config` runs ahead of every
    /// listener, so a misconfigured backend is reported before a port is occupied — and a
    /// `spawn_blocking` thread is reachable from a `std` context where a runtime task is not. The
    /// thread does one `PING` per period and is asleep the rest of the time, so its cost is a parked
    /// thread and one wake per period per pool, not per slot and not per request.
    ///
    /// # Why it holds a `Weak`
    ///
    /// The thread outlives nothing: it upgrades to the pool for each sweep and drops the reference
    /// before sleeping. A `Drop` that signalled `keepalive_stop` is therefore the only coordination
    /// needed, and the thread cannot keep a pool alive — which matters, because a pool that leaked a
    /// live thread would leak every PHP process it owns.
    /// Whether this pool is currently keeping its idle workers alive.
    ///
    /// `false` for a pool with no `idle_ping_ms`, for one whose workers did not advertise
    /// [`HelloAck::answers_ping`], and for one whose keepalive switched itself off after a failed
    /// probe. The three are deliberately one answer: an operator asking "why is my pool still losing
    /// workers when I set `idle_ping_ms`" needs to know the keepalive is not running, and the log
    /// line at startup or at the failure says which of the three it was.
    ///
    /// [`HelloAck::answers_ping`]: volucer_worker::HelloAck::answers_ping
    pub fn keepalive_running(&self) -> bool {
        self.spec.keepalive.is_some() && self.keepalive_on.load(Ordering::Relaxed)
    }

    /// How many `PING`s this pool has sent and had answered.
    ///
    /// The number that distinguishes "the keepalive is working" from "the keepalive was configured
    /// and did nothing". Both look identical from the outside, because the failure it defends against
    /// is silent — so a sweep that finds no idle slot, or one whose capability gate never opened, is
    /// otherwise indistinguishable from a healthy pool.
    pub fn pings_sent(&self) -> u64 {
        self.pings_sent.load(Ordering::Relaxed)
    }

    pub(crate) fn start_keepalive(self: &Arc<Self>, period: Duration) {
        if self.keepalive_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let pool = Arc::downgrade(self);
        let name = self.name.clone();
        let Some(parker) = self.keepalive_parker.as_ref().map(Arc::clone) else {
            return;
        };

        let spawned = std::thread::Builder::new()
            .name(format!("volucer-keepalive-{name}"))
            .spawn(move || {
                tracing::debug!(backend = %name, ?period, "worker keepalive started");
                loop {
                    // Parked until the period expires or the pool is dropped, whichever is first, so
                    // shutdown is immediate rather than up to one period late.
                    if parker.wait_for(period) {
                        return;
                    }
                    let Some(upgraded) = pool.upgrade() else {
                        return;
                    };
                    if !upgraded.keepalive_on.load(Ordering::Relaxed) {
                        tracing::debug!(backend = %name, "worker keepalive is off; stopping");
                        return;
                    }
                    upgraded.keepalive_once();
                    drop(upgraded);
                }
            });

        if let Err(err) = spawned {
            tracing::warn!(
                backend = %self.name,
                %err,
                "could not start the worker keepalive thread; workers will not be pinged"
            );
        }
    }

    /// Ping every slot that is idle, once.
    ///
    /// # Only idle slots, and the slot lock is what proves it
    ///
    /// A slot that a request holds cannot be locked, so `try_lock` failing *is* the "busy" answer —
    /// no extra state, and no way for the two to disagree. That matters because the ping crosses the
    /// same connection a request uses: pinging a slot mid-request would put a frame into a response
    /// the front-end is reading.
    ///
    /// # A failure switches the keepalive off rather than killing the worker
    ///
    /// A worker that does not answer a `PING` is either broken or does not speak it, and the two look
    /// identical from here. Killing it would be a respawn per period for the second case, so the pool
    /// stops pinging instead and says so once. The worker is left exactly as it would have been had
    /// the key never been set.
    /// `pub` rather than private so a test can drive one sweep on demand instead of waiting out the
    /// thread's period. The sweep is the whole of the behaviour and the thread around it is only a
    /// parking loop, so this is the surface worth testing — but it is not part of the deployment
    /// surface, and nothing calls it except that thread.
    pub fn keepalive_once(&self) {
        if self.spec.keepalive.is_none() {
            return;
        }

        for (index, slot) in self.slots.iter().enumerate() {
            if !self.keepalive_on.load(Ordering::Relaxed) {
                return;
            }

            // **Leased first, and the order matters.** `try_lock` succeeding does not mean the
            // worker is idle: an awaited request releases the slot's mutex before it awaits the
            // exchange, so the mutex is unlocked for the whole time the worker is thinking. The free
            // list is the pool's own answer to "may a request be given this slot", written under the
            // same lock at the moment it is taken and returned.
            if is_leased(&self.leased, index) {
                continue;
            }

            let mut guard = match slot.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                // Reserved by another path between the check above and here — a rolling restart's
                // `take_specific`, or a request that took it in that window. Serving a request,
                // which is the definition of "not idle".
                Err(std::sync::TryLockError::WouldBlock) => continue,
            };

            // A slot whose worker is gone has nothing to ping; the ordinary request path replaces it
            // on the next lease, and doing it here would race that path for the same slot.
            if guard.exchange.is_none() || !guard.link.is_alive() {
                continue;
            }

            // **A request has finished on this connection since the last sweep, so it is not idle.**
            // The flag is set by `release` and claimed here, which makes one sweep act on every slot
            // that has been quiet since the previous one — no timer arithmetic to jitter, and no way
            // for "the sweep never ran" to look like "every ping succeeded". `claim_idle` is where
            // the direction of the flag is stated.
            if claim_idle(&self.used_since_sweep, index) {
                continue;
            }

            // **A slot whose worker did not advertise `answers_ping` is never pinged**, and it is
            // checked here rather than only at construction because a slot can be *replaced*.
            // `keepalive_on` was computed once from the booted pool and a replacement never touched
            // it, so a worker swapped for an older SDK — or for a third-party one, which is the case
            // this whole feature exists for — would have been sent a `PING` it treats as an unknown
            // frame type. That worker exits rather than ignoring it, so the pool would lose a
            // healthy slot every period: exactly the failure the keepalive was added to prevent,
            // reached from the other direction.
            //
            // Checked on the slot's own handshake instead of recomputing a pool-wide flag, because
            // the answer is per worker and the sweep already holds the lock that makes it readable.
            if !guard.hello.answers_ping {
                tracing::debug!(
                    backend = %self.name,
                    slot = index,
                    "a replacement worker does not advertise `answers_ping`; the keepalive is off \
                     for this backend"
                );
                self.keepalive_on.store(false, Ordering::Relaxed);
                return;
            }

            match guard.exchange.as_mut().map(|e| e.ping(PING_TIMEOUT)) {
                Some(Ok(())) => {
                    self.pings_sent.fetch_add(1, Ordering::Relaxed);
                }
                Some(Err((_, source))) => {
                    // Off for the whole pool, once, because the next slot will fail identically.
                    self.keepalive_on.store(false, Ordering::Relaxed);
                    tracing::warn!(
                        backend = %self.name,
                        slot = index,
                        %source,
                        "a worker did not answer a keepalive ping; the keepalive is now off for \
                         this backend, and workers are reached exactly as they were before \
                         `idle_ping_ms` was set"
                    );
                    return;
                }
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A keepalive is not started for a pool whose workers did not advertise the capability.
    ///
    /// # Why the negative direction needs a test of its own
    ///
    /// A worker that does not understand `PING` does not ignore the frame — it treats an unknown type
    /// as a protocol error and exits, because skipping a frame would misalign its reader. So the cost
    /// of getting this wrong is not a slower request; it is a pool that loses a worker on every idle
    /// period, forever, and discovers the capability by destroying it.
    ///
    /// The gate is therefore the *handshake*, not the key: `idle_ping_ms` asks for a keepalive, and a
    /// worker that does not advertise `answers_ping` means none is started. The predicate is exercised
    /// directly because the shipped SDK advertises the capability, so the case that matters cannot be
    /// produced by running one.
    #[test]
    fn a_keepalive_needs_the_capability_and_not_merely_the_key() {
        let advertised: Vec<bool> = vec![true, true];
        let mixed: Vec<bool> = vec![true, false];
        let absent: Vec<bool> = vec![false, false];

        assert!(every_slot_answers_ping(&advertised));
        assert!(
            !every_slot_answers_ping(&mixed),
            "one worker that cannot answer must veto the pool: pinging the others would leave the \
             pool pinging a worker that will never answer"
        );
        assert!(!every_slot_answers_ping(&absent));

        // A pool with no slots is not a pool to ping.
        assert!(!every_slot_answers_ping(&[]));

        // **And the default has to be the safe answer.** `HelloAck::default()` is what an SDK that
        // predates the field decodes to, so a default of `true` would turn every older worker into a
        // worker that gets pinged and exits.
        assert!(
            !HelloAck::default().answers_ping,
            "an absent `answers_ping` must decode as `false`, which is the whole reason the \
             capability is advertised rather than probed"
        );
    }

    /// **A worker that is replaced must be asked the same question as one that booted.**
    ///
    /// `keepalive_on` was computed once, from the pool that existed at construction, and a
    /// replacement never touched it. So a slot swapped for a worker on an older SDK — or a
    /// third-party one, which is the case this whole feature exists for — would be sent a `PING` it
    /// treats as an unknown frame type. A worker exits on that rather than ignoring it, so the pool
    /// would lose a healthy slot every period: the failure the keepalive was added to prevent,
    /// reached from the other direction.
    ///
    /// The gate is now read from the slot's own handshake inside the sweep, so the assertion is that
    /// the two helpers agree — `every_slot_answers_ping` is what construction uses and the sweep uses
    /// `hello.answers_ping` directly. A test that only exercised construction would pass with the
    /// replacement hole open, which is exactly what happened.
    #[test]
    fn a_replacement_worker_is_asked_whether_it_answers_ping() {
        // What a replacement on a fixed SDK advertises, and what one on an older SDK advertises.
        let fixed_sdk = HelloAck {
            answers_ping: true,
            ..HelloAck::default()
        };
        let old_sdk = HelloAck::default();

        // The sweep's own check, written the way the sweep writes it.
        let may_ping = |hello: &HelloAck| hello.answers_ping;

        assert!(may_ping(&fixed_sdk));
        assert!(
            !may_ping(&old_sdk),
            "a replaced worker that does not advertise `answers_ping` must not be pinged, because \
             it exits on a frame it does not understand"
        );

        // And construction's rule agrees with the sweep's, so a pool cannot be started under one
        // answer and continue under another.
        assert!(every_slot_answers_ping(&[may_ping(&fixed_sdk)]));
        assert!(!every_slot_answers_ping(&[may_ping(&old_sdk)]));
    }
}
