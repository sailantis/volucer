//! An `upstream` origin pool: per-request selection and passive health checks.
//!
//! A pool is a list of origins behind one backend. Selection is per request — round-robin or
//! least-connections — and ejection is **passive**: there is no probe traffic, only the failures
//! real requests observed. An origin that fails [`failure_threshold`](HealthTable::failure_threshold)
//! times in a row is skipped for `cooldown`; after that, one half-open trial request is allowed (a
//! CAS token ensures only one at a time) whose success re-admits the origin and whose failure
//! ejects it again.
//!
//! The selection and ejection logic lives in [`HealthTable`], which holds no clients and takes
//! `now: Instant` on every call, so its tests drive time forward without sleeping. [`OriginPool`]
//! pairs a table with the per-origin clients the server already built at startup.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use volucer_core::config::{ResolvedUpstreamHealth, UpstreamStrategy};
use volucer_upstream::UpstreamClient;

use crate::backend::UpstreamBody;

/// One member's live state. Atomics rather than a lock because every request reads and updates
/// these on the hot path; the CAS on `trial` is the only operation that needs mutual exclusion.
struct MemberHealth {
    /// Requests currently waiting for this member's response head.
    in_flight: AtomicUsize,
    /// Consecutive failures since the last success.
    failures: AtomicU32,
    /// Milliseconds since the table's `base` until which this member is ejected; `0` = healthy.
    ejected_until: AtomicU64,
    /// A half-open trial request is in flight (only one per member at a time).
    trial: AtomicBool,
}

/// A selected member, and whether this request is the half-open trial that may re-admit it.
pub(crate) struct PoolSlot {
    pub(crate) index: usize,
    pub(crate) trial: bool,
}

/// The selection and ejection state of a pool, without any clients.
///
/// `base` exists so tests can choose their own epoch: `select_at`, `failure_at` and the deadline
/// stored in `ejected_until` are all measured as milliseconds from it, so a test passes
/// `base + Duration` rather than sleeping.
pub(crate) struct HealthTable {
    members: Vec<MemberHealth>,
    strategy: UpstreamStrategy,
    failure_threshold: u32,
    cooldown_ms: u64,
    cursor: AtomicUsize,
    base: Instant,
}

impl HealthTable {
    pub(crate) fn new(
        member_count: usize,
        strategy: UpstreamStrategy,
        health: ResolvedUpstreamHealth,
        base: Instant,
    ) -> Self {
        HealthTable {
            members: (0..member_count)
                .map(|_| MemberHealth {
                    in_flight: AtomicUsize::new(0),
                    failures: AtomicU32::new(0),
                    ejected_until: AtomicU64::new(0),
                    trial: AtomicBool::new(false),
                })
                .collect(),
            strategy,
            failure_threshold: health.failure_threshold.max(1),
            cooldown_ms: u64::try_from(health.cooldown.as_millis()).unwrap_or(u64::MAX),
            cursor: AtomicUsize::new(0),
            base,
        }
    }

    fn now_millis(&self, now: Instant) -> u64 {
        let elapsed = now.saturating_duration_since(self.base);
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
    }

