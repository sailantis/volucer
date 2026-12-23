//! The loader, against a module this workspace builds.
//!
//! These tests load `volucer_module_fixture` through [`volucer_module::load`] and drive it with the
//! *safe* views ([`RequestView`], [`ResponseView`]) rather than the raw structs. That combination is
//! the point: the loader's job is to make a C ABI safe enough for a backend to use, so a test that
//! assembled raw structs by hand would be testing the escape hatch instead of the contract.
//!
//! # Why the fixture rather than the PHP module
//!
//! The ABI has two halves, written in two repositories. Testing this half against `volucer_php` would
//! make every case here depend on a PHP SDK, so it would run on the machines that build PHP and skip
//! everywhere else — and a skip in a passing run is invisible. The fixture is a real `cdylib` in this
//! workspace that implements the header with no interpreter, so all of it runs everywhere. The
//! plugin repository keeps the other half: its conformance suite loads `volucer_php` through this
//! crate, pinned to one Volucer release.
//!
//! # The fixture's configuration is process-global
//!
//! Its refusals (`VOLUCER_FIXTURE_ABI`, `VOLUCER_FIXTURE_UNLINKED`, …) are read through the
//! environment, so the cases that set one live in their own test binary rather than beside the ones
//! that need a healthy module. `tests/refusals.rs` is that binary.

use std::path::PathBuf;

use volucer_module::abi::{self, RequestView, ResponseView};
use volucer_module::{load, LoadedModule, ModuleError};

/// The fixture's file name on the current platform.
///
/// Only names this platform can actually load are considered. A workspace shared between Windows and
/// WSL leaves both `.dll` and `.so` in `target/debug`, and a list that offered the foreign name as a
/// fallback picked it and reported `LoadLibraryExW` error 193 — "not a valid Win32 application" —
/// which reads like a broken module rather than a stale file from the other platform. That is how one
/// of these tests used to skip silently, and a host must not load another platform's binary at all.
#[cfg(windows)]
const FIXTURE_NAME: &str = "volucer_module_fixture.dll";
#[cfg(target_os = "macos")]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.so";

/// Find the fixture, or say why it is not there.
fn fixture_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("VOLUCER_MODULE_FIXTURE") {
        let path = PathBuf::from(path);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(format!("{} does not exist", path.display()))
        };
    }
    let mut dir = std::env::current_exe().map_err(|err| err.to_string())?;
    dir.pop();
    if dir.file_name().is_some_and(|name| name == "deps") {
        dir.pop();
    }
    let candidate = dir.join(FIXTURE_NAME);
    if candidate.is_file() {
        Ok(candidate)
    } else {
        Err(format!(
            "no {FIXTURE_NAME} beside the test binary ({}); build -p volucer-module-fixture",
            dir.display()
        ))
    }
}

/// The fixture, loaded and started, shared by every case in this binary.
///
/// # Why one module and one owner thread
///
/// The ABI allows one engine per process and requires `start` and `stop` on the same thread. libtest
/// runs each test on a fresh thread, so a per-test start would make that thread the engine's owner and
/// then let it exit — which is exactly the failure `volucer-php-module`'s own suite hit and had to be
/// rewritten for. The engine is therefore started once, on a thread that parks for the process's life,
/// which is also the pattern a real host uses for a thread pool it does not control.
fn started_module() -> &'static LoadedModule {
    static MODULE: std::sync::OnceLock<LoadedModule> = std::sync::OnceLock::new();
    static STARTED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();

    let module = MODULE.get_or_init(|| {
        let path = fixture_path().unwrap_or_else(|reason| panic!("{reason}"));
        load(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
    });

    let outcome = STARTED.get_or_init(|| {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new()
            .name("fixture-engine-owner".to_string())
            .spawn(move || {
                let result = module.start("", None).map_err(|err| err.to_string());
                let failed = result.is_err();
                let _ = ready_tx.send(result);
                if failed {
                    return;
                }
                loop {
                    std::thread::park();
                }
            })
            .expect("spawn the engine owner thread");

        match ready_rx.recv() {
            Ok(outcome) => outcome,
            Err(_) => Err("the engine owner thread died before reporting".to_string()),
        }
    });

    if let Err(reason) = outcome {
        panic!("the fixture engine did not start: {reason}");
    }
    module
}

