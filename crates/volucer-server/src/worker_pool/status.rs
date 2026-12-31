use super::slots::Slot;
use super::*;

/// The bucket a wait of `micros` belongs in.
///
/// Never negative and never zero-valued, so the index is `floor(log2)` of the wait.
/// `micros == 0` is counted in bucket 0 with the sub-microsecond waits rather than
/// discarded: a request that waited nothing is data too, and dropping it would make every
/// percentile a percentile of the waits that happened to be long enough.
fn wait_bucket(micros: u64) -> usize {
    let value = micros.max(1);
    let floor_log2 = 63 - value.leading_zeros() as usize;
    floor_log2.min(WAIT_BUCKETS - 1)
}

/// The largest wait a bucket can hold, in microseconds.
///
/// A bucket's upper edge is what is reported, and reading a percentile from a histogram
/// always means choosing an edge: this one never understates the bucket, which is the
/// direction that matters when the number is being used to decide whether a tail is real.
fn bucket_upper_edge(index: usize) -> u64 {
    1u64 << (index + 1)
}

/// Fold per-slot capability observations into the pool-wide answer, recording what was observed.
///
/// `observed` is `None` for a slot the caller could not inspect — a busy sibling — and the rule for
/// that case is the reason this is a function rather than a loop: **an unobserved slot contributes
/// its last recorded value, never a guess.** Folding it in as `false` would publish a `false` the
/// pool has never actually seen, and since the cache is only rewritten on a replacement, one busy
/// sibling during one replacement would advertise "cannot stream" until the next replacement — on a
/// quiet deployment, possibly never. Every upload in between would be buffered.
///
/// Factored out so that rule has one definition and a test can drive all three cases; see
/// `an_unobserved_slot_keeps_its_last_answer_rather_than_guessing`.
fn fold_stream_capability(
    recorded: &[std::sync::atomic::AtomicBool],
    observed: &[Option<bool>],
) -> bool {
    if observed.is_empty() {
        // No slots is not a pool that can stream, and it is the one case `all` would answer `true`
        // for on an empty iterator.
        return false;
    }
    observed.iter().enumerate().all(|(index, seen)| match seen {
        Some(seen) => {
            if let Some(known) = recorded.get(index) {
                known.store(*seen, Ordering::Relaxed);
            }
            *seen
        }
        None => recorded
            .get(index)
            .map(|known| known.load(Ordering::Relaxed))
            .unwrap_or(false),
    })
}

impl WorkerPool {
    /// Number of workers in the pool, which does not change.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// The mean time a request waited for a slot, in microseconds.
    ///
    /// The request path times each request from the moment it asks for a slot to the
    /// moment it holds one, and adds that up here; the mean is over the requests this
    /// backend served, not over the slots, so it is comparable with the client-side
    /// figures a load generator reports. It is the queueing half of a request's latency:
    /// a slot is held for the whole request, so this is time spent behind another
    /// request rather than any time the worker spent working.
    ///
    /// Its floor is not zero: the measurement spans the scan as well as the serving
    /// lock, because a request can wait in either, so every request contributes the cost
    /// of a lock taken and released to ask a question - microseconds, against the
    /// milliseconds a real queue is made of.
    ///
    /// Read at shutdown and reported in the log. Near zero on a pool whose workers were
    /// never contended for, which is the answer that matters: it is what says a slow
    /// tail belongs to the front-end or the load generator rather than to the pool.
    ///
    /// Its floor is not zero. The measurement spans the scan as well as the serving
    /// lock, because a request can wait in either, so every request contributes the cost
    /// of a lock taken and released to ask a question — microseconds, against the
    /// milliseconds a real queue is made of. A figure of a few microseconds on an idle
    /// pool is that cost, not contention.
    pub fn mean_slot_wait_us(&self) -> Option<u64> {
        // Empty means nothing was measured, which `total / served` would otherwise report as
        // `0` and read as an idle pool rather than an uninstrumented one.
        if self.wait_us.is_empty() {
            return None;
        }
        let total: u64 = self
            .wait_us
            .iter()
            .map(|us| us.load(Ordering::Relaxed))
            .sum();
        let served = self.served.load(Ordering::Relaxed);
        // A pool that served nothing has no mean to report; that is still "measured", but there
        // is no quotient, and inventing one would be a number nobody asked for.
        (served != 0).then(|| total / served)
    }