    /// Pick a member for one request, or `None` when every member is ejected and no trial is
    /// currently allowed (all cooling down, or a trial is already in flight).
    ///
    /// The returned slot has already incremented `in_flight`; the caller must release it with
    /// [`Self::release_in_flight`] when the request's head settles, and clear the trial token with
    /// [`Self::release_trial`] if a trial ends without an outcome (cancelled).
    pub(crate) fn select_at(&self, now: Instant) -> Option<PoolSlot> {
        if self.members.is_empty() {
            return None;
        }
        let now_ms = self.now_millis(now);
        let len = self.members.len();
        match self.strategy {
            UpstreamStrategy::RoundRobin => {
                let start = self.cursor.fetch_add(1, Ordering::Relaxed) % len;
                for offset in 0..len {
                    let index = (start + offset) % len;
                    if let Some(slot) = self.try_take(index, now_ms) {
                        return Some(slot);
                    }
                }
                None
            }
            UpstreamStrategy::LeastConnections => {
                // A member whose cooldown just elapsed gets its one half-open probe before load
                // balancing continues; the CAS means at most one request per ejected member can
                // take that probe at a time.
                let mut best: Option<(usize, usize)> = None;
                for (index, member) in self.members.iter().enumerate() {
                    let until = member.ejected_until.load(Ordering::Relaxed);
                    if until == 0 {
                        let load = member.in_flight.load(Ordering::Relaxed);
                        if best.is_none_or(|(_, best_load)| load < best_load) {
                            best = Some((index, load));
                        }
                    } else if until <= now_ms
                        && member
                            .trial
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                            .is_ok()
                    {
                        member.in_flight.fetch_add(1, Ordering::Relaxed);
                        return Some(PoolSlot { index, trial: true });
                    }
                }
                if let Some((index, _)) = best {
                    self.members[index]
                        .in_flight
                        .fetch_add(1, Ordering::Relaxed);
                    return Some(PoolSlot {
                        index,
                        trial: false,
                    });
                }
                None
            }
        }
    }

    /// Take one healthy member, or an eligible half-open trial, at `index`.
    fn try_take(&self, index: usize, now_ms: u64) -> Option<PoolSlot> {
        let member = &self.members[index];
        let until = member.ejected_until.load(Ordering::Relaxed);
        if until == 0 {
            member.in_flight.fetch_add(1, Ordering::Relaxed);
            return Some(PoolSlot {
                index,
                trial: false,
            });
        }
        if until <= now_ms
            && member
                .trial
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            member.in_flight.fetch_add(1, Ordering::Relaxed);
            return Some(PoolSlot { index, trial: true });
        }
        None
    }

    /// Record a successful response head for `index`.
    ///
    /// Returns `true` when this success re-admitted an ejected member (including a half-open
    /// trial), which is what the caller logs as a recovery.
    pub(crate) fn success_at(&self, index: usize, trial: bool) -> bool {
        let member = &self.members[index];
        if trial {
            member.failures.store(0, Ordering::Relaxed);
            let was_ejected = member.ejected_until.swap(0, Ordering::AcqRel) != 0;
            member.trial.store(false, Ordering::Release);
            return was_ejected;
        }
        // A stale request that started before an ejection must not clear the half-open state or
        // the ejection itself.
        if member.ejected_until.load(Ordering::Acquire) == 0
            && !member.trial.load(Ordering::Acquire)
        {
            member.failures.store(0, Ordering::Relaxed);
        }
        false
    }

    /// Record a failed request for `index`.
    ///
    /// Returns `Some(failures)` when this failure ejected the member (or re-ejected it after a
    /// failed trial), so the caller logs the ejection once; `None` when the streak is below the
    /// threshold or the member was already ejected.
    pub(crate) fn failure_at(&self, index: usize, now: Instant, trial: bool) -> Option<u32> {
        let member = &self.members[index];
        let failures = member
            .failures
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if failures < self.failure_threshold && !trial {
            return None;
        }
        let now_ms = self.now_millis(now);
        // `.max(1)` keeps the ejected sentinel distinguishable from `0` even for a zero-length
        // cooldown (configuration refuses it; a hand-built table should not misbehave).
        let deadline = now_ms.saturating_add(self.cooldown_ms).max(1);
        let previous = member.ejected_until.swap(deadline, Ordering::AcqRel);
        // Only the trial request itself may release the half-open token. A stale request that was
        // already in flight before the ejection must not clear a newer trial's token.
        if trial || previous == 0 {
            member.trial.store(false, Ordering::Release);
        }
        if previous == 0 || previous <= now_ms {
            Some(failures)
        } else {
            None
        }
    }

    pub(crate) fn release_in_flight(&self, index: usize) {
        self.members[index]
            .in_flight
            .fetch_sub(1, Ordering::Relaxed);
    }

    pub(crate) fn release_trial(&self, index: usize) {
        self.members[index].trial.store(false, Ordering::Release);
    }

    pub(crate) fn failure_threshold(&self) -> u32 {
        self.failure_threshold
    }

    pub(crate) fn cooldown(&self) -> Duration {
        Duration::from_millis(self.cooldown_ms)
    }
}

