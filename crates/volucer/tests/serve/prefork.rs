//! `kind = "embedded_prefork"`: the two-level forked worker path, over a real process tree.
//!
//! What only the shipped binary can be asked: that the supervisor binds the listener once, that the
//! manager boots the interpreter and forks workers, that a worker serves over an inherited socket,
//! that a killed worker is replaced, and that a `SIGTERM` to the supervisor drains the whole tree.
//!
//! The module is `volucer-module-fixture`, which implements the ABI without an interpreter. That
//! makes this run on any Unix host with nothing installed, and it is enough for the half Volucer
//! owns — the process layout, the fork, the adoption call and the inherited listener. The other
//! half, the real NTS PHP engine, is proven by `volucer-php-plugin`'s own suite.

#![cfg(unix)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::harness::*;

#[cfg(target_os = "macos")]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.so";

fn fixture_module() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("VOLUCER_MODULE_FIXTURE") {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let mut dir = std::env::current_exe().ok()?;
    dir.pop();
    if dir.file_name().is_some_and(|name| name == "deps") {
        dir.pop();
    }
    let candidate = dir.join(FIXTURE_NAME);
    candidate.is_file().then_some(candidate)
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("volucer-prefork-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    dir
}

/// One entry in `ps`, enough to find the generation.
#[derive(Debug)]
struct Process {
    pid: i32,
    ppid: i32,
}

/// The processes whose command line names this test's configuration.
fn processes_naming(config: &std::path::Path) -> Vec<Process> {
    let output = std::process::Command::new("ps")
        .args(["-e", "-o", "pid=,ppid=,args="])
        .output()
        .expect("ps runs");
    let needle = config.display().to_string();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains(&needle))
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            Some(Process { pid, ppid })
        })
        .collect()
}

/// The supervisor is the one process in the tree whose parent is not in the tree.
fn supervisor_of(processes: &[Process], config: &std::path::Path) -> Option<i32> {
    let _ = config;
    let ids: Vec<i32> = processes.iter().map(|process| process.pid).collect();
    processes
        .iter()
        .find(|process| !ids.contains(&process.ppid))
        .map(|process| process.pid)
}

fn write_config(root: &std::path::Path, fixture: &std::path::Path, extra: &str) -> PathBuf {
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 2\n\
         request_timeout = \"30s\"\n\
         mode = \"per_request\"\n\
         {extra}",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");
    config_path
}

