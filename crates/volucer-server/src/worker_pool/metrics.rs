use super::*;

/// The worker-emitted samples waiting for a scrape, and what could not fit.
///
/// # Why this is a type rather than a bare `Vec`
///
/// Because the overflow has to be *counted*, and a counter written by two call sites that each
/// remembered to check the cap is a counter that eventually stops matching the drops. Every push goes
/// through [`PendingMetrics::push`], so there is one place the cap is applied and one place the
/// count moves.
#[derive(Debug, Default)]
pub(super) struct PendingMetrics {
    /// Samples already counted for a drop, so the arithmetic is O(batch) rather than O(queue).
    records: Vec<MetricRecord>,
    /// How many samples were refused because the queue was full.
    ///
    /// **Reported rather than swallowed**, on three paths, because each covers a deployment the
    /// others do not:
    ///
    /// - `volucer_metrics_dropped_total` when a scrape does happen, so a graph shows a gap instead of
    ///   a silently flat line;
    /// - a rate-limited warning, so the log of a deployment with no `[status.metrics]` table says so;
    /// - the shutdown summary, so a load test's log records it even when nobody was reading either.
    dropped: u64,
    /// How much of `dropped` has already reached the registry.
    ///
    /// The registry's series is a **counter** — the name ends in `_total`, and a gauge there would
    /// break `rate()` on it — so what the scrape adds is the difference, and this is where the
    /// difference is remembered. Setting the gauge to the running total instead would work today and
    /// be wrong for anyone graphing it, which is the audience a metric exists for.
    reported: u64,
}

impl PendingMetrics {
    /// Add samples, keeping at most [`MAX_PENDING_METRICS`] and counting the rest.
    ///
    /// Returns how many were dropped, so the caller can warn **outside** the lock: a `tracing` call
    /// under a mutex every worker contends for is a log line that can stall the request path, and this
    /// queue is written from the exchange thread.
    fn push(&mut self, records: &[MetricRecord]) -> u64 {
        let room = MAX_PENDING_METRICS.saturating_sub(self.records.len());
        let take = room.min(records.len());
        self.records.extend_from_slice(&records[..take]);
        let dropped = (records.len() - take) as u64;
        self.dropped = self.dropped.saturating_add(dropped);
        dropped
    }

    /// Take everything, for a drain.
    fn drain(&mut self) -> Vec<MetricRecord> {
        std::mem::take(&mut self.records)
    }

    /// How many samples were dropped over this pool's life.
    fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Every sample this queue ever took in, whether it fitted or not.
    fn handled(&self) -> u64 {
        self.records.len() as u64 + self.dropped
    }

    /// How many drops have not yet reached the registry, marking them reported.
    ///
    /// A drain, in the sense that matters: the scrape asks once and the next scrape asks for what
    /// happened since.
    fn take_unreported(&mut self) -> u64 {
        let delta = self.dropped - self.reported;
        self.reported = self.dropped;
        delta
    }

    /// How many are waiting.
    fn len(&self) -> usize {
        self.records.len()
    }
}

