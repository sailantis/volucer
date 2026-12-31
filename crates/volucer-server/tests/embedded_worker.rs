//! Worker mode, driven end to end against the fixture module.
//!
//! # Why this is a test binary of its own
//!
//! **One engine per process.** `tests/embedded.rs` already starts one for its per-request cases, so a
//! worker backend cannot start a second — and that is the module's rule rather than a limitation of these
//! tests. A real deployment has the same constraint, which is why `Config` refuses two
//! `embedded_language` backends.
//!
//! # What the fixture proves, and what it cannot
//!
//! The fixture has no interpreter, so it reproduces the *host-facing* contract: a loop that pops requests
//! and answers them, a drain when the pool closes, and the outcome classification. That is the half
//! Volucer owns, and it runs on every platform with nothing installed.
//!
//! What only `volucer-php-plugin`'s conformance suite can prove is the other half — that a real PHP
//! entrypoint boots once, that request-scoped SAPI state is reset per iteration, and that an `exit()` or a
//! bailout ends the lane as documented.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use volucer_core::config::{BackendConfig, EmbeddedLanguageConfig};
use volucer_fcgi::Request;
use volucer_server::Backend;

/// The fixture's file name on the current platform.
#[cfg(windows)]
const FIXTURE_NAME: &str = "volucer_module_fixture.dll";
#[cfg(target_os = "macos")]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.so";

fn fixture_path() -> PathBuf {
    if let Some(path) = std::env::var_os("VOLUCER_MODULE_FIXTURE") {
        return PathBuf::from(path);
    }
    let mut dir = std::env::current_exe().expect("the test binary has a path");
    dir.pop();
    if dir.file_name().is_some_and(|name| name == "deps") {
        dir.pop();
    }
    dir.join(FIXTURE_NAME)
}

/// A TOML basic string, so a Windows path's backslashes survive.
fn toml_string(path: &std::path::Path) -> String {
    let mut out = String::with_capacity(path.as_os_str().len() + 2);
    out.push('"');
    for character in path.display().to_string().chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// The one worker backend every case shares, for the same one-engine-per-process reason.
fn backend() -> Option<Arc<Backend>> {
    static BACKEND: OnceLock<Option<Arc<Backend>>> = OnceLock::new();
    BACKEND
        .get_or_init(|| {
            let path = fixture_path();
            if !path.is_file() {
                eprintln!(
                    "skip: {} is missing; build -p volucer-module-fixture first",
                    path.display()
                );
                return None;
            }
            let entrypoint = std::env::temp_dir().join("volucer-worker-entrypoint.php");
            let text = format!(
                "module = {}\nrequest_timeout = \"30s\"\nlanes = 2\nmode = \"worker\"\nentrypoint = {}\n",
                toml_string(&path),
                toml_string(&entrypoint)
            );
            let config: EmbeddedLanguageConfig = toml::from_str(&text).expect("the table parses");
            match Backend::from_config("app", &BackendConfig::EmbeddedLanguage(config)) {
                Ok(backend) => Some(Arc::new(backend)),
                Err(err) => panic!("{}: {err}", path.display()),
            }
        })
        .clone()
}

macro_rules! require {
    ($name:literal) => {
        match backend() {
            Some(backend) => backend,
            None => {
                eprintln!("skip {}: no fixture module was built", $name);
                return;
            }
        }
    };
}

fn request(path: &str) -> Request {
    Request {
        params: vec![
            (b"REQUEST_METHOD".to_vec(), b"GET".to_vec()),
            (b"REQUEST_URI".to_vec(), path.as_bytes().to_vec()),
            // The fixture echoes the path it was handed. `SCRIPT_FILENAME` is present because every real
            // request carries one, but worker mode ignores it: the entrypoint is fixed by the operator.
            (b"SCRIPT_FILENAME".to_vec(), b"/srv/app/worker.php".to_vec()),
            (b"SERVER_PROTOCOL".to_vec(), b"HTTP/1.1".to_vec()),
            (b"HTTP_HOST".to_vec(), b"example.test".to_vec()),
        ],
        ..Request::default()
    }
}

fn body(response: &volucer_fcgi::Response) -> String {
    let (_, _, body) = volucer_fcgi::parse_response(&response.stdout);
    String::from_utf8_lossy(body).into_owned()
}

#[test]
fn a_worker_lane_answers_a_request_without_a_script_in_the_request() {
    let backend = require!("a_worker_lane_answers_a_request_without_a_script_in_the_request");
    let response = backend
        .request(request("/hello"))
        .expect("the worker lane answers");
    assert_eq!(volucer_fcgi::parse_response(&response.stdout).0, 200);
    let body = body(&response);
    assert!(
        body.contains("/hello"),
        "the response should echo the path it was handed, got {body:?}"
    );
}

#[test]
fn successive_requests_are_answered_by_the_same_lane() {
    // The property that distinguishes this mode from per-request: the loop survives between requests.
    //
    // The fixture's counter is **per lane**, and this pool has two, so the sequence is not monotonic —
    // measured as `[1, 5, 7, 6, 8, 7]` before this was written to assert the real property. What proves a
    // resident loop is that the counters keep *climbing*: a fresh lane per request would answer `1` every
    // time, and the maximum reached would never grow past the lane count.
    let backend = require!("successive_requests_are_answered_by_the_same_lane");
    let mut counters = Vec::new();
    for index in 0..12 {
        let response = backend
            .request(request(&format!("/page-{index}")))
            .expect("the worker lane answers");
        let body = body(&response);
        let counter = body
            .strip_prefix("worker ")
            .and_then(|rest| rest.split(':').next())
            .and_then(|number| number.parse::<usize>().ok())
            .unwrap_or_else(|| panic!("the fixture's body should carry a counter, got {body:?}"));
        counters.push(counter);
        assert!(
            body.contains(&format!("/page-{index}")),
            "request {index} must be answered with its own path, got {body:?}"
        );
    }

    let peak = counters.iter().copied().max().unwrap_or(0);
    assert!(
        peak > 2,
        "a resident loop must serve more requests per lane than there are lanes; \
         a fresh lane per request would never exceed 2. Counters were {counters:?}"
    );
}

#[test]
fn a_worker_lane_answers_concurrent_requests_in_parallel() {
    // Two lanes, so two requests that each take a moment overlap. The fixture answers instantly, so this
    // asserts the weaker property that concurrency is not *serialised*: N requests complete, none hang,
    // and the set of answers is the set of paths that were sent.
    let backend = require!("a_worker_lane_answers_concurrent_requests_in_parallel");
    let started = Instant::now();
    let handles: Vec<_> = (0..8)
        .map(|index| {
            let backend = Arc::clone(&backend);
            std::thread::spawn(move || {
                backend
                    .request(request(&format!("/concurrent-{index}")))
                    .map(|response| body(&response))
                    .expect("the worker lane answers")
            })
        })
        .collect();

    let mut answered = Vec::new();
    for (index, handle) in handles.into_iter().enumerate() {
        let body = handle.join().expect("no thread panicked");
        assert!(
            body.contains(&format!("/concurrent-{index}")),
            "each response must carry its own request's path, got {body:?}"
        );
        answered.push(body);
    }

    assert_eq!(answered.len(), 8);
    // A generous bound: this is a liveness assertion, not a timing one. A serialised implementation would
    // still finish well within it, so a tight number here would be a flaky test rather than a stronger one.
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "eight concurrent worker requests took {:?}",
        started.elapsed()
    );
}

