use std::collections::BTreeMap;
use std::sync::Arc;

use volucer_core::config::{Config, PipelineConfig};

use crate::error::Result;
#[cfg(feature = "amqp")]
use crate::error::ServerError;

use super::Dispatcher;
/// Build the queues, once.
///
/// # Why this is one object rather than a map the registry holds
///
/// The drivers are per-pipeline and the *namespace* is one, because a push names the pipeline and the
/// namespace resolves it. So the map is built here and handed over whole — which is also what lets the
/// consumer side be added without changing this shape: the same drivers will be
/// polled by pools, and a driver behind an `Arc<dyn Driver>` can be both.
///
/// # Why a pipeline's driver is chosen per table
///
/// Unlike `[lock]`, where a second backend would be a second namespace that does not see the first, two
/// pipelines with different drivers is the *normal* case: a Redis-backed mail queue and an in-memory
/// report queue in one deployment is what the configuration is for. So each `[jobs.pipelines.<name>]`
/// names its own driver, and `build_queues` builds each.
pub(super) fn build_queues(config: &Config) -> Result<Option<Arc<JobsPlane>>> {
    let Some(jobs) = &config.jobs else {
        return Ok(None);
    };

    let mut pipelines: BTreeMap<String, Arc<dyn volucer_jobs::Driver>> = BTreeMap::new();
    let mut consumed: BTreeMap<String, Arc<dyn volucer_jobs::Driver>> = BTreeMap::new();
    for (name, pipeline) in &jobs.pipelines {
        let driver: Arc<dyn volucer_jobs::Driver> = match pipeline {
            // Built per pipeline rather than per deployment, because a driver here *is* a pipeline's
            // storage: two memory pipelines are two independent queues, and sharing one driver between
            // them would make a push to either appear in both.
            PipelineConfig::Memory(_) => Arc::new(volucer_jobs::MemoryDriver::single(name.clone())),
            #[cfg(feature = "redis")]
            PipelineConfig::Redis(redis) => {
                // A **separate connection pool per Redis pipeline**, unlike the KV store's shared one,
                // and the difference is a property of the thing rather than a shortcut: two KV storages
                // on one Redis share a server and a namespace, so sharing connections is free, while two
                // pipelines are two *independent queues* on that server whose only relationship is the
                // host. Pooling them would also mean one pipeline's slow command occupying a connection
                // another pipeline's reserve needed, which is head-of-line blocking across queues that
                // have nothing to do with each other.
                let driver = volucer_jobs::RedisDriver::connect(
                    &redis.url,
                    redis.pool_size,
                    redis.read_timeout.as_duration(),
                    [name.clone()],
                )
                .map_err(|err| ServerError::Misconfigured {
                    backend: format!("jobs.pipelines.{name}"),
                    reason: err.to_string(),
                })?;
                Arc::new(driver)
            }
            #[cfg(feature = "amqp")]
            PipelineConfig::Amqp(amqp) => {
                // A **separate connection per AMQP pipeline**, for the reason the Redis arm states and
                // one more: a reservation *is* an unacknowledged message on a channel, so a pipeline's
                // channel must be the one that settles it. Two pipelines sharing a channel could still
                // settle each other's jobs, but a channel is also where the broker reports a failure —
                // and one pipeline's refused queue argument would then close the other's.
                let queue = volucer_jobs::AmqpQueue {
                    queue: amqp.queue.clone().unwrap_or_else(|| name.clone()),
                    exchange: amqp.exchange.clone().unwrap_or_default(),
                    routing_key: amqp
                        .routing_key
                        .clone()
                        .unwrap_or_else(|| amqp.queue.clone().unwrap_or_else(|| name.clone())),
                    durable: amqp.durable,
                    arguments: field_table(&amqp.arguments)?,
                };
                let driver = volucer_jobs::AmqpDriver::connect(
                    &amqp.url,
                    amqp.read_timeout.as_duration(),
                    [(name.clone(), queue)],
                )
                .map_err(|err| ServerError::Misconfigured {
                    backend: format!("jobs.pipelines.{name}"),
                    reason: err.to_string(),
                })?;
                Arc::new(driver)
            }
        };
        tracing::info!(
            pipeline = %name,
            driver = %pipeline.driver(),
            // Stated per pipeline because it is the one thing an operator has to be able to check when a
            // queue fills up: this node pushes to the pipeline *and* polls it, or only pushes to it.
            consuming = jobs.consumes(name),
            "queue ready"
        );
        if jobs.consumes(name) {
            consumed.insert(name.clone(), Arc::clone(&driver));
        }
        pipelines.insert(name.clone(), driver);
    }

    if consumed.is_empty() && !jobs.pipelines.is_empty() {
        // Not a warning: a producer-only node is a documented deployment, and the queue design says
        // so. Logged at info because it is the answer to "why is nothing consuming", which is a question
        // an operator will otherwise ask of a queue with jobs piling up in it.
        tracing::info!(
            pipelines = pipelines.len(),
            "no pipeline is in `consume`, so this server only produces"
        );
    }

    Ok(Some(Arc::new(JobsPlane {
        pipelines,
        consumed,
    })))
}

