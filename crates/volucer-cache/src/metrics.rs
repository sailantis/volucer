//! The `volucer_cache_*` metric set.
//!
//! # Why the names live here rather than at the call sites
//!
//! A metric name is an interface: a dashboard, an alert and a run book are written against it, and a name that
//! drifted between the place that describes it and the place that writes it would produce a graph that
//! silently goes flat. The strings are in one module so the only way to get a name wrong is to edit this file.
//!
//! # Labels come from closed sets
//!
//! `pool` is a deployment-chosen name and is therefore a **bounded** label — one series per pool, not one per
//! request. Nothing else here is labelled by anything a client controls: no path, no host, no query string.
//! That is why the store's counters are plain numbers and this module does the label assembly, rather than
//! the store calling `counter_add` with a name it assembled.
//!
//! # Why this prefix and not `rr_http_`
//!
//! The `rr_http_*` family is an interface with dashboards that already exist, and [`volucer_metrics::http`]
//! says so and tests its membership literally. A family describing a volucer-specific decision cannot go in
//! it, so this one is `volucer_cache_`, which is the same boundary
//! [`volucer_metrics::http::VOLUCER_PREFIX`] draws.

use std::sync::atomic::Ordering;

use volucer_metrics::{Kind, Registry};

use crate::pools::Pools;

/// The prefix every metric in this set carries.
pub const PREFIX: &str = "volucer_cache_";

/// The full name for one metric.
fn name(suffix: &str) -> String {
    format!("{PREFIX}{suffix}")
}

/// Register every metric in the set.
///
/// Called once at startup and idempotent, so a second call with the same names and help is a no-op and a caller
/// does not have to be careful about doing it twice. Called only when a cache is configured: a deployment that
/// does not cache must not expose a family of zeroes that suggests one exists.
pub fn describe(registry: &Registry) {
    registry.describe(
        &name("lookup_total"),
        Kind::Counter,
        "Cache lookups, by pool and result",
    );
    registry.describe(
        &name("insert_total"),
        Kind::Counter,
        "Responses stored, by pool",
    );
    registry.describe(
        &name("refused_total"),
        Kind::Counter,
        "Responses not stored, by pool and reason",
    );
    registry.describe(
        &name("eviction_total"),
        Kind::Counter,
        "Entries dropped to make room, by pool and reason",
    );
    registry.describe(&name("entries"), Kind::Gauge, "Entries held in one pool");
    registry.describe(
        &name("bytes"),
        Kind::Gauge,
        "Bytes accounted for in one pool",
    );
    registry.describe(
        &name("max_bytes"),
        Kind::Gauge,
        "The byte bound one pool enforces",
    );
    registry.describe(&name("filling"), Kind::Gauge, "Fills in flight in one pool");
    registry.describe(
        &name("collapse_total"),
        Kind::Counter,
        "Requests that joined another request's fill, by pool and outcome",
    );
}

/// How many lookups found an entry.
const RESULT_HIT: &str = "hit";
/// How many lookups found nothing.
const RESULT_MISS: &str = "miss";
/// How many lookups were answered by an entry inside a `stale-while-revalidate` window.
const RESULT_STALE: &str = "stale";
/// How many lookups found an entry that needed the origin, and served it under `stale-if-error` after a failure.
const RESULT_STALE_IF_ERROR: &str = "stale-if-error";
/// How many lookups found a stale entry with no window permitting it, and reached a producer instead.
const RESULT_REVALIDATED: &str = "revalidated";
/// How many requests were refused by a bypass table or a disabled site.
const RESULT_BYPASS: &str = "bypass";

/// The outcome of one request, as a metric label.
///
/// A **closed set** whose members partition the requests that reach the cache: every one of them records exactly
/// one, at the point the decision is final. That is what makes a hit ratio computable — `hit / (hit + miss + ...)`
/// — rather than a ratio between two numbers that overlap.
///
/// It is `#[non_exhaustive]`-shaped in spirit but written as a plain enum because it is internal: adding a variant
/// is a compile error at every `match`, which is the property that keeps the partition exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Result {
    /// A fresh entry answered.
    Hit,
    /// Nothing usable was stored, and a producer was asked.
    Miss,
    /// A stale entry answered while one request refreshed it.
    Stale,
    /// A stale entry answered because the origin failed.
    StaleIfError,
    /// A stale entry with no window permitting it: a producer was asked.
    Revalidated,
    /// A bypass table refused the request, or the site has no cache.
    Bypass,
}

impl Result {
    /// The label this outcome carries in `volucer_cache_lookup_total`.
    pub fn as_str(self) -> &'static str {
        match self {
            Result::Hit => RESULT_HIT,
            Result::Miss => RESULT_MISS,
            Result::Stale => RESULT_STALE,
            Result::StaleIfError => RESULT_STALE_IF_ERROR,
            Result::Revalidated => RESULT_REVALIDATED,
            Result::Bypass => RESULT_BYPASS,
        }
    }

    /// This outcome as a number, for a value that has to cross an `await` inside an atomic.
    ///
    /// Numbers from one so that zero can mean "not counted", which is a state no outcome has: see
    /// [`Result::from_number`]. Both directions are pinned against each other by a test, because a mapping written
    /// twice is a mapping that can disagree with itself.
    pub fn number(self) -> u8 {
        match self {
            Result::Hit => 1,
            Result::Miss => 2,
            Result::Stale => 3,
            Result::StaleIfError => 4,
            Result::Revalidated => 5,
            Result::Bypass => 6,
        }
    }

    /// The inverse of [`Result::number`], and `None` for a value nothing recorded.
    pub fn from_number(number: u8) -> Option<Result> {
        match number {
            1 => Some(Result::Hit),
            2 => Some(Result::Miss),
            3 => Some(Result::Stale),
            4 => Some(Result::StaleIfError),
            5 => Some(Result::Revalidated),
            6 => Some(Result::Bypass),
            _ => None,
        }
    }
}

