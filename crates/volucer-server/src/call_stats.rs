//! Call-plane counters for the `kv` and `lock` namespaces.
//!
//! One process-wide instance owned by the [`Dispatcher`](crate::Dispatcher), shared by every
//! backend's namespace so two backends granted the same KV storage report one total. Counters are
//! lock-free atomics indexed by configured storage, fixed operation list and fixed outcome, and the
//! scrape publishes the totals absolutely.
//!
//! A call whose storage is not one of the configured names is not counted: the storage label comes
//! from the call's method name, so accepting an arbitrary one would let a worker widen the series
//! set. The same rule applies to an unknown operation.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use volucer_metrics::calls::{Outcome, KV_OPERATIONS, LOCK_OPERATIONS};
use volucer_worker::Return;

/// Per-storage, per-operation, per-outcome KV call counters and per-operation lock counters.
#[derive(Debug)]
pub struct CallStats {
    /// Configured KV storage names, each mapped to its row.
    storages: HashMap<String, usize>,
    /// `storages` × `KV_OPERATIONS` × `Outcome::ALL`.
    kv: Vec<Vec<[AtomicU64; Outcome::COUNT]>>,
    /// `LOCK_OPERATIONS` × `Outcome::ALL`.
    lock: Vec<[AtomicU64; Outcome::COUNT]>,
}

impl CallStats {
    /// Build the counters for the configured KV storage names.
    pub fn new(storages: impl IntoIterator<Item = String>) -> Self {
        let names: Vec<String> = storages.into_iter().collect();
        let index: HashMap<String, usize> = names
            .iter()
            .enumerate()
            .map(|(row, name)| (name.clone(), row))
            .collect();
        let zero = || std::array::from_fn(|_| AtomicU64::new(0));
        let kv = names
            .iter()
            .map(|_| {
                KV_OPERATIONS
                    .iter()
                    .map(|_| std::array::from_fn(|_| AtomicU64::new(0)))
                    .collect()
            })
            .collect();
        let lock = LOCK_OPERATIONS.iter().map(|_| zero()).collect();
        CallStats {
            storages: index,
            kv,
            lock,
        }
    }

    /// Count one KV call. Unknown storages and operations are ignored rather than labelled.
    pub fn record_kv(&self, storage: &str, operation: &str, outcome: Outcome) {
        let Some(&row) = self.storages.get(storage) else {
            return;
        };
        let Some(op) = KV_OPERATIONS
            .iter()
            .position(|candidate| *candidate == operation)
        else {
            return;
        };
        self.kv[row][op][outcome.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// Count one lock call. Unknown operations are ignored rather than labelled.
    pub fn record_lock(&self, operation: &str, outcome: Outcome) {
        let Some(op) = LOCK_OPERATIONS
            .iter()
            .position(|candidate| *candidate == operation)
        else {
            return;
        };
        self.lock[op][outcome.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// Publish every non-zero total on a scrape.
    ///
    /// Only non-zero series are written: a configured storage with no calls would otherwise add
    /// `operations × outcomes` zero lines to the page. The totals are cumulative, so once a series
    /// appears it never disappears.
    pub fn publish(&self, registry: &volucer_metrics::Registry) {
        for (storage, &row) in &self.storages {
            for (op, operation) in KV_OPERATIONS.iter().enumerate() {
                for outcome in Outcome::ALL {
                    let count = self.kv[row][op][outcome.index()].load(Ordering::Relaxed);
                    if count > 0 {
                        volucer_metrics::calls::publish_kv(
                            registry, storage, operation, outcome, count,
                        );
                    }
                }
            }
        }
        for (op, operation) in LOCK_OPERATIONS.iter().enumerate() {
            for outcome in Outcome::ALL {
                let count = self.lock[op][outcome.index()].load(Ordering::Relaxed);
                if count > 0 {
                    volucer_metrics::calls::publish_lock(registry, operation, outcome, count);
                }
            }
        }
    }
}

/// The outcome of a call from its answer: served, refused, or left undetermined.
///
/// Lock contention is layered on top of this by the lock namespace: `acquired: false` is a served
/// call with outcome [`Outcome::Contended`].
pub(crate) fn outcome_of(result: &Return) -> Outcome {
    if result.ok {
        Outcome::Ok
    } else if result.unknown {
        Outcome::UnknownState
    } else {
        Outcome::Refused
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use volucer_metrics::Registry;

    fn registry() -> Registry {
        let registry = Registry::new();
        volucer_metrics::calls::describe(&registry);
        registry
    }

    #[test]
    fn counts_kv_calls_by_storage_operation_and_outcome() {
        let stats = CallStats::new(["sessions".to_string()]);
        stats.record_kv("sessions", "get", Outcome::Ok);
        stats.record_kv("sessions", "get", Outcome::Ok);
        stats.record_kv("sessions", "set", Outcome::UnknownState);
        // Unknown storage and unknown operation are ignored rather than labelled.
        stats.record_kv("other", "get", Outcome::Ok);
        stats.record_kv("sessions", "bogus", Outcome::Ok);

        let registry = registry();
        stats.publish(&registry);
        let rendered = registry.render();
        assert!(
            rendered.contains(
                "volucer_kv_calls_total{operation=\"get\",outcome=\"ok\",storage=\"sessions\"} 2\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "volucer_kv_calls_total{operation=\"set\",outcome=\"unknown_state\",storage=\"sessions\"} 1\n"
            ),
            "{rendered}"
        );
        assert!(!rendered.contains("other"), "{rendered}");
        assert!(!rendered.contains("bogus"), "{rendered}");
    }

    #[test]
    fn counts_lock_calls_and_keeps_contention_separate() {
        let stats = CallStats::new(Vec::new());
        stats.record_lock("acquire", Outcome::Contended);
        stats.record_lock("acquire", Outcome::Contended);
        stats.record_lock("release", Outcome::Ok);
        stats.record_lock("nope", Outcome::Ok);

        let registry = registry();
        stats.publish(&registry);
        let rendered = registry.render();
        assert!(
            rendered.contains(
                "volucer_lock_calls_total{operation=\"acquire\",outcome=\"contended\"} 2\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("volucer_lock_calls_total{operation=\"release\",outcome=\"ok\"} 1\n"),
            "{rendered}"
        );
        assert!(!rendered.contains("nope"), "{rendered}");
    }

    #[test]
    fn publishing_twice_reports_the_same_totals() {
        let stats = CallStats::new(["sessions".to_string()]);
        stats.record_kv("sessions", "has", Outcome::Ok);
        let registry = registry();
        stats.publish(&registry);
        let once = registry.render();
        stats.publish(&registry);
        assert_eq!(once, registry.render());
    }

    #[test]
    fn outcomes_partition_the_closed_set() {
        assert_eq!(Outcome::ALL.len(), Outcome::COUNT);
        for (index, outcome) in Outcome::ALL.into_iter().enumerate() {
            assert_eq!(outcome.index(), index);
        }
    }
}