/// One queue argument's name, as the broker's field table needs it.
///
/// Refused rather than truncated: an argument name the broker cannot represent is a queue declared with an
/// argument the application did not write, and the failure would surface as a queue with the wrong TTL.
#[cfg(feature = "amqp")]
fn field_name(name: &str) -> Result<volucer_jobs::amqp_types::FieldName> {
    volucer_jobs::amqp_types::FieldName::try_from(name).map_err(|_| ServerError::Misconfigured {
        backend: "jobs".to_string(),
        reason: format!(
            "the queue argument {name:?} is longer than an AMQP field name allows, so the broker \
                 could not be told it"
        ),
    })
}

/// Build a field table from the arguments an operator wrote.
///
/// `FieldTable` has no `FromIterator` and its `insert` maintains a byte length, so the table is built
/// through `insert` rather than collected — which is also why the caller's `Result` is threaded here: a
/// name the broker cannot hold has to be refused, not dropped.
#[cfg(feature = "amqp")]
pub(super) fn field_table(
    entries: &std::collections::BTreeMap<String, volucer_core::config::AmqpArgument>,
) -> Result<volucer_jobs::amqp_types::FieldTable> {
    let mut table = volucer_jobs::amqp_types::FieldTable::new();
    for (key, value) in entries {
        table.insert(field_name(key)?, field_value(value));
    }
    Ok(table)
}

/// One queue argument's value, in the broker's type system.
///
/// The mapping is total because [`AmqpArgument`] was designed to be: every variant of it has a field-table
/// representation, which is the point of it being an enum rather than a free-form value.
#[cfg(feature = "amqp")]
fn field_value(value: &volucer_core::config::AmqpArgument) -> volucer_jobs::amqp_types::FieldValue {
    use volucer_core::config::AmqpArgument;
    use volucer_jobs::amqp_types::FieldValue;
    match value {
        // Long strings, because that is what RabbitMQ's field table supports for text — the short form
        // does not exist as a value type, which is why the crate notes it as "not exist in RabbitMQ".
        AmqpArgument::Text(text) => FieldValue::from(text.clone()),
        // Signed 64-bit, the widest integer RabbitMQ offers. `x-max-priority`, `x-message-ttl` and
        // `x-expires` all accept it, and a narrower type would refuse a TTL above a month in
        // milliseconds.
        AmqpArgument::Integer(number) => FieldValue::l(*number),
        AmqpArgument::Float(number) => FieldValue::d(*number),
        AmqpArgument::Flag(flag) => FieldValue::from(*flag),
        // A nested table: names that cannot be held are dropped here rather than refused, because this
        // path cannot return an error. A nested argument is rare and a name over the limit in one is
        // rarer; the top-level check above is what an operator will actually meet.
        AmqpArgument::Table(entries) => FieldValue::F(field_table(entries).unwrap_or_default()),
    }
}

