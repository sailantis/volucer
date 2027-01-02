//! The metrics and status endpoints, over a real socket.
//!
//! A real `TcpStream` and a real HTTP request rather than a unit call on `answer`, because the
//! things worth testing here are the ones a unit call cannot reach: that a bound address is
//! actually served, that a query string does not change the path, that the status code a readiness
//! probe reads is the configured one, and that a second `start` on the same address fails rather
//! than silently sharing a port.
//!
//! Nothing here is skipped when it cannot run. There is no external service — the listener binds
//! loopback and the client is `std::net::TcpStream` — so a skip would be a disguise for a broken
//! test.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use volucer_core::config::PairKind;
use volucer_http::status::{Readiness, RunningStatus, StatusServices, WorkerControl, WorkerGrant};

/// A [`StatusServices`] with exactly one pair entry, for the upstream kind.
///
/// One helper rather than five `pairs: vec![…]` literals: the entries grew a `PairRoutes` wrapper when
/// the second kind arrived, and a test that spelled the wrapper out would have to be edited five times
/// the next time it changes.
fn pairs_for(
    control: Option<Arc<dyn volucer_http::PairControl>>,
    gate: Option<Arc<volucer_http::PairSwitchGate>>,
) -> Vec<volucer_http::PairRoutes> {
    vec![volucer_http::PairRoutes {
        kind: PairKind::Upstream,
        control,
        gate,
    }]
}

/// One HTTP/1.1 GET, returning the whole response as text.
///
/// `Connection: close` so the read terminates on EOF rather than on a length the test would have to
/// parse — the assertions are about the status line and the body, and a `Content-Length` parser
/// would be fixture machinery nothing checks.
fn get(address: std::net::SocketAddr, path: &str) -> (String, String) {
    request(address, "GET", path)
}

/// One HTTP/1.1 request with a method, returning the whole response as text.
fn request(address: std::net::SocketAddr, method: &str, path: &str) -> (String, String) {
    let mut stream = TcpStream::connect(address).expect("connect to the listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    // A `Content-Length: 0` on the mutating method, because a `POST` without one is framed by the
    // connection closing — which `hyper` accepts, but a test that relied on it would be testing the
    // reader's leniency rather than the route.
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .expect("write the request");
    stream.flush().expect("flush");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");
    let raw = String::from_utf8(raw).expect("the response is UTF-8");

    let (head, body) = raw.split_once("\r\n\r\n").expect("a header/body split");
    (head.to_string(), body.to_string())
}

/// A readiness that can be flipped from the test, so both answers are reachable.
struct Flappable {
    ready: AtomicBool,
    reasons: Vec<String>,
}

impl Readiness for Flappable {
    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }

    fn reasons(&self) -> Vec<String> {
        if self.ready.load(Ordering::Relaxed) {
            Vec::new()
        } else {
            self.reasons.clone()
        }
    }
}

/// A registry served as-is, with a path and an optional prefix.
///
/// What the tests need that the production code does not: a `MetricsSource` whose render is whatever
/// the test put in the registry. `DispatcherMetrics` in the CLI is the other implementation, and it
/// is tested where it lives — against a real pool — because its `refresh` reads live worker state
/// that could not be faked here without the test asserting on its own fixture.
struct FixedSource {
    registry: volucer_metrics::Registry,
    path: String,
    prefix: Option<String>,
}

impl FixedSource {
    fn at(path: &str) -> Self {
        FixedSource {
            registry: volucer_metrics::Registry::new(),
            path: path.to_string(),
            prefix: None,
        }
    }
}

impl volucer_http::MetricsSource for FixedSource {
    fn render(&self) -> String {
        self.registry.render()
    }

    fn path(&self) -> &str {
        &self.path
    }

    fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref()
    }
}

fn metrics_services() -> StatusServices {
    let source = FixedSource::at("/metrics");
    source
        .registry
        .describe("rr_test_total", volucer_metrics::Kind::Counter, "A counter");
    source.registry.counter_add("rr_test_total", &[], 1);

    StatusServices {
        metrics: Some(Arc::new(source)),
        ..StatusServices::default()
    }
}

#[test]
fn the_dashboard_is_served_at_the_configured_path_with_the_metrics_path_injected() {
    let source = FixedSource::at("/custom-metrics");
    source
        .registry
        .describe("rr_test_total", volucer_metrics::Kind::Counter, "A counter");
    source.registry.counter_add("rr_test_total", &[], 1);
    let services = StatusServices {
        metrics: Some(Arc::new(source)),
        dashboard: Some(volucer_core::config::StatusDashboard {
            path: "/".to_string(),
        }),
        ..StatusServices::default()
    };
    let running = RunningStatus::start("127.0.0.1:0", services).expect("start");
    let (head, body) = get(running.local_addr(), "/");

    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: text/html; charset=utf-8"),
        "{head}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "the live page must not be cached: {head}"
    );
    assert!(
        body.contains("const METRICS_PATH = \"/custom-metrics\";"),
        "the configured metrics path is injected as a JSON string: {body}"
    );
    assert!(
        body.contains("const METRICS_PREFIX = \"\";"),
        "no prefix is configured here: {body}"
    );
    assert!(
        !body.contains("__VOLUCER_METRICS_PATH__") && !body.contains("__VOLUCER_METRICS_PREFIX__"),
        "every placeholder is replaced: {body}"
    );
    assert!(
        !body.contains("http://") && !body.contains("https://"),
        "the page must not depend on any external resource: {body}"
    );

    let (head, _) = get(running.local_addr(), "/?refresh=1");
    assert!(
        head.starts_with("HTTP/1.1 200 OK"),
        "a query string does not change the path: {head}"
    );
    running.stop();
}

#[test]
fn the_dashboard_injects_a_configured_prefix_and_answers_head_without_a_body() {
    let source = FixedSource {
        registry: volucer_metrics::Registry::new(),
        path: "/metrics".to_string(),
        prefix: Some("myapp_".to_string()),
    };
    let services = StatusServices {
        metrics: Some(Arc::new(source)),
        dashboard: Some(volucer_core::config::StatusDashboard {
            path: "/status".to_string(),
        }),
        ..StatusServices::default()
    };
    let running = RunningStatus::start("127.0.0.1:0", services).expect("start");
    let (head, body) = get(running.local_addr(), "/status");
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert!(
        body.contains("const METRICS_PREFIX = \"myapp_\";"),
        "{body}"
    );

    let (head, body) = request(running.local_addr(), "HEAD", "/status");
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert!(body.is_empty(), "HEAD carries no body: {body:?}");
    running.stop();
}

#[test]
fn the_dashboard_escapes_a_script_tag_in_the_metrics_path() {
    let source = FixedSource::at("/m</script><script>alert(1)</script>");
    let services = StatusServices {
        metrics: Some(Arc::new(source)),
        dashboard: Some(volucer_core::config::StatusDashboard {
            path: "/dash".to_string(),
        }),
        ..StatusServices::default()
    };
    let running = RunningStatus::start("127.0.0.1:0", services).expect("start");
    let (head, body) = get(running.local_addr(), "/dash");

    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert!(
        body.contains(
            r#"const METRICS_PATH = "/m\u003c/script>\u003cscript>alert(1)\u003c/script>";"#
        ),
        "`<` is escaped so the value cannot close the script block: {body}"
    );
    assert!(
        !body.contains(r#""/m</script>"#),
        "the raw closing tag never appears inside the script: {body}"
    );
    running.stop();
}

#[test]
fn the_dashboard_is_absent_when_unconfigured_or_without_metrics() {
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            metrics: Some(Arc::new(FixedSource::at("/metrics"))),
            ..StatusServices::default()
        },
    )
    .expect("start");
    let (head, _) = get(running.local_addr(), "/");
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    running.stop();

    // A page without a metrics source cannot load anything, so the route does not exist.
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            dashboard: Some(volucer_core::config::StatusDashboard {
                path: "/".to_string(),
            }),
            ..StatusServices::default()
        },
    )
    .expect("start");
    let (head, _) = get(running.local_addr(), "/");
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    running.stop();
}

#[test]
fn the_dashboard_sits_behind_the_status_password() {
    let source = FixedSource::at("/metrics");
    let services = StatusServices {
        metrics: Some(Arc::new(source)),
        dashboard: Some(volucer_core::config::StatusDashboard {
            path: "/".to_string(),
        }),
        auth: Some(status_auth(&["/health", "/ready"], 10)),
        ..StatusServices::default()
    };
    let running = RunningStatus::start("127.0.0.1:0", services).expect("start");
    let (head, _) = request_with_auth(running.local_addr(), "/", None);
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");
    let (head, _) = request_with_auth(running.local_addr(), "/", Some(STATUS_RIGHT));
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    running.stop();
}

#[test]
fn the_exposition_is_served_at_the_configured_path() {
    let running = RunningStatus::start("127.0.0.1:0", metrics_services()).expect("start");
    let (head, body) = get(running.local_addr(), "/metrics");

    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert!(
        head.contains("content-type: text/plain; version=0.0.4"),
        "the version is part of the content type, and a scraper reads it:\n{head}"
    );
    assert!(body.contains("# TYPE rr_test_total counter"), "{body}");
    assert!(body.contains("rr_test_total 1"), "{body}");
    running.stop();
}

/// A query string is how a scraper adds a cache-buster, so it must not change which endpoint is
/// reached. Treating `/metrics?x=1` as a different path would answer 404 to a legitimate scrape.
#[test]
fn a_query_string_does_not_change_the_path() {
    let running = RunningStatus::start("127.0.0.1:0", metrics_services()).expect("start");
    let (head, body) = get(running.local_addr(), "/metrics?cache=1234");

    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert!(body.contains("rr_test_total 1"), "{body}");
    running.stop();
}

/// A prefix is applied at render time, so the registry's names stay RoadRunner's. The awkward part
/// is a histogram's derived series — `_bucket`, `_sum`, `_count` — whose names must be prefixed in
/// step with the family the `# TYPE` line names.
#[test]
fn a_prefix_is_applied_to_every_name_including_a_histograms_suffixes() {
    let registry = volucer_metrics::Registry::new();
    registry.describe_histogram("rr_h", "A histogram", &[0.5]);
    let _ = registry.observe("rr_h", &[], 0.25);
    registry.describe("rr_c", volucer_metrics::Kind::Counter, "A counter");
    registry.counter_add("rr_c", &[], 2);

    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            metrics: Some(Arc::new(FixedSource {
                registry,
                path: "/metrics".to_string(),
                prefix: Some("myapp_".to_string()),
            })),
            ..StatusServices::default()
        },
    )
    .expect("start");

    let (_, body) = get(running.local_addr(), "/metrics");
    assert!(body.contains("# HELP myapp_rr_c A counter"), "{body}");
    assert!(body.contains("# TYPE myapp_rr_c counter"), "{body}");
    assert!(body.contains("myapp_rr_c 2"), "{body}");
    assert!(body.contains("# TYPE myapp_rr_h histogram"), "{body}");
    assert!(body.contains("myapp_rr_h_bucket{le=\"0.5\"} 1"), "{body}");
    assert!(body.contains("myapp_rr_h_sum 0.25"), "{body}");
    assert!(body.contains("myapp_rr_h_count 1"), "{body}");
    assert!(
        !body.contains("\nrr_c"),
        "no unprefixed line is left behind:\n{body}"
    );
    running.stop();
}

#[test]
fn health_answers_while_the_process_is_alive_even_if_it_is_not_ready() {
    let readiness = Arc::new(Flappable {
        ready: AtomicBool::new(false),
        reasons: vec!["http pool: 0 of 4 workers ready".to_string()],
    });
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            readiness: Some(readiness),
            ..StatusServices::default()
        },
    )
    .expect("start");

    // The distinction that matters: alive is not the same question as able to serve.
    let (head, _) = get(running.local_addr(), "/health");
    assert!(
        head.starts_with("HTTP/1.1 200 OK"),
        "a server that is merely still booting must not be restarted:\n{head}"
    );
    running.stop();
}

