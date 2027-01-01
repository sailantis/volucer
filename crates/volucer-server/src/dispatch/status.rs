use std::sync::Arc;

use crate::backend::Backend;
use crate::error::Result;

use super::Dispatcher;
/// Register the application metrics a deployment declared in `[metrics.collect]`.
///
/// **This is what makes `emitMetric` reach the exposition at all**, and it lives here rather than in
/// the binary for one reason worth stating: *that is where a test can reach it*. A version of this in
/// `main.rs` is testable only by copying its arms into a test, and a test that copies the code under
/// test passes when the code regresses — which is the exact shape of the bug this function fixes.
/// Three tests of the pool passed while every real `emitMetric` was dropped, because each of them
/// declared its own metric by hand.
///
/// A registry refuses a name nobody described, deliberately: it has no `# TYPE` and no `# HELP` to
/// write, and letting a worker widen the set at runtime is how a `/metrics` page becomes unbounded.
/// So the deployment declares its names here, once, before anything is served.
///
/// Idempotent, because the registry is. Names are assumed valid: `Config::validate` has refused
/// anything the exposition could not parse, and a second check here would be a rule written twice.
pub fn describe_collected(
    registry: &volucer_metrics::Registry,
    metrics: &volucer_core::config::StatusMetrics,
) {
    use volucer_core::config::CollectedKind;
    use volucer_metrics::Kind;

    for (name, metric) in &metrics.collect {
        match metric.kind {
            CollectedKind::Counter => registry.declare(name, Kind::Counter, &metric.help),
            CollectedKind::Gauge => registry.declare(name, Kind::Gauge, &metric.help),
            CollectedKind::Histogram => {
                registry.declare_histogram(name, &metric.help, &metric.buckets)
            }
        }
    }
}

impl Dispatcher {
    /// Slot contention in every worker pool, for the caller to report.
    ///
    /// `&self`, so it is readable at any time. The CLI reads it once, after the
    /// listeners have stopped, so a load test's numbers are in the log next to the
    /// arm they belong to.
    pub fn contention(&self) -> Vec<crate::backend::Contention> {
        self.backends
            .values()
            .filter_map(Backend::worker_contention)
            .collect()
    }

    /// Whether every worker pool can serve a request now.
    ///
    /// **Only worker pools count, and the asymmetry is the point.** A pool that volucer started
    /// itself is the one that spends a measurable time booting — four worker processes, each
    /// loading an application — so it is the one a readiness probe should wait for. An `external`
    /// FastCGI server is already running and supervised by systemd, and an `upstream` origin is
    /// somebody else's process; waiting for either would be this server reporting on a runtime it
    /// does not own.
    ///
    /// A dispatcher with no worker pools at all is ready, which is the honest answer for a
    /// static-only deployment or one behind an already-running FastCGI pool.
    pub fn is_ready(&self) -> bool {
        self.backends.values().all(|backend| backend.is_ready())
    }

    /// One line per worker pool that cannot serve yet, for the body of a 503.
    pub fn readiness_reasons(&self) -> Vec<String> {
        self.backends
            .values()
            .filter_map(Backend::readiness_reason)
            .collect()
    }

    /// Publish every worker pool's gauges into a metrics registry.
    ///
    /// `&self` and one call at one moment, so the numbers a scrape reads are one picture of the
    /// pool rather than several: `workers_ready + workers_working + workers_invalid` equals
    /// `total_workers` by construction, and a graph where the parts do not sum to the whole is a
    /// graph nobody trusts when it matters.
    ///
    /// Called on the scrape rather than on a timer. A background timer would be a thread whose only
    /// job is to be read by a metric nobody may ever fetch, and the cost here is a handful of atomic
    /// stores per pool — measured against a scrape that already renders every family in the process.
    pub fn publish_metrics(&self, registry: &volucer_metrics::Registry) {
        for backend in self.backends.values() {
            backend.publish_metrics(registry);
        }
        self.publish_request_metrics(registry);
        self.call_stats.publish(registry);
        if let Some(queues) = &self.queues {
            for (pipeline, depth, in_flight) in queues.depths() {
                volucer_metrics::jobs::publish_pipeline(registry, pipeline, depth, in_flight);
            }
        }
    }