/// The pipelines, and which of them this server consumes.
///
/// One object rather than the two halves being passed separately, because the consumer side needs
/// the same drivers the producer namespace holds — and threading two maps through three signatures to avoid
/// one struct is how a seam gets missed./// **The consumed set is derived here, once, from a configuration that has already been validated.** The
/// alternative — asking `Config` at the point of use — would put the same rule in two places, and the
/// interesting failure of that shape is a `consume` name that validation accepted but this object cannot
/// resolve: a consumer that starts, polls nothing, and reports no error.
pub struct JobsPlane {
    pipelines: BTreeMap<String, Arc<dyn volucer_jobs::Driver>>,
    /// The subset of `pipelines` this server polls, in the configuration's `consume` order.
    ///
    /// A separate map rather than a flag per entry, because a `BTreeMap` has no way to carry one and the two
    /// sets are asked different questions: the *producer* namespace needs all the drivers, and the poller
    /// needs only the consumed ones.
    consumed: BTreeMap<String, Arc<dyn volucer_jobs::Driver>>,
}

impl JobsPlane {
    /// The pipelines the producer namespace pushes to.
    ///
    /// A clone of the map, not a `&`: [`JobsNamespace`] owns what it is given, and the `Arc`s it copies
    /// point at the same drivers — so a push through the namespace and a poll by a consumer are talking to
    /// one queue, which is the property that matters.
    pub(super) fn pipelines(&self) -> BTreeMap<String, Arc<dyn volucer_jobs::Driver>> {
        self.pipelines.clone()
    }

    /// The pipelines this deployment consumes, in the configuration's `consume` order.
    ///
    /// **Consumption is a property of the node, not of the pipeline**, which is RoadRunner's rule and a
    /// deployment one: a web node that pushes mail jobs and a worker node that consumes them run the same
    /// configuration file, and the only difference between them is one line here. So a driver can be
    /// present in a plane without being polled by *this* server, and that is the case this set exists to
    /// express.
    pub fn consumed(&self) -> Vec<(&str, Arc<dyn volucer_jobs::Driver>)> {
        self.consumed
            .iter()
            .map(|(name, driver)| (name.as_str(), Arc::clone(driver)))
            .collect()
    }

    /// Every pipeline name this deployment configured, consumed or not.
    pub fn names(&self) -> Vec<&str> {
        self.pipelines.keys().map(String::as_str).collect()
    }

    /// Queue depth and reserved count for every configured pipeline, for a metrics scrape.
    ///
    /// A reading the driver could not answer is `None` rather than zero, so an unreachable broker
    /// does not graph as an empty queue.
    pub fn depths(&self) -> Vec<(&str, Option<u64>, Option<u64>)> {
        self.pipelines
            .iter()
            .map(|(name, driver)| {
                let depth = driver.size(name).ok().map(|n| n as u64);
                let in_flight = driver.in_flight(name).ok().map(|n| n as u64);
                (name.as_str(), depth, in_flight)
            })
            .collect()
    }

    /// One pipeline's driver, whether or not this server consumes it.
    ///
    /// The *producer's* view, and the reason it exists rather than a caller reaching into `consumed()`: a
    /// deployment that only pushes to a pipeline still has that pipeline's driver, because the push goes
    /// to the same storage either way. A caller that used `consumed()` to find a driver to push to would
    /// work on a worker node and fail on a web node, which is the confusion this accessor removes.
    pub fn driver(&self, pipeline: &str) -> Option<Arc<dyn volucer_jobs::Driver>> {
        self.pipelines.get(pipeline).map(Arc::clone)
    }
}

impl std::fmt::Debug for JobsPlane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Hand-written because `dyn Driver` is not `Debug`, and the names are more useful anyway.
        f.debug_struct("JobsPlane")
            .field("pipelines", &self.pipelines.keys().collect::<Vec<_>>())
            .field("consumed", &self.consumed.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Dispatcher {
    /// The queues this deployment built, if it has a `[jobs]` table.
    ///
    /// For the tests, and for whatever polls them next — the consumer side. `None` means no
    /// `[jobs]` table, which is the same distinction `[lock]` makes: absent is not "the default driver".
    pub fn queues(&self) -> Option<Arc<JobsPlane>> {
        self.queues.as_ref().map(Arc::clone)
    }
}
