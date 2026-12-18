use super::*;
use crate::error::ServerError;
use crate::pool::slot::Slot;
use crate::pool::startup::wait_until_listening_with;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;
use volucer_fcgi::Endpoint;

/// The startup probe must not mistake *somebody else's* listener for its own child.
///
/// **This is the falsification of the guard, not a test of the happy path.** The defect it
/// pins: a slot's port is freed by a probe and bound by `php-cgi` a moment later, so another
/// process can be on it. A connect then succeeds, the slot is recorded as healthy, and the
/// first real request comes back a 502 — which is what `Test (windows-latest)` reported in
/// run 39829499236.
///
/// The settle is injected so the child can be made to exit *inside* the window,
/// deterministically. With the guard removed this test fails, because the slot is reported
/// healthy; with it, the exit is seen and the error is the one the caller retries on.
#[test]
fn a_listener_that_is_not_ours_is_not_mistaken_for_a_started_slot() {
    let _serial = port_lock();

    // A stand-in for the foreign process: something listening on the port that is not the
    // child, and that will never answer a FastCGI record.
    let squatter = TcpListener::bind("127.0.0.1:0").expect("bind the squatted port");
    let port = squatter.local_addr().expect("address").port();

    // A child that has already ended, which is exactly the state a `php-cgi` that lost the
    // bind is in.
    let child = if cfg!(windows) {
        Command::new("cmd")
            .args(["/C", "exit", "3"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    } else {
        Command::new("true").spawn()
    }
    .expect("spawn a child that exits immediately");

    let mut slot = Slot {
        child,
        // A TCP endpoint names no slot in its address, and `slot_index_of` answers 0 for it — which
        // is what this test wants: it never replaces this slot, it only waits on the child.
        index: 0,
        endpoint: Endpoint::Tcp(format!("127.0.0.1:{port}")),
        served: Arc::new(AtomicU64::new(0)),
        clients: Vec::new(),
        recycle_due: false,
        replacing: false,
        generation: 0,
        retiring: Vec::new(),
    };

    // The settle waits for the child to be gone, so the test does not depend on how long
    // that takes on a loaded runner.
    let err = wait_until_listening_with(
        &mut slot,
        Path::new("php-cgi-that-lost-the-bind"),
        Duration::from_secs(5),
        &mut |child| {
            let _ = child.wait();
        },
    )
    .expect_err("a listener belonging to another process is not a started slot");

    assert!(
        matches!(err, ServerError::StartupExited { .. }),
        "a lost bind has to look like one, because that is the only error the caller retries \
             on a fresh port: {err:?}"
    );
    drop(squatter);
}