#[test]
fn ready_answers_the_configured_status_and_says_why_it_is_not() {
    let readiness = Arc::new(Flappable {
        ready: AtomicBool::new(false),
        reasons: vec!["http pool: 0 of 4 workers ready".to_string()],
    });
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            readiness: Some(readiness.clone()),
            ..StatusServices::default()
        },
    )
    .expect("start");

    let (head, body) = get(running.local_addr(), "/ready");
    assert!(head.starts_with("HTTP/1.1 503"), "{head}");
    assert!(
        body.contains("0 of 4 workers ready"),
        "the body is what puts the reason in the probe's log:\n{body}"
    );

    // And the same endpoint flips without the listener being restarted, which is the whole reason
    // readiness is a trait rather than a snapshot.
    readiness.ready.store(true, Ordering::Relaxed);
    let (head, body) = get(running.local_addr(), "/ready");
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert!(body.contains("ready"), "{body}");
    running.stop();
}

/// A load balancer that expects 503 specifically, rather than any non-2xx, is why the code is
/// configurable — so the setting has to reach the response.
#[test]
fn the_unavailable_status_is_the_configured_one() {
    let readiness = Arc::new(Flappable {
        ready: AtomicBool::new(false),
        reasons: Vec::new(),
    });
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            readiness: Some(readiness),
            unavailable_status: 500,
            ..StatusServices::default()
        },
    )
    .expect("start");

    let (head, _) = get(running.local_addr(), "/ready");
    assert!(head.starts_with("HTTP/1.1 500"), "{head}");
    running.stop();
}

/// Every other path is a 404, so neither endpoint becomes a second way to ask whether the server is
/// up — and so a scrape endpoint does not become a surface for anything else.
#[test]
fn anything_else_is_a_404() {
    let running = RunningStatus::start("127.0.0.1:0", metrics_services()).expect("start");

    for path in [
        "/",
        "/health",
        "/ready",
        "/metrics/",
        "/METRICS",
        "/../metrics",
    ] {
        let (head, _) = get(running.local_addr(), path);
        assert!(
            head.starts_with("HTTP/1.1 404"),
            "{path} should not be served:\n{head}"
        );
    }
    running.stop();
}

/// With metrics configured and readiness not, `/health` and `/ready` are 404 — the endpoints belong
/// to the table that turned them on, and a deployment that wanted one must not silently get the
/// other.
#[test]
fn readiness_endpoints_are_absent_when_no_readiness_is_configured() {
    let running = RunningStatus::start("127.0.0.1:0", metrics_services()).expect("start");

    for path in ["/health", "/ready"] {
        let (head, _) = get(running.local_addr(), path);
        assert!(head.starts_with("HTTP/1.1 404"), "{path}:\n{head}");
    }
    running.stop();
}

/// The metrics path is a setting, so a deployment whose reverse proxy already owns `/metrics` can
/// move it. A fixed path would make that a routing conflict rather than a naming choice.
#[test]
fn the_metrics_path_is_configurable() {
    let source = FixedSource::at("/internal/counters");
    source
        .registry
        .describe("rr_test_total", volucer_metrics::Kind::Counter, "A counter");
    source.registry.counter_add("rr_test_total", &[], 1);

    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            metrics: Some(Arc::new(source)),
            ..StatusServices::default()
        },
    )
    .expect("start");

    let (head, body) = get(running.local_addr(), "/internal/counters");
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert!(body.contains("rr_test_total 1"), "{body}");

    let (head, _) = get(running.local_addr(), "/metrics");
    assert!(
        head.starts_with("HTTP/1.1 404"),
        "the default path is no longer served:\n{head}"
    );
    running.stop();
}

/// An address that is already taken fails the bind rather than reporting a port it does not hold,
/// and — the part worth pinning — the failure happens *in* `start`, before any thread exists.
#[test]
fn a_second_listener_on_the_same_address_is_an_error() {
    let running = RunningStatus::start("127.0.0.1:0", metrics_services()).expect("start");
    let address = running.local_addr().to_string();

    let second = RunningStatus::start(&address, metrics_services());
    assert!(
        second.is_err(),
        "two listeners on one address must not be possible"
    );

    running.stop();
}

/// `stop` releases the port, which is what makes the previous test's failure a bind rather than a
/// leak, and what makes a restart in a deployment work at all.
#[test]
fn stopping_releases_the_address() {
    let running = RunningStatus::start("127.0.0.1:0", metrics_services()).expect("start");
    let address = running.local_addr().to_string();
    running.stop();

    let again = RunningStatus::start(&address, metrics_services());
    assert!(
        again.is_ok(),
        "the port should be free: {}",
        again.err().map_or(String::new(), |err| err.to_string())
    );
    if let Ok(listener) = again {
        listener.stop();
    }
}

/// With no metrics and no readiness, the listener still binds and answers 404 to everything. That
/// is what a `[status]` table with neither configured would produce, and it must not be a panic on
/// the first request.
#[test]
fn an_empty_configuration_answers_404_rather_than_failing() {
    let running = RunningStatus::start("127.0.0.1:0", StatusServices::default()).expect("start");

    let (head, _) = get(running.local_addr(), "/metrics");
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    running.stop();
}

// ---------------------------------------------------------------------------------------------
// The worker-control routes
// ---------------------------------------------------------------------------------------------

/// A worker list the test controls, and a record of what was asked for.
///
/// The two methods are the whole of the surface, so a fake is honest here: what the routes can get
/// wrong is *routing* and *status-code mapping*, and neither needs a PHP process. The part that needs
/// one is `PoolLookup`'s own index arithmetic, which is tested where it lives — against real pools,
/// because a fake pool directory would agree with whatever the test believed about indices.
struct FakeControl {
    workers: Vec<volucer_server::WorkerStatus>,
    outcome: Mutex<Result<(), volucer_server::ResetRefusal>>,
    asked: Mutex<Vec<usize>>,
    /// How long a reset pretends to take, so a test can prove it did not block the listener.
    delay: Duration,
    /// What `respawn_idle` answers, and how many times it was called.
    ///
    /// The count is separate from the report because the questions are different: a report says what
    /// a sweep did, and a test that asserts "the route must not reach the pools" needs the call to
    /// have happened *at all*, which an empty report cannot distinguish from one that did nothing.
    sweep: Mutex<Vec<volucer_server::RespawnReport>>,
    sweeps: std::sync::atomic::AtomicUsize,
}

impl FakeControl {
    fn with(workers: usize, outcome: Result<(), volucer_server::ResetRefusal>) -> Self {
        FakeControl {
            workers: (0..workers)
                .map(|index| volucer_server::WorkerStatus {
                    backend: "app".to_string(),
                    index,
                    slot: index,
                    pid: 1000 + index as u32,
                    idle: index % 2 == 0,
                    served: index as u64,
                    memory_bytes: 0,
                    runtime: "8.3.31 (cli)".to_string(),
                    boot_id: 0,
                })
                .collect(),
            outcome: Mutex::new(outcome),
            asked: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
            // A complete sweep by default, so a test that only cares about the route does not have to
            // build a report.
            sweep: Mutex::new(vec![volucer_server::RespawnReport {
                backend: "app".to_string(),
                replaced: (0..workers).collect(),
                ..volucer_server::RespawnReport::default()
            }]),
            sweeps: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl WorkerControl for FakeControl {
    fn workers(&self) -> Vec<volucer_server::WorkerStatus> {
        self.workers.clone()
    }

    fn restart(&self, index: usize) -> Result<(), volucer_server::ResetRefusal> {
        self.asked.lock().expect("not poisoned").push(index);
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        self.outcome.lock().expect("not poisoned").clone()
    }

    fn respawn_idle(&self) -> Vec<volucer_server::RespawnReport> {
        self.sweeps
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.sweep.lock().expect("not poisoned").clone()
    }
}

fn worker_services(control: Arc<FakeControl>) -> StatusServices {
    StatusServices {
        workers: Some(control),
        reset_gate: Some(Arc::new(volucer_http::WorkerResetGate::open(
            WorkerGrant::ALL,
        ))),
        ..StatusServices::default()
    }
}

/// With no gate at all, **no route answers** — an ungranted method is absent, and absent is the
/// safe direction.
///
/// A `None` gate used to mean "open", which contradicted its own documentation ("`None` means the
/// gate is permanently shut") and made a listener built without one fail open. Configuring a
/// mutation route is a positive act; forgetting to is not consent.
#[test]
fn an_absent_gate_leaves_no_worker_route() {
    let control = Arc::new(FakeControl::with(1, Ok(())));
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            workers: Some(control),
            ..StatusServices::default()
        },
    )
    .expect("start");
    for (method, path) in [("GET", "/workers"), ("POST", "/workers/0/reset")] {
        let (head, _) = request(running.local_addr(), method, path);
        assert!(
            head.starts_with("HTTP/1.1 404") || head.starts_with("HTTP/1.1 405"),
            "no grant means no route, for {method} {path}:\n{head}"
        );
    }
    running.stop();
}

/// A cache control that records what it was asked, so a route test can prove the handler ran.
struct FakeCache {
    purges: Mutex<Vec<(String, bool)>>,
    tags: Mutex<Vec<Vec<String>>>,
    prefixes: Mutex<Vec<Vec<String>>>,
    clears: Mutex<usize>,
    /// Every epoch the routes asked to publish, so a test can assert the fleet was told.
    ///
    /// **The reason this exists.** `publish` has a default that does nothing, which is right for a
    /// deployment with a local epoch and wrong for a test: a route that forgot to call it at all would
    /// leave the default in place and the fleet silently uninformed. It is recorded here rather than left
    /// to the default so a missing call is a failed assertion instead of a passing no-op.
    published: Mutex<Vec<u64>>,
    /// Makes `publish` fail, for the routes that have to report a fleet they could not reach.
    publish_fails: bool,
}

impl FakeCache {
    fn new() -> Self {
        FakeCache {
            purges: Mutex::new(Vec::new()),
            tags: Mutex::new(Vec::new()),
            prefixes: Mutex::new(Vec::new()),
            clears: Mutex::new(0),
            published: Mutex::new(Vec::new()),
            publish_fails: false,
        }
    }

    /// A control whose epoch server refuses, so a route's failure path is reachable.
    fn unreachable() -> Self {
        FakeCache {
            publish_fails: true,
            ..FakeCache::new()
        }
    }

    /// The epochs published so far.
    fn published(&self) -> Vec<u64> {
        self.published.lock().expect("not poisoned").clone()
    }
}

impl volucer_http::CacheControl for FakeCache {
    fn describe(&self) -> serde_json::Value {
        serde_json::json!({ "pools": [{ "name": "default", "entries": 0 }] })
    }

    fn purge(&self, url: &str, soft: bool) -> Result<volucer_http::CacheOutcome, String> {
        self.purges
            .lock()
            .expect("not poisoned")
            .push((url.to_string(), soft));
        Ok(volucer_http::CacheOutcome {
            matched: 1,
            generation: 7,
        })
    }

    fn ban_tags(&self, tags: &[String]) -> Result<volucer_http::CacheOutcome, String> {
        self.tags.lock().expect("not poisoned").push(tags.to_vec());
        Ok(volucer_http::CacheOutcome {
            matched: 2,
            generation: 8,
        })
    }

    fn ban_prefixes(&self, prefixes: &[String]) -> Result<volucer_http::CacheOutcome, String> {
        self.prefixes
            .lock()
            .expect("not poisoned")
            .push(prefixes.to_vec());
        Ok(volucer_http::CacheOutcome {
            matched: 3,
            generation: 9,
        })
    }

    fn clear(&self) -> Result<volucer_http::CacheOutcome, String> {
        *self.clears.lock().expect("not poisoned") += 1;
        Ok(volucer_http::CacheOutcome {
            matched: 4,
            generation: 10,
        })
    }

