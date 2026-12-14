//! Request collapse: one fill at a time for one representation.
//!
//! # The problem, stated as a measurement
//!
//! A cold cache and a hundred concurrent requests for one page is a hundred origin requests. The page
//! takes an application and a database to produce, so the burst arrives at exactly the moment the
//! application is least able to answer it — which is why "thundering herd" is the first thing anyone
//! says about caches. Collapsing is the answer: the first request *owns* the fill and the rest wait for
//! its result.
//!
//! # Why the wait is bounded, and why the bound is a configuration key
//!
//! A cache must never make a site unavailable. If the owner's fill hangs, every waiter would hang with
//! it, and the cache would have converted one slow request into an outage. So a waiter waits at most
//! [`CachePoolPlan::lock_wait`] and then proceeds to the origin itself: the collapse is an
//! optimisation, and an optimisation that can fail must fail *open*. Waiting is also what
//! `lock_wait = "0s"` switches off, while ownership — which is what makes `stale-while-revalidate` cost
//! one origin request instead of one per client — stays on.
//!
//! # Why a `Semaphore` and not a `Notify`
//!
//! A waiter has to be woken by a fill that finished *before* it started waiting, and
//! [`tokio::sync::Notify::notify_waiters`] stores no permit: a notification raised a microsecond early
//! reaches nobody, and the waiter sleeps until its timeout. A [`tokio::sync::Semaphore`] that is
//! **closed** instead answers every future `acquire` immediately, so "the fill is done" is a state
//! rather than an event and the race cannot exist. There is no lost wakeup to test for because there
//! is no way to write one.
//!
//! # Why the guard removes its own entry
//!
//! [`Flight`] is a guard, and its `Drop` closes the gate *and* removes the map entry. Every way a fill
//! can end — a stored response, a refused one, a body that failed to read, a backend that failed, the
//! task being cancelled because the client went away — therefore releases the waiters, and none of
//! those paths has to remember to. A collapse that leaked one entry per cancelled request would turn
//! the optimisation into an outage of its own, slowly.
//!
//! **Clocking order is load-bearing**: the gate is closed *before* the entry is removed. A waiter that
//! reads the map therefore either finds a live gate (and is woken by the close) or finds nothing (and
//! re-checks the cache, which by then holds the fill's result). Reversing the two would open a window
//! in which a waiter sees neither.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    /// A fill was in flight and finished, so the cache should be asked again.
    Joined,
    /// A fill was in flight and did not finish inside the limit. The caller proceeds as though there
    /// were no cache, which is the fail-open direction.
    TimedOut,
    /// Nothing was in flight, so there was nothing to wait for.
    NotFilling,
}

/// One in-flight fill, as a waiter sees it.
#[derive(Debug)]
struct Gate {
    /// Zero permits and, once the fill ends, closed.
    ///
    /// Closed rather than permitted, so that [`Gate::wait`] is idempotent for every waiter and for
    /// waiters that arrive after the fill is already over — see the module documentation.
    done: tokio::sync::Semaphore,
}

impl Gate {
    fn new() -> Arc<Gate> {
        Arc::new(Gate {
            done: tokio::sync::Semaphore::new(0),
        })
    }

    /// Wake everyone waiting, and everyone who asks from now on.
    fn finish(&self) {
        self.done.close();
    }

    /// Wait for the fill to end. Returns at once if it already has.
    async fn wait(&self) {
        // `Err` is the closed state, which is exactly the answer this is waiting for.
        let _ = self.done.acquire().await;
    }
}

/// One shard of the in-flight table: a key to its gate.
type InFlight = std::sync::Mutex<HashMap<Vec<u8>, Arc<Gate>>>;

/// The in-flight fills of one pool.
///
/// Sharded like the store it belongs to and for the same reason: a lookup takes one shard's lock, so
/// concurrent misses on different keys do not serialise against each other.
pub struct Collapse {
    shards: Box<[InFlight]>,
}

impl std::fmt::Debug for Collapse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Collapse")
            .field("shards", &self.shards.len())
            .field("in_flight", &self.in_flight())
            .finish()
    }
}

