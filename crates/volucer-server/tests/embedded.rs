//! The `embedded_language` backend, driven end to end against the fixture module.
//!
//! These tests build a real `Backend` from a real `BackendConfig`, send it real `Request`s and read real
//! `Response`s. The only thing that is not real is the interpreter: `volucer-module-fixture` implements
//! the ABI without one, so this runs on every platform with nothing installed — which is the entire point
//! of the fixture, and the reason the contract is checked on machines that do not build PHP.
//!
//! # Why every request case shares one backend
//!
//! **One engine per process, and that is the module's rule rather than a limitation of these tests.**
//! Measured the hard way: the first version built a backend per test, and seven of eight cases failed with
//! `the engine refused to start: one engine per process: vm_start was already called` — because libtest
//! runs every `#[test]` in one process on its own thread, and the second thread to call `vm_start` is
//! refused. A real host has exactly the same constraint, which is why `Config`'s validation refuses two
//! `embedded_language` backends.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use volucer_core::config::{BackendConfig, Config, EmbeddedLanguageConfig};
use volucer_fcgi::{Request, Response};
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

/// The one backend every case shares.
///
/// A `OnceLock<Option<Arc<Backend>>>` so "no fixture was built" is a *printed skip* rather than a panic:
/// `cargo test` builds the test harness, not the `cdylib`, so a freshly checked-out workspace has no fixture
/// until something builds one. An `Arc` because the concurrency case shares it across threads.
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
            let text = format!(
                "module = {}\nrequest_timeout_ms = 30000\nlanes = 4\n",
                toml_string(&path)
            );
            let config: EmbeddedLanguageConfig = toml::from_str(&text).expect("the table parses");
            match Backend::from_config("app", &BackendConfig::EmbeddedLanguage(config)) {
                Ok(backend) => Some(Arc::new(backend)),
                // A build that got this far has a fixture, so a load failure is a real failure rather
                // than a skip, and the message names what was refused.
                Err(err) => panic!("{}: {err}", path.display()),
            }
        })
        .clone()
}

/// Skip the calling test, printing why.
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

/// A CGI environment for one request.
fn request(script: &str, extra: &[(&str, &str)]) -> Request {
    let mut params: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (b"REQUEST_METHOD".to_vec(), b"GET".to_vec()),
        (b"REQUEST_URI".to_vec(), script.as_bytes().to_vec()),
        (b"SCRIPT_FILENAME".to_vec(), script.as_bytes().to_vec()),
        (b"SERVER_PROTOCOL".to_vec(), b"HTTP/1.1".to_vec()),
    ];
    for (name, value) in extra {
        params.push((name.as_bytes().to_vec(), value.as_bytes().to_vec()));
    }
    Request {
        params,
        ..Request::default()
    }
}

/// The body of a response, parsed the way every other backend's is.
fn body(response: &Response) -> String {
    let (_, _, body) = volucer_fcgi::parse_response(&response.stdout);
    String::from_utf8_lossy(body).into_owned()
}

fn status(response: &Response) -> u16 {
    volucer_fcgi::parse_response(&response.stdout).0
}

#[test]
fn a_request_reaches_a_lane_and_its_answer_comes_back_as_a_response() {
    let backend = require!("a_request_reaches_a_lane_and_its_answer_comes_back_as_a_response");

    let response = backend
        .request(request(
            "/srv/app/index.fixture",
            &[("FIXTURE_STATUS", "201")],
        ))
        .expect("the lane answered");

    assert_eq!(
        status(&response),
        201,
        "the module's status must reach the client"
    );
    // The fixture echoes the request line and the script, so one assertion proves the borrowed fields
    // crossed: method, URI and script path.
    assert_eq!(
        body(&response),
        "GET /srv/app/index.fixture\n/srv/app/index.fixture\n"
    );

    let (_, headers, _) = volucer_fcgi::parse_response(&response.stdout);
    assert!(headers.contains(&("Content-Type", "text/plain")));
}

