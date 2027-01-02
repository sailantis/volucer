//! What merging several processes' expositions produces, for `embedded_prefork`.

use volucer_metrics::{ExpositionMerger, ExpositionPart, HistogramSnapshot, Kind, Registry};

/// Merge `base` with one exposition per remote process, with no state carried between calls:
/// every part is the first sighting of a fresh worker, so counters are summed directly.
fn merge_expositions(base: &str, parts: &[String]) -> String {
    let indexed: Vec<ExpositionPart> = parts
        .iter()
        .enumerate()
        .map(|(worker, text)| ExpositionPart {
            worker,
            instance: format!("part-{worker}"),
            text: text.clone(),
        })
        .collect();
    ExpositionMerger::new().merge(base, &indexed)
}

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

fn request_counter(count: u64) -> String {
    part(|registry| {
        registry.describe("rr_http_request_total", Kind::Counter, "Requests served");
        registry.counter_set("rr_http_request_total", &[("status", "200")], count);
    })
}

fn from_instance(worker: usize, instance: &str, text: String) -> ExpositionPart {
    ExpositionPart {
        worker,
        instance: instance.to_string(),
        text,
    }
}

#[test]
fn a_worker_restart_keeps_the_merged_counter_monotonic() {
    let mut merger = ExpositionMerger::new();
    let scrape = |merger: &mut ExpositionMerger, instance: &str, count: u64| {
        merger.merge("", &[from_instance(0, instance, request_counter(count))])
    };

    assert!(scrape(&mut merger, "a", 5).contains("rr_http_request_total{status=\"200\"} 5\n"));
    assert!(scrape(&mut merger, "a", 8).contains("rr_http_request_total{status=\"200\"} 8\n"));
    // The worker was replaced and its counter restarted at 2: the merged total keeps going up.
    assert!(scrape(&mut merger, "b", 2).contains("rr_http_request_total{status=\"200\"} 10\n"));
    // A replacement that already served more than the old baseline is still a restart: the
    // instance changed, so all of its 4 requests are new rather than a delta from 2.
    assert!(scrape(&mut merger, "c", 4).contains("rr_http_request_total{status=\"200\"} 14\n"));
}

#[test]
fn a_missing_worker_keeps_its_contribution_and_deltas_stay_correct_when_it_returns() {
    let mut merger = ExpositionMerger::new();
    let scrape = |merger: &mut ExpositionMerger, parts: &[ExpositionPart]| merger.merge("", parts);

    let both = scrape(
        &mut merger,
        &[
            from_instance(0, "a", request_counter(10)),
            from_instance(1, "b", request_counter(4)),
        ],
    );
    assert!(
        both.contains("rr_http_request_total{status=\"200\"} 14\n"),
        "{both}"
    );

    // Worker 1 was unreachable: its accumulated share stays, worker 0's delta is added.
    let one = scrape(&mut merger, &[from_instance(0, "a", request_counter(12))]);
    assert!(
        one.contains("rr_http_request_total{status=\"200\"} 16\n"),
        "{one}"
    );

    // Worker 1 is back with one more request since last time.
    let back = scrape(
        &mut merger,
        &[
            from_instance(0, "a", request_counter(12)),
            from_instance(1, "b", request_counter(5)),
        ],
    );
    assert!(
        back.contains("rr_http_request_total{status=\"200\"} 17\n"),
        "{back}"
    );
}

#[test]
fn gauges_are_readings_not_accumulated() {
    let connections = |open: f64| {
        part(|registry| {
            registry.describe(
                "volucer_listener_connections",
                Kind::Gauge,
                "Open connections",
            );
            registry.gauge_set(
                "volucer_listener_connections",
                &[("listener", "http")],
                open,
            );
        })
    };
    let mut merger = ExpositionMerger::new();
    assert!(merger
        .merge("", &[from_instance(0, "a", connections(2.0))])
        .contains("volucer_listener_connections{listener=\"http\"} 2\n"));
    assert!(merger
        .merge("", &[from_instance(0, "a", connections(3.0))])
        .contains("volucer_listener_connections{listener=\"http\"} 3\n"));
}

#[test]
fn histogram_lines_accumulate_as_deltas_across_scrapes() {
    let histogram = |hits: u64, sum: f64| {
        part(|registry| {
            registry.describe_histogram("req_latency", "Latency", &[0.1, 1.0]);
            registry.histogram_set(
                "req_latency",
                &[("status", "200")],
                &HistogramSnapshot {
                    counts: vec![hits, hits],
                    sum,
                    count: hits,
                },
            );
        })
    };
    let mut merger = ExpositionMerger::new();
    let first = merger.merge("", &[from_instance(0, "a", histogram(2, 0.25))]);
    assert!(
        first.contains("req_latency_count{status=\"200\"} 2\n"),
        "{first}"
    );
    assert!(
        first.contains("req_latency_sum{status=\"200\"} 0.25\n"),
        "{first}"
    );

    let second = merger.merge("", &[from_instance(0, "a", histogram(3, 0.5))]);
    assert!(
        second.contains("req_latency_bucket{le=\"+Inf\",status=\"200\"} 3\n"),
        "{second}"
    );
    assert!(
        second.contains("req_latency_count{status=\"200\"} 3\n"),
        "{second}"
    );
    assert!(
        second.contains("req_latency_sum{status=\"200\"} 0.5\n"),
        "{second}"
    );
}

#[test]
fn the_base_absolute_and_worker_totals_add_without_double_counting() {
    let lookups = |hits: u64| {
        part(|registry| {
            registry.describe("volucer_cache_lookup_total", Kind::Counter, "Lookups");
            registry.counter_set(
                "volucer_cache_lookup_total",
                &[("result", "hit"), ("pool", "default")],
                hits,
            );
        })
    };
    let mut merger = ExpositionMerger::new();
    let series = "volucer_cache_lookup_total{pool=\"default\",result=\"hit\"}";
    let first = merger.merge(&lookups(100), &[from_instance(0, "a", lookups(5))]);
    assert!(first.contains(&format!("{series} 105\n")), "{first}");
    let second = merger.merge(&lookups(101), &[from_instance(0, "a", lookups(8))]);
    assert!(second.contains(&format!("{series} 109\n")), "{second}");
}

#[test]
fn the_cache_byte_bound_is_taken_once_not_summed() {
    let pool = || {
        part(|registry| {
            registry.describe("volucer_cache_max_bytes", Kind::Gauge, "The byte bound");
            registry.gauge_set("volucer_cache_max_bytes", &[("pool", "default")], 1024.0);
        })
    };
    let merged = merge_expositions("", &[pool(), pool()]);
    assert!(
        merged.contains("volucer_cache_max_bytes{pool=\"default\"} 1024\n"),
        "{merged}"
    );
}