    /// The largest wait that at most `fraction` of requests exceeded, in microseconds.
    ///
    /// The pool's own p99, or p50, or whatever fraction is asked for - the counterpart of
    /// the client's figure, measured inside the pool so the two can be compared without a
    /// load generator in between. A histogram edge rather than an exact sample, so the
    /// answer is never smaller than the truth; see [`bucket_upper_edge`].
    pub fn slot_wait_percentile_us(&self, fraction: f64) -> Option<u64> {
        if !self.measure_wait {
            return None;
        }
        let served = self.served.load(Ordering::Relaxed);
        if served == 0 {
            return None;
        }
        let counts: Vec<u64> = self
            .wait_buckets
            .iter()
            .map(|bucket| bucket.load(Ordering::Relaxed))
            .collect();
        let mut cumulative = 0u64;
        for (index, count) in counts.iter().enumerate() {
            cumulative += count;
            if cumulative as f64 >= fraction * served as f64 {
                return Some(bucket_upper_edge(index));
            }
        }
        Some(bucket_upper_edge(WAIT_BUCKETS - 1))
    }

    /// Requests this pool attempted, which is the denominator of the means above.
    pub fn requests_served(&self) -> u64 {
        self.served.load(Ordering::Relaxed)
    }

    /// The slot with the most wait attributed to it, and that wait in microseconds.
    ///
    /// The counterpart of [`WorkerPool::mean_slot_wait_us`]: a mean hides the shape
    /// this exists to detect, where one slot takes the queueing and the rest are idle.
    pub fn busiest_slot_wait_us(&self) -> Option<(usize, u64)> {
        if !self.measure_wait {
            return None;
        }
        self.wait_us
            .iter()
            .enumerate()
            .map(|(index, us)| (index, us.load(Ordering::Relaxed)))
            .max_by_key(|(_, us)| *us)
    }