/// A running origin pool: the health table plus the clients built at startup.
pub(crate) struct OriginPool {
    table: HealthTable,
    origins: Vec<String>,
    clients: Vec<Arc<UpstreamClient<UpstreamBody>>>,
}

impl OriginPool {
    pub(crate) fn new(
        origins: Vec<String>,
        clients: Vec<Arc<UpstreamClient<UpstreamBody>>>,
        strategy: UpstreamStrategy,
        health: ResolvedUpstreamHealth,
    ) -> Self {
        debug_assert_eq!(origins.len(), clients.len());
        let table = HealthTable::new(origins.len(), strategy, health, Instant::now());
        OriginPool {
            table,
            origins,
            clients,
        }
    }

    /// Reserve a member for one request, returning its guard and the client to dial.
    pub(crate) fn reserve(
        self: &Arc<Self>,
        now: Instant,
    ) -> Option<(PoolRequest, Arc<UpstreamClient<UpstreamBody>>)> {
        let slot = self.table.select_at(now)?;
        let client = Arc::clone(&self.clients[slot.index]);
        Some((
            PoolRequest {
                pool: Arc::clone(self),
                index: slot.index,
                trial: slot.trial,
                finished: AtomicBool::new(false),
            },
            client,
        ))
    }

    pub(crate) fn origin(&self, index: usize) -> &str {
        &self.origins[index]
    }

    pub(crate) fn member_count(&self) -> usize {
        self.origins.len()
    }
}

/// One request's reservation on a pool member.
///
/// Holds the in-flight count until the request's response head settles (or the request is
/// abandoned). When the member was selected as a half-open trial and the request ends without an
/// outcome — the client disconnected before the origin answered — the trial token is released so
/// another probe may run.
pub(crate) struct PoolRequest {
    pool: Arc<OriginPool>,
    index: usize,
    trial: bool,
    finished: AtomicBool,
}

impl PoolRequest {
    pub(crate) fn origin(&self) -> &str {
        self.pool.origin(self.index)
    }

    pub(crate) fn index(&self) -> usize {
        self.index
    }

    pub(crate) fn failure_threshold(&self) -> u32 {
        self.pool.table.failure_threshold()
    }

    pub(crate) fn cooldown(&self) -> Duration {
        self.pool.table.cooldown()
    }

    /// Record a successful response head.
    pub(crate) fn record_success(&self) -> bool {
        if self.finished.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.pool.table.success_at(self.index, self.trial)
    }

    /// Record a transport failure or a 5xx response head.
    pub(crate) fn record_failure(&self, now: Instant) -> Option<u32> {
        if self.finished.swap(true, Ordering::AcqRel) {
            return None;
        }
        self.pool.table.failure_at(self.index, now, self.trial)
    }
}

impl Drop for PoolRequest {
    fn drop(&mut self) {
        if self.trial && !self.finished.swap(true, Ordering::AcqRel) {
            self.pool.table.release_trial(self.index);
        }
        self.pool.table.release_in_flight(self.index);
    }
}

