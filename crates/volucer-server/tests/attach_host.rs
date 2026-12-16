//! `volucer-php-host --serve` under the `attach` backend: the whole path, with no fixture in the
//! middle.
//!
//! # What this suite adds to the plugin's own tests
//!
//! The plugin proves that a forked child serves through the engine it inherited. That is necessary
//! and not sufficient: the question this suite answers is whether **Volucer's existing supervisor**
//! can drive it, which is the entire reason `--serve` speaks the worker protocol instead of inventing
//! a transport.
//!
//! So every test here configures a real `AttachConfig` with `command` set, lets `WorkerPool` spawn
//! the master, gate on a `HELLO`/`HELLO_ACK`, and dial the slots — exactly as an operator's
//! configuration would. Nothing about the host is reimplemented in the test.
//!
//! # Why the binary is found rather than built here
//!
//! `volucer-php-host` lives in another repository, and this crate must build on a machine with no
//! PHP SDK at all. `VOLUCER_PHP_HOST` names the binary; without it the tests report why they skipped
//! instead of failing, which is the same contract `require_php!` uses for `php` itself.
//!
//! ```text
//! PHP_SDK_PATH=~/php-sdk-8.5.13-nts cargo build -p volucer-php-ffi --features host,serve \
//!     --bin volucer-php-host
//! VOLUCER_PHP_HOST=~/volucer-php-plugin/target/debug/volucer-php-host \
//!     cargo test -p volucer-server --test attach_host -- --nocapture
//! ```

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

use volucer_core::config::{AttachConfig, TimeSpan};
use volucer_fcgi::{build_params, Request, RequestInfo, Routing};
use volucer_server::WorkerPool;

mod common;
use common::serial;

/// The `volucer-php-host` binary, when the environment names one that can serve.
fn find_host() -> Option<PathBuf> {
    let path = std::env::var_os("VOLUCER_PHP_HOST").map(PathBuf::from)?;
    if !path.is_file() {
        return None;
    }
    Some(path)
}