    /// Charge one request's wait for a slot to the counters the shutdown report reads.
    ///
    /// `queued_at` is the acquisition's `Instant`, or `None` when this pool is not measuring. The
    /// `Option` carries the decision rather than a closure so that the clock is read once, at the
    /// one place it is taken, and only when someone will read the answer — on a host whose
    /// clocksource is `xen`, reading it is a syscall rather than a vDSO call.
    #[inline]
    pub(super) fn record_wait_us(&self, index: usize, queued_at: Option<Instant>) {
        let Some(queued_at) = queued_at else {
            return;
        };
        let waited_us = queued_at.elapsed().as_micros() as u64;
        if let Some(counter) = self.wait_us.get(index) {
            counter.fetch_add(waited_us, Ordering::Relaxed);
        }
        if let Some(bucket) = self.wait_buckets.get(wait_bucket(waited_us)) {
            bucket.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// The process ids of the workers, for diagnostics and tests.
    ///
    /// A replaced worker gets a new one, so this is also how a test observes a
    /// recycle without having to make the pool report it.
    pub fn pids(&self) -> Vec<u32> {
        self.locked_slots()
            .iter()
            .map(|slot| slot.link.id())
            .collect()
    }

    /// What each worker last reported as its peak resident set, in bytes.
    ///
    /// Zero until a worker has served a request, because the figure comes from
    /// the `END` frame and a worker that has served nothing has not reported one.
    pub fn peak_memory_bytes(&self) -> Vec<u64> {
        self.locked_slots()
            .iter()
            .map(|slot| slot.peak_memory_bytes)
            .collect()
    }

    /// The PHP version each worker reported at handshake.
    ///
    /// Worth knowing at startup: a pool running an unexpected PHP version is a
    /// deployment problem, and the handshake is the only place it is ever said.
    /// Owned strings rather than borrows, because the values live behind a lock
    /// that is released as soon as this returns.
    pub fn php_versions(&self) -> Vec<String> {
        self.locked_slots()
            .iter()
            .map(|slot| slot.hello.php_version.clone())
            .collect()
    }

    /// Whether each worker agreed to omit the per-frame checksum.
    ///
    /// The worker's *answer*, recorded from its `HELLO_ACK`, not the pool's configuration: a
    /// worker running an SDK that predates the option answers `false` whatever was offered, and
    /// an operator comparing this against `checksum = "optional"` is the only way to see the
    /// difference. A `false` here while the configuration says `optional` means that worker is
    /// still hashing every frame.
    pub fn no_checksum_agreed(&self) -> Vec<bool> {
        self.locked_slots()
            .iter()
            .map(|slot| slot.hello.no_checksum)
            .collect()
    }

    /// Whether this pool can stream a request body instead of buffering it.
    ///
    /// `true` only when **every** slot advertised `stream_request_body`, because a caller that got
    /// `true` here and then landed on a slot that did not would have to fall back after the body was
    /// already half-read — and a body can only be drained once. The conservative answer costs one
    /// `Vec` per upload on a mixed pool, which is exactly what happened before this existed;
    /// the optimistic one would corrupt a request.
    ///
    /// A pool whose workers are all older than the capability answers `false` for the same reason,
    /// which is what makes this safe to ship before every SDK has caught up.
    pub fn streams_request_bodies(&self) -> bool {
        self.all_slots_stream_bodies.load(Ordering::Relaxed)
    }

    /// Recompute [`Self::all_slots_stream_bodies`] after a slot was replaced.
    ///
    /// Called from every path that boots a replacement, so the cached answer can only ever be
    /// conservative: a pool that respawns one worker on an SDK without the capability stops
    /// advertising it, which is the direction the rule above requires. Cheap and rare — once per
    /// replacement, never per request.
    ///
    /// # `try_lock`, and why this is not `locked_slots`
    ///
    /// **Most callers hold the slot they just replaced**, so a `lock` here would re-lock a
    /// `std::sync::Mutex` from the thread that already owns it and hang that thread for the life of the
    /// process. That is not a theoretical objection: the first version of this cache used `lock`, and
    /// `a_worker_that_asks_to_be_recycled_is_replaced` deadlocked — 0.1 s of CPU in 15 minutes — because
    /// `after_response` and `PoolEnding::finish` both refresh while their guard is live.
    ///
    /// `slot` names the one guard the caller is known to hold, so it is read through that guard and
    /// never locked again. Every other slot is `try_lock`ed, for the reason
    /// [`Self::worker_status`] gives at length: this is reachable from an exchange thread whose own
    /// worker is mid-request.
    ///
    /// # A slot that cannot be locked is *unknown*, not "no", and unknown is not cached
    ///
    /// A busy sibling is not evidence about the worker inside it, so folding it into the answer
    /// would publish a `false` this pool has never observed — and because the cache is only written
    /// here, one replacement during a busy period would advertise "cannot stream" until the *next*
    /// replacement, which on a quiet deployment could be never. Every upload in between would be
    /// buffered. So a `WouldBlock` **leaves the cached value alone** rather than storing the
    /// conservative guess: the earlier `true` came from handshakes that were actually read, and it
    /// stays true until something is actually observed to contradict it.
    ///
    /// That is also why the answer is kept **per slot** rather than as one boolean: the value a
    /// replacement contributes is stored on the slot it belongs to, so a later refresh with the lock
    /// in hand can fold it in without having to observe the busy one again.
    pub(super) fn refresh_stream_capability(&self, slot: Option<(usize, &Slot)>) {
        // The slot this caller holds is read through its own guard; every other slot is
        // `try_lock`ed. `None` means "could not observe", which the fold treats as "last answer
        // stands" rather than as a guess.
        let observed: Vec<Option<bool>> = self
            .slots
            .iter()
            .enumerate()
            .map(|(index, candidate)| match slot {
                Some((held, held_slot)) if held == index => {
                    Some(held_slot.hello.stream_request_body)
                }
                _ => match candidate.try_lock() {
                    Ok(guard) => Some(guard.hello.stream_request_body),
                    Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                        Some(poisoned.into_inner().hello.stream_request_body)
                    }
                    // Busy: this slot's own cached answer stands, which is an answer that was read
                    // from a handshake rather than a guess.
                    Err(std::sync::TryLockError::WouldBlock) => None,
                },
            })
            .collect();
        let all = fold_stream_capability(&self.stream_capable, &observed);
        self.all_slots_stream_bodies.store(all, Ordering::Relaxed);

        // **The WebSocket capability is swept in the same pass**, and the reason is the one the
        // streaming flag's own note gives: a second sweep would be a second place to remember, and the
        // two would drift the first time a replacement path was added. The difference is only the
        // direction of the fold ? a slot that cannot stream costs a buffered `Vec`, while a slot that
        // cannot serve a WebSocket would be handed a connection's event it cannot answer, so the same
        // conservative `false` is the safe answer for both.
        let observed: Vec<Option<bool>> = self
            .slots
            .iter()
            .enumerate()
            .map(|(index, candidate)| match slot {
                Some((held, held_slot)) if held == index => Some(held_slot.hello.websocket),
                _ => match candidate.try_lock() {
                    Ok(guard) => Some(guard.hello.websocket),
                    Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                        Some(poisoned.into_inner().hello.websocket)
                    }
                    Err(std::sync::TryLockError::WouldBlock) => None,
                },
            })
            .collect();
        let all = fold_stream_capability(&self.websocket_capable, &observed);
        self.all_slots_serve_websockets
            .store(all, Ordering::Relaxed);
    }