/// Publish one process's cache numbers.
///
/// One pass per pool, and every number is read once — a scrape that read `hits` and then `entries` from a live
/// store would take two pictures of it, and a dashboard where the parts do not add up is a dashboard nobody
/// trusts.
///
/// **Counters are published with [`Registry::counter_set`], not `counter_add`.** The store's counters are
/// process-lifetime totals, so adding one on every scrape would double it per scrape and the graph's slope would
/// be the scrape interval rather than the traffic. Gauges are naturally absolute and use `gauge_set`.
pub fn publish(registry: &Registry, pools: &Pools) {
    for (pool, store) in pools.iter() {
        let stats = store.stats();
        // **The five outcomes, from the one counter set that partitions the traffic.**
        for outcome in [
            Result::Hit,
            Result::Miss,
            Result::Stale,
            Result::StaleIfError,
            Result::Revalidated,
            Result::Bypass,
        ] {
            let value = match outcome {
                Result::Hit => stats.served.load(Ordering::Relaxed),
                Result::Miss => stats.missed.load(Ordering::Relaxed),
                Result::Stale => stats.stale_while_revalidate.load(Ordering::Relaxed),
                Result::StaleIfError => stats.stale_if_error.load(Ordering::Relaxed),
                Result::Revalidated => stats.revalidations.load(Ordering::Relaxed),
                Result::Bypass => stats.bypassed.load(Ordering::Relaxed),
            };
            if value > 0 {
                registry.counter_set(
                    &name("lookup_total"),
                    &[("pool", pool.as_str()), ("result", outcome.as_str())],
                    value,
                );
            }
        }
        let inserts = stats.inserts.load(Ordering::Relaxed);
        if inserts > 0 {
            registry.counter_set(&name("insert_total"), &[("pool", pool.as_str())], inserts);
        }
        let too_large = stats.refused_too_large.load(Ordering::Relaxed);
        if too_large > 0 {
            registry.counter_set(
                &name("refused_total"),
                &[("pool", pool.as_str()), ("reason", "too-large")],
                too_large,
            );
        }
        let over_budget = stats.refused_eviction_budget.load(Ordering::Relaxed);
        if over_budget > 0 {
            registry.counter_set(
                &name("refused_total"),
                &[("pool", pool.as_str()), ("reason", "eviction-budget")],
                over_budget,
            );
        }
        let invalidated = stats.refused_invalidated.load(Ordering::Relaxed);
        if invalidated > 0 {
            registry.counter_set(
                &name("refused_total"),
                &[("pool", pool.as_str()), ("reason", "invalidated")],
                invalidated,
            );
        }
        let expired = stats.evicted_expired.load(Ordering::Relaxed);
        if expired > 0 {
            registry.counter_set(
                &name("eviction_total"),
                &[("pool", pool.as_str()), ("reason", "expired")],
                expired,
            );
        }
        let lru = stats.evicted_lru.load(Ordering::Relaxed);
        if lru > 0 {
            registry.counter_set(
                &name("eviction_total"),
                &[("pool", pool.as_str()), ("reason", "lru")],
                lru,
            );
        }
        let ttl = stats.evicted_ttl_first.load(Ordering::Relaxed);
        if ttl > 0 {
            registry.counter_set(
                &name("eviction_total"),
                &[("pool", pool.as_str()), ("reason", "ttl-first")],
                ttl,
            );
        }
        // **The two stale causes were already published above, as outcomes.**
        let collapsed = stats.collapsed.load(Ordering::Relaxed);
        if collapsed > 0 {
            registry.counter_set(
                &name("collapse_total"),
                &[("pool", pool.as_str()), ("outcome", "joined")],
                collapsed,
            );
        }
        let timed_out = stats.collapse_timeouts.load(Ordering::Relaxed);
        if timed_out > 0 {
            registry.counter_set(
                &name("collapse_total"),
                &[("pool", pool.as_str()), ("outcome", "timeout")],
                timed_out,
            );
        }
        // **The gauges are written even at zero**, unlike the counters: "this pool holds nothing" is the answer a
        // graph needs, and a missing series is indistinguishable from an exporter that stopped.
        registry.gauge_set(
            &name("entries"),
            &[("pool", pool.as_str())],
            store.len() as f64,
        );
        registry.gauge_set(
            &name("bytes"),
            &[("pool", pool.as_str())],
            store.used_bytes() as f64,
        );
        registry.gauge_set(
            &name("max_bytes"),
            &[("pool", pool.as_str())],
            store.plan().max_bytes.as_usize() as f64,
        );
        // In flight, not cumulative: a build-up here is the one reading that explains a slow deployment that no
        // hit rate accounts for.
        registry.gauge_set(
            &name("filling"),
            &[("pool", pool.as_str())],
            store.filling() as f64,
        );
    }
}