    fn publish<'a>(
        &'a self,
        outcome: &'a volucer_http::CacheOutcome,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::result::Result<(), String>> + Send + 'a>,
    > {
        Box::pin(async move {
            if self.publish_fails {
                return Err("the epoch's server did not answer".to_string());
            }
            self.published
                .lock()
                .expect("not poisoned")
                .push(outcome.generation);
            Ok(())
        })
    }
}

/// One request with a body, for the JSON the cache routes take.
fn post_json(address: std::net::SocketAddr, path: &str, body: &str) -> (String, String) {
    let mut stream = TcpStream::connect(address).expect("connect to the listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .expect("write the request");
    stream.flush().expect("flush");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");
    let raw = String::from_utf8(raw).expect("the response is UTF-8");
    let (head, body) = raw.split_once("\r\n\r\n").expect("a header/body split");
    (head.to_string(), body.to_string())
}

/// A status listener with the cache surface and the grants a test names.
fn cache_listener(control: &Arc<FakeCache>, grant: volucer_http::CacheGrant) -> RunningStatus {
    RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            cache_control: Some(Arc::clone(control) as Arc<dyn volucer_http::CacheControl>),
            cache_gate: Some(Arc::new(volucer_http::CacheControlGate::open(grant))),
            ..StatusServices::default()
        },
    )
    .expect("start")
}

#[test]
fn a_purge_names_a_url_and_reports_what_it_touched() {
    let control = Arc::new(FakeCache::new());
    let running = cache_listener(&control, volucer_http::CacheGrant::ALL);

    let (head, body) = post_json(
        running.local_addr(),
        "/cache/purge",
        r#"{"url": "https://example.test/page"}"#,
    );
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        body.contains("\"matched\":1"),
        "the answer says how many entries were touched: {body}"
    );
    assert!(
        body.contains("\"generation\":7"),
        "and the generation, which is what correlates a purge with a refused in-flight fill: {body}"
    );
    assert!(
        !body.contains("example.test"),
        "the answer must not echo the URL back: a private listener is not a place to build a URL \
         inventory: {body}"
    );
    assert_eq!(
        control.purges.lock().expect("not poisoned").as_slice(),
        &[("https://example.test/page".to_string(), false)],
        "and the handler saw the URL and a hard mode"
    );

    // The explicit soft mode reaches the handler as soft.
    let (head, _) = post_json(
        running.local_addr(),
        "/cache/purge",
        r#"{"url": "https://example.test/page", "mode": "soft"}"#,
    );
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(
        control.purges.lock().expect("not poisoned")[1],
        ("https://example.test/page".to_string(), true)
    );

    // And a mode that is neither is refused rather than ignored, because a purge that quietly ran the
    // wrong way is the failure an operator cannot see.
    let (head, _) = post_json(
        running.local_addr(),
        "/cache/purge",
        r#"{"url": "https://example.test/page", "mode": "sometimes"}"#,
    );
    assert!(head.starts_with("HTTP/1.1 400"), "{head}");
    running.stop();
}

/// **A purge tells the fleet, and this is the test that did not exist.**
///
/// `epoch = "shared"` makes one Redis counter the fleet's invalidation watermark, and a peer only learns an
/// entry it holds was named when a purge *publishes* the generation it produced. The route called
/// `control.purge` and never `control.publish`, so the counter never moved: an operator purging one instance
/// saw `matched: 1` and every other instance kept serving the page. `publish`'s default is a no-op, so nothing
/// in this file could notice — a route that forgot the call and a deployment with a local epoch look the same.
///
/// Asserted on the recorded epochs rather than on a status code, because a route that returned `200` while
/// publishing nothing is exactly the shape of the bug.
#[test]
fn a_purge_publishes_the_generation_it_produced() {
    let control = Arc::new(FakeCache::new());
    let running = cache_listener(&control, volucer_http::CacheGrant::ALL);

    let (head, _) = post_json(
        running.local_addr(),
        "/cache/purge",
        r#"{"url": "https://example.test/page"}"#,
    );
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(
        control.published(),
        vec![7],
        "the purge's own generation has to reach the epoch's server, or a shared epoch only reaches \
         the instance that answered the request"
    );

    let (head, _) = post_json(
        running.local_addr(),
        "/cache/purge",
        r#"{"url": "https://example.test/page", "mode": "soft"}"#,
    );
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(
        control.published(),
        vec![7, 7],
        "a soft purge is a purge: the peer has to revalidate as well"
    );
    running.stop();
}

/// The same for a clear, which is the operation an operator is most likely to run from one node and
/// expect everywhere.
#[test]
fn a_clear_publishes_the_generation_it_produced() {
    let control = Arc::new(FakeCache::new());
    let running = cache_listener(&control, volucer_http::CacheGrant::ALL);

    let (head, _) = post_json(running.local_addr(), "/cache/clear", r#"{"confirm": true}"#);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(
        control.published(),
        vec![10],
        "a clear that stopped at this process would leave every peer serving what was just emptied"
    );
    running.stop();
}

/// A purge this instance applied but could not publish is reported, not presented as fleet-wide.
///
/// The distinction the answer has to carry: the entries *were* removed here, and the peers *were not* told. A
/// `200` would let a deploy script believe the fleet is consistent when one node is serving a page that was
/// named for removal.
#[test]
fn a_purge_that_cannot_reach_the_epoch_server_says_so() {
    let control = Arc::new(FakeCache::unreachable());
    let running = cache_listener(&control, volucer_http::CacheGrant::ALL);

    let (head, body) = post_json(
        running.local_addr(),
        "/cache/purge",
        r#"{"url": "https://example.test/page"}"#,
    );
    assert!(head.starts_with("HTTP/1.1 502"), "{head}");
    assert!(
        body.contains("in this process only"),
        "the answer has to say the invalidation did happen, just not everywhere: {body}"
    );
    running.stop();
}

#[test]
fn a_ban_names_a_tag_or_a_prefix_and_refuses_a_kind_it_does_not_know() {
    let control = Arc::new(FakeCache::new());
    let running = cache_listener(&control, volucer_http::CacheGrant::ALL);

    let (head, body) = post_json(
        running.local_addr(),
        "/cache/ban",
        r#"{"kind": "tag", "value": "product:7"}"#,
    );
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(body.contains("\"matched\":2"), "{body}");
    assert_eq!(
        control.tags.lock().expect("not poisoned").as_slice(),
        &[vec!["product:7".to_string()]]
    );

    // Several at once, which is what a deploy script invalidating a category and a product together
    // wants without two round trips.
    let (head, _) = post_json(
        running.local_addr(),
        "/cache/ban",
        r#"{"kind": "tag", "values": ["a", "b"]}"#,
    );
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(
        control.tags.lock().expect("not poisoned")[1],
        vec!["a".to_string(), "b".to_string()]
    );

    let (head, _) = post_json(
        running.local_addr(),
        "/cache/ban",
        r#"{"kind": "url-prefix", "value": "/products/"}"#,
    );
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(
        control.prefixes.lock().expect("not poisoned").as_slice(),
        &[vec!["/products/".to_string()]]
    );

    // An unknown kind is a 400 rather than a silent no-op: a ban that matched nothing would be
    // indistinguishable from one that matched everything the operator meant.
    let (head, _) = post_json(
        running.local_addr(),
        "/cache/ban",
        r#"{"kind": "regex", "value": ".*"}"#,
    );
    assert!(head.starts_with("HTTP/1.1 400"), "{head}");
    assert!(
        control.tags.lock().expect("not poisoned").len() == 2,
        "and no handler was reached"
    );
    running.stop();
}

/// A prefix that matches every path is `clear`, and it must cost what `clear` costs.
///
/// `"".starts_with("")` is true and so is `"/text".starts_with("/")`, so either spelling empties every pool through
/// a route that asks for no confirmation. That is not a privilege escalation — `/cache/clear` needs `cache.ban` and
/// so does this — but it is the one guardrail on this surface reachable by a request that looks harmless, and the
/// rail exists precisely so an accidental clear is not a typo away.
#[test]
fn a_ban_that_matches_every_path_must_be_confirmed_like_a_clear() {
    let control = Arc::new(FakeCache::new());
    let running = cache_listener(&control, volucer_http::CacheGrant::ALL);

    for body in [
        r#"{"kind": "url-prefix", "value": ""}"#,
        r#"{"kind": "url-prefix", "value": "/"}"#,
        // The same thing through the list spelling, which is the form a deploy script that builds its
        // selectors programmatically naturally produces.
        r#"{"kind": "url-prefix", "values": ["/products/", ""]}"#,
    ] {
        let (head, answer) = post_json(running.local_addr(), "/cache/ban", body);
        assert!(
            head.starts_with("HTTP/1.1 400"),
            "{body} must be refused without a confirmation: {head}"
        );
        assert!(answer.contains("confirm"), "{answer}");
    }
    assert!(
        control.prefixes.lock().expect("not poisoned").is_empty(),
        "and no handler was reached, so no pool was emptied"
    );

    // Stated, it runs — the capability is real and is only made deliberate.
    let (head, _) = post_json(
        running.local_addr(),
        "/cache/ban",
        r#"{"kind": "url-prefix", "value": "/", "confirm": true}"#,
    );
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(
        control.prefixes.lock().expect("not poisoned").as_slice(),
        &[vec!["/".to_string()]]
    );

    // A prefix that names a subtree is untouched by any of this, which is the case the route exists for.
    let (head, _) = post_json(
        running.local_addr(),
        "/cache/ban",
        r#"{"kind": "url-prefix", "value": "/products/"}"#,
    );
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    running.stop();
}