    /// Whether this pool can serve a WebSocket connection's events.
    ///
    /// `true` only when **every** slot advertised `websocket`, for the reason
    /// [`Self::streams_request_bodies`] states about its own flag: the caller that got `true` and then
    /// landed on a slot that never advertised it would hand a connection's event to a worker that
    /// cannot answer. The conservative answer refuses the upgrade at the handshake, which is a client
    /// that retries rather than a client that believes it is connected.
    pub fn serves_websockets(&self) -> bool {
        self.all_slots_serve_websockets.load(Ordering::Relaxed)
    }

    /// This pool's workers, one entry each, for `workers.list`.
    ///
    /// `backend` is left empty and filled in by the caller that knows what this pool is called — the
    /// dispatcher — because a pool does not know its own configured name in the sense a list needs: it
    /// has one, but it is a label for logs, and a status entry whose backend came from the pool could
    /// disagree with the key the dispatcher indexed it under.
    ///
    /// # `try_lock`, never `lock`, and why that is not a shortcut
    ///
    /// **This method is reachable from a call, and a call is served on the exchange thread of a worker
    /// whose request is in flight** — which holds that worker's slot lock for the whole of the request.
    /// So a `workers.list` that took each slot lock in turn would block on the caller's *own* slot,
    /// waiting for a lock the caller is holding. That is not a theoretical race: it is what the first
    /// end-to-end test of the call plane did, hanging until the 30-second request deadline killed the
    /// worker with no hint of which call was to blame. It is also why `locked_slots`'s "the lock is never
    /// held across a request" is no longer true — a call runs *inside* one.
    ///
    /// `try_lock` turns that into an answer. A contended slot is one that is serving a request right now,
    /// which is precisely what `idle: false` means, so it is described correctly rather than skipped or
    /// waited for. Its counters are behind the lock the request holds and are reported as zero, which is
    /// the honest value for "not observable from here" — and they are not actionable anyway: a worker
    /// serving a request cannot be reset, `WorkerPool::restart` refuses it with `AllBusy`.
    ///
    /// A poisoned lock is reported the same way. It should not happen — the only panic inside a slot is
    /// caught by `catch_unwind` in the codec — and a pool whose locks are poisoned is not one to hand
    /// work to, so "not idle, nothing known" is the safer of the two available answers.
    pub fn worker_status(&self) -> Vec<crate::calls::WorkerStatus> {
        // The free list is read **once**, before the slots are, so one answer describes one instant: a
        // slot cannot be described as idle here and taken a microsecond later by a request that this
        // list never saw.
        let free = self
            .free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ids
            .clone();
        self.slots
            .iter()
            .enumerate()
            .map(|(index, slot)| {
                let unobserved = crate::calls::WorkerStatus {
                    backend: String::new(),
                    index,
                    slot: index,
                    pid: 0,
                    idle: false,
                    served: 0,
                    memory_bytes: 0,
                    runtime: String::new(),
                    boot_id: 0,
                };
                match slot.try_lock() {
                    Ok(slot) => crate::calls::WorkerStatus {
                        pid: slot.link.id(),
                        idle: free.contains(&index),
                        served: slot.served,
                        memory_bytes: slot.peak_memory_bytes,
                        runtime: format!("{} ({})", slot.hello.php_version, slot.hello.sapi),
                        boot_id: slot.hello.boot_id,
                        ..unobserved
                    },
                    Err(_) => unobserved,
                }
            })
            .collect()
    }

