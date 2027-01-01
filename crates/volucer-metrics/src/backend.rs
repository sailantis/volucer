//! The `volucer_backend_*` metric set: requests every backend kind serves.
//!
//! # Why this exists beside `rr_http_*`
//!
//! `rr_http_*` is RoadRunner's set with RoadRunner's shape: pool-scoped, labelled by response status
//! and nothing else. A deployment whose backends are `external`, `spawn_cgi` or `upstream` has no
//! worker pool to report on, and a deployment with two worker pools cannot tell them apart in that
//! set. This family carries the configured backend name as a bounded label and covers every kind,
//! so "which backend is failing" has an answer that does not depend on the backend having workers.
//!
//! The labels are closed: `backend` is a configured name and `status` is a three-digit code.

use crate::http::{RequestSeries, DURATION_BUCKETS};
use crate::{HistogramSnapshot, Kind, Registry};

/// The prefix every metric in this set carries.
pub const PREFIX: &str = "volucer_backend_";

/// Register every metric in the set.
pub fn describe(registry: &Registry) {
    registry.describe(
        &name("request_total"),
        Kind::Counter,
        "Requests served, by backend and response status",
    );
    registry.describe_histogram(
        &name("request_duration_seconds"),
        "Time to serve a request, by backend and response status",
        &DURATION_BUCKETS,
    );
}

/// One backend's request series, ready to publish.
///
/// Borrowed rather than owned so a scrape does not clone every series into a second map: the
/// caller already holds them, and publication is read-only.
pub struct BackendSeries<'a> {
    pub backend: &'a str,
    pub series: &'a [RequestSeries],
}

/// Publish every backend's request totals and duration histograms on a scrape.
///
/// Statuses with no requests are skipped: the recording side only reports the ones it has seen, and
/// a caller that hands over the full fixed array publishes nothing for the empty slots.
pub fn publish(registry: &Registry, backends: &[BackendSeries<'_>]) {
    for entry in backends {
        for series in entry.series {
            if series.count == 0 {
                continue;
            }
            let status = series.status.to_string();
            let labels = [("backend", entry.backend), ("status", status.as_str())];
            registry.counter_set(&name("request_total"), &labels, series.count);
            registry.histogram_set(
                &name("request_duration_seconds"),
                &labels,
                &HistogramSnapshot {
                    counts: series.buckets.to_vec(),
                    sum: series.sum,
                    count: series.count,
                },
            );
        }
    }
}

/// The full name for a metric in this set.
fn name(suffix: &str) -> String {
    format!("{PREFIX}{suffix}")
}