    /// Start recording per-backend request statistics for the metrics scrape.
    ///
    /// Called once at startup when the deployment has a metrics consumer (`[status.metrics]` or
    /// `[telemetry.metrics]`). Before it runs the request path checks one relaxed flag and records
    /// nothing, so a deployment with no metrics pays neither the clock read nor the counters.
    pub fn enable_request_metrics(&self) {
        self.request_metrics.enable(self.backends.keys().cloned());
    }

    /// Whether request statistics are being recorded.
    pub fn request_metrics_enabled(&self) -> bool {
        self.request_metrics.enabled()
    }

    /// Record one completed request served by `backend`.
    ///
    /// `status` is the status the client saw, and `seconds` the wall time from the request arriving
    /// to its answer being ready. A no-op when [`Self::enable_request_metrics`] has not been called.
    pub fn record_request(&self, backend: &str, status: u16, seconds: f64) {
        self.request_metrics.record(backend, status, seconds);
    }

    /// Publish every backend's request totals, plus the `rr_http_*` aggregate for worker pools.
    fn publish_request_metrics(&self, registry: &volucer_metrics::Registry) {
        use std::collections::BTreeMap;

        use volucer_metrics::http::{RequestSeries, DURATION_BUCKET_COUNT};

        let mut per_backend: Vec<(String, Vec<RequestSeries>)> = Vec::new();
        let mut worker_aggregate: BTreeMap<u16, (u64, [u64; DURATION_BUCKET_COUNT], f64)> =
            BTreeMap::new();
        for (name, backend) in &self.backends {
            let Some(series) = self.request_metrics.series(name) else {
                continue;
            };
            if series.is_empty() {
                continue;
            }
            // `rr_http_*` is pool-scoped: only a worker pool is what RoadRunner's set describes.
            // Every other kind is covered by `volucer_backend_*` alone.
            if matches!(backend, crate::backend::Backend::Worker { .. }) {
                for entry in &series {
                    let slot = worker_aggregate.entry(entry.status).or_insert((
                        0,
                        [0; DURATION_BUCKET_COUNT],
                        0.0,
                    ));
                    slot.0 += entry.count;
                    for (total, bucket) in slot.1.iter_mut().zip(entry.buckets.iter()) {
                        *total += *bucket;
                    }
                    slot.2 += entry.sum;
                }
            }
            per_backend.push((name.clone(), series));
        }
        if per_backend.is_empty() {
            return;
        }
        let views: Vec<volucer_metrics::backend::BackendSeries<'_>> = per_backend
            .iter()
            .map(|(name, series)| volucer_metrics::backend::BackendSeries {
                backend: name.as_str(),
                series,
            })
            .collect();
        volucer_metrics::backend::publish(registry, &views);
        let aggregate: Vec<RequestSeries> = worker_aggregate
            .into_iter()
            .map(|(status, (count, buckets, sum))| RequestSeries {
                status,
                count,
                buckets,
                sum,
            })
            .collect();
        volucer_metrics::http::publish_requests(registry, &aggregate);
    }

    /// Requests the named backend is admitting right now, or `None` when it has no such counter.
    ///
    /// One line of passthrough to [`Backend::in_flight`], which see for why the number is exposed at
    /// all: a test proves that a blocking and an awaited request share one `max_connections` budget
    /// by watching the count reach the cap, and there is no other observable that distinguishes
    /// "shared" from "one each".
    pub fn in_flight(&self, backend: &str) -> Option<usize> {
        self.backends.get(backend).and_then(Backend::in_flight)
    }