impl Collapse {
    /// A collapse registry with `shards` shards, at least one.
    pub fn new(shards: usize) -> Arc<Collapse> {
        let shards = (0..shards.max(1))
            .map(|_| Mutex::new(HashMap::new()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Arc::new(Collapse { shards })
    }

    /// How many fills are in flight, across every shard.
    ///
    /// A diagnostic rather than a metric: it is read by a test that asserts every guard released, and
    /// a number that had to be a metric would need a scrape to check a leak.
    pub fn in_flight(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| self.lock(shard).len())
            .sum::<usize>()
    }

    /// The index of the shard a key belongs to.
    fn shard_of(&self, key: &[u8]) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        (hasher.finish() as usize) % self.shards.len()
    }

    fn lock<'a>(
        &self,
        shard: &'a InFlight,
    ) -> std::sync::MutexGuard<'a, HashMap<Vec<u8>, Arc<Gate>>> {
        shard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Become the owner of a fill for `key`, or say that one is already running.
    ///
    /// `None` is not an error: it means another request is already asking the origin for exactly this
    /// representation, and this one should wait for it instead of asking again.
    pub fn try_own(self: &Arc<Self>, key: &[u8]) -> Option<Flight> {
        let index = self.shard_of(key);
        let mut map = self.lock(&self.shards[index]);
        if map.contains_key(key) {
            return None;
        }
        let gate = Gate::new();
        map.insert(key.to_vec(), Arc::clone(&gate));
        Some(Flight {
            collapse: Arc::clone(self),
            index,
            key: key.to_vec(),
            gate,
        })
    }

    /// Wait for the fill of `key` to end, for at most `limit`.
    ///
    /// A zero limit never waits: the caller is told nothing was joined, because a deployment that wrote
    /// `lock_wait = "0s"` said it did not want requests held for other requests' fills. Ownership is
    /// unaffected — the *first* request still fills, which is what a burst needs — and only the
    /// waiting is switched off.
    pub async fn wait(&self, key: &[u8], limit: Duration) -> Waited {
        if limit.is_zero() {
            return Waited::NotFilling;
        }
        let gate = {
            let map = self.lock(&self.shards[self.shard_of(key)]);
            // Cloned out so the lock is not held across the await. A guard holding a `MutexGuard`
            // across an `.await` would also be a future that is not `Send`, which the request path
            // requires.
            map.get(key).map(Arc::clone)
        };
        let Some(gate) = gate else {
            return Waited::NotFilling;
        };
        match tokio::time::timeout(limit, gate.wait()).await {
            Ok(()) => Waited::Joined,
            Err(_) => Waited::TimedOut,
        }
    }
}

/// Ownership of one fill. Dropping it ends the fill.
///
/// Held by the request that is talking to the origin, and moved along with the cache decision so that
/// the ownership lasts exactly as long as the fill does. See the module documentation for why the
/// release is a `Drop` rather than a call.
#[derive(Debug)]
pub struct Flight {
    collapse: Arc<Collapse>,
    index: usize,
    key: Vec<u8>,
    gate: Arc<Gate>,
}

