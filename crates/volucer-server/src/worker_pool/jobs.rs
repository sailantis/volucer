use super::respawn::{replace, respawn};
use super::retry::AttemptError;
use super::slots::{Slot, SlotExchange};
use super::*;

/// Run one job on a consumer, putting the slot back into rotation if the pipes survived.
///
/// The counterpart of [`invoke`], and it deliberately does not compute a `retryable` flag: a job has no
/// verb, so there is no "would running this twice matter?" to ask — see [`WorkerPool::job`] for why the
/// answer for a job belongs to the pipeline's lease rather than to this function.
fn invoke_job(
    slot: &mut Slot,
    pipeline: &str,
    job: &volucer_jobs::Job,
) -> std::result::Result<(Ack, Vec<MetricRecord>), AttemptError> {
    let head = JobHeader {
        pipeline: pipeline.to_string(),
        id: job.id.clone(),
        task: job.task.clone(),
        headers: job
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        attempts: job.attempts,
        // Stamped by the channel from the bytes it frames; this is the value it will overwrite.
        body_len: 0,
        traceparent: job.header("traceparent").map(str::to_string),
    };

    let result = match slot.exchange.as_mut() {
        Some(SlotExchange::Threaded(exchange)) => exchange.job(head, &job.payload, JOB_TIMEOUT),
        // A job on an awaited connection, bridged to the pool's runtime. A consumer pool is a
        // `[jobs.pool]` table, which is a spawned worker today, so this is for completeness — and it
        // exists because a connection with no way to answer a job would be a slot that silently
        // could not serve its own backend's kind.
        Some(SlotExchange::Awaited(exchange)) => {
            let payload = job.payload.clone();
            let connection = Arc::clone(exchange);
            connection.block_on(async {
                let waiting = Arc::clone(&connection);
                // **`JOB_TIMEOUT`, exactly as the threaded arm applies.** A consumer that accepts the
                // payload and never acknowledges would otherwise hold this slot for ever, and the
                // point of a job timeout is that an unacknowledged job is *requeued* rather than lost
                // to a slot that will never come back. Without this the awaited variant was the one
                // path a job could be lost on for good.
                match tokio::time::timeout(JOB_TIMEOUT, waiting.request_job(head, &payload)).await {
                    Ok(outcome) => outcome,
                    Err(_) => Err((RequestStage::Reading, WorkerError::Timeout(JOB_TIMEOUT))),
                }
            })
        }
        // A slot is only chosen while it has an exchange, so this cannot happen; reported rather than
        // panicked, for the same reason `invoke` reports it.
        None => Err((
            RequestStage::Sending,
            WorkerError::Closed("the consumer has no exchange".to_string()),
        )),
    };

    match result {
        Ok(answer) => Ok(answer),
        Err((stage, source)) => {
            if source.is_fatal() {
                // The stream has desynchronised, or the consumer is gone. Either way this slot must not
                // serve again until it is replaced, and `Slot::exchange` is what records that.
                slot.terminate();
            }
            Err(AttemptError {
                retryable: matches!(stage, RequestStage::Sending),
                source,
            })
        }
    }
}

impl WorkerPool {
    /// Hand one job to the next consumer in rotation.
    ///
    /// # Why this does not reuse `attempt`'s retry policy
    ///
    /// A request is replayed when the failure proves the application may not have run it — that is what
    /// `may_retry` decides, from the stage and the verb. **A job has no verb**, and a stage alone is not
    /// enough: a job that failed while `Sending` certainly did not reach the consumer, but the sensible
    /// answer there is not "try the next consumer" either — it is to hand the job back to the pipeline,
    /// where its `attempts` counter and its lease are the application's to reason about.
    ///
    /// So this reports the failure and the caller requeues. Doing it here would put a retry policy in the
    /// server that no application asked for, and it would be one that cannot be turned off: the two
    /// consumers of one job would be two different database transactions.
    ///
    /// The consumer's *fate* is still decided here, and the rule is the one a request uses: a fatal
    /// failure drops the exchange so the slot is replaced before it serves anything else, and a
    /// non-fatal one leaves the consumer in rotation.
    pub fn job(&self, pipeline: &str, job: &volucer_jobs::Job) -> Result<Ack> {
        let queued_at = self.measure_wait.then(Instant::now);
        let lease = self.acquire()?;
        let index = lease.index();
        // The same three counters the request path charges, and for the same reason: a consumer waiting
        // for a slot is queueing exactly as a request is, and a pool that published `requests_queue` and
        // the wait histogram as zero for a busy consumer pool would be a graph that says there is no
        // contention while jobs queue behind one another.
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);
        // Restored here: the job path is the one that *does* consume a duration, through
        // `after_job`, so its clock was never the dead one.
        let started = Instant::now();

        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // The same question `attempt` asks and for the same reason: a leased slot can still hold a dead
        // consumer, and the process is the only thing that answers it.
        if !slot.is_available() {
            tracing::warn!(pool = %self.name, slot = index, "a consumer died; replacing it");
            let outcome = respawn(
                &self.name,
                &self.spec,
                index as u32,
                &self.guard,
                self.call_handler.as_ref(),
                &mut slot,
            );
            drop(slot);
            self.refresh_stream_capability(None);
            return match outcome {
                Ok(()) => Err(ServerError::NoWorker {
                    backend: self.name.clone(),
                }),
                Err(source) => Err(source),
            };
        }