impl std::fmt::Debug for PoolRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolRequest")
            .field("index", &self.index)
            .field("origin", &self.origin())
            .field("trial", &self.trial)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COOLDOWN: Duration = Duration::from_millis(1_000);

    fn table(count: usize, strategy: UpstreamStrategy, threshold: u32) -> (HealthTable, Instant) {
        let base = Instant::now();
        let health = ResolvedUpstreamHealth {
            failure_threshold: threshold,
            cooldown: COOLDOWN,
        };
        (HealthTable::new(count, strategy, health, base), base)
    }

    /// Release every held slot, so tests that only care about selection do not leak in-flight
    /// counts into later assertions.
    fn release(table: &HealthTable, slot: PoolSlot) {
        table.release_in_flight(slot.index);
        table.release_trial(slot.index);
    }

    #[test]
    fn round_robin_rotates_through_the_healthy_members_in_order() {
        let (table, now) = table(3, UpstreamStrategy::RoundRobin, 3);
        let mut seen = Vec::new();
        for _ in 0..6 {
            let slot = table.select_at(now).expect("a healthy member");
            assert!(!slot.trial);
            seen.push(slot.index);
            release(&table, slot);
        }
        assert_eq!(seen, vec![0, 1, 2, 0, 1, 2]);
    }

    #[test]
    fn least_connections_picks_the_idle_member() {
        let (table, now) = table(2, UpstreamStrategy::LeastConnections, 3);
        let first = table.select_at(now).expect("a member");
        assert_eq!(first.index, 0, "the tie goes to the lowest-numbered member");
        // Holding the first request must send the next to the idle member.
        let second = table.select_at(now).expect("a member");
        assert_eq!(second.index, 1);
        assert!(!second.trial);
        // With both busy, the tie returns to member 0.
        let third = table.select_at(now).expect("a member");
        assert_eq!(third.index, 0);
        table.release_in_flight(first.index);
        table.release_in_flight(second.index);
        table.release_in_flight(third.index);
    }

    #[test]
    fn a_success_resets_the_failure_streak() {
        let (table, now) = table(1, UpstreamStrategy::RoundRobin, 2);
        assert_eq!(
            table.failure_at(0, now, false),
            None,
            "one failure is below two"
        );
        assert!(
            !table.success_at(0, false),
            "a healthy success reports no recovery"
        );
        assert_eq!(
            table.failure_at(0, now, false),
            None,
            "the streak restarted, so one more failure is still below the threshold"
        );
    }

    #[test]
    fn failures_eject_for_the_cooldown_then_allow_one_half_open_trial() {
        let (table, base) = table(1, UpstreamStrategy::RoundRobin, 2);
        assert_eq!(table.failure_at(0, base, false), None);
        assert_eq!(
            table.failure_at(0, base, false),
            Some(2),
            "the second consecutive failure ejects the only member"
        );

        // Ejected: no request until the cooldown has elapsed.
        assert!(table.select_at(base + COOLDOWN / 2).is_none());
        // After the cooldown, exactly one trial is allowed; a second concurrent request sees the
        // trial token held and is refused rather than piling a second probe onto the origin.
        let trial = table
            .select_at(base + COOLDOWN + Duration::from_millis(1))
            .expect("one trial");
        assert_eq!(trial.index, 0);
        assert!(trial.trial);
        assert!(
            table
                .select_at(base + COOLDOWN + Duration::from_millis(1))
                .is_none(),
            "only one half-open trial at a time"
        );

        // The trial failed: the member is ejected for another cooldown.
        assert!(table
            .failure_at(0, base + COOLDOWN + Duration::from_millis(1), true)
            .is_some());
        assert!(table
            .select_at(base + COOLDOWN + Duration::from_millis(2))
            .is_none());

        // The next trial succeeds and re-admits the member.
        let trial = table
            .select_at(base + COOLDOWN * 2 + Duration::from_millis(3))
            .expect("a second trial");
        assert!(trial.trial);
        assert!(
            table.success_at(0, true),
            "success on the trial reports recovery"
        );
        let healthy = table
            .select_at(base + COOLDOWN * 2 + Duration::from_millis(3))
            .expect("healthy again");
        assert_eq!(healthy.index, 0);
        assert!(
            !healthy.trial,
            "after recovery it is an ordinary healthy member"
        );
        release(&table, trial);
        release(&table, healthy);
    }

    #[test]
    fn an_ejected_member_is_skipped_while_another_is_healthy() {
        let (table, base) = table(2, UpstreamStrategy::RoundRobin, 1);
        // Eject member 0 by selecting it first, failing it, and releasing the failed request's
        // in-flight count the way a finished request would.
        let first = table.select_at(base).expect("a member");
        assert_eq!(first.index, 0);
        assert_eq!(table.failure_at(0, base, false), Some(1));
        table.release_in_flight(0);
        // The next two requests go to member 1, even on rounds where member 0 would be its turn.
        for _ in 0..2 {
            let slot = table
                .select_at(base + Duration::from_millis(10))
                .expect("a healthy member");
            assert_eq!(slot.index, 1);
            release(&table, slot);
        }
        // Once the cooldown elapses, a rotation turn may probe member 0 as a single trial.
        let mut probed_trial = false;
        for _ in 0..2 {
            let slot = table
                .select_at(base + COOLDOWN + Duration::from_millis(1))
                .expect("a member");
            if slot.index == 0 {
                assert!(
                    slot.trial,
                    "an ejected member is only reached as a half-open trial"
                );
                probed_trial = true;
            }
            release(&table, slot);
            if probed_trial {
                break;
            }
        }
        assert!(
            probed_trial,
            "the ejected member must be retried after its cooldown"
        );
    }

    #[test]
    fn all_members_ejected_refuses_until_a_cooldown_elapses() {
        let (table, base) = table(2, UpstreamStrategy::RoundRobin, 1);
        assert_eq!(table.failure_at(0, base, false), Some(1));
        assert_eq!(table.failure_at(1, base, false), Some(1));
        assert!(
            table.select_at(base + COOLDOWN / 2).is_none(),
            "every member is ejected and no cooldown has elapsed"
        );
        // Each member has its own cooldown and its own single trial token, so both become
        // eligible together and each gets exactly one probe; a third request has none left.
        let first = table
            .select_at(base + COOLDOWN + Duration::from_millis(1))
            .expect("a trial for one member");
        let second = table
            .select_at(base + COOLDOWN + Duration::from_millis(1))
            .expect("a trial for the other member");
        assert_ne!(first.index, second.index);
        assert!(first.trial && second.trial);
        assert!(
            table
                .select_at(base + COOLDOWN + Duration::from_millis(1))
                .is_none(),
            "no more trials while both are in flight"
        );
        release(&table, first);
        release(&table, second);
    }

    #[test]
    fn a_stale_failure_does_not_release_an_in_flight_trial() {
        let (table, base) = table(1, UpstreamStrategy::RoundRobin, 1);
        let stale = table
            .select_at(base)
            .expect("a request starts while healthy");
        assert_eq!(table.failure_at(0, base, false), Some(1));
        let trial = table
            .select_at(base + COOLDOWN + Duration::from_millis(1))
            .expect("a half-open trial");
        assert!(trial.trial);

        // The old request fails while the trial is still running. It pushes the ejection deadline
        // out, but the trial token belongs to the trial and must stay held.
        table.failure_at(0, base + COOLDOWN + Duration::from_millis(1), false);
        let later = base + COOLDOWN * 2 + Duration::from_millis(10);
        assert!(
            table.select_at(later).is_none(),
            "no second trial may start while the first is still in flight"
        );

        // The trial's own failure releases the token; the next cooldown allows a fresh trial.
        assert!(table.failure_at(0, later, true).is_some());
        let next = table
            .select_at(base + COOLDOWN * 3 + Duration::from_millis(20))
            .expect("the next trial after the first one ends");
        assert!(next.trial);
        release(&table, stale);
        release(&table, trial);
        release(&table, next);
    }

    #[test]
    fn least_connections_probes_an_eligible_ejected_member_once() {
        let (table, base) = table(2, UpstreamStrategy::LeastConnections, 1);
        assert_eq!(table.failure_at(0, base, false), Some(1));
        // Member 1 is healthy; before the cooldown every request goes to it.
        let healthy = table.select_at(base).expect("healthy member");
        assert_eq!(healthy.index, 1);
        assert!(!healthy.trial);
        release(&table, healthy);
        // After the cooldown the first request is the half-open probe of member 0...
        let trial = table
            .select_at(base + COOLDOWN + Duration::from_millis(1))
            .expect("trial");
        assert_eq!(trial.index, 0);
        assert!(trial.trial);
        // ...and while it is in flight, requests go to the healthy member again.
        let fallback = table
            .select_at(base + COOLDOWN + Duration::from_millis(1))
            .expect("healthy member");
        assert_eq!(fallback.index, 1);
        assert!(!fallback.trial);
        release(&table, trial);
        release(&table, fallback);
    }
}