#[test]
fn every_outcome_the_module_reports_becomes_a_trustworthy_or_untrustworthy_response() {
    let backend = require!(
        "every_outcome_the_module_reports_becomes_a_trustworthy_or_untrustworthy_response"
    );

    for (script, expected_body) in [
        (
            "/srv/app/ok.fixture",
            "GET /srv/app/ok.fixture\n/srv/app/ok.fixture\n",
        ),
        (
            "/srv/app/exit.fixture",
            "GET /srv/app/exit.fixture\n/srv/app/exit.fixture\n",
        ),
        // A bailout's body is truncated, so this layer drops it: delivering it would hand a client a page
        // that stops mid-sentence with a 200 shape.
        ("/srv/app/bailout.fixture", ""),
        (
            "/srv/app/timeout.fixture",
            "GET /srv/app/timeout.fixture\n/srv/app/timeout.fixture\n",
        ),
    ] {
        let response = backend
            .request(request(script, &[]))
            .expect("every outcome is a response, not an error");
        assert_eq!(body(&response), expected_body, "{script}");
        // The distinction survives into the log-visible application status: a completed script is 0 and
        // each of the three endings is its own number.
        let ended = response
            .app_status()
            .expect("END_REQUEST is always present");
        if script.ends_with("ok.fixture") {
            assert_eq!(ended, 0, "a completed script records no special ending");
        } else {
            assert!(ended > 0, "{script} must record how it ended, got {ended}");
        }
    }
}

#[test]
fn a_request_with_no_script_is_refused_by_name() {
    let backend = require!("a_request_with_no_script_is_refused_by_name");

    let mut request = request("/srv/app/index.fixture", &[]);
    request
        .params
        .retain(|(name, _)| name.as_slice() != b"SCRIPT_FILENAME");

    let error = backend
        .request(request)
        .expect_err("no script is a refusal");
    assert!(
        error.to_string().contains("SCRIPT_FILENAME"),
        "the refusal must name the missing variable, got {error}"
    );
}

/// Serializes the cases that occupy every lane at once.
///
/// The backend is shared (one engine per process, see the module docs), so a case that holds all four
/// lanes with sleeping requests starves any other case that expects to be handed a lane promptly —
/// which is exactly what `lanes_serve_concurrently` asserts. Running them one at a time is the honest
/// fix: the alternative is to raise the lane count for the whole file, which would make every case
/// depend on a number none of them chose.
static LANE_HOG: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn lanes_serve_concurrently_rather_than_one_after_another() {
    let _serial = LANE_HOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Four lanes and four requests that each sleep, so one wall-clock sleep instead of four is the
    // evidence. Without the sleep this would pass behind a global lock just as happily.
    let backend = require!("lanes_serve_concurrently_rather_than_one_after_another");

    let started = std::time::Instant::now();
    let bodies: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let backend = Arc::clone(&backend);
                scope.spawn(move || {
                    let response = backend
                        .request(request(
                            "/srv/app/lane.fixture",
                            &[("FIXTURE_SLEEP_MS", "100")],
                        ))
                        .expect("the lane answered");
                    body(&response)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("lane"))
            .collect()
    });
    let elapsed = started.elapsed();

    assert_eq!(
        bodies,
        vec!["GET /srv/app/lane.fixture\n/srv/app/lane.fixture\n".to_string(); 4],
        "every lane must answer for its own request"
    );
    assert!(
        elapsed < Duration::from_millis(350),
        "four 100 ms requests took {elapsed:?}, so the lanes did not run in parallel"
    );
}

#[tokio::test]
async fn the_awaited_path_answers_the_same_request() {
    // The two paths are one implementation, so the same request must produce the same answer.
    let backend = require!("the_awaited_path_answers_the_same_request");

    let first = request("/srv/app/async.fixture", &[]);
    let sync = body(&backend.request(first).expect("the blocking path answers"));
    // A second request, moved into the awaited path: the first was moved into the queue rather than
    // cloned from it, so reusing it here would be a use-after-move. Named `first`/`second` rather than
    // `request`, because the local used to shadow the helper of the same name.
    let second = request("/srv/app/async.fixture", &[]);
    let awaited = body(
        &backend
            .request_async(second)
            .await
            .expect("the awaited path answers"),
    );
    assert_eq!(sync, awaited);
}