/// Wait until the process tree has a supervisor, a manager and the requested number of workers.
fn wait_for_tree(config: &std::path::Path, workers: usize) -> Option<Vec<Process>> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let processes = processes_naming(config);
        // 1 supervisor + 1 manager + N workers.
        if processes.len() >= workers + 2 {
            return Some(processes);
        }
        if Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_prefork_deployment_serves_through_forked_workers_and_replaces_a_killed_one() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    let root = scratch("serve");
    let config_path = write_config(&root, &fixture, "");
    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    // The fixture reports itself thread-safe unless the switch is set, and `embedded_prefork`
    // refuses a thread-safe engine: that refusal is the point of `load_prefork`, so the test has to
    // ask for the one identity a forked engine can have.
    let Some(server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!(
            "the prefork server did not start from {}",
            config_path.display()
        );
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");

    let processes = wait_for_tree(&config_path, 2)
        .unwrap_or_else(|| panic!("expected a supervisor, manager and two workers for {address}"));
    assert_eq!(
        processes.len(),
        4,
        "one supervisor, one manager and two workers: {processes:?}",
        processes = processes
            .iter()
            .map(|process| (process.pid, process.ppid))
            .collect::<Vec<_>>()
    );
    let supervisor = supervisor_of(&processes, &config_path).expect("the tree has a root");
    let workers: Vec<i32> = processes
        .iter()
        .filter(|process| {
            // A worker is a leaf of this tree (no process names it as parent).
            !processes.iter().any(|other| other.ppid == process.pid) && process.pid != supervisor
        })
        .map(|process| process.pid)
        .collect();
    assert_eq!(workers.len(), 2, "two workers, got {workers:?}");

    // A request answers through an inherited listener, inside a forked worker.
    let response = http_get(&address, "/hello");
    assert_eq!(
        response.status,
        200,
        "the worker must serve the request, body: {:?}",
        response.text()
    );

    // Kill one worker: the manager replaces it, and the replacement serves.
    let victim = workers[0];
    // SAFETY: kill(2) with a pid from the tree this test started.
    let sent = unsafe { libc_kill(victim, libc::SIGKILL) };
    assert_eq!(sent, 0, "the worker could not be killed");
    let before: Vec<i32> = processes.iter().map(|process| process.pid).collect();
    let deadline = Instant::now() + Duration::from_secs(15);
    let replaced = loop {
        let after = processes_naming(&config_path);
        let fresh = after
            .iter()
            .any(|process| !before.contains(&process.pid) && process.pid != victim);
        if fresh && after.len() == 4 {
            break true;
        }
        if Instant::now() > deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        replaced,
        "the manager did not replace a killed worker; tree now: {:?}",
        processes_naming(&config_path)
            .iter()
            .map(|process| (process.pid, process.ppid))
            .collect::<Vec<_>>()
    );
    let response = http_get(&address, "/after-kill");
    assert_eq!(response.status, 200, "a replacement worker must serve");

    // SIGTERM to the supervisor drains the whole tree.
    let mut server = server;
    let (status, summary) = server.stop_gracefully(Duration::from_secs(15));
    assert!(
        status.success(),
        "a drained stop must exit 0, got {status:?}"
    );
    assert!(
        summary.contains("stopped"),
        "the supervisor must print its stop line, got {summary:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !processes_naming(&config_path).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        processes_naming(&config_path).is_empty(),
        "the whole tree must be gone after SIGTERM, left: {:?}",
        processes_naming(&config_path)
            .iter()
            .map(|process| (process.pid, process.ppid))
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The opt-in two-thread layout still forks, serves and drains the same way.
///
/// The inline default is covered by the test above through `mode = "per_request"`; a `worker`
/// deployment with `reactor = "threaded"` takes the lane-thread path instead, and must not deadlock
/// the runtime loop or leave the lane unpolled.
#[test]
fn a_threaded_prefork_worker_serves_through_a_lane_and_drains() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    let root = scratch("threaded");
    let entrypoint = root.join("worker.php");
    std::fs::write(
        &entrypoint,
        "<?php\n// the fixture only needs a real path to boot\n",
    )
    .expect("write the entrypoint");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 1\n\
         request_timeout = \"30s\"\n\
         mode = \"worker\"\n\
         reactor = \"threaded\"\n\
         entrypoint = {entrypoint}\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
        entrypoint = toml_string(&entrypoint.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");
    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    let Some(server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!(
            "the threaded prefork server did not start from {}",
            config_path.display()
        );
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");

    let processes = wait_for_tree(&config_path, 1)
        .unwrap_or_else(|| panic!("expected a supervisor, manager and worker for {address}"));
    assert_eq!(
        processes.len(),
        3,
        "one supervisor, one manager, one worker"
    );
    let response = http_get(&address, "/threaded");
    assert_eq!(response.status, 200);
    assert!(
        response.text().contains("worker 1: /threaded"),
        "the fixture worker must have served through the lane: {:?}",
        response.text()
    );

    let mut server = server;
    let (status, summary) = server.stop_gracefully(Duration::from_secs(15));
    assert!(
        status.success(),
        "a drained stop must exit 0, got {status:?}"
    );
    assert!(
        summary.contains("stopped"),
        "the supervisor prints `stopped`"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !processes_naming(&config_path).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(processes_naming(&config_path).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// The default inline `worker` layout serves a burst of concurrent requests and drains cleanly.
///
/// This is the path with no lane thread: the response wait task lives on the worker's one
/// runtime, so `send_response` has to be flushed by the next `take_request`. A single sequential
/// request would not catch a missing flush or a deadlocked queue; concurrent calls to a keep-alive
/// server do.
#[test]
fn an_inline_prefork_worker_flushes_concurrent_responses_and_drains() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)\n"
        );
    };

    let root = scratch("inline-worker");
    let entrypoint = root.join("worker.php");
    std::fs::write(&entrypoint, "<?php\n").expect("write the entrypoint");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 2\n\
         request_timeout = \"30s\"\n\
         mode = \"worker\"\n\
         entrypoint = {entrypoint}\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
        entrypoint = toml_string(&entrypoint.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");
    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    let Some(server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!(
            "the inline prefork worker did not start from {}",
            config_path.display()
        );
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let processes = processes_naming(&config_path);
        if processes.len() >= 4 {
            break;
        }
        if Instant::now() > deadline {
            panic!("expected a supervisor, manager and two workers, got {processes:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let address_for_workers = address.clone();
    let workers: Vec<_> = (0..8)
        .map(|index| {
            let address = address_for_workers.clone();
            std::thread::spawn(move || {
                let path = format!("/burst-{index}");
                let response = http_get(&address, &path);
                (path, response.status, response.text())
            })
        })
        .collect();
    for worker in workers {
        let (path, status, body) = worker.join().expect("the request worker did not panic");
        assert_eq!(status, 200, "{path} failed: {body:?}");
        assert!(
            body.contains(&format!(": {path}")),
            "the fixture response must match the request: {body:?}"
        );
    }

    let mut server = server;
    let (status, summary) = server.stop_gracefully(Duration::from_secs(15));
    assert!(
        status.success(),
        "an inline worker stop must exit 0: {status:?}"
    );
    assert!(
        summary.contains("stopped"),
        "the supervisor prints `stopped`"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !processes_naming(&config_path).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(processes_naming(&config_path).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_prefork_deployment_refuses_the_combination_it_cannot_serve() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    // A FastCGI listener is refused with the reason named, rather than ignored.
    let root = scratch("refusal");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         fastcgi = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 1\n\
         request_timeout = \"30s\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let output = run_to_exit(
        &binary,
        &["serve", "--config", &config_path.display().to_string()],
    );
    assert!(
        !output.status.success(),
        "a prefork deployment with a FastCGI listener must refuse to start"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("FastCGI"),
        "the refusal must name the unsupported listener, got {stderr:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, signal: i32) -> i32;
}
