//! The `volucer_jobs_*` set: pipeline depth gauges and consumer outcome counters.

use volucer_metrics::jobs;
use volucer_metrics::Registry;

fn registry_with_the_set() -> Registry {
    let registry = Registry::new();
    jobs::describe(&registry);
    registry
}

#[test]
fn publishes_queue_depth_and_in_flight_as_gauges_per_pipeline() {
    let registry = registry_with_the_set();
    jobs::publish_pipeline(&registry, "emails", Some(5), Some(2));
    jobs::publish_pipeline(&registry, "reports", Some(0), Some(0));

    let rendered = registry.render();
    assert!(
        rendered.contains("volucer_jobs_queue_depth{pipeline=\"emails\"} 5\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("volucer_jobs_in_flight{pipeline=\"emails\"} 2\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("volucer_jobs_queue_depth{pipeline=\"reports\"} 0\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("# TYPE volucer_jobs_queue_depth gauge\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("# TYPE volucer_jobs_in_flight gauge\n"),
        "{rendered}"
    );
}

/// A driver that could not answer omits that gauge instead of publishing zero.
#[test]
fn an_unavailable_reading_is_skipped_rather_than_zero() {
    let registry = registry_with_the_set();
    jobs::publish_pipeline(&registry, "emails", None, Some(1));

    let rendered = registry.render();
    assert!(!rendered.contains("volucer_jobs_queue_depth"), "{rendered}");
    assert!(
        rendered.contains("volucer_jobs_in_flight{pipeline=\"emails\"} 1\n"),
        "{rendered}"
    );
}

#[test]
fn processed_totals_are_published_absolutely_by_outcome() {
    let registry = registry_with_the_set();
    jobs::publish_processed(&registry, 7, 2, 1);
    jobs::publish_processed(&registry, 7, 2, 1);

    let rendered = registry.render();
    assert!(
        rendered.contains("volucer_jobs_processed_total{outcome=\"acked\"} 7\n"),
        "publishing twice must not accumulate: {rendered}"
    );
    assert!(
        rendered.contains("volucer_jobs_processed_total{outcome=\"requeued\"} 2\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("volucer_jobs_processed_total{outcome=\"rejected\"} 1\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("# TYPE volucer_jobs_processed_total counter\n"),
        "{rendered}"
    );
    assert_eq!(registry.refused_series(), Vec::new());
}