/// Attach the calling thread for the duration of a test.
///
/// A guard, because detaching is not optional: a thread that exits while still registered leaves the
/// engine holding a registration for memory that is about to be freed.
struct Attached<'a> {
    module: &'a LoadedModule,
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        // SAFETY: this thread attached, and detaches exactly once, here.
        unsafe { (self.module.functions().thread_detach)() };
    }
}

fn attach(module: &LoadedModule) -> Attached<'_> {
    // SAFETY: registering before the first request on this thread, as the ABI requires.
    let rc = unsafe { (module.functions().thread_attach)() };
    assert_eq!(rc, abi::OK, "vm_thread_attach: {}", module.last_error());
    Attached { module }
}

/// Run one request through the safe views.
fn run(
    module: &LoadedModule,
    script: &str,
    method: &str,
    query: &str,
    body: &[u8],
    content_type: Option<&str>,
) -> ResponseView {
    let mut builder = RequestView::builder()
        .method(method)
        .uri(script)
        .query(query)
        .body(body)
        .script(script)
        .server("REQUEST_METHOD", method)
        .server("SERVER_PROTOCOL", "HTTP/1.1");
    if let Some(content_type) = content_type {
        builder = builder.content_type(content_type);
    }
    let view = builder.build().expect("the request has no NUL");

    let mut raw = abi::AbiResponse::default();
    // SAFETY: `view` is alive for the whole call, and `raw` is a valid, zeroed response.
    let rc = unsafe { (module.functions().execute)(view.as_raw(), &mut raw) };
    assert_eq!(
        rc,
        abi::OK,
        "vm_execute failed ({rc}): {}",
        module.last_error()
    );
    // SAFETY: `execute` filled `raw`, and this is the only place it is freed.
    unsafe { ResponseView::take(module.functions(), &mut raw) }
}

// ---------------------------------------------------------------------------
// Loading: what the loader itself decides
// ---------------------------------------------------------------------------

#[test]
fn a_missing_module_names_the_path_it_could_not_open() {
    let err = load(std::path::Path::new("/nonexistent/libvolucer_php.so")).unwrap_err();
    assert!(matches!(err, ModuleError::Open { .. }), "{err:?}");
    assert!(
        err.to_string().contains("/nonexistent/libvolucer_php.so"),
        "the error must name the path, got {err}"
    );
}

#[test]
fn a_file_that_is_not_a_shared_object_is_refused_at_open() {
    let dir = std::env::temp_dir().join("volucer-module-not-a-library");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(FIXTURE_NAME);
    std::fs::write(&path, b"not an ELF or PE image").unwrap();

    let err = load(&path).unwrap_err();
    assert!(
        matches!(err, ModuleError::Open { .. }),
        "a malformed image must fail at open, got {err:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_loaded_module_reports_its_language_and_version() {
    let module = started_module();
    let identity = module.identity();
    assert_eq!(identity.language, "fixture");
    assert_eq!(identity.version, "1.0.0");
    assert!(identity.linked, "load refuses an unlinked module");
    assert!(identity.thread_safe, "load refuses a non-ZTS module");
    assert_eq!(
        identity.module_api, 20_250_925,
        "the module API must cross intact, because an extension is checked against it"
    );
    assert_eq!(identity.abi_version, abi::ABI_VERSION);
}

#[test]
fn the_loader_does_not_report_a_started_module_as_a_stub() {
    // The pair is a real distinction: `load` refuses a module with no engine, so anything this type
    // holds has one, and `is_stub` must not claim otherwise.
    assert!(!started_module().is_stub());
}

// ---------------------------------------------------------------------------
// Requests: what crosses the ABI and what comes back
// ---------------------------------------------------------------------------

#[test]
fn every_borrowed_field_of_a_request_arrives() {
    let module = started_module();
    let _attached = attach(module);

    let response = run(
        module,
        "/srv/app/index.fixture",
        "POST",
        "a=1&b=2",
        b"the body",
        Some("application/x-www-form-urlencoded"),
    );

    // The fixture echoes the request line, the script, the content type and the body, so one
    // assertion covers the borrowed-pointer contract for all of them.
    assert_eq!(response.status, 200);
    assert_eq!(
        String::from_utf8_lossy(&response.body),
        "POST /srv/app/index.fixture?a=1&b=2\n\
         /srv/app/index.fixture\n\
         content-type: application/x-www-form-urlencoded\n\
         the body"
    );
}

#[test]
fn a_request_without_a_content_type_sends_no_content_type() {
    // NULL and empty are different claims at this boundary — "no body to parse" versus an empty
    // string — so a body sent without one must not arrive as `content-type: `.
    let module = started_module();
    let _attached = attach(module);

    let response = run(module, "/srv/app/none.fixture", "GET", "", b"", None);
    let body = String::from_utf8_lossy(&response.body).into_owned();
    assert!(
        !body.contains("content-type"),
        "an absent content type must not become an empty header, got {body:?}"
    );
}

#[test]
fn repeated_response_headers_are_preserved_rather_than_joined() {
    // The claim a response type has to earn: `Set-Cookie` twice is two headers, and joining them with
    // a comma is how a session cookie gets corrupted.
    let module = started_module();
    let _attached = attach(module);

    let response = run(module, "/srv/app/headers.fixture", "GET", "", b"", None);
    let values: Vec<&str> = response
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("X-Fixture"))
        .map(|header| header.value.as_str())
        .collect();
    assert_eq!(values, vec!["alpha", "beta"]);
    assert_eq!(response.header("x-fixture"), Some("alpha"));
}

