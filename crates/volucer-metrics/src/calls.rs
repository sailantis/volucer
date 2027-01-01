//! The `volucer_kv_*` and `volucer_lock_*` metric sets: call-plane usage of KV and locks.
//!
//! Labels are closed sets: the configured storage name, the method verb and a fixed outcome.
//! Never a key or a lock resource name — those are chosen by the application and would make the
//! series count unbounded.

use crate::{Kind, Registry};

/// The KV call counter's name.
pub const KV_CALLS: &str = "volucer_kv_calls_total";
/// The lock call counter's name.
pub const LOCK_CALLS: &str = "volucer_lock_calls_total";

/// Every KV verb the namespace serves.
pub const KV_OPERATIONS: [&str; 9] = [
    "get",
    "set",
    "setIfAbsent",
    "has",
    "delete",
    "clear",
    "ttl",
    "getMultiple",
    "setMultiple",
];

/// Every lock verb the namespace serves.
pub const LOCK_OPERATIONS: [&str; 7] = [
    "acquire",
    "try_acquire",
    "release",
    "release_all",
    "exists",
    "holders",
    "update_ttl",
];

/// What happened to one call.
///
/// A closed set that partitions calls: every recorded call has exactly one outcome. `Contended` is
/// a successful lock acquisition that did not acquire (`acquired: false`) — contention is the
/// reading a lock graph exists for, and folding it into `ok` would hide it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Contended,
    Refused,
    UnknownState,
}

impl Outcome {
    /// Every outcome, in index order.
    pub const ALL: [Outcome; 4] = [
        Outcome::Ok,
        Outcome::Contended,
        Outcome::Refused,
        Outcome::UnknownState,
    ];

    /// How many outcomes there are, for a fixed-size counter array.
    pub const COUNT: usize = Self::ALL.len();

    /// The label value.
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Contended => "contended",
            Outcome::Refused => "refused",
            Outcome::UnknownState => "unknown_state",
        }
    }

    /// The index into a fixed-size counter array.
    pub fn index(self) -> usize {
        match self {
            Outcome::Ok => 0,
            Outcome::Contended => 1,
            Outcome::Refused => 2,
            Outcome::UnknownState => 3,
        }
    }
}

/// Register every metric in these sets.
pub fn describe(registry: &Registry) {
    registry.describe(
        KV_CALLS,
        Kind::Counter,
        "KV calls served, by storage, operation and outcome",
    );
    registry.describe(
        LOCK_CALLS,
        Kind::Counter,
        "Lock calls served, by operation and outcome",
    );
}

/// Publish one KV call total. Written as an absolute count, so a scrape never accumulates.
pub fn publish_kv(
    registry: &Registry,
    storage: &str,
    operation: &str,
    outcome: Outcome,
    count: u64,
) {
    registry.counter_set(
        KV_CALLS,
        &[
            ("storage", storage),
            ("operation", operation),
            ("outcome", outcome.as_str()),
        ],
        count,
    );
}

/// Publish one lock call total. Written as an absolute count, so a scrape never accumulates.
pub fn publish_lock(registry: &Registry, operation: &str, outcome: Outcome, count: u64) {
    registry.counter_set(
        LOCK_CALLS,
        &[("operation", operation), ("outcome", outcome.as_str())],
        count,
    );
}