        let outcome = match invoke_job(&mut slot, pipeline, job) {
            Ok((ack, metrics)) => {
                self.stash_metrics(metrics);
                ack
            }
            Err(AttemptError { source, .. }) => {
                if slot.exchange.is_none() {
                    replace(
                        &self.name,
                        &self.spec,
                        &self.guard,
                        self.call_handler.as_ref(),
                        &mut slot,
                    );
                    self.refresh_stream_capability(Some((index, &slot)));
                }
                return Err(ServerError::WorkerProtocol {
                    backend: self.name.clone(),
                    source,
                });
            }
        };

        let duration = started.elapsed();
        self.after_job(&mut slot, &outcome, duration);
        Ok(outcome)
    }

    /// Hand one job back to its pipeline, whatever the reason.
    ///
    /// A free function rather than a method on the driver, because "requeue" means the same thing to
    /// every driver and a driver that could refuse it would be a driver whose `nack` is an error the
    /// caller cannot act on. The error is returned rather than logged so the caller can decide whether
    /// the *failure to requeue* is worth more than the failure that caused it.
    pub fn requeue(
        driver: &dyn volucer_jobs::Driver,
        pipeline: &str,
        reservation: &str,
    ) -> Result<()> {
        driver
            .nack(pipeline, reservation)
            .map_err(|source| ServerError::JobHandoff {
                reason: source.to_string(),
            })
    }

    /// Decide what a completed job means for the consumer that produced it.
    ///
    /// The counterpart of [`WorkerPool::after_response`], and it deliberately shares its *rules* rather
    /// than its code: the three recycling signals are the same three (the consumer asked, a count was
    /// reached, memory went over a limit), and reading them from an `Ack` instead of an `END` is the whole
    /// difference. The per-slot counter it reads is the same one — a slot serves one job at a time, so
    /// "served" is "handled" for a consumer pool, which is why `max_jobs` and `max_requests` are the same
    /// threshold under two names.
    ///
    /// `duration` is passed in rather than taken from the `Ack`: the figure a worker reports is the
    /// application's own time, and the pool's is the same span measured from this side. The pool's is
    /// what a recycle threshold on *slow work* would be built from, and it is not used for one today.
    fn after_job(&self, slot: &mut Slot, ack: &Ack, duration: Duration) {
        slot.served += 1;
        slot.peak_memory_bytes = ack.peak_memory_bytes;

        let mut recycle = if ack.keep_alive {
            None
        } else {
            Some("the consumer asked to be recycled")
        };

        if recycle.is_none() {
            if let Some(max) = self.max_requests {
                // `max_jobs` in the configuration, and `0` means never — the same rule the request
                // pool documents at length, and the same reason it is not a bare comparison.
                if max > 0 && slot.served >= max {
                    recycle = Some("max_jobs");
                }
            }
        }

        if recycle.is_none() {
            if let Some(limit) = self.memory_limit_bytes {
                if slot.peak_memory_bytes > limit {
                    recycle = Some("memory_limit_mb");
                }
            }
        }
        if let Some(reason) = recycle {
            tracing::debug!(
                pool = %self.name,
                pid = slot.link.id(),
                reason,
                duration_us = duration.as_micros() as u64,
                "recycling a consumer"
            );
            replace(
                &self.name,
                &self.spec,
                &self.guard,
                self.call_handler.as_ref(),
                slot,
            );
            self.refresh_stream_capability(Some((slot.index as usize, slot)));
        }
    }

    /// Jobs this pool has handed to its consumers.
    ///
    /// The same counter [`WorkerPool::requests_served`] reads, reported under the name that is true for a
    /// consumer pool. One counter rather than two, because `job` charges exactly what `attempt` charges —
    /// a slot wait, a bucket and a served count — and a second counter would be one more thing that can
    /// disagree with the recycling decision, which reads this one.
    pub fn jobs_served(&self) -> u64 {
        self.served.load(Ordering::Relaxed)
    }
}