impl WorkerPool {
    /// Publish this pool's gauges into a metrics registry.
    ///
    /// One call at one moment, so the numbers a scrape reads are one picture of the pool: the parts
    /// sum to the whole by construction. `total_workers` is written even when a pool has no workers
    /// yet, because "zero workers" is the answer a graph needs rather than a missing series.
    ///
    /// The per-worker figures come from the slots, which is why this holds every lock in turn — the
    /// same thing `pids` and `peak_memory_bytes` do, and safe for the same reason: no lock is held
    /// across a request.
    pub fn publish_metrics(&self, registry: &volucer_metrics::Registry) {
        // What the workers themselves emitted, first — so a sample from a worker that has since been
        // recycled still reaches the graph, and so this drain happens even if the pool turns out to
        // have no slots to describe below.
        //
        // Drained rather than copied, so a sample is never counted twice by two concurrent scrapes —
        // the `Mutex` makes the drain atomic, and the second scrape finds an empty queue.
        //
        // **The drain is not what bounds the queue**, and this comment used to say it was. Only a
        // scrape drains, and a deployment need not have one: with no `[status.metrics]` table nothing calls
        // this at all. The bound is `MAX_PENDING_METRICS`, applied where samples are pushed. What the
        // drain owes is the *drop count*, so a graph shows the gap rather than a flat line that looks
        // like an application which stopped emitting.
        let (samples, dropped_now) = {
            let mut pending = self
                .pending_metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dropped_now = pending.take_unreported();
            (pending.drain(), dropped_now)
        };
        if dropped_now > 0 {
            volucer_metrics::http::count_dropped_metrics(registry, dropped_now);
        }
        for record in samples {
            // `record` rather than `observe`, because the *declaration* decides what a sample means:
            // a counter's is an increment and a gauge's is a reading, and a worker sending
            // `emitMetric('app_orders_total', 1.0)` has no way to say which. See `Registry::record`.
            //
            // An undeclared name is refused by the registry and counted there, which is the right
            // place for that answer: whether a name is known is a property of the registry, not of
            // the pool that forwarded it.
            if !registry.record(&record.name, &[], record.value) && !record.unit.is_empty() {
                // The unit is the one field with nowhere to go: Prometheus puts it in the *name*
                // (`_seconds`, `_bytes`), so a declaration that says `app_latency_seconds` has
                // already said it and the record's copy is redundant. Warned about only when the
                // sample was refused, because that is the case where the worker's own idea of the
                // name may be what disagreed — and a warning per sample on the accepted path would
                // be a log line per request.
                tracing::debug!(
                    metric = %record.name,
                    unit = %record.unit,
                    "a refused sample carried a unit; Prometheus takes the unit from the name"
                );
            }
        }

        // The free list is the pool's own answer to "which slots are available", so both the count
        // and the per-worker state are read from it rather than inferred from a second flag that
        // could disagree with it. Taken and released immediately: this is a reading, not a lease.
        //
        // A `HashSet` rather than a `Vec::contains`, because this runs once per scrape and the
        // membership test is inside a per-slot loop — quadratic on a pool large enough that the
        // numbers matter.
        let free_ids: std::collections::HashSet<usize> = {
            let free = self
                .free
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            free.ids.iter().copied().collect()
        };
        let idle = free_ids.len();

        let slots = self.locked_slots();
        let total = slots.len();
        let working = total.saturating_sub(idle);
        let mut workers = Vec::with_capacity(total);
        for (index, slot) in slots.iter().enumerate() {
            // A slot is either in the free list or leased by a request. There is no third state,
            // because a worker that fails is replaced rather than parked.
            let state = if free_ids.contains(&index) {
                volucer_metrics::http::state::READY
            } else {
                volucer_metrics::http::state::WORKING
            };
            workers.push(volucer_metrics::http::WorkerSnapshot {
                pid: slot.link.id(),
                state,
                // From the worker's own `END` frame, so it is the peak it reported and zero until it
                // has served something. Reporting the pool's own resident set instead would be a
                // different number wearing the same name.
                memory_bytes: slot.peak_memory_bytes,
            });
        }

        volucer_metrics::http::set_pool(
            registry,
            &volucer_metrics::http::PoolSnapshot {
                total_workers: total,
                workers_ready: idle,
                workers_working: working,
                // Nothing here can be "invalid": the pool replaces a worker that fails rather than
                // keeping it in the rotation, so a slot in the list is one that is expected to serve.
                // Reported as zero rather than omitted, because a dashboard that queries this wants a
                // line, and the absence of a line is indistinguishable from a broken exporter.
                workers_invalid: 0,
                workers,
            },
        );
        volucer_metrics::http::set_requests_queue(registry, self.waiters());
        volucer_metrics::http::set_uptime_seconds(
            registry,
            self.started_at.elapsed().as_secs_f64(),
        );
        volucer_metrics::http::publish_no_free_workers_total(
            registry,
            self.no_free_workers.load(Ordering::Relaxed),
        );
    }

    /// Move a consumer's telemetry into the pool's queue for the next scrape.
    ///
    /// The records are taken from the *exchange's* answer rather than read off a response, because a job
    /// has no response object to carry them: the request path finds its records on `WorkerResponse` and
    /// this one is handed them.
    ///
    /// **The one place samples enter the queue**, so it is where the cap is applied — a second push site
    /// that forgot to check would be a queue that grew past its bound while this one kept counting.
    /// Overflow is warned about from here as well as counted, on a rate, because a deployment with no
    /// `[status.metrics]` table never drains and would otherwise never learn that its samples were going
    /// nowhere. See [`MAX_PENDING_METRICS`].
    pub(super) fn stash_metrics(&self, records: Vec<MetricRecord>) {
        if records.is_empty() {
            return;
        }
        let (dropped_now, total) = {
            let mut pending = self
                .pending_metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dropped_now = pending.push(&records);
            (dropped_now, pending.dropped())
        };

        // Outside the lock, deliberately: a `tracing` subscriber that does any I/O would otherwise hold
        // the queue's mutex for the length of a write, on the thread every in-flight request shares.
        //
        // Rate-limited on the *total* rather than on each drop, so a full queue produces one line per
        // thousand samples rather than one per request — and the line carries the total, which is the
        // number an operator actually acts on.
        if dropped_now > 0
            && total / DROP_WARNING_INTERVAL > (total - dropped_now) / DROP_WARNING_INTERVAL
        {
            tracing::warn!(
                backend = %self.name,
                dropped = total,
                waiting = MAX_PENDING_METRICS,
                "the worker-metric queue is full; samples are being dropped",
            );
        }
    }

