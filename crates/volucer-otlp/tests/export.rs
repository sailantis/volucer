//! The exporter against a real HTTP server, over a real socket.
//!
//! # Why this test exists and what it is not
//!
//! The encoder's own tests prove the *bytes* are right. They cannot prove that anything ever puts
//! those bytes on a socket, or that the two ids agree with the ones the request carried — and that
//! second one is the entire reason this crate does not use a `tracing` layer. So this drives the
//! whole path: an `Observability` with a real recorder, a real request context, the batcher thread,
//! the `upstream` client, and a collector written here in twenty lines.
//!
//! **The collector is a raw TCP server, not a `hyper` one.** Deliberate: a fixture built from the
//! same library the client uses would agree with the client about a malformed request, which is the
//! one thing a test of a wire format must not do. This parses what it is sent — the request line,
//! the headers, the `Content-Length` and the body — and answers `200 {}`, and the assertions are on
//! the parsed body.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use volucer_core::config::TelemetryConfig;
use volucer_observe::{LogRecorder, Observability};
use volucer_otlp::{Exporter, LogsExporter};

/// One request a collector received.
struct Received {
    request_line: String,
    headers: String,
    body: String,
}

/// A collector that answers every request and reports what it was sent.
///
/// Bound before the exporter starts, so the port is real and the exporter dials it on the first
/// export rather than failing once and being reported.
fn collector() -> (String, mpsc::Receiver<Received>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let address = listener.local_addr().expect("an address");
    let (sender, receiver) = mpsc::channel();

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let Some(received) = read_request(&mut stream) else {
                continue;
            };
            let sent = sender.send(received);
            // `{}` with a length, because a conforming OTLP server answers an empty JSON object and
            // a client that waited for a body that never came would hang rather than proceed.
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
            );
            let _ = stream.flush();
            if sent.is_err() {
                // The test has finished; nothing is listening any more.
                break;
            }
        }
    });

    (format!("http://{address}"), receiver)
}

/// Read one HTTP/1.1 request, headers and all.
fn read_request(stream: &mut TcpStream) -> Option<Received> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("a timeout is settable");

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    // Read until the headers are complete, which is where `Content-Length` becomes readable.
    let header_end = loop {
        if let Some(index) = find_double_crlf(&buffer) {
            break index;
        }
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);

    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }

    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default().to_string();
    let headers = lines.collect::<Vec<_>>().join("\n");
    let body = String::from_utf8_lossy(&buffer[body_start..]).to_string();
    Some(Received {
        request_line,
        headers,
        body,
    })
}

