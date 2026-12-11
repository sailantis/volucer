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
        .request(&request(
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
            .request(&request(script, &[]))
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
        .request(&request)
        .expect_err("no script is a refusal");
    assert!(
        error.to_string().contains("SCRIPT_FILENAME"),
        "the refusal must name the missing variable, got {error}"
    );
}

#[test]
fn lanes_serve_concurrently_rather_than_one_after_another() {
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
                        .request(&request(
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
    // The async path crosses to the blocking pool, so this proves the two paths are one implementation
    // rather than two — the same request, the same answer.
    let backend = require!("the_awaited_path_answers_the_same_request");

    let request = request("/srv/app/async.fixture", &[]);
    let sync = body(
        &backend
            .request(&request)
            .expect("the blocking path answers"),
    );
    let awaited = body(
        &backend
            .request_async(&request)
            .await
            .expect("the awaited path answers"),
    );
    assert_eq!(sync, awaited);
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
