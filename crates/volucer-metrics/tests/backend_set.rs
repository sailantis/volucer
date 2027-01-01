//! The `volucer_backend_*` set: every backend kind, labelled by its configured name and status.

use volucer_metrics::backend::{self, BackendSeries};
use volucer_metrics::http::{RequestSeries, DURATION_BUCKET_COUNT};
use volucer_metrics::Registry;

fn registry_with_the_set() -> Registry {
    let registry = Registry::new();
    backend::describe(&registry);
    registry
}

#[test]
fn the_metric_names_and_kinds_are_what_the_docs_say() {
    let registry = registry_with_the_set();
    assert_eq!(
        registry.names(),
        vec![
            "volucer_backend_request_duration_seconds",
            "volucer_backend_request_total",
        ]
    );

    let mut buckets = [0u64; DURATION_BUCKET_COUNT];
    buckets[DURATION_BUCKET_COUNT - 1] = 1;
    backend::publish(
        &registry,
        &[BackendSeries {
            backend: "app",
            series: &[RequestSeries {
                status: 200,
                count: 1,
                buckets,
                sum: 0.2,
            }],
        }],
    );
    let rendered = registry.render();
    assert!(
        rendered.contains("# TYPE volucer_backend_request_total counter\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("# TYPE volucer_backend_request_duration_seconds histogram\n"),
        "{rendered}"
    );
}

#[test]
fn publishes_absolute_totals_per_backend_and_status() {
    let registry = registry_with_the_set();
    let mut buckets = [0u64; DURATION_BUCKET_COUNT];
    for bucket in &mut buckets[7..] {
        *bucket = 1;
    }
    let series = [
        RequestSeries {
            status: 200,
            count: 1,
            buckets,
            sum: 0.4,
        },
        RequestSeries {
            status: 502,
            count: 1,
            buckets: [0; DURATION_BUCKET_COUNT],
            sum: 60.0,
        },
    ];
    // Two passes model two scrapes of the same totals.
    for _ in 0..2 {
        backend::publish(
            &registry,
            &[BackendSeries {
                backend: "api",
                series: &series,
            }],
        );
    }
    let rendered = registry.render();
    assert!(
        rendered.contains("volucer_backend_request_total{backend=\"api\",status=\"200\"} 1\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("volucer_backend_request_total{backend=\"api\",status=\"502\"} 1\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains(
            "volucer_backend_request_duration_seconds_bucket{backend=\"api\",le=\"1\",status=\"200\"} 1\n"
        ),
        "{rendered}"
    );
    assert!(
        rendered.contains(
            "volucer_backend_request_duration_seconds_count{backend=\"api\",status=\"502\"} 1\n"
        ),
        "{rendered}"
    );
    assert_eq!(registry.refused_series(), Vec::new());
}

/// A backend with no requests publishes nothing: a series for an idle backend would make every
/// deployment with an unused backend show a zero line for it.
#[test]
fn skips_statuses_with_no_requests() {
    let registry = registry_with_the_set();
    backend::publish(
        &registry,
        &[BackendSeries {
            backend: "app",
            series: &[RequestSeries {
                status: 200,
                count: 0,
                buckets: [0; DURATION_BUCKET_COUNT],
                sum: 0.0,
            }],
        }],
    );
    assert!(!registry.render().contains("volucer_backend_"));
}
