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
}

/// How many lookups found an entry.
const RESULT_HIT: &str = "hit";
/// How many lookups found nothing.
const RESULT_MISS: &str = "miss";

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
        let hits = stats.hits.load(Ordering::Relaxed);
        let misses = stats.misses.load(Ordering::Relaxed);
        if hits > 0 {
            registry.counter_set(
                &name("lookup_total"),
                &[("pool", pool.as_str()), ("result", RESULT_HIT)],
                hits,
            );
        }
        if misses > 0 {
            registry.counter_set(
                &name("lookup_total"),
                &[("pool", pool.as_str()), ("result", RESULT_MISS)],
                misses,
            );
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
    }
}