#[test]
fn a_clear_must_be_confirmed_and_an_ungranted_route_does_not_exist() {
    let control = Arc::new(FakeCache::new());
    let running = cache_listener(
        &control,
        volucer_http::CacheGrant {
            read: true,
            purge: true,
            ban: false,
        },
    );

    // Granted and confirmed: it runs.
    let (head, body) = post_json(running.local_addr(), "/cache/clear", r#"{"confirm": true}"#);
    assert!(
        head.starts_with("HTTP/1.1 404"),
        "a clear is granted by `cache.ban`, which this listener withheld: {head}"
    );
    assert!(
        *control.clears.lock().expect("not poisoned") == 0,
        "and the handler must not have run"
    );

    // Ungranted entirely: the whole surface is a 404, not a 403.
    let gate_closed = cache_listener(&control, volucer_http::CacheGrant::NONE);
    let (head, _) = get(gate_closed.local_addr(), "/cache");
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    gate_closed.stop();
    let _ = body;
    running.stop();
}

/// **An oversized body is refused by the reader, not after it has been buffered.**
///
/// The difference is the whole finding: a cap compared against a `Vec` that already exists bounds nothing, because the
/// allocation the bound exists to prevent has already happened. So this sends a body far over the limit and asserts
/// the answer names the bound — which is only reachable through `Limited`, since a post-hoc check would still have had
/// to read the whole thing and a `Content-Length` check would miss a chunked body, which is the shape that can arrive
/// forever.
///
/// The test is deliberately not about "does a large body fail" — a truncated JSON body fails too — but about the
/// message, because that is what distinguishes the bound being enforced from the parse failing.
#[test]
fn an_oversized_cache_operation_body_is_refused_by_the_bound_and_not_by_the_parser() {
    let control = Arc::new(FakeCache::new());
    let running = cache_listener(&control, volucer_http::CacheGrant::ALL);

    // Comfortably over 64 KiB, and valid JSON so that only the bound can refuse it.
    let padding = "x".repeat(128 * 1024);
    let body = format!(r#"{{"url": "/page", "pad": "{padding}"}}"#);
    let (head, answer) = post_json(running.local_addr(), "/cache/purge", &body);
    assert!(head.starts_with("HTTP/1.1 400"), "{head}");
    assert!(
        answer.contains("65536") && answer.contains("bound"),
        "the refusal has to name the bound, which is what says the body was never buffered: {answer}"
    );
    assert!(
        !answer.contains("not JSON"),
        "a valid body over the bound must be refused by the bound rather than reported as malformed: {answer}"
    );
    assert!(
        control.purges.lock().expect("not poisoned").is_empty(),
        "and no purge may have run"
    );

    // The same route with a body just inside the bound still works, so the check is a bound and not a wall.
    let small = format!(r#"{{"url": "/page", "pad": "{}"}}"#, "x".repeat(1024));
    let (head, _) = post_json(running.local_addr(), "/cache/purge", &small);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(
        control.purges.lock().expect("not poisoned").len(),
        1,
        "an ordinary body must still reach the handler"
    );
    running.stop();
}

#[test]
fn a_clear_without_a_confirmation_is_refused() {
    let control = Arc::new(FakeCache::new());
    let running = cache_listener(&control, volucer_http::CacheGrant::ALL);

    // An accidental clear is the most expensive mistake on this surface, so it has to be stated.
    let (head, body) = post_json(running.local_addr(), "/cache/clear", "{}");
    assert!(head.starts_with("HTTP/1.1 400"), "{head}");
    assert!(body.contains("confirm"), "{body}");
    assert_eq!(*control.clears.lock().expect("not poisoned"), 0);

    let (head, body) = post_json(running.local_addr(), "/cache/clear", r#"{"confirm": true}"#);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(body.contains("\"matched\":4"), "{body}");
    assert_eq!(*control.clears.lock().expect("not poisoned"), 1);
    running.stop();
}

#[test]
fn a_cache_surface_with_no_cache_does_not_exist() {
    // **`None` is not the same answer as "not granted"**, and neither is the same as "the route is there but empty".
    // A deployment with no `[server.cache]` must not answer `{}` to `GET /cache`: that reads as a cache holding
    // nothing rather than a deployment that caches nothing.
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            cache_control: None,
            cache_gate: Some(Arc::new(volucer_http::CacheControlGate::open(
                volucer_http::CacheGrant::ALL,
            ))),
            ..StatusServices::default()
        },
    )
    .expect("start");
    for path in ["/cache", "/cache/purge", "/cache/ban", "/cache/clear"] {
        let (head, _) = if path == "/cache" {
            get(running.local_addr(), path)
        } else {
            post_json(running.local_addr(), path, "{}")
        };
        assert!(
            head.starts_with("HTTP/1.1 404"),
            "{path} must not exist without a cache: {head}"
        );
    }
    running.stop();
}

#[test]
fn a_get_on_a_mutation_route_is_a_method_refusal_rather_than_a_missing_route() {
    let control = Arc::new(FakeCache::new());
    let running = cache_listener(&control, volucer_http::CacheGrant::ALL);
    let (head, _) = get(running.local_addr(), "/cache/purge");
    assert!(
        head.starts_with("HTTP/1.1 405"),
        "the path exists, just not for GET — which is the distinction an operator needs: {head}"
    );
    assert!(
        control.purges.lock().expect("not poisoned").is_empty(),
        "and no purge ran"
    );
    running.stop();
}

/// The cache surface is **reloadable**, in both directions, and the default purge mode moves with it.
///
/// `[status] allow` and `[server.cache.purge] soft_purge` are both read per request off the gate, so a `SIGHUP`
/// that added a grant or flipped the mode has to take effect on the next request rather than at the next restart —
/// otherwise the only way to open a route is to restart, which is the failure `WorkerResetGate` exists to avoid for
/// the workers.
///
/// The two directions are both asserted, and the ungranted answer is a 404 rather than a 403: an endpoint that
/// exists and refuses is an endpoint an attacker can enumerate.
#[test]
fn a_reload_opens_and_closes_the_cache_routes_without_a_restart() {
    let control = Arc::new(FakeCache::new());
    let gate = Arc::new(volucer_http::CacheControlGate::open(
        volucer_http::CacheSettings {
            grant: volucer_http::CacheGrant::NONE,
            soft_purge: false,
            on_roll: volucer_core::config::CacheOnRoll::None,
        },
    ));
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            cache_control: Some(Arc::clone(&control) as Arc<dyn volucer_http::CacheControl>),
            cache_gate: Some(Arc::clone(&gate)),
            ..StatusServices::default()
        },
    )
    .expect("start");

    // Nothing granted: the surface does not exist, and the route that is *not* a mutation agrees.
    let (head, _) = get(running.local_addr(), "/cache");
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    let (head, _) = post_json(
        running.local_addr(),
        "/cache/purge",
        r#"{"url": "https://example.test/page"}"#,
    );
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");

    // A reload grants the purge alone, and `soft_purge` — the half that is not a route at all.
    let previous = gate.set(volucer_http::CacheSettings {
        on_roll: volucer_core::config::CacheOnRoll::None,
        grant: volucer_http::CacheGrant {
            read: false,
            purge: true,
            ban: false,
        },
        soft_purge: true,
    });
    assert_eq!(
        previous.grant,
        volucer_http::CacheGrant::NONE,
        "set must report what it replaced, so the reloader can say whether anything changed"
    );

    let (head, _) = post_json(
        running.local_addr(),
        "/cache/purge",
        r#"{"url": "https://example.test/page"}"#,
    );
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "a granted route must answer on the very next request:\n{head}"
    );
    assert_eq!(
        control.purges.lock().expect("not poisoned").as_slice(),
        &[("https://example.test/page".to_string(), true)],
        "and an unstated mode must be the **reloaded** soft_purge, not the one the process started with"
    );
    // The grant is per route, so the routes it did not name are still absent.
    let (head, _) = get(running.local_addr(), "/cache");
    assert!(
        head.starts_with("HTTP/1.1 404"),
        "`cache.read` was not granted, so the report must stay absent: {head}"
    );

    // And closing it again is the same edit in reverse.
    let _ = gate.set(volucer_http::CacheSettings::default());
    let (head, _) = post_json(
        running.local_addr(),
        "/cache/purge",
        r#"{"url": "https://example.test/page"}"#,
    );
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    assert_eq!(
        control.purges.lock().expect("not poisoned").len(),
        1,
        "and a closed route must not reach the store"
    );
    running.stop();
}

/// An explicit mode beats the configured one in **both** directions.
///
/// The rule is "the request's mode, else the deployment's", and the half that is easy to get wrong is
/// `"mode": "hard"` beside `soft_purge = true`: written as `soft || configured` it would ask for a hard purge and
/// run a soft one, which is the failure mode nobody inspects because the purge *appears* to work — the page goes
/// stale and is refreshed, just not forgotten.
#[test]
fn an_explicit_purge_mode_overrides_the_configured_default() {
    let control = Arc::new(FakeCache::new());
    let gate = Arc::new(volucer_http::CacheControlGate::open(
        volucer_http::CacheSettings {
            grant: volucer_http::CacheGrant::ALL,
            soft_purge: true,
            on_roll: volucer_core::config::CacheOnRoll::None,
        },
    ));
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            cache_control: Some(Arc::clone(&control) as Arc<dyn volucer_http::CacheControl>),
            cache_gate: Some(Arc::clone(&gate)),
            ..StatusServices::default()
        },
    )
    .expect("start");

    for (body, want_soft) in [
        (r#"{"url": "https://example.test/a"}"#, true),
        (
            r#"{"url": "https://example.test/b", "mode": "hard"}"#,
            false,
        ),
        (r#"{"url": "https://example.test/c", "mode": "soft"}"#, true),
    ] {
        let (head, _) = post_json(running.local_addr(), "/cache/purge", body);
        assert!(head.starts_with("HTTP/1.1 200"), "{body}: {head}");
        let seen = control
            .purges
            .lock()
            .expect("not poisoned")
            .last()
            .expect("the handler ran")
            .1;
        assert_eq!(
            seen,
            want_soft,
            "with soft_purge = true, {body} must ask for {} mode",
            if want_soft { "a soft" } else { "a hard" }
        );
    }
    running.stop();
}

/// `GET /cache` answers the numbers an operator diagnoses a pool with, and **no inventory**.
///
/// The report is the only view of a running cache, so what it omits matters as much as what it has: a URL, a key or
/// a tag in this body would make an unauthenticated-by-default listener a list of everything the deployment serves.
/// What it must have is the pair that answers "is the pool the problem" — the bytes against their bound — plus the
/// eviction and refusal counters that say whether a full pool is *why* a page keeps missing.
///
/// Asserted against the real [`volucer_http::PoolCacheControl`] over a real store rather than a fake, because a fake
/// would only prove that the route re-serializes what a test told it: the fields have to come from the store.
#[test]
fn the_cache_report_answers_occupancy_and_why_a_pool_is_short_of_room() {
    // A real configuration through the real resolver, which is what `serve` does: a pool named `tenant`, one site on
    // it, and an object bound small enough that one insert is refused — the numbers have to come from a store the
    // production path built, or the test would only prove that the route re-serializes its own fixture.
    let text = r#"
[server]
http = "127.0.0.1:8080"
document_root = "."

[server.cache]
enabled = true
max_bytes = "4MiB"
max_object_bytes = "64KiB"

[server.cache.pools.tenant]
max_bytes = "1MiB"
max_object_bytes = "8KiB"

[sites.shop]
hosts = ["shop.test"]
document_root = "."
default_backend = "app"

[sites.shop.cache]
pool = "tenant"

[backends.app]
kind = "worker"
command = "php worker.php"
"#;
    let config = volucer_core::config::Config::from_toml(text).expect("parses");
    config.validate().expect("validates");
    let (_, pools) = volucer_cache::Pools::from_config(&config).expect("resolves");
    let store = pools.store("tenant").expect("the pool a site names");

    // **A refused insert, so the `refused` half of the answer is a number rather than a field no test reached.**
    // This is the reading that turns "this page keeps missing" into "this response was bigger than the pool stores".
    let oversized = volucer_cache::Entry {
        response: volucer_cache::StoredResponse {
            status: 200,
            headers: Vec::new(),
            body: bytes::Bytes::from(vec![b'x'; 8193]),
        },
        timing: volucer_cache::EntryTiming {
            stored_at: std::time::Instant::now(),
            stored_wall: std::time::SystemTime::now(),
            date: std::time::SystemTime::now(),
            age_offset: Duration::ZERO,
            purged_at: None,
        },
        metadata: volucer_cache::CachingMetadata::default(),
        lifetime: Duration::from_secs(60),
        tags: Vec::new(),
        // A locally produced entry: `insert` fills this in, and the test is about the object bound rather
        // than about invalidation.
        epoch: volucer_cache::UNSTAMPED,
    };
    let primary = volucer_cache::PrimaryKey::build(
        &volucer_cache::KeyRequest {
            site: "shop",
            scheme: "https",
            host: Some("shop.test"),
            path: "/products/7",
            query: "",
            method: volucer_cache::MethodClass::Get,
            generation: 1,
            rule: None,
        },
        &Default::default(),
    );
    let variant = volucer_cache::VariantKey::build(&primary, &[], &NoHeaders);
    assert!(
        store
            .insert(&variant, oversized, std::time::Instant::now())
            .is_err(),
        "the entry has to be refused for this test to have a refusal to report"
    );

    let control = volucer_http::PoolCacheControl::new(&pools).expect("a pool is a surface");
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            cache_control: Some(Arc::new(control) as Arc<dyn volucer_http::CacheControl>),
            cache_gate: Some(Arc::new(volucer_http::CacheControlGate::open(
                volucer_http::CacheGrant::ALL,
            ))),
            ..StatusServices::default()
        },
    )
    .expect("start");

    let (head, body) = get(running.local_addr(), "/cache");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    for required in [
        "\"name\":\"tenant\"",
        "\"max_bytes\":1048576",
        "\"max_object_bytes\":8192",
        "\"filling\":0",
        "\"full\":false",
        "\"too_large\":1",
    ] {
        assert!(
            body.contains(required),
            "the report must answer {required}, or the number it stands for reads as zero: {body}"
        );
    }
    // The inventory rule: nothing that names a page may appear, in any spelling.
    for forbidden in ["products", "shop.test", "https"] {
        assert!(
            !body.contains(forbidden),
            "the report must not be a URL inventory: {forbidden:?} appears in {body}"
        );
    }
    running.stop();
}