#[test]
fn the_backend_reports_application_scope_for_worker_mode() {
    let backend = require!("the_backend_reports_application_scope_for_worker_mode");
    // Read back through the backend rather than the config, so this asserts the wiring and not just the
    // table: `check` prints what the backend says, and a per-request scope here would tell an operator
    // their application state is cleared for them when it is not.
    assert!(
        !backend.resets_per_request(),
        "worker mode must not claim it resets state per request"
    );
}

#[test]
fn a_streamed_request_body_is_pulled_in_chunks() {
    let backend = require!("a_streamed_request_body_is_pulled_in_chunks");
    assert!(
        backend.streams_request_bodies(),
        "a module advertising the capability must be treated as streaming"
    );
    let mut chunks = vec![b"hello ".to_vec(), b"world".to_vec()].into_iter();
    let source = Box::new(move || Ok(chunks.next()));
    let response = backend
        .request_streaming(&request("/body.fixture"), source)
        .expect("the worker lane answers");
    let body = body(&response);
    assert!(
        body.contains("hello world"),
        "the body pulled through read_body must reach the module, got {body:?}"
    );
}

#[test]
fn a_streamed_response_is_relayed_chunk_by_chunk() {
    let backend = require!("a_streamed_response_is_relayed_chunk_by_chunk");
    let delivery = backend
        .request_relayed(
            &request("/stream.fixture"),
            1024,
            volucer_fcgi::Relay::above_budget(),
        )
        .expect("the worker lane answers");
    let volucer_server::Delivery::Relayed(mut relayed) = delivery else {
        panic!("an accepted stream must be relayed");
    };
    let mut body = Vec::new();
    while let Some(chunk) = futures::executor::block_on(relayed.body.recv()) {
        body.extend_from_slice(&chunk);
    }
    assert_eq!(body, b"alpha-beta-gamma");
    assert!(relayed.finished(), "a complete stream must report finished");
}

#[test]
fn a_truncated_stream_is_flagged_unfinished() {
    let backend = require!("a_truncated_stream_is_flagged_unfinished");
    let delivery = backend
        .request_relayed(
            &request("/truncate.fixture"),
            1024,
            volucer_fcgi::Relay::above_budget(),
        )
        .expect("the worker lane answers");
    let volucer_server::Delivery::Relayed(mut relayed) = delivery else {
        panic!("an accepted stream must be relayed");
    };
    while futures::executor::block_on(relayed.body.recv()).is_some() {}
    assert!(
        !relayed.finished(),
        "a stream ended with complete = 0 must report unfinished"
    );
}

#[test]
fn relay_never_buffers_a_streamed_response() {
    let backend = require!("relay_never_buffers_a_streamed_response");
    let delivery = backend
        .request_relayed(
            &request("/stream.fixture"),
            1024,
            volucer_fcgi::Relay::never(),
        )
        .expect("the worker lane answers");
    let volucer_server::Delivery::Buffered(response) = delivery else {
        panic!("relay never must buffer the stream");
    };
    assert_eq!(body(&response), "alpha-beta-gamma");
}