fn find_double_crlf(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn config(endpoint: &str) -> TelemetryConfig {
    TelemetryConfig {
        endpoint: endpoint.to_string(),
        service_name: "checkout".to_string(),
        headers: std::collections::BTreeMap::new(),
        timeout: volucer_core::TimeSpan::from_secs(5),
        batch_size: 4,
        // Short, so the test does not depend on filling a batch — which is the property being
        // tested: a partly-filled batch must be sent on time.
        interval: volucer_core::TimeSpan::from_millis(100),
        // `always`, because these tests are about the wire rather than about cost, and the
        // default (`parent_based`) would drop a request that arrived without a sampled parent.
        sample: volucer_core::config::SampleMode::Always,
        sample_ratio: None,
        metrics: None,
        logs: None,
    }
}

/// The whole path: a request context, the recorder, the batcher, the client, the collector.
#[test]
fn a_recorded_request_reaches_a_collector_with_the_ids_the_request_carried() {
    let (endpoint, received) = collector();
    let exporter = Arc::new(Exporter::start(&config(&endpoint)).expect("an exporter"));
    let observe = Observability::new(
        volucer_observe::access_log::AccessLog::disabled(),
        Some("X-Request-Id".to_string()),
    )
    .with_spans(exporter.recorder());

    // An inbound `traceparent`, exactly as the HTTP front-end reads it: the trace is the caller's,
    // the span is ours, and the caller's span id becomes our parent.
    let caller = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let context = observe.begin(|| Some("abc-123"), || Some(caller));
    observe.record_server_span(
        &context,
        context.started_at,
        std::time::SystemTime::now(),
        volucer_observe::ServerSpanAttributes {
            method: "GET",
            path: "/checkout",
            host: Some("shop.example"),
            status: 200,
            name: "http.request",
            status_message: None,
            extra: &[],
        },
    );

    let request = received
        .recv_timeout(Duration::from_secs(20))
        .expect("the exporter must post a batch without the queue filling up");

    // The request line and the headers, which the encoder's own tests cannot check.
    assert_eq!(request.request_line, "POST /v1/traces HTTP/1.1");
    assert!(
        request
            .headers
            .to_ascii_lowercase()
            .contains("content-type: application/json"),
        "an OTLP/JSON body must be declared as JSON: {}",
        request.headers
    );

    let json: Value = serde_json::from_str(&request.body).expect("the body must be valid JSON");
    let span = &json["resourceSpans"][0]["scopeSpans"][0]["spans"][0];

    // **The assertions this whole design exists for.** The trace id is the caller's, and the span id
    // is the one this server already put on the request it passed to a backend — so a backend's
    // child span, which names that id as its parent, joins this trace.
    assert_eq!(span["traceId"], "4bf92f3577b34da6a3ce929d0e0e4736");
    assert_eq!(
        span["spanId"],
        context.trace.span_id_hex(),
        "the exported span id must be the one PHP received as its parent"
    );
    assert_ne!(
        span["spanId"], "00f067aa0ba902b7",
        "our span is not the caller's"
    );
    assert_eq!(span["parentSpanId"], "00f067aa0ba902b7");
    assert_eq!(span["kind"], 2, "a server span");
    assert_eq!(span["name"], "http.request");
    // The caller's `-01` is the flag exported, so the collector and the backend were told the same
    // thing. A literal `1` here would pass this assertion and be wrong for every `-00` trace.
    assert_eq!(
        span["flags"], 1,
        "the sampled flag must be the one the request carried"
    );

    // And the attributes carry what the request carried, with the status as a number so a backend
    // can range-query it.
    let attributes = span["attributes"].as_array().expect("an array").clone();
    let find = |key: &str| {
        attributes
            .iter()
            .find(|pair| pair["key"] == key)
            .unwrap_or_else(|| panic!("{key} must be present"))
            .clone()
    };
    assert_eq!(find("http.request.method")["value"]["stringValue"], "GET");
    assert_eq!(find("url.path")["value"]["stringValue"], "/checkout");
    assert_eq!(
        find("server.address")["value"]["stringValue"],
        "shop.example"
    );
    assert_eq!(
        find("http.response.status_code")["value"]["intValue"],
        "200"
    );

    // The resource names the deployment, not this crate.
    let resource = json["resourceSpans"][0]["resource"]["attributes"]
        .as_array()
        .expect("an array")
        .clone();
    assert!(resource
        .iter()
        .any(|pair| pair["key"] == "service.name" && pair["value"]["stringValue"] == "checkout"));

    exporter.stop();
}

/// A configured header reaches the collector, because that is how a hosted collector authenticates
/// and a key that was silently dropped would look exactly like a rejected request.
#[test]
fn a_configured_header_is_sent_with_the_export() {
    let (endpoint, received) = collector();
    let mut settings = config(&endpoint);
    settings
        .headers
        .insert("x-honeycomb-team".to_string(), "secret123".to_string());
    settings.interval = volucer_core::TimeSpan::from_millis(50);
    let exporter = Arc::new(Exporter::start(&settings).expect("an exporter"));
    let observe = Observability::disabled().with_spans(exporter.recorder());

    let context = observe.begin(|| None, || None);
    observe.record_server_span(
        &context,
        context.started_at,
        std::time::SystemTime::now(),
        volucer_observe::ServerSpanAttributes {
            // A request with no inbound traceparent is a **root** span: no parent, and a trace id
            // this server minted.
            method: "POST",
            path: "/orders",
            host: None,
            status: 201,
            name: "http.request",
            status_message: None,
            extra: &[],
        },
    );

    let request = received
        .recv_timeout(Duration::from_secs(20))
        .expect("the batch must be sent");
    assert!(
        request
            .headers
            .to_ascii_lowercase()
            .contains("x-honeycomb-team: secret123"),
        "the configured header was not sent: {}",
        request.headers
    );

    let json: Value = serde_json::from_str(&request.body).expect("valid JSON");
    let span = &json["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    assert!(
        span.get("parentSpanId").is_none(),
        "a request with no inbound trace is a root span"
    );
    assert_eq!(span["traceId"], context.trace.trace_id_hex());

    exporter.stop();
}

/// A deployment with **no collector listening** must serve requests and lose only its spans — this
/// is the failure mode that decides whether tracing is safe to turn on, and it is asserted rather
/// than asserted-in-a-comment because the exporter's whole contract is "the request path never
/// waits on the network".
#[test]
fn an_unreachable_collector_loses_spans_and_never_fails_a_request() {
    // Bound and dropped, so the port is almost certainly free: connecting to it is a refusal.
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let address = listener.local_addr().expect("an address");
    drop(listener);

    let mut settings = config(&format!("http://{address}"));
    settings.interval = volucer_core::TimeSpan::from_millis(50);
    settings.timeout = volucer_core::TimeSpan::from_millis(500);
    let exporter = Arc::new(Exporter::start(&settings).expect("an exporter"));
    let observe = Observability::disabled().with_spans(exporter.recorder());

    // Every one of these must return promptly, with no panic and no block.
    let started = std::time::Instant::now();
    for _ in 0..200 {
        let context = observe.begin(|| None, || None);
        observe.record_server_span(
            &context,
            context.started_at,
            std::time::SystemTime::now(),
            volucer_observe::ServerSpanAttributes {
                method: "GET",
                path: "/health",
                host: None,
                status: 200,
                name: "http.request",
                status_message: None,
                extra: &[],
            },
        );
    }
    let elapsed = started.elapsed();
    // The bound is generous — this is a smoke test that recording did not become a synchronous
    // 500 ms dial per span, which is what a naive implementation would do.
    assert!(
        elapsed < Duration::from_secs(5),
        "recording 200 spans took {elapsed:?}, which means the request path is waiting on the \
         network"
    );

    // The batch is attempted and fails rather than being silently discarded, and the stop still
    // returns — a shutdown that hung on an unreachable collector would be worse than the outage.
    let stopped = std::time::Instant::now();
    exporter.stop();
    assert!(stopped.elapsed() < Duration::from_secs(10));
    let counts = exporter.counts();
    assert_eq!(
        counts.exported, 0,
        "nothing can have been exported to a port nothing listens on"
    );
}

/// A trace the caller asked **not** to record is not exported — and the collector, being absent,
/// cannot be the reason. This is the end-to-end half of the flag fix: the encoder can carry a zero
/// flag, and `record_server_span` can decline, but only this shows that a real exporter posting to
/// a real collector sends nothing for a `-00` request.
#[test]
fn a_request_the_caller_marked_unsampled_produces_no_export_at_all() {
    let (endpoint, received) = collector();
    let mut settings = config(&endpoint);
    settings.interval = volucer_core::TimeSpan::from_millis(50);
    settings.sample = volucer_core::config::SampleMode::ParentBased;
    let exporter = Arc::new(Exporter::start(&settings).expect("an exporter"));
    let observe = Observability::disabled()
        .with_spans(exporter.recorder())
        .with_sampling(volucer_observe::Sampler::ParentBased);

    // The caller's flag is clear: "do not record this". nginx filters on `$otel_parent_sampled`
    // for exactly this case.
    let caller = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00";
    let context = observe.begin(|| Some("abc-123"), || Some(caller));
    assert!(
        !context.trace.sampled(),
        "the caller's flag must be honoured"
    );
    observe.record_server_span(
        &context,
        context.started_at,
        std::time::SystemTime::now(),
        volucer_observe::ServerSpanAttributes {
            method: "GET",
            path: "/checkout",
            host: Some("shop.example"),
            status: 200,
            name: "http.request",
            status_message: None,
            extra: &[],
        },
    );

    // And a root — no inbound `traceparent` — *is* exported, which is the other half of the
    // default: without it, a standalone deployment would export nothing while believing otherwise.
    let root = observe.begin(|| None, || None);
    assert!(root.trace.sampled(), "a root must be recorded");
    observe.record_server_span(
        &root,
        root.started_at,
        std::time::SystemTime::now(),
        volucer_observe::ServerSpanAttributes {
            method: "GET",
            path: "/",
            host: None,
            status: 200,
            name: "http.request",
            status_message: None,
            extra: &[],
        },
    );

    let request = received
        .recv_timeout(Duration::from_secs(20))
        .expect("the root's span must be exported");
    let json: Value = serde_json::from_str(&request.body).expect("valid JSON");
    let spans = json["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .expect("an array");
    assert_eq!(
        spans.len(),
        1,
        "only the root was exported; the unsampled trace must have produced nothing"
    );
    // The one that arrived is the root's, not the dropped trace's — asserted by the trace id,
    // because a batch of one that happened to be the wrong one would satisfy the count.
    assert_eq!(spans[0]["traceId"], root.trace.trace_id_hex());
    assert_eq!(spans[0]["flags"], 1);

    exporter.stop();
}

/// The metrics exporter posts the registry snapshot to `/v1/metrics`, on the same endpoint.
#[test]
fn the_metrics_exporter_posts_a_snapshot_to_v1_metrics() {
    use volucer_metrics::{Kind, MetricFamily, Sample, SampleValue};

    let (endpoint, received) = collector();
    let mut telemetry = config(&endpoint);
    telemetry.metrics = Some(volucer_core::config::TelemetryMetricsConfig {
        interval: volucer_core::TimeSpan::from_millis(50),
    });
    let exporter = volucer_otlp::MetricsExporter::start(
        &telemetry,
        Box::new(|| {
            vec![MetricFamily {
                name: "app_requests_total".to_string(),
                help: "Requests".to_string(),
                kind: Kind::Counter,
                samples: vec![Sample {
                    labels: vec![("route".to_string(), "/".to_string())],
                    value: SampleValue::Counter(7),
                }],
            }]
        }),
    )
    .expect("the exporter starts");

    let sent = received
        .recv_timeout(Duration::from_secs(10))
        .expect("the collector receives an export");
    assert!(
        sent.request_line.contains("/v1/metrics"),
        "the request line names the metrics path: {}",
        sent.request_line
    );
    let json: Value = serde_json::from_str(&sent.body).expect("valid JSON");
    let metric = &json["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0];
    assert_eq!(metric["name"], "app_requests_total");
    assert_eq!(metric["sum"]["dataPoints"][0]["asInt"], "7");

    exporter.stop();
    assert!(exporter.counts().exported >= 1);
}

/// The log exporter's whole path: a request record, the batcher thread, the client, and
/// `POST /v1/logs` to a raw-TCP collector.
#[test]
fn a_request_record_reaches_a_collector_on_the_logs_path_with_its_ids() {
    let (endpoint, received) = collector();
    let mut settings = config(&endpoint);
    settings.logs = Some(volucer_core::config::TelemetryLogsConfig::default());
    let exporter = Arc::new(LogsExporter::start(&settings).expect("a log exporter"));
    let observe = Observability::disabled().with_logs(exporter.recorder());

    let context = observe.begin(
        || Some("abc-123"),
        || Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"),
    );
    let trace_id = context.trace.trace_id_hex();
    let span_id = context.trace.span_id_hex();
    let record = volucer_observe::access_log::Record {
        id: "abc-123",
        method: "GET",
        target: "/logs?x=1",
        status: 200,
        protocol: "HTTP/1.1",
        peer: Some("203.0.113.7".parse().expect("an address")),
        remote_user: None,
        host: Some("shop.example"),
        user_agent: Some("curl/8.0"),
        referer: None,
        total_seconds: 0.012,
        origin_seconds: Some(0.004),
        bytes_sent: 1234,
        trace_id: Some(&trace_id),
        span_id: Some(&span_id),
    };
    assert!(observe.exports_logs_for(Some("alpha")));
    let recorder = observe.log_recorder().expect("configured");
    recorder.record(&record, Some("alpha"));

    let request = received
        .recv_timeout(Duration::from_secs(20))
        .expect("the log batch must be posted");
    assert_eq!(request.request_line, "POST /v1/logs HTTP/1.1");
    assert!(
        request
            .headers
            .to_ascii_lowercase()
            .contains("content-type: application/json"),
        "{}",
        request.headers
    );
    let json: Value = serde_json::from_str(&request.body).expect("valid JSON");
    let log = &json["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0];
    assert_eq!(log["traceId"], trace_id);
    assert_eq!(log["spanId"], span_id);
    assert_eq!(log["severityText"], "INFO");
    let attributes = log["attributes"].as_array().expect("an array").clone();
    let find = |key: &str| {
        attributes
            .iter()
            .find(|pair| pair["key"] == key)
            .unwrap_or_else(|| panic!("{key} must be present"))
            .clone()
    };
    assert_eq!(find("site")["value"]["stringValue"], "alpha");
    assert_eq!(find("request_id")["value"]["stringValue"], "abc-123");
    assert_eq!(find("remote_addr")["value"]["stringValue"], "203.0.113.7");
    assert_eq!(find("user_agent")["value"]["stringValue"], "curl/8.0");
    assert_eq!(find("status")["value"]["intValue"], "200");

    let resource = json["resourceLogs"][0]["resource"]["attributes"]
        .as_array()
        .expect("an array")
        .clone();
    assert!(resource
        .iter()
        .any(|pair| pair["key"] == "service.name" && pair["value"]["stringValue"] == "checkout"));
    assert!(
        resource
            .iter()
            .any(|pair| pair["key"] == "service.instance.id"),
        "the pid distinguishes prefork workers' exports"
    );

    exporter.stop();
    assert!(exporter.counts().exported >= 1);
}

fn log_record(status: u16) -> volucer_observe::access_log::Record<'static> {
    volucer_observe::access_log::Record {
        id: "00112233445566778899aabbccddeeff",
        method: "GET",
        target: "/",
        status,
        protocol: "HTTP/1.1",
        peer: None,
        remote_user: None,
        host: None,
        user_agent: None,
        referer: None,
        total_seconds: 0.001,
        origin_seconds: None,
        bytes_sent: 0,
        trace_id: Some("4bf92f3577b34da6a3ce929d0e0e4736"),
        span_id: Some("00f067aa0ba902b7"),
    }
}

/// `status_min` and `sample_ratio` filter at the source, before a record is queued.
#[test]
fn the_logs_export_honours_status_min_and_sample_ratio_at_the_source() {
    let (endpoint, received) = collector();
    let mut settings = config(&endpoint);
    settings.logs = Some(volucer_core::config::TelemetryLogsConfig {
        sample_ratio: Some(1.0),
        status_min: Some(500),
    });
    let exporter = Arc::new(LogsExporter::start(&settings).expect("a log exporter"));
    // The 200 is below `status_min` and must not be posted; the 500 is kept and is the sentinel
    // that proves the batch went out at all.
    exporter.record(&log_record(200), Some("alpha"));
    exporter.record(&log_record(500), Some("alpha"));

    let request = received
        .recv_timeout(Duration::from_secs(20))
        .expect("the kept record must be posted");
    let json: Value = serde_json::from_str(&request.body).expect("valid JSON");
    let records = json["resourceLogs"][0]["scopeLogs"][0]["logRecords"]
        .as_array()
        .expect("an array");
    assert_eq!(
        records.len(),
        1,
        "only the status >= 500 record is exported"
    );
    let attributes = records[0]["attributes"].as_array().expect("an array");
    assert!(attributes
        .iter()
        .any(|pair| pair["key"] == "status" && pair["value"]["intValue"] == "500"));
    exporter.stop();

    // A ratio of zero drops everything: nothing is ever posted, so the collector's queue stays
    // empty even after the batch interval elapses.
    let (endpoint, received) = collector();
    let mut settings = config(&endpoint);
    settings.logs = Some(volucer_core::config::TelemetryLogsConfig {
        sample_ratio: Some(0.0),
        status_min: None,
    });
    let exporter = Arc::new(LogsExporter::start(&settings).expect("a log exporter"));
    exporter.record(&log_record(200), Some("alpha"));
    exporter.stop();
    assert!(
        received.recv_timeout(Duration::from_millis(300)).is_err(),
        "sample_ratio = 0.0 must export nothing"
    );
}