/// A header lookup that has none, for a variant key that varies by nothing.
struct NoHeaders;

impl volucer_core::HeaderLookup for NoHeaders {
    fn header(&self, _name: &str) -> Option<&str> {
        None
    }
}

/// The reloadable half of `[status] allow`. Both directions are asserted, and the
/// *ungranted* answer is a 404/405 rather than a 403 — the property that stops an attacker
/// enumerating the surface — so a test that only checked "not 200" would pass against a 403.
#[test]
fn a_shut_gate_removes_the_worker_routes_entirely() {
    let control = Arc::new(FakeControl::with(2, Ok(())));
    let gate = Arc::new(volucer_http::WorkerResetGate::open(WorkerGrant {
        list: true,
        reset: true,
        restart: false,
    }));
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            workers: Some(Arc::clone(&control) as Arc<dyn volucer_http::WorkerControl>),
            reset_gate: Some(Arc::clone(&gate)),
            ..StatusServices::default()
        },
    )
    .expect("start");

    // Open: the routes answer.
    let (head, _) = get(running.local_addr(), "/workers");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    // Ungranted, exactly as a reload that removed the names would.
    assert!(gate.set(WorkerGrant::NONE).any());
    let (head, _) = get(running.local_addr(), "/workers");
    assert!(
        head.starts_with("HTTP/1.1 404"),
        "an ungranted route must be a 404, not a 403 — an endpoint that exists and refuses is an \
         endpoint an attacker can enumerate:\n{head}"
    );
    let (head, _) = request(running.local_addr(), "POST", "/workers/1/reset");
    assert!(
        head.starts_with("HTTP/1.1 405") || head.starts_with("HTTP/1.1 404"),
        "and a POST to it must not reach the pool:\n{head}"
    );
    assert!(
        control.asked.lock().expect("not poisoned").is_empty(),
        "no reset may have been attempted while the route was ungranted"
    );

    // Granted again, as a reload in the other direction would.
    assert!(!gate.set(WorkerGrant::ALL).any());
    let (head, _) = get(running.local_addr(), "/workers");
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "granting the route must bring it back with no restart:\n{head}"
    );
    running.stop();
}

/// The list may be granted without the reset, which is the half that makes the grant a list.
///
/// A deployment that wants to *see* a pool should not have to arm a `POST` to do it, and the
/// refusal that protects the recycle is about the recycle alone.
#[test]
fn the_list_may_be_granted_alone() {
    let control = Arc::new(FakeControl::with(1, Ok(())));
    let gate = Arc::new(volucer_http::WorkerResetGate::open(WorkerGrant {
        list: true,
        reset: false,
        restart: false,
    }));
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            workers: Some(Arc::clone(&control) as Arc<dyn volucer_http::WorkerControl>),
            reset_gate: Some(Arc::clone(&gate)),
            ..StatusServices::default()
        },
    )
    .expect("start");

    let (head, _) = get(running.local_addr(), "/workers");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    let (head, _) = request(running.local_addr(), "POST", "/workers/0/reset");
    assert!(
        head.starts_with("HTTP/1.1 404"),
        "the reset is not granted, so its route must not exist:\n{head}"
    );
    assert!(
        control.asked.lock().expect("not poisoned").is_empty(),
        "an ungranted reset must not reach the pool"
    );
    running.stop();
}

/// `GET /workers` renders the list the pool gave, and it is the same JSON `workers.list` answers.
#[test]
fn the_worker_list_is_served_as_json() {
    let control = Arc::new(FakeControl::with(3, Ok(())));
    let running =
        RunningStatus::start("127.0.0.1:0", worker_services(Arc::clone(&control))).expect("start");

    let (head, body) = get(running.local_addr(), "/workers");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        head.to_lowercase()
            .contains("content-type: application/json"),
        "a scripted caller has to be told what it is parsing: {head}"
    );

    let list: serde_json::Value = serde_json::from_str(&body).expect("the body is JSON");
    assert_eq!(list.as_array().map(Vec::len), Some(3), "{body}");
    // The three fields a scripted caller actually keys on, and the global index is asserted because
    // that is the number `POST` takes.
    assert_eq!(list[1]["index"], 1);
    assert_eq!(list[1]["slot"], 1);
    assert_eq!(list[1]["backend"], "app");
    assert_eq!(list[2]["pid"], 1002);
    running.stop();
}

/// A successful reset is a `200` with the index it was given, and the index reached the pool.
#[test]
fn a_reset_is_a_post_to_the_index_and_answers_what_it_did() {
    let control = Arc::new(FakeControl::with(2, Ok(())));
    let running =
        RunningStatus::start("127.0.0.1:0", worker_services(Arc::clone(&control))).expect("start");

    let (head, body) = request(running.local_addr(), "POST", "/workers/1/reset");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let answer: serde_json::Value = serde_json::from_str(&body).expect("the body is JSON");
    assert_eq!(answer["restarted"], 1, "{body}");
    assert_eq!(
        control.asked.lock().expect("not poisoned").as_slice(),
        &[1],
        "the pool was asked about the index in the path, not about 0 or about the whole pool"
    );
    running.stop();
}

/// **The three refusals are three status codes, and that is the whole reason the trait returns a
/// type.** `curl -f` has to fail on the first without the caller parsing a document to find out.
#[test]
fn each_refusal_is_its_own_status_code() {
    for (refusal, expected) in [
        (
            volucer_server::ResetRefusal::NoSuchWorker {
                index: 1,
                workers: 1,
            },
            "HTTP/1.1 404",
        ),
        (
            volucer_server::ResetRefusal::Busy { index: 1 },
            "HTTP/1.1 409",
        ),
        (
            volucer_server::ResetRefusal::Failed {
                index: 1,
                reason: "php exited".to_string(),
            },
            "HTTP/1.1 500",
        ),
    ] {
        let control = Arc::new(FakeControl::with(2, Err(refusal.clone())));
        let running = RunningStatus::start("127.0.0.1:0", worker_services(control)).expect("start");

        let (head, body) = request(running.local_addr(), "POST", "/workers/1/reset");
        assert!(
            head.starts_with(expected),
            "{refusal:?} must be {expected}: {head}"
        );
        // The body explains, and it names the index the *caller* asked about rather than the pool's
        // local one — the difference is what tells an operator which worker to look at.
        let answer: serde_json::Value = serde_json::from_str(&body).expect("the body is JSON");
        assert_eq!(answer["index"], 1, "{refusal:?}: {body}");
        assert!(
            answer["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty()),
            "{refusal:?} has to say why: {body}"
        );
        running.stop();
    }
}

/// **The routes do not exist until the deployment asks for them.** This is the safety of the whole
/// feature, so it is asserted on the surface a caller sees: a `404` on the path, and a `405` on a
/// method — never a `403`, which would be an endpoint that exists and refuses, and therefore one an
/// attacker can enumerate.
#[test]
fn the_worker_routes_are_absent_when_they_are_not_configured() {
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            readiness: Some(Arc::new(Flappable {
                ready: AtomicBool::new(true),
                reasons: Vec::new(),
            })),
            ..StatusServices::default()
        },
    )
    .expect("start");

    // The rest of the listener still works, so the 404s below are about the route and not about a
    // listener that failed to start.
    let (head, _) = get(running.local_addr(), "/health");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    let (head, _) = get(running.local_addr(), "/workers");
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");

    let (head, _) = request(running.local_addr(), "POST", "/workers/0/reset");
    assert!(
        !head.starts_with("HTTP/1.1 200"),
        "an unconfigured mutation route must not answer a POST: {head}"
    );
    running.stop();
}

/// A reset that takes a while does not stop the listener answering a readiness probe.
///
/// This is the reason `restart` goes through `spawn_blocking`, and it is the failure the alternative
/// produces in production: the orchestrator's probe times out *because* an operator recycled a
/// worker, and the container leaves rotation for the duration of a PHP boot.
///
/// **The test had to be rewritten to be worth having.** The first version sent one slow reset and
/// then a probe, and it passed with `spawn_blocking` removed: the runtime had a spare thread, so an
/// inline `restart` blocked one of many and the probe ran on another. The falsification is what
/// found that, and the shape that catches it is *fill the runtime, then probe* — three blocking
/// resets against a two-thread listener leave nothing free, so an inline reset parks the probe for the
/// whole delay while a `spawn_blocking` one does not.
#[test]
fn slow_resets_do_not_block_the_readiness_probe() {
    let mut control = FakeControl::with(4, Ok(()));
    control.delay = Duration::from_millis(600);
    let control = Arc::new(control);
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            workers: Some(Arc::clone(&control) as Arc<dyn WorkerControl>),
            readiness: Some(Arc::new(Flappable {
                ready: AtomicBool::new(true),
                reasons: Vec::new(),
            })),
            reset_gate: Some(Arc::new(volucer_http::WorkerResetGate::open(
                WorkerGrant::ALL,
            ))),
            ..StatusServices::default()
        },
    )
    .expect("start");
    let address = running.local_addr();

    // Three, against a listener with two runtime threads: enough to occupy every thread an inline
    // implementation could run on, and therefore enough for the probe below to be a real question.
    let resets: Vec<_> = (0..3)
        .map(|index| {
            std::thread::spawn(move || request(address, "POST", &format!("/workers/{index}/reset")))
        })
        .collect();

    // Long enough for every reset to reach its blocking work, short enough that the assertion below
    // is about concurrency and not about the sleep finishing.
    std::thread::sleep(Duration::from_millis(150));
    let started = std::time::Instant::now();
    let (head, _) = get(address, "/ready");
    let elapsed = started.elapsed();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        elapsed < Duration::from_millis(400),
        "the probe waited {elapsed:?} behind three resets; restart is not off the runtime's thread"
    );

    for reset in resets {
        let (head, _) = reset.join().expect("the reset thread finished");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    }
    running.stop();
}

/// A mutating method on a read-only route is a `405` with an `Allow`, not the exposition.
#[test]
fn a_post_to_a_read_only_route_is_refused_with_allow() {
    let running = RunningStatus::start("127.0.0.1:0", metrics_services()).expect("start");

    let (head, body) = request(running.local_addr(), "POST", "/metrics");
    assert!(head.starts_with("HTTP/1.1 405"), "{head}");
    assert!(
        head.to_lowercase().contains("allow: get, head"),
        "a 405 has to say what it allows: {head}"
    );
    assert!(
        !body.contains("rr_test_total"),
        "the exposition must not be the body of a refused POST: {body}"
    );
    running.stop();
}

/// `GET` on the reset path is a `405`: the path is routed and the method is wrong, which is what tells
/// somebody who typed `curl` instead of `curl -XPOST` what they did.
#[test]
fn a_get_on_the_reset_path_names_the_method_rather_than_the_path() {
    let control = Arc::new(FakeControl::with(1, Ok(())));
    let running =
        RunningStatus::start("127.0.0.1:0", worker_services(Arc::clone(&control))).expect("start");

    let (head, _) = get(running.local_addr(), "/workers/0/reset");
    assert!(head.starts_with("HTTP/1.1 405"), "{head}");
    assert!(
        control.asked.lock().expect("not poisoned").is_empty(),
        "a GET must not reset anything"
    );
    running.stop();
}

