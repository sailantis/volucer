//! A crashing interpreter takes the listener with it, which is the trade this backend documents.
//!
//! # Why this test is about a crash rather than about an error
//!
//! Every other backend here can lose a process and keep serving: a `worker` slot dies and the pool
//! replaces it, an `attach` child dies and the supervisor restarts it, an `upstream` origin goes away
//! and the answer is a 502. An `embedded_language` backend cannot do any of those, because the
//! interpreter is *in* the listener's address space. A native extension that segfaults, calls
//! `abort()` or corrupts the heap kills the server, and recovery is the service manager's.
//!
//! That is stated in three places an operator reads — the configuration module's own docs,
//! `volucer check`'s warning, and the backend documentation — and until this file existed **no test
//! could fail if it stopped being true.** A claim that a design trades isolation for throughput is
//! the claim most worth pinning, because the plausible failure is not "the crash stopped crashing"
//! but "somebody added a `catch_unwind` at the ABI boundary and the warning became a lie".
//!
//! # Why a real process
//!
//! The assertion is about the lifecycle of a process, so it cannot be made in one. A test that drove
//! the pool in-process would have to catch something uncatchable, or would abort the test runner.
//! So this spawns `volucer serve` and reads what happened to it: the exit status for the signal, and
//! the absence of a response for the request that never returned.
//!
//! # What it does not prove
//!
//! That PHP itself crashes the same way. The fixture has no interpreter, so `crash.fixture` is it
//! calling `abort()` at the point where a real module would be returning from a native extension.
//! What that shares with the real case is the part Volucer owns: the crash happens on a lane thread
//! inside the listener's address space, and nothing between the lane and `main` contains it.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::harness::*;

#[cfg(windows)]
const FIXTURE_NAME: &str = "volucer_module_fixture.dll";
#[cfg(target_os = "macos")]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.so";

/// The fixture module, or `None` when it is not there.
///
/// Silent about why: the caller prints the reason with the suite's own `skip_or_fail!`, which expands
/// to a bare `return` and so has to be written in a test rather than in a helper that returns a value.
fn fixture_module() -> Option<PathBuf> {
    let path = match std::env::var_os("VOLUCER_MODULE_FIXTURE") {
        Some(path) => PathBuf::from(path),
        None => {
            let mut dir = std::env::current_exe().expect("the test binary has a path");
            dir.pop();
            if dir.file_name().is_some_and(|name| name == "deps") {
                dir.pop();
            }
            dir.join(FIXTURE_NAME)
        }
    };
    path.is_file().then_some(path)
}

fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("volucer-embedded-crash-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    dir
}

/// Send one FastCGI request and read the status back, or say why there was none.
///
/// `connect` failing is the expected outcome after the crash, so it is returned rather than panicked:
/// the assertion is about what the process did afterwards, and a missing answer is a symptom of it,
/// not the proof.
///
/// The CGI variables are assembled here rather than with [`params_for`], which installs a front
/// controller: that rewrites `SCRIPT_FILENAME` to `index.php`, so every request would reach the same
/// script and the crash request would never be the one executed.
fn get(address: &str, script: &str) -> std::io::Result<u16> {
    let params: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (b"REQUEST_METHOD".to_vec(), b"GET".to_vec()),
        (b"REQUEST_URI".to_vec(), script.as_bytes().to_vec()),
        (b"SCRIPT_FILENAME".to_vec(), script.as_bytes().to_vec()),
        (b"SERVER_PROTOCOL".to_vec(), b"HTTP/1.1".to_vec()),
    ];
    Ok(request(address, &params, &[])?.0)
}

/// Wait for the process to exit, and report its status.
///
/// A bounded wait rather than [`std::process::Child::wait`], because the failure this test must
/// distinguish is "the server survived the crash" — and an unbounded wait turns that into a hang
/// rather than a failure with a message.
fn wait_for_exit(server: &mut Server, within: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + within;
    loop {
        match server.child.try_wait().expect("try_wait") {
            Some(status) => return Some(status),
            None if Instant::now() > deadline => return None,
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}

#[test]
fn a_crashing_lane_takes_the_listener_with_it() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    let root = scratch("listener");
    let script_dir = root.join("public");
    std::fs::create_dir_all(&script_dir).expect("create the document root");

    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\n\
         default_backend = \"app\"\n\
         fastcgi = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_language\"\n\
         module = {module}\n\
         request_timeout_ms = 30000\n\
         lanes = 1\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let mut server = Server::start(&binary, &config_path).unwrap_or_else(|| {
        panic!(
            "the server did not start from {}; a fixture module and a free port are all it needs",
            config_path.display()
        )
    });

    // A request that answers first, so the test proves the server was serving before it proves it
    // died. Without this a server that never started would fail the crash assertion for the wrong
    // reason, and the message would point at the crash rather than at the configuration.
    let status =
        get(&server.address, "/ok.fixture").expect("the first request reaches the listener");
    assert_eq!(
        status, 200,
        "the listener must serve before the crash, got {status}"
    );

    // The crash. The answer never arrives: the lane aborts, and what remains of the server is gone.
    let response = get(&server.address, "/crash.fixture");

    // Either the connection could not be established (the listener was already gone) or it was
    // established and reset without a complete answer. Both are "no answer", which is the observable
    // consequence; the exit status below is the proof of the cause.
    let answered_200 = matches!(response, Ok(200));
    assert!(
        !answered_200,
        "a crashed lane must not answer with a 200, got {response:?}"
    );

    let status = wait_for_exit(&mut server, Duration::from_secs(10)).unwrap_or_else(|| {
        panic!(
            "the listener survived a lane that aborted. That is not what this backend documents: a \
             native extension crash must take the process, and a `catch_unwind` between the lane and \
             `main` that contains it makes the operator-facing warning false. Server at {}.",
            server.address
        )
    });

    assert!(
        !status.success(),
        "the listener must exit abnormally after a lane aborted, got {status:?}"
    );

    // On Unix the mechanism is a signal, and asserting it pins the *kind* of death rather than only
    // "not success" — a clean exit 0 would also be `!success` on some platforms and mean something
    // entirely different.
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert!(
            status.signal().is_some(),
            "an abort must terminate by signal, got {status:?} (code {:?})",
            status.code()
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}