#[test]
fn a_server_entry_decides_the_status() {
    // `$_SERVER` is the only channel a host has for the CGI variables PHP needs, so an entry that
    // arrives must be one the module can read by name.
    let module = started_module();
    let _attached = attach(module);

    let view = RequestView::builder()
        .method("GET")
        .uri("/srv/app/status.fixture")
        .script("/srv/app/status.fixture")
        .server("FIXTURE_STATUS", "418")
        .build()
        .unwrap();
    let mut raw = abi::AbiResponse::default();
    // SAFETY: both outlive the call.
    let rc = unsafe { (module.functions().execute)(view.as_raw(), &mut raw) };
    assert_eq!(rc, abi::OK, "{}", module.last_error());
    // SAFETY: filled by `execute`, freed once.
    let response = unsafe { ResponseView::take(module.functions(), &mut raw) };
    assert_eq!(response.status, 418);
}

#[test]
fn the_log_and_the_fatal_flag_cross() {
    let module = started_module();
    let _attached = attach(module);

    let response = run(module, "/srv/app/fatal.fixture", "GET", "", b"", None);
    assert!(response.had_fatal, "the module said this was a fatal error");
    assert!(
        response.log.contains("fixture served"),
        "the interpreter's log lines must cross, got {:?}",
        response.log
    );
}

#[test]
fn each_outcome_arrives_as_an_outcome_and_not_as_a_failure() {
    // The split that is load-bearing: `vm_execute` returns `VM_OK` whenever a response exists, and
    // `outcome` says how the script ended. A host that treated `exit()` as a transport failure would
    // turn every `die` into a 502.
    let module = started_module();
    let _attached = attach(module);

    for (script, expected) in [
        ("/srv/app/ok.fixture", abi::OUTCOME_OK),
        ("/srv/app/exit.fixture", abi::OUTCOME_EXIT),
        ("/srv/app/bailout.fixture", abi::OUTCOME_BAILOUT),
        ("/srv/app/timeout.fixture", abi::OUTCOME_TIMEOUT),
    ] {
        let response = run(module, script, "GET", "", b"", None);
        assert_eq!(
            response.outcome, expected,
            "{script} reported the wrong outcome"
        );
    }
}

#[test]
fn a_bailouts_body_is_the_one_body_marked_untrustworthy() {
    // A truncated body delivered as though it were complete is a page that stops mid-sentence with a
    // 200 shape, so the response type has to be able to say "do not send this".
    let module = started_module();
    let _attached = attach(module);

    assert!(run(module, "/srv/app/ok.fixture", "GET", "", b"", None).body_is_trustworthy());
    assert!(run(module, "/srv/app/exit.fixture", "GET", "", b"", None).body_is_trustworthy());
    assert!(run(module, "/srv/app/timeout.fixture", "GET", "", b"", None).body_is_trustworthy());
    assert!(!run(module, "/srv/app/bailout.fixture", "GET", "", b"", None).body_is_trustworthy());
}

// ---------------------------------------------------------------------------
// Lanes and lifecycle
// ---------------------------------------------------------------------------