/// A path that is *almost* the route is a `404`, so there is exactly one spelling of it.
#[test]
fn a_malformed_reset_path_is_not_a_route() {
    let control = Arc::new(FakeControl::with(1, Ok(())));
    let running =
        RunningStatus::start("127.0.0.1:0", worker_services(Arc::clone(&control))).expect("start");

    for path in ["/workers/0/reset/", "/workers//reset", "/workers/x/reset"] {
        let (head, _) = get(running.local_addr(), path);
        assert!(head.starts_with("HTTP/1.1 404"), "{path}: {head}");
    }
    assert!(
        control.asked.lock().expect("not poisoned").is_empty(),
        "no malformed path may reach the pool"
    );
    running.stop();
}

/// **A sweep is `200` when it finished and `202` when it did not**, and the difference is the exit
/// status a deploy script reads.
///
/// The route could have answered `200` for both and put `complete` in the body, but a pipeline that
/// shells out to `curl` reads the code and not the document — and "accepted but incomplete" is the
/// one answer it must not mistake for done, because a sweep that left a busy slot behind has not
/// deployed everything yet.
#[test]
fn a_complete_sweep_is_200_and_a_partial_one_is_202() {
    for (reports, expected) in [
        (
            vec![volucer_server::RespawnReport {
                backend: "app".to_string(),
                replaced: vec![0, 1],
                ..volucer_server::RespawnReport::default()
            }],
            "HTTP/1.1 200",
        ),
        (
            vec![volucer_server::RespawnReport {
                backend: "app".to_string(),
                replaced: vec![0],
                skipped_busy: vec![1],
                ..volucer_server::RespawnReport::default()
            }],
            "HTTP/1.1 202",
        ),
        // An unmanaged backend has nothing replaced, so it is not a finished deploy either — a
        // php-fpm pool is rolled by php-fpm, and saying 200 would tell a pipeline it was done.
        (
            vec![volucer_server::RespawnReport::unmanaged_by(
                "fpm",
                4,
                "php-fpm owns this pool",
            )],
            "HTTP/1.1 202",
        ),
    ] {
        let mut control = FakeControl::with(2, Ok(()));
        control.sweep = Mutex::new(reports.clone());
        let running =
            RunningStatus::start("127.0.0.1:0", worker_services(Arc::new(control))).expect("start");

        let (head, body) = request(running.local_addr(), "POST", "/workers/restart");
        assert!(
            head.starts_with(expected),
            "{reports:?} must be {expected}: {head}"
        );
        let answer: serde_json::Value = serde_json::from_str(&body).expect("the body is JSON");
        assert_eq!(
            answer["complete"],
            expected == "HTTP/1.1 200",
            "the body and the status must agree: {body}"
        );
        assert!(
            answer["backends"].as_array().is_some_and(|b| !b.is_empty()),
            "the per-backend report is returned, because it is what says which slot to sweep next: \
             {body}"
        );
        running.stop();
    }
}

/// **The sweep route exists only when it is granted, separately from the reset.**
///
/// The point of a third method rather than an alias: a deploy pipeline wants the sweep and has no
/// business picking a worker off by index, so granting one must not grant the other.
#[test]
fn the_sweep_route_is_granted_separately_from_the_reset() {
    let control = Arc::new(FakeControl::with(2, Ok(())));
    let gate = Arc::new(volucer_http::WorkerResetGate::open(WorkerGrant {
        list: false,
        reset: false,
        restart: true,
    }));
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            workers: Some(Arc::clone(&control) as Arc<dyn WorkerControl>),
            reset_gate: Some(Arc::clone(&gate)),
            ..StatusServices::default()
        },
    )
    .expect("start");

    // Granted: the sweep answers, and `restart` is never read as an index.
    let (head, _) = request(running.local_addr(), "POST", "/workers/restart");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        control.sweeps.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "the sweep reached the pools"
    );

    // Not granted: `reset` and `list` were never asked for, so their routes do not exist — and the
    // sweep is not an alias for the reset in either direction.
    let (head, _) = request(running.local_addr(), "POST", "/workers/0/reset");
    assert!(
        head.starts_with("HTTP/1.1 404"),
        "granting the sweep must not grant a per-worker reset: {head}"
    );
    let (head, _) = get(running.local_addr(), "/workers");
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");

    // A `GET` on the sweep path is a 405 rather than a 404: the path *is* routed, which is what
    // tells a caller who typed `curl` instead of `curl -XPOST` what they did wrong.
    let (head, _) = get(running.local_addr(), "/workers/restart");
    assert!(head.starts_with("HTTP/1.1 405"), "{head}");
    running.stop();
}

/// An ungranted sweep is a 404 on the whole gate, which is the safe direction.
#[test]
fn the_sweep_route_is_absent_until_it_is_granted() {
    let control = Arc::new(FakeControl::with(2, Ok(())));
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            workers: Some(Arc::clone(&control) as Arc<dyn WorkerControl>),
            reset_gate: Some(Arc::new(volucer_http::WorkerResetGate::open(WorkerGrant {
                list: true,
                reset: true,
                restart: false,
            }))),
            ..StatusServices::default()
        },
    )
    .expect("start");

    let (head, _) = request(running.local_addr(), "POST", "/workers/restart");
    assert!(
        head.starts_with("HTTP/1.1 404"),
        "a sweep the file did not grant must not exist, not refuse: {head}"
    );
    assert_eq!(
        control.sweeps.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "and it must not have reached the pools"
    );
    running.stop();
}

/// **A deployment with no worker pool still answers the sweep**, because a `spawn_cgi` pool and a
/// supervised `upstream` origin are both swept and neither holds a `WorkerPool`.
///
/// This is the defect the live `upstream` run found: the whole worker surface was gated on the pool
/// handle, so `POST /workers/restart` answered `405` on exactly the deployments whose code it is able
/// to roll. The list and the reset stay absent — they act on a slot by index and there is none — and
/// that difference is asserted here rather than described.
#[test]
fn a_deployment_with_no_worker_pool_still_answers_the_sweep() {
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            // `workers: None`, which is what `workers_control` returns when the dispatcher has no
            // `worker` or `attach` backend.
            workers: None,
            reset_gate: Some(Arc::new(volucer_http::WorkerResetGate::open(WorkerGrant {
                list: false,
                reset: false,
                restart: true,
            }))),
            ..StatusServices::default()
        },
    )
    .expect("start");

    let (head, body) = request(running.local_addr(), "POST", "/workers/restart");
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "an empty sweep left nothing behind, so it is complete rather than in progress: {head}"
    );
    let answer: serde_json::Value = serde_json::from_str(&body).expect("the body is JSON");
    assert_eq!(
        answer["complete"], true,
        "there is nothing to roll, so nothing is left half-rolled: {body}"
    );
    assert!(
        answer["backends"].as_array().is_some_and(|b| b.is_empty()),
        "and it says so rather than inventing a backend: {body}"
    );

    // The two routes that need a pool stay absent, and they are 404 rather than 405 for the reason
    // an ungranted route is: a path that cannot be honoured does not exist.
    let (head, _) = get(running.local_addr(), "/workers");
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    let (head, _) = request(running.local_addr(), "POST", "/workers/0/reset");
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    running.stop();
}

/// A sweep on a deployment with no pool is still ungranted when the file did not grant it.
///
/// The answer is the same one any ungranted route gives — `404` when the router knows the path but
/// not the method, `405` when the grant is absent altogether and the path never reaches the router —
/// and never a `403`. Asserting "not 200 and no `403`" is what the property actually is; pinning one
/// of the two codes would be pinning which layer happened to answer.
#[test]
fn a_sweep_with_no_pool_is_still_a_404_when_it_is_ungranted() {
    for gate in [
        WorkerGrant::NONE,
        WorkerGrant {
            list: true,
            reset: true,
            restart: false,
        },
    ] {
        let running = RunningStatus::start(
            "127.0.0.1:0",
            StatusServices {
                workers: None,
                reset_gate: Some(Arc::new(volucer_http::WorkerResetGate::open(gate))),
                ..StatusServices::default()
            },
        )
        .expect("start");

        let (head, _) = request(running.local_addr(), "POST", "/workers/restart");
        assert!(
            !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.1 202"),
            "an ungranted sweep must not have run for {gate:?}: {head}"
        );
        assert!(
            !head.starts_with("HTTP/1.1 403"),
            "an endpoint that exists and refuses is one an attacker can enumerate: {head}"
        );
        assert!(
            head.starts_with("HTTP/1.1 404") || head.starts_with("HTTP/1.1 405"),
            "{gate:?}: {head}"
        );
        running.stop();
    }
}

/// A fake `PairControl`, so the routes are tested without a dispatcher or a process.
struct FakeUpstream {
    states: Vec<volucer_server::PairState>,
    switched: std::sync::Mutex<Vec<String>>,
}

impl FakeUpstream {
    fn with(pair: bool) -> Self {
        FakeUpstream {
            states: vec![volucer_server::PairState {
                backend: "app".to_string(),
                kind: volucer_core::config::PairKind::Upstream,
                pair,
                active: volucer_core::config::PairSide::Blue,
                sides: vec![volucer_server::PairSideState {
                    side: volucer_core::config::PairSide::Blue,
                    address: "http://127.0.0.1:3000".to_string(),
                    active: true,
                    supervised: false,
                    pid: None,
                    reloads: false,
                    port: Some(3000),
                }],
            }],
            switched: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl volucer_http::PairControl for FakeUpstream {
    fn pairs(&self, kind: PairKind) -> Vec<volucer_server::PairState> {
        self.states
            .iter()
            .filter(|state| state.is(kind))
            .cloned()
            .collect()
    }

    fn switch_pair(
        &self,
        _kind: PairKind,
        _selector: &volucer_server::RespawnSelector,
    ) -> Vec<volucer_server::RespawnReport> {
        self.switched
            .lock()
            .expect("not poisoned")
            .push("app".to_string());
        Vec::new()
    }

    fn backend_names(&self) -> Vec<String> {
        vec!["app".to_string()]
    }
}

/// **The upstream routes are absent until a grant names them**, in both directions.
///
/// The same assertion the worker routes get, and the reason it is worth repeating: `upstream.switch`
/// is a mutation that moves live traffic, so an ungranted one has to be a 404 rather than a route that
/// exists and refuses. A test that only checked "not 200" would pass against a 403.
#[test]
fn the_upstream_routes_are_absent_until_they_are_granted() {
    let control = Arc::new(FakeUpstream::with(true));
    let gate = Arc::new(volucer_http::PairSwitchGate::open(
        PairKind::Upstream,
        volucer_http::PairGrant::NONE,
    ));
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            pairs: pairs_for(
                Some(Arc::clone(&control) as Arc<dyn volucer_http::PairControl>),
                Some(Arc::clone(&gate)),
            ),

            ..StatusServices::default()
        },
    )
    .expect("start");

    for (method, path) in [("GET", "/upstream"), ("POST", "/upstream/switch")] {
        let (head, _) = request(running.local_addr(), method, path);
        assert!(
            head.starts_with("HTTP/1.1 404"),
            "{method} {path} is ungranted and must be a 404, not a route that exists and refuses:\n{head}"
        );
    }

    // Granted, exactly as a reload would.
    let _ = gate.set(volucer_http::PairGrant::ALL);
    let (head, body) = get(running.local_addr(), "/upstream");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(body.contains("app"), "the report names the backend: {body}");
    assert!(body.contains("blue"), "and the side that is active: {body}");

    // Withdrawn again, which is the direction that lets an operator close a cut-over surface.
    let _ = gate.set(volucer_http::PairGrant::NONE);
    let (head, _) = request(running.local_addr(), "POST", "/upstream/switch");
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    running.stop();
}

/// A list may be granted without the switch, which is the half that makes the grant a list.
///
/// A deployment should be able to *see* its pair without arming the lever that moves traffic.
#[test]
fn the_upstream_list_may_be_granted_alone() {
    let control = Arc::new(FakeUpstream::with(true));
    let gate = Arc::new(volucer_http::PairSwitchGate::open(
        PairKind::Upstream,
        volucer_http::PairGrant {
            read: true,
            switch: false,
        },
    ));
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            pairs: pairs_for(
                Some(Arc::clone(&control) as Arc<dyn volucer_http::PairControl>),
                Some(Arc::clone(&gate)),
            ),

            ..StatusServices::default()
        },
    )
    .expect("start");

    let (head, _) = get(running.local_addr(), "/upstream");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let (head, _) = request(running.local_addr(), "POST", "/upstream/switch");
    assert!(
        head.starts_with("HTTP/1.1 404"),
        "the switch was not granted:\n{head}"
    );
    assert!(
        control.switched.lock().expect("not poisoned").is_empty(),
        "no switch may be attempted while the route is ungranted"
    );
    running.stop();
}