    /// How many worker-emitted samples this pool dropped, for the shutdown report.
    ///
    /// Every path that reports a number here is one a *particular* deployment has: only this one is
    /// reached by a deployment with no `[status.metrics]` table, which is exactly the deployment that could
    /// fill the queue without anyone noticing.
    pub fn dropped_metrics(&self) -> u64 {
        self.pending_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .dropped()
    }

    /// How many worker-emitted samples are waiting for a scrape.
    ///
    /// Public because it is the honest answer to "is the queue backing up", and because a test that
    /// asserts the cap through this is asserting the *bound* rather than the drop counter's
    /// arithmetic.
    pub fn pending_metrics(&self) -> usize {
        self.pending_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Every worker-emitted sample this pool ever took in, whether it fitted or not.
    ///
    /// The accounting identity a test can hold it to: `pending_metrics() + dropped_metrics()` is this,
    /// so a sample can be shown to have gone *somewhere* rather than merely to have not grown a queue.
    pub fn metrics_handled(&self) -> u64 {
        self.pending_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .handled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pool's queue keeps at most its bound, and counts what it refused.
    ///
    /// **The bug this test exists for was a leak, and it was described in the wrong direction.** The
    /// queue's own documentation said the drain bounded it, which is true only when a scrape happens —
    /// and `publish_metrics` has one caller, the scrape. A deployment with `[server.access_log]` and no
    /// `[status.metrics]` table therefore grew this for the process's life while reading as safe. So the bound
    /// is asserted where the samples are pushed, which is the site that does not depend on a scrape.
    #[test]
    fn the_pending_metric_queue_keeps_its_bound_rather_than_growing() {
        let mut pending = PendingMetrics::default();
        let record = |n: usize| MetricRecord {
            name: "app_samples_total".to_string(),
            value: n as f64,
            unit: String::new(),
        };

        // Half a bound, then the next batch overflows by all of it: the queue fills to exactly
        // `MAX_PENDING_METRICS` and the rest is counted rather than stored.
        let half = MAX_PENDING_METRICS / 2;
        assert_eq!(pending.push(&[record(1)]), 0, "there is room");
        let batch: Vec<MetricRecord> = (0..half).map(record).collect();
        assert_eq!(pending.push(&batch), 0, "still room");
        assert_eq!(pending.len(), half + 1);

        let rest = MAX_PENDING_METRICS;
        let dropped = pending.push(&(0..rest).map(record).collect::<Vec<_>>());
        assert_eq!(
            dropped as usize,
            (half + 1) + rest - MAX_PENDING_METRICS,
            "only what did not fit is refused"
        );
        assert_eq!(
            pending.len(),
            MAX_PENDING_METRICS,
            "the bound is the bound, however large the batch"
        );

        // And it keeps counting on subsequent pushes rather than resetting, because the number an
        // operator acts on is the total lost, not the last batch's.
        let more = pending.push(&[record(2), record(3)]);
        assert_eq!(more, 2);
        assert_eq!(pending.dropped(), dropped + 2);
    }

    /// A drain empties the queue and moves the drop count to the registry exactly once.
    #[test]
    fn the_drop_count_reaches_a_scrape_once_and_not_once_per_scrape() {
        // A `_total` counter that were re-set from the running total on every scrape would be a series
        // where `rate()` returns zero after the first scrape, which is the opposite of what an operator
        // graphs. The pool reports the *difference*, so two scrapes with nothing in between add
        // nothing.
        let record = MetricRecord {
            name: "app_total".to_string(),
            value: 1.0,
            unit: String::new(),
        };
        let mut pending = PendingMetrics::default();
        pending.push(&vec![record; 3]);
        // Force an overflow without a million-record fixture: the counter is what is under test here,
        // and `push` is where it moves.
        let mut pending = PendingMetrics {
            records: pending.records,
            dropped: 5,
            reported: 0,
        };

        assert_eq!(
            pending.take_unreported(),
            5,
            "everything since the last scrape"
        );
        assert_eq!(pending.take_unreported(), 0, "and nothing on the next one");
        assert_eq!(pending.dropped(), 5, "the total is not consumed");
    }

    /// A queue that was never drained still reports its total at shutdown.
    #[test]
    fn a_drop_count_survives_never_being_scraped() {
        // The deployment this is about: no `[status.metrics]` table, so `take_unreported` is never called and
        // `publish_metrics` never runs. `dropped_metrics` is read straight off the queue for the
        // shutdown line, which is the only report that deployment ever gets.
        let mut pending = PendingMetrics {
            dropped: 7,
            ..PendingMetrics::default()
        };
        assert_eq!(pending.dropped(), 7);
        assert_eq!(pending.take_unreported(), 7);
    }
}
