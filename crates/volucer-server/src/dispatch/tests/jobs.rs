use super::*;
#[cfg(feature = "amqp")]
use std::collections::BTreeMap;

#[cfg(feature = "amqp")]
use super::super::jobs::field_table;
/// A queue argument reaches the broker's type system through the dispatcher, not only through the
/// parser.
///
/// The gap this closes is real: the configuration could parse `x-queue-type = "quorum"` into an
/// [`AmqpArgument`] and the driver could understand a field table, and the *conversion between them*
/// could still have stringified a number or dropped a key. Asserted through [`field_table`] because
/// that is the function `build_queues` calls, so a test of it is a test of the seam.
#[cfg(feature = "amqp")]
#[test]
fn a_queue_argument_reaches_the_brokers_type_system_with_its_type_intact() {
    use volucer_core::config::AmqpArgument;
    use volucer_jobs::amqp_types::{FieldName, FieldValue};

    let mut arguments = BTreeMap::new();
    arguments.insert(
        "x-queue-type".to_string(),
        AmqpArgument::Text("quorum".to_string()),
    );
    arguments.insert("x-max-priority".to_string(), AmqpArgument::Integer(10));
    arguments.insert(
        "x-single-active-consumer".to_string(),
        AmqpArgument::Flag(true),
    );

    let table = field_table(&arguments).expect("every name is short enough for a field name");
    assert!(
            matches!(
                table.get(&FieldName::try_from("x-queue-type").expect("a valid name")),
                Some(FieldValue::S(text)) if text.as_ref() == "quorum"
            ),
            "a string argument must arrive as a string, because RabbitMQ rejects a queue type it cannot \
             read as text"
        );
    assert!(
            matches!(
                table.get(&FieldName::try_from("x-max-priority").expect("a valid name")),
                Some(FieldValue::l(10))
            ),
            "and a number as a signed 64-bit integer, which is the integer type RabbitMQ's field table \
             actually uses"
        );
    assert!(matches!(
        table.get(&FieldName::try_from("x-single-active-consumer").expect("a valid name")),
        Some(FieldValue::t(true))
    ));

    // A name too long for the broker is refused rather than dropped, because a silently missing
    // argument is a queue declared with a TTL nobody wrote. The bound is AMQP's `shortstr`: 255
    // octets, which is what the client's `TryFrom` enforces — measured, since 200 characters is
    // *accepted* and a test asserting otherwise would have been asserting the wrong limit.
    let mut too_long = BTreeMap::new();
    too_long.insert("x".repeat(300), AmqpArgument::Integer(1));
    assert!(
        field_table(&too_long).is_err(),
        "an argument name past the 255-octet short-string limit must be an error, not a silently \
             dropped key"
    );
}

#[test]
fn queue_depth_is_published_per_pipeline_on_a_scrape() {
    use volucer_core::config::{JobsConfig, MemoryPipelineConfig, PipelineConfig};

    let mut config = config_with(&[("app", unreachable_backend())], "app");
    config.jobs = Some(JobsConfig {
        consume: Vec::new(),
        pipelines: [(
            "emails".to_string(),
            PipelineConfig::Memory(MemoryPipelineConfig {}),
        )]
        .into_iter()
        .collect(),
        pool: None,
    });
    let dispatcher = Dispatcher::from_config(&config, cgi::Routing::default()).unwrap();
    let queues = dispatcher.queues().expect("a jobs plane");
    let drivers = queues.pipelines();
    let emails = drivers.get("emails").expect("emails");
    emails
        .push("emails", volucer_jobs::Pushed::new("SendEmail"))
        .expect("push");
    emails
        .push("emails", volucer_jobs::Pushed::new("SendEmail"))
        .expect("push");

    let registry = volucer_metrics::Registry::new();
    volucer_metrics::jobs::describe(&registry);
    dispatcher.publish_metrics(&registry);
    let rendered = registry.render();
    assert!(
        rendered.contains("volucer_jobs_queue_depth{pipeline=\"emails\"} 2\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("volucer_jobs_in_flight{pipeline=\"emails\"} 0\n"),
        "{rendered}"
    );
}