/// A `GET` on the switch path is a 405, because the path *is* routed — which is what tells a caller
/// who typed `curl` instead of `curl -XPOST` what they did wrong.
#[test]
fn a_get_on_the_switch_path_is_a_405() {
    let control = Arc::new(FakeUpstream::with(true));
    let gate = Arc::new(volucer_http::PairSwitchGate::open(
        PairKind::Upstream,
        volucer_http::PairGrant::ALL,
    ));
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            pairs: pairs_for(
                Some(Arc::clone(&control) as Arc<dyn volucer_http::PairControl>),
                Some(Arc::clone(&gate)),
            ),

            ..StatusServices::default()
        },
    )
    .expect("start");
    let (head, _) = get(running.local_addr(), "/upstream/switch");
    assert!(head.starts_with("HTTP/1.1 405"), "{head}");
    running.stop();
}

/// A granted route on a deployment with no `upstream` backend answers an empty list, and a switch
/// there is a 404 — "there is nothing to switch" rather than "not granted".
#[test]
fn a_granted_upstream_route_with_no_upstream_backend_answers_honestly() {
    let gate = Arc::new(volucer_http::PairSwitchGate::open(
        PairKind::Upstream,
        volucer_http::PairGrant::ALL,
    ));
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            pairs: pairs_for(None, Some(Arc::clone(&gate))),
            ..StatusServices::default()
        },
    )
    .expect("start");
    let (head, body) = get(running.local_addr(), "/upstream");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(body.contains("[]"), "no upstreams: {body}");

    let (head, body) = request(running.local_addr(), "POST", "/upstream/switch");
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    assert!(body.contains("no `upstream` backend"), "{body}");
    running.stop();
}

/// A fake control that answers for **both** kinds, so the two routes can be shown not to answer for
/// each other — which is the property a shared route handler is most likely to break.
struct FakeBoth {
    switched: Mutex<Vec<(PairKind, String)>>,
}

impl FakeBoth {
    fn new() -> Self {
        FakeBoth {
            switched: Mutex::new(Vec::new()),
        }
    }
}

impl volucer_http::PairControl for FakeBoth {
    fn pairs(&self, kind: PairKind) -> Vec<volucer_server::PairState> {
        let address = match kind {
            PairKind::Upstream => "http://127.0.0.1:3000",
            PairKind::External => "unix:/run/php/php8.3-fpm.sock",
        };
        vec![volucer_server::PairState {
            backend: match kind {
                PairKind::Upstream => "node",
                PairKind::External => "fpm",
            }
            .to_string(),
            kind,
            pair: true,
            active: volucer_core::config::PairSide::Blue,
            sides: vec![volucer_server::PairSideState {
                side: volucer_core::config::PairSide::Blue,
                address: address.to_string(),
                active: true,
                supervised: false,
                pid: None,
                reloads: false,
                port: None,
            }],
        }]
    }

    fn switch_pair(
        &self,
        kind: PairKind,
        selector: &volucer_server::RespawnSelector,
    ) -> Vec<volucer_server::RespawnReport> {
        // **Filtered by kind, as the trait requires.** A fixture that switched regardless would make
        // `/external/switch?target=node` succeed — the bug this fake exists to be able to show.
        let name = match kind {
            PairKind::Upstream => "node",
            PairKind::External => "fpm",
        };
        if !selector.selects(name, None) {
            return Vec::new();
        }
        self.switched
            .lock()
            .expect("not poisoned")
            .push((kind, name.to_string()));
        let mut report = volucer_server::RespawnReport::new(name.to_string());
        report.replaced.push(0);
        vec![report]
    }

    fn backend_names(&self) -> Vec<String> {
        vec!["node".to_string(), "fpm".to_string()]
    }
}

fn pairs_for_both(
    control: Arc<dyn volucer_http::PairControl>,
    upstream: Arc<volucer_http::PairSwitchGate>,
    external: Arc<volucer_http::PairSwitchGate>,
) -> Vec<volucer_http::PairRoutes> {
    vec![
        volucer_http::PairRoutes {
            kind: PairKind::Upstream,
            control: Some(Arc::clone(&control)),
            gate: Some(upstream),
        },
        volucer_http::PairRoutes {
            kind: PairKind::External,
            control: Some(control),
            gate: Some(external),
        },
    ]
}

/// **`/upstream` and `/external` answer for their own kind and never for each other's**, which is the
/// property a shared route handler is most likely to break.
///
/// A deployment with both kinds is the only shape that can show it: with one kind, answering for the
/// wrong one looks like answering for the right one.
#[test]
fn each_pair_route_answers_only_for_its_own_kind() {
    let control = Arc::new(FakeBoth::new());
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            pairs: pairs_for_both(
                Arc::clone(&control) as Arc<dyn volucer_http::PairControl>,
                Arc::new(volucer_http::PairSwitchGate::open(
                    PairKind::Upstream,
                    volucer_http::PairGrant::ALL,
                )),
                Arc::new(volucer_http::PairSwitchGate::open(
                    PairKind::External,
                    volucer_http::PairGrant::ALL,
                )),
            ),
            ..StatusServices::default()
        },
    )
    .expect("start");

    let (head, body) = get(running.local_addr(), "/upstream");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(body.contains("\"node\""), "the upstream is listed: {body}");
    assert!(
        !body.contains("\"fpm\""),
        "an external must not appear under /upstream: {body}"
    );

    let (head, body) = get(running.local_addr(), "/external");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(body.contains("\"fpm\""), "the external is listed: {body}");
    assert!(
        !body.contains("\"node\""),
        "an upstream must not appear under /external: {body}"
    );

    // And the switches go to their own kind.
    let (head, _body) = request(running.local_addr(), "POST", "/external/switch?target=fpm");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let switched = control.switched.lock().expect("not poisoned").clone();
    assert_eq!(switched, vec![(PairKind::External, "fpm".to_string())]);
    running.stop();
}

/// **`external.switch` opens `/external/switch` and says nothing about `/upstream`**, which is the
/// point of separate grants: arming a cut-over of your origins is not arming your php-fpm pools.
#[test]
fn the_two_kinds_are_granted_separately() {
    let control = Arc::new(FakeBoth::new());
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            pairs: pairs_for_both(
                Arc::clone(&control) as Arc<dyn volucer_http::PairControl>,
                Arc::new(volucer_http::PairSwitchGate::open(
                    PairKind::Upstream,
                    volucer_http::PairGrant::NONE,
                )),
                Arc::new(volucer_http::PairSwitchGate::open(
                    PairKind::External,
                    volucer_http::PairGrant::ALL,
                )),
            ),
            ..StatusServices::default()
        },
    )
    .expect("start");

    let (head, _) = get(running.local_addr(), "/upstream");
    assert!(
        head.starts_with("HTTP/1.1 404"),
        "an ungranted route does not exist, even when the backend does: {head}"
    );
    let (head, _) = request(running.local_addr(), "POST", "/upstream/switch");
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");

    let (head, _) = get(running.local_addr(), "/external");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let (head, _) = request(running.local_addr(), "POST", "/external/switch?target=fpm");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    let switched = control.switched.lock().expect("not poisoned").clone();
    assert_eq!(
        switched,
        vec![(PairKind::External, "fpm".to_string())],
        "no upstream switch may be attempted while its route is ungranted"
    );
    running.stop();
}

/// A `GET` on the external switch path is a 405, for the reason the upstream one is: the path *is*
/// routed, and the difference tells a caller who typed `curl` what they did wrong.
#[test]
fn a_get_on_the_external_switch_path_is_a_405() {
    let control = Arc::new(FakeBoth::new());
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            pairs: pairs_for_both(
                Arc::clone(&control) as Arc<dyn volucer_http::PairControl>,
                Arc::new(volucer_http::PairSwitchGate::open(
                    PairKind::Upstream,
                    volucer_http::PairGrant::ALL,
                )),
                Arc::new(volucer_http::PairSwitchGate::open(
                    PairKind::External,
                    volucer_http::PairGrant::ALL,
                )),
            ),
            ..StatusServices::default()
        },
    )
    .expect("start");
    let (head, _) = get(running.local_addr(), "/external/switch");
    assert!(head.starts_with("HTTP/1.1 405"), "{head}");
    running.stop();
}

/// A switch that names the wrong kind's backend is a 400 and not a silent success — the answer a
/// deploy pipeline must never get for a cut-over that touched nothing.
#[test]
fn switching_a_backend_of_the_other_kind_is_a_400() {
    let control = Arc::new(FakeBoth::new());
    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            pairs: pairs_for_both(
                Arc::clone(&control) as Arc<dyn volucer_http::PairControl>,
                Arc::new(volucer_http::PairSwitchGate::open(
                    PairKind::Upstream,
                    volucer_http::PairGrant::ALL,
                )),
                Arc::new(volucer_http::PairSwitchGate::open(
                    PairKind::External,
                    volucer_http::PairGrant::ALL,
                )),
            ),
            ..StatusServices::default()
        },
    )
    .expect("start");

    // `node` is an upstream, asked for by the external route. The route's own control filters by kind
    // and answers an empty report, which the route reads as a 400 rather than a success.
    let (head, body) = request(running.local_addr(), "POST", "/external/switch?target=node");
    assert!(head.starts_with("HTTP/1.1 400"), "{head}");
    assert!(body.contains("nothing was switched"), "{body}");
    running.stop();
}

// ---------------------------------------------------------------------------------------------
// A roll invalidating the cache
//
// The sweep is the deploy's own step, so `on_roll` and `--purge-cache` both reach the cache here. What
// these pin is that the answer says which of the three happened, because "the cache was left alone" and
// "the cache was forgotten" are indistinguishable to a client that only reads `complete`.
// ---------------------------------------------------------------------------------------------

/// A running status listener with a cache and the sweep granted.
fn sweep_listener(on_roll: volucer_core::config::CacheOnRoll) -> RunningStatus {
    let pools = volucer_cache::Pools::build(&cache_plan_with_pool(), std::iter::empty());
    let control =
        volucer_http::PoolCacheControl::new(&pools).expect("the pool exists, so the surface does");
    RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            workers: None,
            reset_gate: Some(Arc::new(volucer_http::WorkerResetGate::open(WorkerGrant {
                list: false,
                reset: false,
                restart: true,
            }))),
            cache_control: Some(Arc::new(control)),
            cache_gate: Some(Arc::new(volucer_http::CacheControlGate::open(
                volucer_http::CacheSettings {
                    grant: volucer_http::CacheGrant::ALL,
                    soft_purge: false,
                    on_roll,
                },
            ))),
            ..StatusServices::default()
        },
    )
    .expect("start")
}

/// One memory pool, so a sweep has something to invalidate.
fn cache_plan_with_pool() -> volucer_core::cache::CachePools {
    // Built through the real planner rather than a literal, so this cannot disagree with what
    // `SiteCache::from_config` produces for the same file.
    let config = volucer_core::config::Config::from_toml(
        r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
"#,
    )
    .expect("the file parses");
    volucer_core::cache::SiteCache::from_config(&config)
        .expect("the cache resolves")
        .pools()
        .clone()
}