#[test]
fn an_unattached_thread_is_refused_by_name() {
    // Every thread that serves must register, and the loader cannot do it for them. The refusal has to
    // name the mistake rather than reporting "not started", which would send an operator to the wrong
    // conclusion.
    let module = started_module();

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let view = RequestView::builder()
                .method("GET")
                .uri("/srv/app/index.fixture")
                .script("/srv/app/index.fixture")
                .build()
                .unwrap();
            let mut raw = abi::AbiResponse::default();
            // SAFETY: both outlive the call.
            let rc = unsafe { (module.functions().execute)(view.as_raw(), &mut raw) };
            let _ = tx.send((rc, module.last_error()));
        });
    });

    let (rc, message) = rx.recv().unwrap();
    assert_eq!(rc, abi::ERR_NOT_ATTACHED, "{message}");
    assert!(
        message.contains("vm_thread_attach"),
        "the refusal must name the registration, got {message}"
    );
}

#[test]
fn lanes_run_in_parallel_through_one_module() {
    // The loader hands out plain function pointers and cannot enforce a lane count, so what this
    // proves is the property a backend relies on: N registered threads really do execute at once.
    //
    // The fixture is told to sleep inside each call, which is what makes the claim testable. Four
    // instant requests would pass just as happily behind a global lock, so a bound on wall-clock time
    // is only meaningful if each call costs something.
    let module = started_module();
    let _attached = attach(module);

    let started = std::time::Instant::now();
    let bodies: Vec<Vec<u8>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(move || {
                    // Each lane registers itself, which is the contract a backend has to honour.
                    let _lane = attach(module);
                    let view = RequestView::builder()
                        .method("GET")
                        .uri("/srv/app/lane.fixture")
                        .script("/srv/app/lane.fixture")
                        .server("FIXTURE_SLEEP_MS", "100")
                        .build()
                        .unwrap();
                    let mut raw = abi::AbiResponse::default();
                    // SAFETY: both outlive the call.
                    let rc = unsafe { (module.functions().execute)(view.as_raw(), &mut raw) };
                    assert_eq!(rc, abi::OK, "{}", module.last_error());
                    // SAFETY: filled by `execute`, freed once.
                    unsafe { ResponseView::take(module.functions(), &mut raw) }.body
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("lane"))
            .collect()
    });
    let elapsed = started.elapsed();

    assert_eq!(bodies.len(), 4);
    assert!(
        bodies.iter().all(|body| body == &bodies[0]),
        "every lane must answer for its own request"
    );
    // Four 100 ms requests on four lanes take roughly one sleep, not four. The bound is loose because
    // CI is slow; the claim is about parallelism, not about a number.
    assert!(
        elapsed < std::time::Duration::from_millis(350),
        "four lanes took {elapsed:?}, so they did not run in parallel"
    );
}

#[test]
fn a_deferred_request_stays_open_until_finished() {
    // The split lifecycle's contract: `vm_execute_deferred` returns the answer while the request is
    // still open, `vm_request_finish` closes it exactly once, and the module advertises the entry
    // points it exports. A host that replies before teardown relies on all three, and the fixture is
    // the only module that can prove the host side without a PHP engine.
    let module = started_module();
    let _attached = attach(module);

    let deferred = module
        .functions()
        .deferred
        .expect("the fixture exports the split lifecycle");
    let view = RequestView::builder()
        .method("GET")
        .uri("/srv/app/deferred.fixture")
        .script("/srv/app/deferred.fixture")
        .build()
        .unwrap();

    let mut raw = abi::AbiResponse::default();
    // SAFETY: `view` outlives the call and `raw` is a zeroed response.
    let rc = unsafe { (deferred.execute)(view.as_raw(), &mut raw) };
    assert_eq!(rc, abi::OK, "{}", module.last_error());
    let response = unsafe { ResponseView::take(module.functions(), &mut raw) };
    assert_eq!(response.status, 200);

    // While it is open, a second deferred request on the same thread is refused rather than
    // corrupting the first.
    let mut second = abi::AbiResponse::default();
    let again = unsafe { (deferred.execute)(view.as_raw(), &mut second) };
    assert_ne!(again, abi::OK, "an open request must not be re-entered");
    unsafe { (module.functions().response_free)(&mut second) };

    // SAFETY: the deferred request above is open on this thread.
    assert_eq!(
        unsafe { (deferred.finish)() },
        1,
        "finish closes the open request"
    );
    assert_eq!(unsafe { (deferred.finish)() }, 0, "finish is idempotent");
}
