//! The `volucer_jobs_*` metric set: pipeline depth and consumer outcomes.
//!
//! Queue depth and reserved count are readings of the driver at scrape time, one series per
//! configured pipeline. Processed totals come from the consumer poller's counters, which are
//! cumulative for the process's life and published absolutely.

use crate::{Kind, Registry};

/// The prefix every metric in this set carries.
pub const PREFIX: &str = "volucer_jobs_";

/// Register every metric in the set.
pub fn describe(registry: &Registry) {
    registry.describe(
        &name("queue_depth"),
        Kind::Gauge,
        "Jobs ready to be reserved, by pipeline",
    );
    registry.describe(
        &name("in_flight"),
        Kind::Gauge,
        "Jobs held by a live reservation, by pipeline",
    );
    registry.describe(
        &name("processed_total"),
        Kind::Counter,
        "Jobs finished by consumers, by outcome",
    );
}

/// Publish one pipeline's queue readings.
///
/// `None` for a reading the driver could not answer (a broker that is unreachable), so a broken
/// connection is not graphed as an empty queue.
pub fn publish_pipeline(
    registry: &Registry,
    pipeline: &str,
    queue_depth: Option<u64>,
    in_flight: Option<u64>,
) {
    let labels = [("pipeline", pipeline)];
    if let Some(depth) = queue_depth {
        registry.gauge_set(&name("queue_depth"), &labels, depth as f64);
    }
    if let Some(in_flight) = in_flight {
        registry.gauge_set(&name("in_flight"), &labels, in_flight as f64);
    }
}

/// Publish the consumer poller's lifetime totals.
///
/// Written even at zero once a consumer exists: an outcome with no entries yet is a fact, not a
/// missing series.
pub fn publish_processed(registry: &Registry, acked: u64, requeued: u64, rejected: u64) {
    for (outcome, value) in [
        ("acked", acked),
        ("requeued", requeued),
        ("rejected", rejected),
    ] {
        registry.counter_set(&name("processed_total"), &[("outcome", outcome)], value);
    }
}

fn name(suffix: &str) -> String {
    format!("{PREFIX}{suffix}")
}