/// `on_roll = "none"` answers `"none"` and leaves the cache alone.
#[test]
fn a_sweep_with_on_roll_none_says_it_did_nothing() {
    let running = sweep_listener(volucer_core::config::CacheOnRoll::None);
    let (head, body) = request(running.local_addr(), "POST", "/workers/restart");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let answer: serde_json::Value = serde_json::from_str(&body).expect("the body is JSON");
    assert_eq!(
        answer["cache"]["policy"], "none",
        "an operator must be able to tell that the cache was left alone rather than forgotten: {body}"
    );
    assert!(
        answer["cache"]["matched"].is_null(),
        "and nothing was counted, because nothing was done: {body}"
    );
}

/// `on_roll = "stale"` marks rather than drops, and reports how many it marked.
#[test]
fn a_sweep_with_on_roll_stale_marks_the_cache() {
    let running = sweep_listener(volucer_core::config::CacheOnRoll::Stale);
    let (head, body) = request(running.local_addr(), "POST", "/workers/restart");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let answer: serde_json::Value = serde_json::from_str(&body).expect("the body is JSON");
    assert_eq!(answer["cache"]["policy"], "stale", "{body}");
    assert!(
        answer["cache"]["generation"]
            .as_u64()
            .is_some_and(|g| g > 0),
        "a soft purge advances the generation, which is what the fleet is told: {body}"
    );
    assert_eq!(
        answer["cache"]["fleet_notified"], true,
        "a local epoch has nobody to tell, so publishing succeeds trivially: {body}"
    );
}

/// `?purge=stale` turns invalidation on for a deployment whose file says `none`.
///
/// The reason the flag exists: a site that never set `on_roll` still needs a one-off deploy that forgets what
/// the deploy made stale, without editing the file and reloading.
#[test]
fn a_requested_purge_overrides_on_roll_none() {
    let running = sweep_listener(volucer_core::config::CacheOnRoll::None);
    let (head, body) = request(running.local_addr(), "POST", "/workers/restart?purge=stale");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let answer: serde_json::Value = serde_json::from_str(&body).expect("the body is JSON");
    assert_eq!(
        answer["cache"]["policy"], "stale",
        "the query asks and the file answers `none`, so the request has to win when it asks for more: {body}"
    );
}

/// `?purge=clear` empties, and is not talked down to `stale` by a file that says `stale`.
#[test]
fn a_requested_clear_is_stronger_than_a_configured_stale() {
    let running = sweep_listener(volucer_core::config::CacheOnRoll::Stale);
    let (head, body) = request(running.local_addr(), "POST", "/workers/restart?purge=clear");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let answer: serde_json::Value = serde_json::from_str(&body).expect("the body is JSON");
    assert_eq!(
        answer["cache"]["policy"], "clear",
        "`clear` is the stronger of the two, so a request for it must not be weakened to what the file says: \
         {body}"
    );
}

/// `?purge=0` is "not asked", so a script can pass the parameter unconditionally.
#[test]
fn a_false_purge_parameter_does_not_invalidate() {
    let running = sweep_listener(volucer_core::config::CacheOnRoll::None);
    let (head, body) = request(running.local_addr(), "POST", "/workers/restart?purge=0");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let answer: serde_json::Value = serde_json::from_str(&body).expect("the body is JSON");
    assert_eq!(
        answer["cache"]["policy"], "none",
        "a computed `purge=0` must mean the same thing as no parameter at all: {body}"
    );
}

/// **The query the CLI builds reaches the route**, asserted end to end rather than by reading the code.
///
/// The flag and the route are two files apart and the parameter is assembled by string concatenation, which is
/// exactly the shape where a separator bug survives unit tests: a bare selector encodes to `""` and a targeted
/// one to `"?target=app"`, so appending `purge=` without checking for the first `?` produces a URL that looks
/// fine and a route that never sees the parameter.
#[test]
fn the_purge_parameter_the_cli_builds_is_the_one_the_route_reads() {
    // Every shape `workers_restart` can construct, including the targeted one that already has a `?`.
    for (query, expected) in [
        (None, volucer_core::config::CacheOnRoll::None),
        (Some(""), volucer_core::config::CacheOnRoll::None),
        (
            Some("?purge=stale"),
            volucer_core::config::CacheOnRoll::Stale,
        ),
        (
            Some("?purge=clear"),
            volucer_core::config::CacheOnRoll::Clear,
        ),
        // **No `target` case here.** A targeted sweep against this listener is refused with a `400`
        // ("matches no backend, and this deployment has none configured"), which is the route working
        // correctly — and it means the `&` separator a targeted sweep produces cannot be exercised from
        // here. `workers::restart_query`'s own test covers it, where the string is built.
        // The bare flag, which `default_missing_value` makes `stale`.
        (Some("?purge"), volucer_core::config::CacheOnRoll::Stale),
        (Some("?purge=1"), volucer_core::config::CacheOnRoll::Stale),
    ] {
        let running = sweep_listener(volucer_core::config::CacheOnRoll::None);
        let path = match query {
            Some(query) => format!("/workers/restart{query}"),
            None => "/workers/restart".to_string(),
        };
        let (head, body) = request(running.local_addr(), "POST", &path);
        assert!(head.starts_with("HTTP/1.1 200"), "{path}: {head} {body}");
        let answer: serde_json::Value = serde_json::from_str(&body).expect("the body is JSON");
        assert_eq!(
            answer["cache"]["policy"],
            expected.as_str(),
            "{path} must resolve to {} — the answer says which policy ran: {body}",
            expected.as_str()
        );
    }
}

// ------------------------------------------------------------ authentication and TLS
//
// `[status.basic_auth]` and `[status.tls]`: a password in front of the routes that change the
// process, and HTTPS for a listener that leaves the loopback interface. The probes stay reachable
// with `except`, which is why `paths`/`except` are the same `PathScope` the site listener uses.

/// `open sesame`, hashed at bcrypt's lowest cost so the test does not spend seconds hashing.
const STATUS_HASH: &str = "$2y$04$XtwCfHXbprk6k8smDTpjfOw09urELyo9mREJ7u8lwzi9wEKqJFrSO";
/// `alice:open sesame`
const STATUS_RIGHT: &str = "Basic YWxpY2U6b3BlbiBzZXNhbWU=";

fn status_auth(except: &[&str], attempts: u32) -> Arc<volucer_core::BasicAuth> {
    let except: Vec<String> = except.iter().map(|path| path.to_string()).collect();
    Arc::new(volucer_core::BasicAuth::new(
        "Status".to_string(),
        std::collections::BTreeMap::from([("alice".to_string(), STATUS_HASH.to_string())]),
        volucer_core::PathScope::new(&[], &except, "status.basic_auth").expect("scope"),
        volucer_core::RateLimitPolicy::new(
            volucer_core::KeyMode::Ip,
            None,
            attempts,
            Duration::from_secs(60),
            None,
            None,
        )
        .expect("policy"),
    ))
}

fn ready_services(auth: Arc<volucer_core::BasicAuth>) -> StatusServices {
    StatusServices {
        metrics: Some(Arc::new(FixedSource::at("/metrics"))),
        readiness: Some(Arc::new(Flappable {
            ready: AtomicBool::new(true),
            reasons: Vec::new(),
        })),
        auth: Some(auth),
        ..StatusServices::default()
    }
}

fn request_with_auth(
    address: std::net::SocketAddr,
    path: &str,
    authorization: Option<&str>,
) -> (String, String) {
    let mut stream = TcpStream::connect(address).expect("connect to the listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let authorization = authorization
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\n{authorization}Connection: close\r\n\r\n"
    )
    .expect("write the request");
    stream.flush().expect("flush");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");
    let raw = String::from_utf8(raw).expect("the response is UTF-8");
    let (head, body) = raw.split_once("\r\n\r\n").expect("a header/body split");
    (head.to_string(), body.to_string())
}

#[test]
fn a_password_protects_the_status_routes_and_can_leave_the_probes_open() {
    let running = RunningStatus::start(
        "127.0.0.1:0",
        ready_services(status_auth(&["/health", "/ready"], 10)),
    )
    .expect("start");

    let (head, _) = request_with_auth(running.local_addr(), "/metrics", None);
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("www-authenticate: basic realm=\"status\""),
        "the browser prompt has to carry the configured realm: {head}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "a 401 must not be cached: {head}"
    );

    let (head, _) = request_with_auth(running.local_addr(), "/metrics", Some(STATUS_RIGHT));
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    // The probes are excepted and stay open for the orchestrator.
    let (head, _) = request_with_auth(running.local_addr(), "/health", None);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    // An ungranted route is refused with the same 401, so the password gate does not reveal
    // whether the route exists.
    let (head, _) = request_with_auth(running.local_addr(), "/workers", None);
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");
}

#[test]
fn guessing_a_status_password_is_cut_off_with_a_429() {
    let running =
        RunningStatus::start("127.0.0.1:0", ready_services(status_auth(&[], 2))).expect("start");

    // `alice:a`, `alice:b`, `alice:c`
    let statuses: Vec<u16> = ["YWxpY2U6YQ==", "YWxpY2U6Yg==", "YWxpY2U6Yw=="]
        .iter()
        .map(|guess| {
            let (head, _) = request_with_auth(
                running.local_addr(),
                "/metrics",
                Some(&format!("Basic {guess}")),
            );
            head.split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .expect("a status code")
        })
        .collect();
    assert_eq!(statuses, [401, 401, 429]);

    // A fourth wrong password, well-formed this time, is still limited.
    let (head, _) = request_with_auth(running.local_addr(), "/metrics", Some("Basic YWxpY2U6ZA=="));
    assert!(head.starts_with("HTTP/1.1 429"), "{head}");
    assert!(
        head.to_ascii_lowercase().contains("retry-after:"),
        "the limiter's wait has to be stated: {head}"
    );
}

/// A synchronous TLS GET, trusting exactly `cert_der`.
fn tls_get(
    address: std::net::SocketAddr,
    path: &str,
    authorization: Option<&str>,
    cert_der: &[u8],
) -> (String, String) {
    volucer_http::tls::install_crypto_provider();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(cert_der.to_vec()))
        .expect("the fixture certificate parses");
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name =
        rustls::pki_types::ServerName::try_from("127.0.0.1".to_string()).expect("a server name");
    let connection = rustls::ClientConnection::new(Arc::new(config), name).expect("client");
    let tcp = TcpStream::connect(address).expect("connect");
    tcp.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let mut stream = rustls::StreamOwned::new(connection, tcp);
    let authorization = authorization
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{authorization}Connection: close\r\n\r\n"
    )
    .expect("write the request");
    stream.flush().expect("flush");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");
    let raw = String::from_utf8(raw).expect("the response is UTF-8");
    let (head, body) = raw.split_once("\r\n\r\n").expect("a header/body split");
    (head.to_string(), body.to_string())
}

#[test]
fn the_status_listener_serves_https_with_a_password() {
    let dir = std::env::temp_dir().join(format!(
        "volucer-status-tls-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    let generated = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()])
        .expect("generate a self-signed certificate");
    let certificate = dir.join("status.crt");
    let key = dir.join("status.key");
    std::fs::write(&certificate, generated.cert.pem()).expect("write cert");
    std::fs::write(&key, generated.key_pair.serialize_pem()).expect("write key");

    let running = RunningStatus::start(
        "127.0.0.1:0",
        StatusServices {
            tls: Some(volucer_core::config::StatusTls {
                certificate: certificate.clone(),
                key,
            }),
            ..ready_services(status_auth(&["/health"], 10))
        },
    )
    .expect("start");

    let cert_der = generated.cert.der().to_vec();
    let (head, _) = tls_get(running.local_addr(), "/health", None, &cert_der);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    let (head, _) = tls_get(running.local_addr(), "/metrics", None, &cert_der);
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");

    let (head, _) = tls_get(
        running.local_addr(),
        "/metrics",
        Some(STATUS_RIGHT),
        &cert_der,
    );
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    let _ = std::fs::remove_dir_all(&dir);
}