    /// Every slot, locked in turn.
    ///
    /// The lock is held only long enough to read a field, so this is safe from any thread that is *not*
    /// serving one of these workers. It is **not** safe from the exchange thread: a call is handled there
    /// while its request holds the slot lock, so a call that reached this would wait for itself; see
    /// [`WorkerPool::worker_status`] for the `try_lock` version the call path uses.
    pub(super) fn locked_slots(&self) -> Vec<std::sync::MutexGuard<'_, Slot>> {
        self.slots
            .iter()
            .map(|slot| slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
            .collect()
    }

    /// Whether this pool has at least one worker able to take a request.
    ///
    /// **A pool is ready when a slot is free, not when every worker is idle.** The distinction
    /// matters because a worker pool is built by starting every process and waiting for each to
    /// finish its handshake, and that takes as long as the application takes to boot — hundreds of
    /// milliseconds for a framework, more for one that opens database connections at boot. So a
    /// readiness probe that waited for all of them would hold traffic back long after the first
    /// worker could have answered, while one that answered immediately would send traffic to a pool
    /// that has nothing to serve it with.
    ///
    /// A free slot is exactly the condition the request path needs, which is why this asks it that
    /// way rather than counting handshakes: `free_slots` is already what `pick_slot` waits on, and a
    /// second, subtly different notion of "available" is how a readiness probe and a dispatcher come
    /// to disagree about whether a deployment is up.
    pub fn is_ready(&self) -> bool {
        self.free_slots() > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **A slot that was never inspected keeps its last answer, and a busy sibling is not a "no".**
    ///
    /// The cache is only rewritten on a replacement, so a wrong `false` is not a one-request cost:
    /// it advertises "this pool cannot stream request bodies" until the *next* replacement, which on
    /// a deployment that never recycles a worker may be never. Every upload in between would be
    /// buffered — and buffering is a whole-`Vec` allocation of the client's upload, on a path that
    /// was deliberately built to avoid it.
    ///
    /// The bug this test exists for: `refresh_stream_capability` folded `WouldBlock` in as `false`,
    /// so one replacement that happened while a sibling was serving silently downgraded a fully
    /// capable pool. The conservative *direction* was right; applying it to a slot nobody looked at
    /// was not.
    #[test]
    fn an_unobserved_slot_keeps_its_last_answer_rather_than_guessing() {
        let recorded = |values: &[bool]| -> Vec<AtomicBool> {
            values.iter().map(|value| AtomicBool::new(*value)).collect()
        };

        // Two capable slots, nothing observed yet: the pool streams.
        let known = recorded(&[true, true]);
        assert!(fold_stream_capability(&known, &[None, None]));
        assert!(known.iter().all(|flag| flag.load(Ordering::Relaxed)));

        // The genuine "no": a replacement observed to lack the capability vetoes the pool, which is
        // the direction the cache exists for.
        assert!(!fold_stream_capability(&known, &[Some(false), None]));
        assert!(!fold_stream_capability(&known, &[Some(false), Some(true)]));

        // And it stays recorded, so the next refresh with both slots observable does not resurrect
        // a `true` from nowhere.
        assert!(!fold_stream_capability(&known, &[None, None]));

        // A pool with no slots is not one that can stream, which is the case `all` would get wrong.
        assert!(!fold_stream_capability(&[], &[]));

        // A slot that was never recorded and cannot be observed contributes `false`: there is
        // nothing to stand on, and the safe answer for an unknown is this one.
        let empty: Vec<AtomicBool> = Vec::new();
        assert!(!fold_stream_capability(&empty, &[None]));
    }

    /// The concurrency guarantee, stated as a type-level fact.
    ///
    /// `WorkerPool` used to take `&mut self` on the request path, which meant the
    /// dispatcher had to hold a lock for the whole of `dispatch` and a pool of
    /// `n` workers served one request at a time — `workers` bought recycling but
    /// not parallelism. It now takes `&self`, with a lock per slot, so this
    /// compiles: a shared pool can be reached from several threads at once. If a
    /// future change reintroduces a pool-wide exclusive borrow, this test stops
    /// compiling, which is the earliest possible warning.
    #[test]
    fn a_pool_can_be_reached_from_several_threads_at_once() {
        fn assert_shareable<T: Send + Sync>() {}
        assert_shareable::<WorkerPool>();
        assert_shareable::<crate::pool::CgiPool>();

        // The shape that matters: the same pool, through a shared reference, from
        // more than one thread. `request` itself takes `&self` for the same
        // reason.
        fn reach_shared(pool: &WorkerPool) -> Vec<usize> {
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..4).map(|_| scope.spawn(|| pool.len())).collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            })
        }

        let _ = reach_shared;
    }

    /// The histogram's bucket edges, which is where a percentile can go wrong quietly.
    #[test]
    fn wait_buckets_are_monotonic_and_cover_the_range_a_wait_can_occupy() {
        // Every bucket is reachable, so a wait of zero and a wait of a whole request are never
        // counted together: below a microsecond is measurement noise and belongs in the first
        // bucket, not in a discard the percentiles would then be computed without.
        assert_eq!(wait_bucket(0), 0);
        assert_eq!(wait_bucket(1), 0);
        assert_eq!(wait_bucket(2), 1);
        assert_eq!(wait_bucket(3), 1);
        assert_eq!(wait_bucket(1_000), 9);
        assert_ne!(wait_bucket(1_000), wait_bucket(2_000));

        // Monotonic, so the cumulative walk in `slot_wait_percentile_us` cannot see a larger
        // wait sorted into an earlier bucket and report a percentile that is too small.
        let mut previous = 0;
        for micros in 0..200_000u64 {
            let bucket = wait_bucket(micros);
            assert!(bucket >= previous, "{micros} us went backwards");
            previous = bucket;
        }

        // A wait past the last edge must saturate rather than index out of the array, and the
        // last edge is beyond the point at which the request timeout replaces the worker.
        assert_eq!(wait_bucket(1_000_000), WAIT_BUCKETS - 1);
        assert_eq!(wait_bucket(u64::MAX), WAIT_BUCKETS - 1);
        assert!(bucket_upper_edge(WAIT_BUCKETS - 1) > 1_000_000);
    }
}
