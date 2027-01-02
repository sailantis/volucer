//! Per-backend request counting for the metrics scrape.
//!
//! The request path records into lock-free atomics and the scrape publishes the totals, which is
//! the same split the cache and worker pools use: a registry lookup on the request path would put a
//! lock in front of every response, while a scrape happens once per interval and can afford to read
//! a few thousand counters.
//!
//! The status is a three-digit HTTP code, so the counters are flat arrays indexed by `status - 100`
//! rather than a map. That bounds the memory (one slot per possible code) and makes recording two
//! atomic operations and a bucket scan, no allocation and no lock. Only statuses that have been
//! seen are reported on a scrape.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;

use volucer_metrics::http::{RequestSeries, DURATION_BUCKETS, DURATION_BUCKET_COUNT};

/// The lowest HTTP status code.
const STATUS_MIN: u16 = 100;
/// How many status codes `100..=599` spans.
const STATUS_SPAN: usize = 500;

/// Requests served by one backend, counted per response status.
#[derive(Debug)]
pub struct RequestStats {
    counts: Box<[AtomicU64]>,
    /// Cumulative bucket counts, `STATUS_SPAN * DURATION_BUCKET_COUNT` entries.
    buckets: Box<[AtomicU64]>,
    /// Sum of observed durations per status, as `f64` bits.
    sums: Box<[AtomicU64]>,
}

impl Default for RequestStats {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestStats {
    pub fn new() -> Self {
        let counts = (0..STATUS_SPAN).map(|_| AtomicU64::new(0)).collect();
        let buckets = (0..STATUS_SPAN * DURATION_BUCKET_COUNT)
            .map(|_| AtomicU64::new(0))
            .collect();
        let sums = (0..STATUS_SPAN).map(|_| AtomicU64::new(0)).collect();
        RequestStats {
            counts,
            buckets,
            sums,
        }
    }

    /// Record one completed request.
    ///
    /// A status outside `100..=599` is ignored rather than clamped: no HTTP response carries one,
    /// and folding it into a neighbouring code would make the graph lie about which code it was.
    pub fn record(&self, status: u16, seconds: f64) {
        let Some(index) = status
            .checked_sub(STATUS_MIN)
            .map(usize::from)
            .filter(|index| *index < STATUS_SPAN)
        else {
            return;
        };
        let seconds = if seconds.is_finite() && seconds >= 0.0 {
            seconds
        } else {
            0.0
        };
        self.counts[index].fetch_add(1, Ordering::Relaxed);
        let first = DURATION_BUCKETS.partition_point(|bound| *bound < seconds);
        if first < DURATION_BUCKET_COUNT {
            let base = index * DURATION_BUCKET_COUNT;
            for slot in &self.buckets[base + first..base + DURATION_BUCKET_COUNT] {
                slot.fetch_add(1, Ordering::Relaxed);
            }
        }
        add_f64(&self.sums[index], seconds);
    }

    /// The statuses seen so far, each with its count and duration histogram.
    pub fn series(&self) -> Vec<RequestSeries> {
        let mut out = Vec::new();
        for index in 0..STATUS_SPAN {
            if self.counts[index].load(Ordering::Relaxed) == 0 {
                continue;
            }
            let base = index * DURATION_BUCKET_COUNT;
            let mut buckets = [0u64; DURATION_BUCKET_COUNT];
            for (offset, slot) in self.buckets[base..base + DURATION_BUCKET_COUNT]
                .iter()
                .enumerate()
            {
                buckets[offset] = slot.load(Ordering::Relaxed);
            }
            let sum = f64::from_bits(self.sums[index].load(Ordering::Relaxed));
            // Re-read after the buckets, because `record` increments `count` before them: a count
            // read after them can never be smaller than the last bucket, which `histogram_set`
            // requires of the snapshot.
            let count = self.counts[index].load(Ordering::Relaxed);
            out.push(RequestSeries {
                status: STATUS_MIN + index as u16,
                count,
                buckets,
                sum,
            });
        }
        out
    }
}

/// Add `value` to an `AtomicU64` holding `f64` bits.
///
/// A read-modify-write rather than `fetch_add` because `f64` has no atomic add. A scrape racing an
/// observation loses at most one increment from the sum, the same guarantee the bucket counts give.
fn add_f64(slot: &AtomicU64, value: f64) {
    let mut current = slot.load(Ordering::Relaxed);
    loop {
        let next = f64::from_bits(current) + value;
        match slot.compare_exchange_weak(
            current,
            next.to_bits(),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(seen) => current = seen,
        }
    }
}

/// The dispatcher's request-metrics switch and per-backend counters.
///
/// Nothing is allocated until [`RequestMetrics::enable`] is called, which the server does when a
/// deployment has a metrics consumer (`[status.metrics]` or `[telemetry.metrics]`). Until then the
/// request path checks one relaxed flag and skips the clock read and the recording.
#[derive(Debug, Default)]
pub struct RequestMetrics {
    enabled: AtomicBool,
    stats: OnceLock<BTreeMap<String, RequestStats>>,
}

impl RequestMetrics {
    /// Start recording for the named backends.
    ///
    /// Idempotent: the map is built once, and a second call only re-sets the flag. Names that are
    /// not configured backends are simply absent, and [`RequestMetrics::record`] ignores them.
    pub fn enable(&self, backends: impl IntoIterator<Item = String>) {
        let stats: BTreeMap<String, RequestStats> = backends
            .into_iter()
            .map(|name| (name, RequestStats::new()))
            .collect();
        let _ = self.stats.set(stats);
        self.enabled.store(true, Ordering::Release);
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn record(&self, backend: &str, status: u16, seconds: f64) {
        if !self.enabled() {
            return;
        }
        if let Some(stats) = self.stats.get().and_then(|map| map.get(backend)) {
            stats.record(status, seconds);
        }
    }

    /// The series for one backend, or `None` when recording is not enabled.
    pub fn series(&self, backend: &str) -> Option<Vec<RequestSeries>> {
        self.stats.get()?.get(backend).map(RequestStats::series)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_by_status_and_publishes_cumulative_buckets() {
        let stats = RequestStats::new();
        stats.record(200, 0.003);
        stats.record(200, 0.3);
        stats.record(500, 2.0);

        let series = stats.series();
        assert_eq!(series.len(), 2);
        assert_eq!(series[0].status, 200);
        assert_eq!(series[0].count, 2);
        let bound = |value: f64| DURATION_BUCKETS.iter().position(|b| *b == value).unwrap();
        assert_eq!(series[0].buckets[bound(0.005)], 1);
        assert_eq!(series[0].buckets[bound(0.5)], 2);
        assert!(series[0].sum > 0.30 && series[0].sum < 0.31);
        assert_eq!(series[1].status, 500);
        assert_eq!(series[1].count, 1);
    }

    #[test]
    fn ignores_statuses_outside_the_http_range() {
        let stats = RequestStats::new();
        stats.record(99, 0.1);
        stats.record(600, 0.1);
        assert!(stats.series().is_empty());
    }

    #[test]
    fn an_unrecorded_backend_is_silent() {
        let metrics = RequestMetrics::default();
        assert!(!metrics.enabled());
        metrics.record("app", 200, 0.1);
        assert!(metrics.series("app").is_none());

        metrics.enable(["app".to_string()]);
        metrics.record("other", 200, 0.1);
        metrics.record("app", 200, 0.1);
        assert_eq!(metrics.series("app").map(|series| series.len()), Some(1));
        assert!(metrics.series("other").is_none());
    }
}
