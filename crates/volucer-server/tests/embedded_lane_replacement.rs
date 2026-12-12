//! A worker lane that ends its loop is replaced, so promised concurrency is not silently lost.
//!
//! # Why this is a test binary of its own
//!
//! Two reasons, and both are the same rule seen twice. **One engine per process**: `tests/embedded.rs`
//! and `tests/embedded_worker.rs` each start one, so a third cannot start another. And this file needs a
//! *differently configured* pool — one lane, and a fixture told to end its loop after a request — which
//! cannot share the `OnceLock` backend the other worker tests build.
//!
//! # What this proves, and what it cannot
//!
//! The fixture has no interpreter, so "the lane ended" is the fixture returning the documented
//! `0` from `take_request`, not a PHP `exit()` or a bailout. What that shares with the real case is the
//! part Volucer owns: the lane thread exits, `lanes_lost` records it, and the pool starts a successor
//! unless it is closing. What only a real engine can prove is that a rebooted lane serves a correctly
//! reset application — that is `volucer-php-plugin`'s conformance suite.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use volucer_core::config::{BackendConfig, EmbeddedLanguageConfig};
use volucer_fcgi::Request;
use volucer_server::Backend;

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

fn request(path: &str) -> Request {
    Request {
        params: vec![
            (b"REQUEST_METHOD".to_vec(), b"GET".to_vec()),
            (b"REQUEST_URI".to_vec(), path.as_bytes().to_vec()),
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

/// The per-lane counter the fixture puts in its body, so a successor can be told from its predecessor.
fn counter(body: &str) -> Option<usize> {
    body.strip_prefix("worker ")
        .and_then(|rest| rest.split(':').next())
        .and_then(|number| number.trim().parse().ok())
}

/// The one worker pool every case shares, for the same one-engine-per-process reason as the other
/// worker tests: a second `Backend` would ask the module to start a second engine and be refused.
///
/// The fixture is told to end each lane after one request, so every request in these cases exercises
/// replacement.
fn backend() -> Option<&'static Backend> {
    static BACKEND: OnceLock<Option<Backend>> = OnceLock::new();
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
            let entrypoint = std::env::temp_dir().join("volucer-lane-replacement.php");
            let text = format!(
                "module = {}\nrequest_timeout_ms = 30000\nlanes = 1\nmode = \"worker\"\nentrypoint = {}\n",
                toml_string(&path),
                toml_string(&entrypoint)
            );
            let config: EmbeddedLanguageConfig = toml::from_str(&text).expect("the table parses");
            config
                .validate("app")
                .expect("a worker backend with an entrypoint is valid");
            // Set before the engine starts, because the fixture reads it inside `vm_worker_run` on a
            // lane thread.
            std::env::set_var("VOLUCER_FIXTURE_WORKER_ENDS_AFTER", "1");
            match Backend::from_config("app", &BackendConfig::EmbeddedLanguage(config)) {
                Ok(backend) => Some(backend),
                Err(err) => panic!("{}: {err}", path.display()),
            }
        })
        .as_ref()
}

/// Serialises the cases, because they share one pool: `lanes_lost` and `live` are per-backend counters,
/// so two tests running at once would each see the other's lanes ending and neither could assert a count.
fn exclusive() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Wait until the pool reports its promised lane count again, or give up.
///
/// Replacement runs on the dying lane's own thread, so the pool is whole again *shortly after* an answer
/// arrives rather than before it. Asserting immediately would be a race; asserting never would let a
/// permanently shrunken pool pass.
fn wait_for_live(backend: &Backend, wanted: usize, within: Duration) -> usize {
    let deadline = Instant::now() + within;
    let mut live = backend.embedded_lanes_live().unwrap_or(0);
    while Instant::now() < deadline {
        live = backend.embedded_lanes_live().unwrap_or(0);
        if live == wanted {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    live
}

#[test]
fn a_lane_that_ends_its_loop_is_replaced_and_the_pool_keeps_serving() {
    let _guard = exclusive();
    // Four requests with one lane, each request ending the lane it ran on: without replacement the
    // second request would wait for a lane that no longer exists.
    let Some(backend) = backend() else {
        return;
    };

    let mut counters = Vec::new();
    for index in 0..4 {
        let response = backend
            .request(&request(&format!("/replacement-{index}")))
            .unwrap_or_else(|err| {
                panic!("request {index} must be served by a successor lane: {err:?}")
            });
        let text = body(&response);
        assert!(
            text.contains(&format!("/replacement-{index}")),
            "request {index} must come back with its own path, got {text:?}"
        );
        let counter = counter(&text).unwrap_or_else(|| panic!("no counter in {text:?}"));
        assert_eq!(
            counter, 1,
            "each request must be the first one its own lane serves, which is what proves the \
             predecessor was replaced rather than reused; got {counter} for request {index}"
        );
        counters.push(counter);
    }

    assert_eq!(counters, vec![1, 1, 1, 1]);
    let lost = backend
        .embedded_lanes_lost()
        .expect("an embedded backend reports its lost lanes");
    assert!(
        lost >= 3,
        "three lanes ended and each should be recorded as lost as well as replaced, got {lost}"
    );
    let live = wait_for_live(backend, 1, Duration::from_secs(5));
    assert_eq!(
        live, 1,
        "the pool should still have the one lane it promised, got {live}"
    );
}

#[test]
fn a_lane_is_replaced_promptly_rather_than_on_the_next_request() {
    let _guard = exclusive();
    // Replacement runs on the dying lane's own thread, so the pool is whole again before the next
    // request arrives. This asserts the successor is ready quickly rather than eventually — a pool that
    // only respawned when a request found no lane would add a cold boot to that request's latency.
    let Some(backend) = backend() else {
        return;
    };
    backend
        .request(&request("/ends-now"))
        .expect("the first request is served");
    let live = wait_for_live(backend, 1, Duration::from_secs(5));
    assert_eq!(
        live, 1,
        "the successor should be registered before the next request"
    );
}