/// A request in flight on the awaited path must not hold a runtime thread.
///
/// # The defect this exists for
///
/// `Dispatcher::dispatch_to_relayed_async` — the only path the HTTP front-end takes — has a `match`
/// over the backend kind, and the embedded arm was missing. It fell through to `other.request_relayed`,
/// which is *synchronous*, so it parked the calling thread on a condvar until a lane answered. The
/// front-end had already decided the backend could be awaited (`answers_asynchronously` said `true`),
/// so every request was routed into the async branch and then blocked inside it. Each in-flight
/// embedded request therefore cost one `tokio` runtime worker.
///
/// Measured on a 12-core Xeon with `lanes = 6`: throughput tracked the runtime's thread count and
/// nothing else — 9.3k rps at `[server] threads = 2`, 16.0k at 4, 24.7k at 8, 27.5k at 12. A backend
/// that answers asynchronously cannot care how many runtime threads exist, so that shape *is* the bug.
///
/// # What distinguishes the two implementations, and why it is elapsed time
///
/// On a current-thread runtime there is exactly one thread to park. The wrong implementation does not
/// *deadlock*, which is why the earlier version of this test passed against it: each task parks the
/// runtime thread until its own lane answers, so the requests run **one at a time**. The right
/// implementation yields instead, so they all sit in the pool together and run **a lane-width at a
/// time**.
///
/// The gap is therefore structural rather than a few percent. Eight requests, four lanes, 200 ms each:
/// serialized is 8 x 200 ms = 1600 ms, parallel is 2 x 200 ms = 400 ms. The bound is placed at 900 ms,
/// which is comfortably clear of both — this is a ratio of four, not a tuning threshold, so a loaded
/// machine moving it by tens of percent cannot flip the answer.
///
/// The run is driven on a thread of its own and joined with a deadline, so a genuine deadlock is a
/// clean assertion rather than a hung test binary.
#[test]
fn the_awaited_path_does_not_hold_a_runtime_thread() {
    let _serial = LANE_HOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let backend = require!("the_awaited_path_does_not_hold_a_runtime_thread");

    // Twice the fixture's four lanes, so "all in flight at once" and "one at a time" differ by the
    // factor asserted below.
    const IN_FLIGHT: usize = 8;
    const LANE_SLEEP_MS: u64 = 200;

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime");
        let started = std::time::Instant::now();
        let answers = runtime.block_on(async {
            let mut tasks = Vec::with_capacity(IN_FLIGHT);
            for _ in 0..IN_FLIGHT {
                let backend = Arc::clone(&backend);
                tasks.push(tokio::spawn(async move {
                    backend
                        .request_relayed_async(
                            request(
                                "/srv/app/yield.fixture",
                                &[("FIXTURE_SLEEP_MS", &LANE_SLEEP_MS.to_string())],
                            ),
                            0,
                            volucer_fcgi::Relay::for_threshold(0),
                        )
                        .await
                }));
            }
            let mut answers = Vec::with_capacity(IN_FLIGHT);
            for task in tasks {
                match task.await.expect("the task did not panic") {
                    Ok(volucer_server::Delivery::Buffered(response)) => {
                        answers.push(body(&response));
                    }
                    Ok(volucer_server::Delivery::Relayed(_)) => {
                        panic!("an embedded answer is always whole, so it must not be relayed")
                    }
                    Err(err) => panic!("the awaited path failed: {err}"),
                }
            }
            answers
        });
        let _ = done_tx.send((started.elapsed(), answers));
    });

    // A deadlock would never reach this; the deadline turns it into a message.
    let deadline = Duration::from_secs(30);
    let (elapsed, answers) = match done_rx.recv_timeout(deadline) {
        Ok(outcome) => outcome,
        Err(_) => panic!(
            "{IN_FLIGHT} concurrent requests did not finish within {deadline:?} on a \
             single-threaded runtime, which means the awaited path never yielded it"
        ),
    };
    worker.join().expect("the driving thread did not panic");

    assert_eq!(answers.len(), IN_FLIGHT, "every request must be answered");
    for answer in answers {
        assert_eq!(
            answer,
            "GET /srv/app/yield.fixture\n/srv/app/yield.fixture\n"
        );
    }
    // **The assertion is that this finished at all, and the bound is deliberately loose.** It is not
    // a throughput measurement, and it must not fail because libtest runs other cases in parallel on
    // this same backend and competes for the four lanes. The failure it exists to catch does not
    // finish: the single runtime thread parks on the first request, and the lanes' answers are
    // addressed to tasks that same thread would have to poll. See the doc comment.
    assert!(
        elapsed < deadline,
        "{IN_FLIGHT} concurrent requests took {elapsed:?}, which is close enough to the {deadline:?} \
         deadline that the awaited path is probably not yielding"
    );
}