/// Why the `--serve` tests cannot run here, if they cannot.
///
/// Three distinct reasons, each reported separately: a missing binary, a binary built without the
/// `serve` feature (which exits non-zero with a message rather than offering the mode), and a
/// thread-safe engine (which `--serve` refuses by design).
fn skip_reason() -> Option<String> {
    let host = match find_host() {
        Some(host) => host,
        None => {
            return Some(
                "VOLUCER_PHP_HOST is not set to a volucer-php-host binary; build one with \
                 `PHP_SDK_PATH=<nts sdk> cargo build -p volucer-php-ffi --features host,serve \
                 --bin volucer-php-host`"
                    .to_string(),
            )
        }
    };
    let output = Command::new(&host).arg("--version").output().ok()?;
    if !output.status.success() {
        return Some(format!(
            "{} --version failed: {}",
            host.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    // `--serve` is gated on a unix build and the `serve` feature. A binary without it refuses the
    // flag with an explanation, so asking is how this suite learns rather than assuming.
    let usage = Command::new(&host)
        .args(["--serve", "--help"])
        .output()
        .ok()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&usage.stdout),
        String::from_utf8_lossy(&usage.stderr)
    );
    if text.contains("--serve is not available in this build") {
        return Some(format!(
            "{} was built without the `serve` feature",
            host.display()
        ));
    }
    None
}

/// Skip, with a printed reason, the way the rest of this suite does.
macro_rules! require_host {
    () => {
        match skip_reason() {
            Some(reason) => {
                eprintln!("skipping {}: {reason}", module_path!());
                return;
            }
            None => {}
        }
    };
}

/// A PHP file the host will run when a request names none.
fn script(dir: &Path, name: &str, source: &str) -> PathBuf {
    std::fs::create_dir_all(dir).expect("a temporary directory");
    let path = dir.join(format!("{name}.php"));
    std::fs::write(&path, source).expect("the script");
    path
}

/// An `attach` configuration whose `command` is the host in `--serve` mode.
///
/// `relay` is set to a path under `dir` and the command names no address: `Supervisor` exports the
/// same path as `VOLUCER_RELAY_SOCKET`, and `--serve` reads it. That is the property worth exercising
/// — one copy of the address, in the configuration that owns it.
fn serve_config(host: &Path, script: &Path, relay: &Path, workers: u32) -> AttachConfig {
    AttachConfig {
        relay: Some(format!("unix:{}", relay.display())),
        workers,
        max_requests: None,
        checksum: Default::default(),
        measure_wait: false,
        // **On, and it is not decoration.** A `--serve` child blocks in a read between requests, and
        // a supervisor's deadline on that read cannot be told from a closed socket. The plugin's own
        // notes record the measured cost of getting this wrong: 96 children retired and 96
        // replacements in one idle minute.
        idle_ping: Some(TimeSpan::from_millis(200)),
        services: Vec::new(),
        grpc_services: Vec::new(),
        grpc_serve_any: false,
        grpc_proto: Vec::new(),
        grpc_proto_services: Vec::new(),
        request_timeout: None,
        command: Some(format!(
            "{} --serve --script {}",
            host.display(),
            script.display()
        )),
        working_dir: None,
        env: Default::default(),
        ready_timeout: Some(TimeSpan::from_millis(30_000)),
        restart_limit: None,
        restart_backoff: None,
        strip_headers: Vec::new(),
    }
}

/// A URI that routes **directly to the probe script**, with no front controller.
///
/// The routing matters and getting it wrong looks like a broken host: a default `Routing` names
/// `index.php` as the front controller, so every request routes to that one file and the worker's own
/// `--script` is never consulted. Naming the probe as the script to execute is what makes the request
/// reach the PHP this test wrote.
fn get_probe(probe: &Path) -> Request {
    let routing = Routing {
        document_root: probe.parent().expect("a parent").to_path_buf(),
        front_controller: None,
        ..Routing::default()
    };
    let info = RequestInfo {
        method: "GET".to_string(),
        uri: "/probe.php".to_string(),
        ..RequestInfo::default()
    };
    Request {
        params: build_params(&info, &routing).expect("params build"),
        body: Vec::new(),
        keep_conn: true,
        websocket: None,
    }
}

fn body_of(response: &volucer_fcgi::Response) -> String {
    let text = String::from_utf8_lossy(&response.stdout);
    match text.split_once("\r\n\r\n") {
        Some((_, body)) => body.to_string(),
        None => text.to_string(),
    }
}

/// A page that reports which process answered and what the engine looks like.
const PROBE: &str = r#"<?php
$opcache = function_exists('opcache_get_status') ? @opcache_get_status(false) : null;
$ppid = 0;
$stat = @file_get_contents('/proc/self/stat');
if ($stat !== false && preg_match('/\)\s+\S+\s+(\d+)/', $stat, $m)) {
    $ppid = (int) $m[1];
}
header('Content-Type: application/json');
echo json_encode([
    'pid'        => getmypid(),
    'ppid'       => $ppid,
    'uri'        => $_SERVER['REQUEST_URI'] ?? '',
    'upload_ok'  => function_exists('is_uploaded_file'),
    'opcache'    => $opcache['opcache_enabled'] ?? false,
    'zts'        => PHP_ZTS,
]);
"#;

/// **The whole path: Volucer starts the master, gates on the handshake, dials the slots, serves.**
#[test]
fn an_attach_backend_supervises_a_fork_per_connection_host() {
    let _serial = serial();
    require_host!();

    let host = find_host().expect("skip_reason found one");
    let dir = std::env::temp_dir().join(format!("volucer-attach-host-{}", std::process::id()));
    let script = script(&dir, "probe", PROBE);

    let pool = WorkerPool::start_attached(
        "app",
        &serve_config(&host, &script, &dir.join("workers.sock"), 2),
        None,
    )
    .expect("volucer starts the master, gates on HELLO_ACK, and dials two slots");

    assert_eq!(2, pool.len(), "one slot per connection dialled");

    // Two distinct children, which is what "one child per connection" means from the outside.
    let pids: std::collections::BTreeSet<u32> = pool.pids().into_iter().collect();
    assert_eq!(
        2,
        pids.len(),
        "two connections must reach two forked children: {pids:?}"
    );

    // And they serve, with the engine the mode is for.
    for _ in 0..4 {
        let response = pool
            .request(&get_probe(&script))
            .expect("the child answered");
        assert_eq!(
            200,
            response.parse_status_headers().0,
            "the worker failed; body: {:?}",
            body_of(&response)
        );
        let body = body_of(&response);
        assert!(body.contains("\"zts\":false"), "an NTS engine: {body}");
        assert!(
            body.contains("\"upload_ok\":true"),
            "the engine keeps a real SAPI, which is the strongest reason this mode exists: {body}"
        );
        assert!(
            body.contains("\"opcache\":true"),
            "the booted OPcache reached the child: {body}"
        );
    }
}

/// The pool keeps every slot through the idle period a keepalive exists for.
///
/// This is the failure the protocol's `answers_ping` field was added for, and it is worth a test
/// rather than a note: a worker that advertises the capability and does not answer is retired at the
/// first idle read, so a pool left quiet loses all of its slots at once.
#[test]
fn idle_slots_are_pinged_and_survive_rather_than_being_retired() {
    let _serial = serial();
    require_host!();

    let host = find_host().expect("skip_reason found one");
    let dir = std::env::temp_dir().join(format!("volucer-attach-idle-{}", std::process::id()));
    let script = script(&dir, "probe", PROBE);
    let pool = WorkerPool::start_attached(
        "app",
        &serve_config(&host, &script, &dir.join("workers.sock"), 2),
        None,
    )
    .expect("the pool attaches");

    let before: std::collections::BTreeSet<u32> = pool.pids().into_iter().collect();
    // Longer than several `idle_ping` periods, so the keepalive runs more than once.
    std::thread::sleep(std::time::Duration::from_millis(900));
    let after: std::collections::BTreeSet<u32> = pool.pids().into_iter().collect();

    assert_eq!(
        before, after,
        "an idle pool must keep its children; a change here means PING is not being answered or a \
         slot was retired"
    );
    assert_eq!(2, pool.len(), "every slot is still usable after idling");

    let response = pool
        .request(&get_probe(&script))
        .expect("the child still answers");
    assert_eq!(200, response.parse_status_headers().0);
}

/// A child that recycles is replaced from the same booted master, not from a fresh interpreter.
///
/// The distinction is the deploy semantics `attach` documents: restarting *children* deploys nothing,
/// because a child inherits the master's heap. Here it also means the replacement is warm, so
/// recycling is cheap; a host that rebooted per recycle would make `max_requests` expensive enough
/// that nobody would use it.
#[test]
fn a_recycled_child_is_replaced_without_restarting_the_master() {
    let _serial = serial();
    require_host!();

    let host = find_host().expect("skip_reason found one");
    let dir = std::env::temp_dir().join(format!("volucer-attach-recycle-{}", std::process::id()));
    let script = script(&dir, "probe", PROBE);

    let mut config = serve_config(&host, &script, &dir.join("workers.sock"), 1);
    // Recycle after every request, so the replacement is exercised immediately.
    config.max_requests = Some(1);
    config.idle_ping = None;
    let pool = WorkerPool::start_attached("app", &config, None).expect("the pool attaches");

    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..3 {
        let response = pool
            .request(&get_probe(&script))
            .expect("a replacement child answers");
        assert_eq!(200, response.parse_status_headers().0);
        let body = body_of(&response);
        // The master's pid is the child's parent, and it must not change: a recycle that restarted
        // the master would deploy new code, which is a different (and much more expensive) event.
        let master: u32 = body
            .split("\"ppid\":")
            .nth(1)
            .and_then(|tail| tail.split([',', '}']).next())
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or_else(|| panic!("a ppid in {body:?}"));
        seen.insert(master);
    }
    assert_eq!(
        1,
        seen.len(),
        "every replacement must descend from one master, not a restarted one: {seen:?}"
    );
}