impl Drop for Flight {
    fn drop(&mut self) {
        // **The gate first, then the entry.** A waiter that reads the map between the two finds a
        // closed gate and returns at once; one that reads it afterwards finds nothing and re-checks
        // the cache. The other order would let it find neither.
        self.gate.finish();
        let mut map = self.collapse.lock(&self.collapse.shards[self.index]);
        // Only if this flight still owns the slot: a later fill for the same key has its own gate, and
        // removing it here would let a third request own a fill that is already running.
        if map
            .get(&self.key)
            .is_some_and(|gate| Arc::ptr_eq(gate, &self.gate))
        {
            map.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime")
    }

    #[test]
    fn one_owner_at_a_time_and_the_guard_releases_the_key() {
        let collapse = Collapse::new(4);
        let first = collapse.try_own(b"key").expect("nobody owns it yet");
        assert!(
            collapse.try_own(b"key").is_none(),
            "a second owner for one key would be two origin requests for one page"
        );
        // A different key is a different fill, so it is not held up by this one.
        let other = collapse.try_own(b"other").expect("a different key");
        assert_eq!(collapse.in_flight(), 2);
        drop(first);
        assert_eq!(collapse.in_flight(), 1, "one guard released one entry");
        assert!(
            collapse.try_own(b"key").is_some(),
            "a released key may be filled again"
        );
        drop(other);
    }

    #[test]
    fn a_dropped_guard_wakes_a_waiter() {
        let runtime = runtime();
        runtime.block_on(async {
            let collapse = Collapse::new(2);
            let flight = collapse.try_own(b"key").expect("an owner");
            let waiter = {
                let collapse = Arc::clone(&collapse);
                tokio::spawn(async move { collapse.wait(b"key", Duration::from_secs(30)).await })
            };
            // Yield so the waiter reaches the gate before it is closed. `joined` is *not* what makes
            // this test meaningful — the closed state is, and that is what the next assertion pins.
            tokio::task::yield_now().await;
            drop(flight);
            assert_eq!(waiter.await.expect("the task"), Waited::Joined);
        });
    }

    #[test]
    fn a_fill_that_finishes_before_a_waiter_arrives_still_releases_it() {
        // The lost-wakeup case, run in the order that would break a `Notify`. The gate is closed and
        // its entry removed before anything waits, so the second half here is `NotFilling` — which is
        // why the request path re-checks the cache on both answers.
        let runtime = runtime();
        runtime.block_on(async {
            let collapse = Collapse::new(1);
            drop(collapse.try_own(b"key").expect("an owner"));
            assert_eq!(
                collapse.wait(b"key", Duration::from_secs(30)).await,
                Waited::NotFilling
            );
        });
    }

    #[test]
    fn a_wait_that_expires_is_reported_and_does_not_cancel_the_fill() {
        let runtime = runtime();
        runtime.block_on(async {
            let collapse = Collapse::new(1);
            let flight = collapse.try_own(b"key").expect("an owner");
            assert_eq!(
                collapse.wait(b"key", Duration::from_millis(5)).await,
                Waited::TimedOut
            );
            assert_eq!(
                collapse.in_flight(),
                1,
                "a waiter giving up must not end the owner's fill"
            );
            drop(flight);
        });
    }

    #[test]
    fn a_zero_limit_never_waits_but_still_lets_one_request_own_the_fill() {
        let runtime = runtime();
        runtime.block_on(async {
            let collapse = Collapse::new(1);
            let flight = collapse.try_own(b"key").expect("an owner");
            assert_eq!(
                collapse.wait(b"key", Duration::ZERO).await,
                Waited::NotFilling
            );
            assert!(collapse.try_own(b"key").is_none(), "still one owner");
            drop(flight);
        });
    }

    #[test]
    fn concurrent_misses_collapse_into_one_fill() {
        // The property this whole module exists for, with the count the test cares about: N requests,
        // one owner.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a multi-thread runtime");
        runtime.block_on(async {
            let collapse = Collapse::new(4);
            let owned = Arc::new(AtomicUsize::new(0));
            let mut tasks = Vec::new();
            for _ in 0..16 {
                let collapse = Arc::clone(&collapse);
                let owned = Arc::clone(&owned);
                tasks.push(tokio::spawn(async move {
                    match collapse.try_own(b"one-page") {
                        Some(flight) => {
                            owned.fetch_add(1, Ordering::Relaxed);
                            // Stand in for the origin request the owner is making.
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            drop(flight);
                        }
                        None => {
                            let waited = collapse.wait(b"one-page", Duration::from_secs(5)).await;
                            assert_ne!(waited, Waited::TimedOut);
                        }
                    }
                }));
            }
            for task in tasks {
                task.await.expect("a task");
            }
            assert_eq!(
                owned.load(Ordering::Relaxed),
                1,
                "sixteen concurrent misses must produce exactly one fill"
            );
            assert_eq!(collapse.in_flight(), 0);
        });
    }
}