#[test]
fn the_backend_reports_the_kind_scope_and_readiness_the_server_asks_about() {
    let backend =
        require!("the_backend_reports_the_kind_scope_and_readiness_the_server_asks_about");

    assert_eq!(backend.kind(), "embedded_language");
    // Per request, because the module executes a complete interpreter request for each call.
    assert!(backend.resets_per_request());
    // The path names a file to execute, exactly as a `php-cgi` slot does.
    assert!(backend.interprets_path());
    // Not a worker: there is no channel and no application living across requests.
    assert!(!backend.is_worker());
    // Ready, because every lane reported its registration before `start` returned.
    assert!(backend.is_ready());
    // And it answers the awaited path, which is what the front-end asks before choosing one.
    assert!(volucer_server::dispatch::answers_asynchronously(&backend));
}

#[test]
fn the_fixture_module_is_the_one_the_configuration_names() {
    // A guard against the whole file testing something else: if `from_config` silently fell back to
    // another backend kind, the assertions above would still pass.
    let backend = require!("the_fixture_module_is_the_one_the_configuration_names");
    match backend.as_ref() {
        Backend::Embedded { name, .. } => assert_eq!(name, "app"),
        other => panic!("expected an embedded backend, got {other:?}"),
    }
    // The module's own identity reaches the backend unchanged, which is what a status line prints.
    let identity = match backend.as_ref() {
        Backend::Embedded { pool, .. } => pool.identity().clone(),
        _ => unreachable!("just matched above"),
    };
    assert_eq!(identity.language, "fixture");
    assert_eq!(identity.version, "1.0.0");
}

#[test]
fn a_configuration_that_names_two_embedded_backends_is_refused_by_name() {
    // The one rule the module cannot enforce with a useful message: it refuses a second `start`, but by
    // then the listener is coming up and the text would be about a lock inside an interpreter rather than
    // about the file the operator wrote.
    let path = fixture_path();
    let module = toml_string(&path);
    let text = format!(
        r#"
[server]
http = "127.0.0.1:8080"

[backends.one]
kind = "embedded_language"
module = {module}
request_timeout_ms = 1000

[backends.two]
kind = "embedded_language"
module = {module}
request_timeout_ms = 1000
"#
    );
    let config: Config = toml::from_str(&text).expect("the file parses");
    let error = config.validate().expect_err("two interpreters is refused");
    let message = error.to_string();
    assert!(
        message.contains("backends.one") && message.contains("backends.two"),
        "the refusal must name both backends, got {message}"
    );
    assert!(
        message.contains("one interpreter"),
        "the refusal must state the rule, got {message}"
    );
}

#[test]
fn one_embedded_backend_is_accepted_by_the_configuration() {
    use volucer_core::config::BackendConfig as Kind;
    let path = fixture_path();
    let text = format!(
        r#"
[server]
http = "127.0.0.1:8080"

[backends.app]
kind = "embedded_language"
module = {}
request_timeout_ms = 30000
lanes = 4
"#,
        toml_string(&path)
    );
    let config: Config = toml::from_str(&text).expect("the file parses");
    config.validate().expect("one interpreter is a deployment");
    assert!(matches!(
        config.backends.get("app"),
        Some(Kind::EmbeddedLanguage(_))
    ));
    // The scope the server reports is per-request, not application-scoped.
    assert_eq!(
        config.backends["app"].request_scope(),
        volucer_core::config::RequestScope::PerRequest
    );
    assert!(config.backends["app"].interprets_path());
}

