//! What merging several processes' expositions produces, for `embedded_prefork`.

use volucer_metrics::{merge_expositions, Kind, Registry};

fn part(build: impl FnOnce(&Registry)) -> String {
    let registry = Registry::new();
    build(&registry);
    registry.render()
}

#[test]
fn counters_split_across_processes_sum() {
    let base = part(|registry| {
        registry.describe("rr_http_request_total", Kind::Counter, "Requests served");
        registry.counter_set("rr_http_request_total", &[("status", "200")], 1);
    });
    let worker_a = part(|registry| {
        registry.describe("rr_http_request_total", Kind::Counter, "Requests served");
        registry.counter_set("rr_http_request_total", &[("status", "200")], 3);
    });
    let worker_b = part(|registry| {
        registry.describe("rr_http_request_total", Kind::Counter, "Requests served");
        registry.counter_set("rr_http_request_total", &[("status", "200")], 4);
        registry.counter_set("rr_http_request_total", &[("status", "500")], 1);
    });

    assert_eq!(
        merge_expositions(&base, &[worker_a, worker_b]),
        "# HELP rr_http_request_total Requests served\n\
         # TYPE rr_http_request_total counter\n\
         rr_http_request_total{status=\"200\"} 8\n\
         rr_http_request_total{status=\"500\"} 1\n"
    );
}

#[test]
fn histogram_buckets_and_sum_and_count_sum_in_bucket_order() {
    let worker = |hits: u64, sum: f64| {
        part(|registry| {
            registry.describe_histogram(
                "volucer_backend_request_duration_seconds",
                "Request duration",
                &[0.1, 1.0],
            );
            registry.histogram_set(
                "volucer_backend_request_duration_seconds",
                &[("backend", "app"), ("status", "200")],
                &volucer_metrics::HistogramSnapshot {
                    counts: vec![hits, hits],
                    sum,
                    count: hits,
                },
            );
        })
    };
    let merged = merge_expositions("", &[worker(2, 0.3), worker(1, 0.2)]);
    assert_eq!(
        merged,
        "# HELP volucer_backend_request_duration_seconds Request duration\n\
         # TYPE volucer_backend_request_duration_seconds histogram\n\
         volucer_backend_request_duration_seconds_bucket{backend=\"app\",le=\"0.1\",status=\"200\"} 3\n\
         volucer_backend_request_duration_seconds_bucket{backend=\"app\",le=\"1\",status=\"200\"} 3\n\
         volucer_backend_request_duration_seconds_bucket{backend=\"app\",le=\"+Inf\",status=\"200\"} 3\n\
         volucer_backend_request_duration_seconds_sum{backend=\"app\",status=\"200\"} 0.5\n\
         volucer_backend_request_duration_seconds_count{backend=\"app\",status=\"200\"} 3\n"
    );
}

#[test]
fn gauges_sum_but_identity_and_clock_gauges_take_the_max() {
    let process = |uptime: f64, version: f64| {
        part(|registry| {
            registry.describe(
                "volucer_listener_connections",
                Kind::Gauge,
                "Open connections",
            );
            registry.gauge_set("volucer_listener_connections", &[("listener", "http")], 2.0);
            registry.describe("rr_http_uptime_seconds", Kind::Gauge, "Uptime");
            registry.gauge_set("rr_http_uptime_seconds", &[], uptime);
            registry.describe("rr_http_embedded_module_api", Kind::Gauge, "Module API");
            registry.gauge_set(
                "rr_http_embedded_module_api",
                &[("backend", "app")],
                version,
            );
        })
    };
    let merged = merge_expositions("", &[process(100.0, 2.0), process(103.0, 2.0)]);
    assert!(merged.contains("volucer_listener_connections{listener=\"http\"} 4\n"));
    assert!(merged.contains("rr_http_uptime_seconds 103\n"));
    assert!(merged.contains("rr_http_embedded_module_api{backend=\"app\"} 2\n"));
}

#[test]
fn a_family_only_a_worker_has_gets_its_header_once_and_declared_families_survive() {
    let base = part(|registry| {
        registry.declare("app_orders_total", Kind::Counter, "Orders counted");
    });
    let worker = part(|registry| {
        registry.describe("volucer_websocket_open", Kind::Gauge, "Open sockets");
        registry.gauge_set("volucer_websocket_open", &[("listener", "http")], 1.0);
        registry.declare("app_orders_total", Kind::Counter, "Orders counted");
    });
    let merged = merge_expositions(&base, &[worker.clone(), worker]);
    assert_eq!(
        merged,
        "# HELP app_orders_total Orders counted\n\
         # TYPE app_orders_total counter\n\
         # HELP volucer_websocket_open Open sockets\n\
         # TYPE volucer_websocket_open gauge\n\
         volucer_websocket_open{listener=\"http\"} 2\n"
    );
}

#[test]
fn labels_with_spaces_and_escapes_are_kept_verbatim_and_garbage_is_skipped() {
    let worker = "# TYPE app_x gauge\n\
                  # HELP app_x Help with a \"quote\"\n\
                  app_x{note=\"two words \\\"quoted\\\"\"} 1\n\
                  not a sample line\n\
                  app_x{note=\"NaN\"} NaN\n";
    let merged = merge_expositions("", &[worker.to_string()]);
    assert!(
        merged.contains("app_x{note=\"two words \\\"quoted\\\"\"} 1\n"),
        "{merged}"
    );
    assert!(merged.contains("app_x{note=\"NaN\"} NaN\n"), "{merged}");
}