    /// Warm connections the named backend is holding open, or `None` when it holds none.
    ///
    /// The other half of the pair above, and for a different property: `MAX_IDLE_CONNECTIONS` is a
    /// total across both paths, so a deployment serving both front-ends from one backend must park
    /// one child rather than one per mode. See [`Backend::retained`].
    pub fn retained(&self, backend: &str) -> Option<usize> {
        self.backends.get(backend).and_then(Backend::retained)
    }

    /// How many interpreter threads this dispatcher's backends add to the process.
    ///
    /// **A lane is a runnable thread that is not a runtime thread, and `tokio` cannot see it.** Measured
    /// on a 12-core host with eight lanes in worker mode and p99 as the metric:
    ///
    /// | `[server] threads` | rps | p50 | p99 |
    /// |---|---:|---:|---:|
    /// | 12 (the machine default) | 155,468 | 0.735 ms | 2.07 ms |
    /// | 8 | 169,865 | 0.689 ms | 1.65 ms |
    /// | 7 | 172,897 | 0.678 ms | **1.50 ms** |
    /// | 6 | 164,832 | 0.723 ms | 1.45 ms |
    /// | 4 | 119,394 | 1.03 ms | 1.86 ms |
    ///
    /// **What the number buys is scheduler delay, not work**, and that is worth stating because the
    /// obvious story is wrong. CPU per request is constant at every thread count (57.6 µs), while a
    /// request's time *waiting for a CPU* is 14.4 µs at seven threads and 30.7 µs at twelve. A request
    /// needs a runtime thread and a lane resident at once, so a woken thread queued behind an unrelated
    /// runnable thread lengthens the request without occupying a core. It is **not** a runnable-thread
    /// count that should match the core count: at four threads the process has exactly one thread per
    /// core and is the worst configuration measured.
    ///
    /// **This is no longer what sizes the HTTP runtime.** `[server] threads` now defaults to half
    /// the cores for every deployment (`ServerSettings::threads_for`), because a backend process is
    /// as much an extra runnable thread as an embedded lane is; the count remains here for
    /// status readers and tests that ask how many interpreter threads a process is carrying.
    ///
    /// This is also why the tail improved only marginally when the queue's shared mutex was replaced
    /// with a lock-free ring: the lock was real but it was not the tail.
    ///
    /// Reported by the dispatcher rather than by each backend because the question is about the
    /// *process* — a deployment may have several embedded backends and they share one runtime.
    #[must_use]
    pub fn lane_threads(&self) -> usize {
        self.backends
            .values()
            .filter_map(Backend::embedded_lanes_live)
            .sum()
    }

    /// Stop every backend.
    ///
    /// `&mut self`, and only reachable by the owner: `Drop` is what reaps the
    /// processes, so this is not on the request path.
    pub fn shutdown(&mut self) {
        for backend in self.backends.values_mut() {
            backend.shutdown();
        }
    }

    /// Install the HTTP runtime that a prefork `worker` pool drives from inside `take_request`.
    ///
    /// Called by the prefork worker after its listener exists and before it reports ready. A
    /// dispatcher with no `embedded_prefork` backend ignores it.
    pub fn install_inline_reactor(
        &self,
        runtime: Arc<tokio::runtime::Runtime>,
        stop: Arc<std::sync::atomic::AtomicBool>,
    ) -> std::result::Result<(), String> {
        for backend in self.backends.values() {
            backend.install_inline_reactor(Arc::clone(&runtime), Arc::clone(&stop))?;
        }
        Ok(())
    }

    /// Run the resident PHP worker loop of a prefork deployment on the calling thread.
    ///
    /// Blocks until the loop ends (the pool closed, `exit()`, or a bailout). A dispatcher without an
    /// `embedded_prefork` backend returns immediately.
    pub fn run_prefork_worker(&self) -> Result<()> {
        for backend in self.backends.values() {
            backend.run_prefork_worker()?;
        }
        Ok(())
    }
}