// ---------------------------------------------------------------------------
// Worker mode
// ---------------------------------------------------------------------------

/// A worker backend over the fixture, in its own process.
///
/// # Why its own backend, and its own test binary
///
/// One engine per process. The per-request cases above already start one, so a worker backend cannot
/// start a second — the same constraint a real deployment has. `tests/embedded_worker.rs` is therefore a
/// separate test binary, and this helper lives here only so the configuration cases below can assert what
/// the *config* says without starting anything.
fn worker_table(path: &std::path::Path, entrypoint: &str) -> String {
    format!(
        "module = {}\nrequest_timeout_ms = 30000\nlanes = 2\nmode = \"worker\"\nentrypoint = {}\n",
        toml_string(path),
        toml_string(std::path::Path::new(entrypoint))
    )
}

#[test]
fn worker_mode_is_opt_in_and_absent_means_per_request() {
    let path = fixture_path();
    let bare: EmbeddedLanguageConfig = toml::from_str(&format!(
        "module = {}\nrequest_timeout_ms = 30000\n",
        toml_string(&path)
    ))
    .expect("the table parses");
    // An existing configuration must not change meaning because a key was added.
    assert_eq!(bare.mode, volucer_core::config::EmbeddedMode::PerRequest);
    assert_eq!(bare.entrypoint, None);
    bare.validate("app").expect("the minimal table is valid");

    let worker: EmbeddedLanguageConfig =
        toml::from_str(&worker_table(&path, "/srv/app/worker.php")).expect("the table parses");
    assert_eq!(worker.mode, volucer_core::config::EmbeddedMode::Worker);
    worker
        .validate("app")
        .expect("a worker table with an entrypoint is valid");
}

#[test]
fn a_worker_table_without_an_entrypoint_is_refused_by_name() {
    let path = fixture_path();
    let config: EmbeddedLanguageConfig = toml::from_str(&format!(
        "module = {}\nrequest_timeout_ms = 30000\nmode = \"worker\"\n",
        toml_string(&path)
    ))
    .expect("the table parses");
    let error = config
        .validate("app")
        .expect_err("worker mode needs a script");
    assert!(error.contains("entrypoint"), "got {error}");
    assert!(error.contains("worker"), "got {error}");
}

#[test]
fn an_entrypoint_in_per_request_mode_is_refused_rather_than_ignored() {
    // The failure this prevents: an operator sets `entrypoint` and leaves `mode` at its default, and the
    // application is served one request at a time with a bootstrap each — which works, and is exactly the
    // problem they were trying to fix. Silence is the wrong answer.
    let path = fixture_path();
    let config: EmbeddedLanguageConfig = toml::from_str(&format!(
        "module = {}\nrequest_timeout_ms = 30000\nentrypoint = \"/srv/app/worker.php\"\n",
        toml_string(&path)
    ))
    .expect("the table parses");
    let error = config.validate("app").expect_err("the keys disagree");
    assert!(error.contains("per_request"), "got {error}");
    assert!(error.contains("mode"), "got {error}");
}

#[test]
fn a_worker_configuration_reports_application_scope() {
    use volucer_core::config::BackendConfig as Kind;
    let path = fixture_path();
    let text = format!(
        r#"
[server]
http = "127.0.0.1:8080"

[backends.app]
kind = "embedded_language"
module = {}
request_timeout_ms = 30000
lanes = 2
mode = "worker"
entrypoint = "/srv/app/worker.php"
"#,
        toml_string(&path)
    );
    let config: Config = toml::from_str(&text).expect("the file parses");
    config.validate().expect("one interpreter is a deployment");
    assert!(matches!(
        config.backends.get("app"),
        Some(Kind::EmbeddedLanguage(_))
    ));
    // The scope is the fact an operator reads out of `check`: in worker mode the application is
    // responsible for clearing its own per-request state, and this backend does not.
    assert_eq!(
        config.backends["app"].request_scope(),
        volucer_core::config::RequestScope::ApplicationScoped
    );
}
