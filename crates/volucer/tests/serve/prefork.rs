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

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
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
fn a_prefork_deployment_resolves_its_module_through_the_modules_table() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    let root = scratch("named-module");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [modules.fixture]\n\
         path = {module}\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = \"fixture\"\n\
         processes = 1\n\
         request_timeout = \"30s\"\n\
         mode = \"per_request\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    let Some(mut server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!(
            "the prefork server did not start from {} with a named module",
            config_path.display()
        );
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");

    let response = http_get(&address, "/named.fixture");
    assert_eq!(
        response.status,
        200,
        "the prefork worker must serve through the named module: {}",
        response.text()
    );
    assert!(
        response.text().contains("GET /named.fixture"),
        "the per-request worker should have answered, got {:?}",
        response.text()
    );

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(
        status.success(),
        "a drained stop must exit 0, got {status:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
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

/// The default `worker` layout is the two-thread one; it forks, serves and drains the same way.
///
/// A `worker` deployment without a `reactor` key takes the lane-thread path, and must not deadlock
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

/// The inline `worker` layout serves a burst of concurrent requests and drains cleanly.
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
         reactor = \"inline\"\n\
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

#[test]
fn a_prefork_deployment_accepts_a_reload_watcher_and_a_per_worker_disk_cache() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    // Both were refused at startup before the sidecar work. A `[reload]` watcher is now driven by
    // the supervisor loop (which must stay thread-free for the next fork), and a `driver = "disk"`
    // pool gives each worker its own subdirectory so the exclusive directory lock is uncontended.
    let root = scratch("reload-disk");
    let watched = root.join("app");
    std::fs::create_dir_all(&watched).expect("create the watched directory");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [server.reload]\n\
         dirs = [\"app\"]\n\
         interval = \"100ms\"\n\
         on_change = \"log\"\n\
         \n\
         [server.cache]\n\
         enabled = true\n\
         driver = \"disk\"\n\
         path = \"var/cache\"\n\
         max_bytes = \"8MiB\"\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 2\n\
         request_timeout = \"30s\"\n\
         mode = \"per_request\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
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
            "the prefork server with a reload watcher and disk cache did not start from {}",
            config_path.display()
        );
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");
    wait_for_tree(&config_path, 2)
        .unwrap_or_else(|| panic!("expected a supervisor, manager and two workers for {address}"));
    let response = http_get(&address, "/hello");
    assert_eq!(response.status, 200, "the worker serves the request");

    // Each worker bound its own directory; the driver's exclusive lock is therefore uncontended.
    // Give the background scan a moment to create the subdirectories.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_both = false;
    while Instant::now() < deadline {
        let zero = root.join("var/cache/worker-0").is_dir();
        let one = root.join("var/cache/worker-1").is_dir();
        if zero && one {
            saw_both = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        saw_both,
        "each worker must open its own disk cache subdirectory under var/cache"
    );

    let mut server = server;
    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

/// The cached certificate written through `rustls-acme`'s own cache, in the **key-first** shape
/// the crate really stores.
///
/// `rustls_acme::AcmeState::order` writes `key_pair.serialize_pem()` followed by the certificate
/// chain, and the earlier `split_pem_pair` assumed the opposite order in every test it had. If the
/// worker cannot split the real shape, a prefork deployment serves the placeholder for ever — which
/// is why this goes through the real `CertCache` and the real order rather than a convenient file.
#[cfg(unix)]
#[test]
fn a_prefork_deployment_serves_its_cached_acme_certificate_to_every_worker() {
    use rustls_acme::CertCache;

    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    let root = scratch("acme-cache");
    let certs = root.join("certs");
    std::fs::create_dir_all(&certs).expect("create the certificate directory");
    std::fs::write(root.join("whoami.txt"), "cached").expect("write the marker");

    // The fallback the configuration names, self-signed and deliberately not what the handshake
    // should present.
    let fallback = rcgen::generate_simple_self_signed(vec!["example.test".to_string()])
        .expect("generate the fallback certificate");
    std::fs::write(certs.join("fallback.crt"), fallback.cert.pem()).expect("write the cert");
    std::fs::write(
        certs.join("fallback.key"),
        fallback.key_pair.serialize_pem(),
    )
    .expect("write the key");
    let fallback_der = fallback.cert.der().to_vec();

    // The issued certificate, in the shape `rustls-acme` stores: key first, then the chain.
    let issued = rcgen::generate_simple_self_signed(vec!["example.test".to_string()])
        .expect("generate the issued certificate");
    let issued_blob = format!("{}{}", issued.key_pair.serialize_pem(), issued.cert.pem());
    let issued_der = issued.cert.der().to_vec();
    assert_ne!(fallback_der, issued_der, "the fixture must differ");

    let directory = volucer_acme::Authority::Staging.directory();
    let cache_dir = root.join("acme-cache");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the cache write");
    runtime.block_on(async {
        rustls_acme::caches::DirCache::new(&cache_dir)
            .store_cert(
                &["example.test".to_string()],
                directory,
                issued_blob.as_bytes(),
            )
            .await
            .expect("the cache is writable");
    });

    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [server.tls]\n\
         certificate = \"certs/fallback.crt\"\n\
         key = \"certs/fallback.key\"\n\
         \n\
         [server.acme]\n\
         domains = [\"example.test\"]\n\
         contact = [\"mailto:ops@example.test\"]\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 2\n\
         request_timeout = \"30s\"\n\
         mode = \"per_request\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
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
            "the prefork server with ACME did not start from {}",
            config_path.display()
        );
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");

    // One supervisor, one manager, two workers and the sidecar that owns the ACME engine.
    wait_for_tree(&config_path, 3).unwrap_or_else(|| {
        panic!("expected a supervisor, manager, two workers and a sidecar for {address}")
    });

    let seen = tls_get_der(&address, "example.test");
    assert_eq!(
        seen.0, issued_der,
        "every prefork worker must serve the cached ACME certificate rather than the fallback the \
         configuration names"
    );
    assert!(
        seen.1.contains("cached"),
        "the request must still be served out of the document root: {:?}",
        seen.1
    );

    // The sidecar owns the ACME engine and binds a private relay socket the workers forward
    // validation handshakes to. Find it by the supervisor's pid, the way the supervisor names it,
    // and assert it is challenge-only: an ordinary `http/1.1` handshake must be refused there, so
    // the relay cannot act as a second serving port even though it answers TLS.
    let processes = processes_naming(&config_path);
    let supervisor = supervisor_of(&processes, &config_path).expect("the tree has a root");
    let relay_prefix = format!("volucer-acme-{supervisor}-");
    let relay_socket = std::fs::read_dir(std::env::temp_dir())
        .expect("the temp directory is readable")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&relay_prefix))
        })
        .map(|dir| dir.join("relay.sock"))
        .find(|socket| socket.exists());
    let relay_socket = match relay_socket {
        Some(socket) => socket,
        None => panic!(
            "a prefork deployment with ACME must bind the challenge relay socket under {}",
            std::env::temp_dir().join(relay_prefix).display()
        ),
    };
    assert!(
        normal_handshake_refused_at(&relay_socket),
        "the challenge relay must refuse a handshake that does not offer exactly acme-tls/1"
    );

    let mut server = server;
    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

/// One TLS exchange against `address`, returning the leaf certificate's DER and the response body.
///
/// Raw sockets and `rustls` directly, so the assertion is about the bytes the server presented.
#[cfg(unix)]
fn tls_get_der(address: &str, host: &str) -> (Vec<u8>, String) {
    use rustls::pki_types::ServerName;
    use std::io::{Read as _, Write as _};

    volucer_http::tls::install_crypto_provider();
    let mut config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCertificate))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    let name = ServerName::try_from(host.to_string()).expect("a server name");
    let connection =
        rustls::ClientConnection::new(Arc::new(config), name).expect("a client connection");
    let socket = std::net::TcpStream::connect(address).expect("connect to the TLS listener");
    socket
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("a read timeout");
    let mut stream = rustls::StreamOwned::new(connection, socket);
    stream
        .write_all(
            format!("GET /whoami.txt HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .expect("write the request");
    stream.flush().expect("flush");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");
    let certificate = stream
        .conn
        .peer_certificates()
        .and_then(|certs| certs.first())
        .map(|cert| cert.as_ref().to_vec())
        .expect("the server must present a certificate");
    let body = match raw.windows(4).position(|window| window == b"\r\n\r\n") {
        Some(split) => String::from_utf8_lossy(&raw[split + 4..]).into_owned(),
        None => String::new(),
    };
    (certificate, body)
}

/// Whether an ordinary `http/1.1` handshake at the relay socket is refused.
///
/// The relay's configuration offers nothing but `acme-tls/1`, so rustls must answer with
/// `NoApplicationProtocol` instead of a challenge or a site certificate. A relay that accepted
/// this would be a TLS endpoint reachable by every browser on the loopback socket.
#[cfg(unix)]
fn normal_handshake_refused_at(relay_socket: &std::path::Path) -> bool {
    use rustls::pki_types::ServerName;

    volucer_http::tls::install_crypto_provider();
    let mut config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCertificate))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    let name = ServerName::try_from("example.test".to_string()).expect("a server name");
    let connection =
        rustls::ClientConnection::new(Arc::new(config), name).expect("a client connection");
    let socket =
        std::os::unix::net::UnixStream::connect(relay_socket).expect("connect to the relay socket");
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("a read timeout");
    let mut stream = rustls::StreamOwned::new(connection, socket);
    stream.conn.complete_io(&mut stream.sock).is_err()
}

#[cfg(unix)]
#[derive(Debug)]
struct AcceptAnyCertificate;

#[cfg(unix)]
impl rustls::client::danger::ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ED25519,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
        ]
    }
}

/// A `scope = "shared"` pool is one shared-memory region every forked worker maps: a fill in one
/// worker is a hit in another. Linux-only, because validation refuses `scope = "shared"` where the
/// region cannot be created.
#[cfg(target_os = "linux")]
#[test]
fn a_shared_cache_pool_is_one_cache_for_every_worker() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    // The fixture answers every request with the worker lane's own count and the path, so a cache
    // hit is visible as the *same* body from a later request whichever worker accepts it.
    let root = scratch("shared-cache");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [server.cache]\n\
         enabled = true\n\
         scope = \"shared\"\n\
         diagnostic = true\n\
         max_bytes = \"16MiB\"\n\
         default_ttl = \"30s\"\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 2\n\
         request_timeout = \"30s\"\n\
         mode = \"per_request\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    let Some(mut server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!(
            "the prefork server with a shared cache did not start from {}",
            config_path.display()
        );
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");
    wait_for_tree(&config_path, 2)
        .unwrap_or_else(|| panic!("expected a supervisor, manager and two workers for {address}"));

    let path = "/shared-fixture-path";
    let first = http_get(&address, path);
    assert_eq!(first.status, 200, "the worker serves the first request");
    let body = first.text();
    assert!(
        body.contains(path),
        "the fixture's own answer names the path: {body:?}"
    );
    assert_eq!(
        first.header("x-volucer-cache"),
        Some("MISS"),
        "the first request was a miss"
    );

    // With one shared cache, every later request is the same stored answer — the origin is not
    // asked again, whichever worker the kernel gave the connection to. (A worker-scope pool would
    // answer `worker 1: …` again from the other worker, with a different body.)
    let mut hits = 0usize;
    for attempt in 0..8 {
        let later = http_get(&address, path);
        assert_eq!(later.status, 200);
        assert_eq!(
            later.text(),
            body,
            "attempt {attempt}: the shared pool serves the stored body from any worker"
        );
        if later.header("x-volucer-cache") == Some("HIT") {
            hits += 1;
        }
    }
    assert!(
        hits >= 6,
        "the cross-worker requests were served from the shared pool ({hits} hits of 8)"
    );

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

/// A `scope = "shared"` disk pool keeps the index in one region and the bodies as files: a hit in
/// one worker is a hit in every worker, and the next generation rebuilds the same index from the
/// directory.
#[cfg(target_os = "linux")]
#[test]
fn a_shared_disk_cache_pool_serves_one_index_and_survives_a_restart() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };
    let root = scratch("shared-disk-cache");
    let cache_dir = root.join("var/cache");
    let config_path = root.join("volucer.toml");
    let write_config = || {
        let config = format!(
            "[server]\n\
             http = \"127.0.0.1:0\"\n\
             document_root = {root}\n\
             \n\
             [server.cache]\n\
             enabled = true\n\
             scope = \"shared\"\n\
             driver = \"disk\"\n\
             path = \"var/cache\"\n\
             diagnostic = true\n\
             max_bytes = \"16MiB\"\n\
             default_ttl = \"30s\"\n\
             \n\
             [backends.app]\n\
             kind = \"embedded_prefork\"\n\
             module = {module}\n\
             processes = 2\n\
             request_timeout = \"30s\"\n\
             mode = \"per_request\"\n",
            root = toml_string(&root.display().to_string()),
            module = toml_string(&fixture.display().to_string()),
        );
        std::fs::write(&config_path, config).expect("write the config");
    };
    write_config();
    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    let Some(mut server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!("the prefork server with a shared disk cache did not start");
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");
    wait_for_tree(&config_path, 2).expect("supervisor, manager and two workers");

    let path = "/shared-disk-fixture-path";
    let first = http_get(&address, path);
    assert_eq!(first.status, 200);
    assert_eq!(
        first.header("x-volucer-cache"),
        Some("MISS"),
        "the first request fills the shared disk pool"
    );
    let body = first.text();
    // Every later request is the same stored body from any worker.
    let mut hits = 0usize;
    for _ in 0..8 {
        let later = http_get(&address, path);
        assert_eq!(later.status, 200);
        assert_eq!(later.text(), body, "the same stored answer from any worker");
        if later.header("x-volucer-cache") == Some("HIT") {
            hits += 1;
        }
    }
    assert!(
        hits >= 6,
        "the shared disk pool served the hits ({hits} of 8)"
    );
    // The bodies are files under the one configured directory (not worker-<index> subdirectories).
    let mut files = Vec::new();
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().and_then(|ext| ext.to_str()) == Some("cache") {
                    out.push(path);
                }
            }
        }
    }
    walk(&cache_dir, &mut files);
    assert_eq!(files.len(), 1, "one cache file for the one URL: {files:?}");
    assert!(
        !cache_dir.join("worker-0").exists(),
        "a shared disk pool uses the one directory, not per-worker subdirectories"
    );

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");

    // A restart rebuilds the index from the directory: the entry is a hit on the first request, no
    // origin fill at all.
    write_config();
    let Some(mut server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!("the prefork server with a shared disk cache did not restart");
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");
    wait_for_tree(&config_path, 2).expect("the restarted tree");
    let restarted = http_get(&address, path);
    assert_eq!(restarted.status, 200);
    assert_eq!(
        restarted.header("x-volucer-cache"),
        Some("HIT"),
        "the restarted supervisor scanned the directory into a fresh index"
    );
    assert_eq!(
        restarted.text(),
        body,
        "the stored body survived the restart"
    );

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

/// A `scope = "worker"` prefork deployment answers the status listener's cache routes by fanning
/// them out to every worker: `GET /cache` merges the workers' reports and a purge reaches each one,
/// so the stored answer is a miss again after the purge.
#[test]
fn a_worker_scope_cache_is_controlled_through_the_sidecar_fanout() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    let root = scratch("worker-cache-fanout");
    let config_path = root.join("volucer.toml");
    // The sidecar binds its status listener after the supervisor's banner was already printed, so
    // the address is reserved here and dialled by port rather than read from the banner.
    let Some(status_port) = free_port_run(1) else {
        skip_or_fail!("no free port for the status listener");
    };
    let status_address = format!("127.0.0.1:{status_port}");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [server.cache]\n\
         enabled = true\n\
         scope = \"worker\"\n\
         diagnostic = true\n\
         max_bytes = \"16MiB\"\n\
         default_ttl = \"30s\"\n\
         \n\
         [status]\n\
         listen = {status_address}\n\
         allow = [\"cache.read\", \"cache.purge\", \"cache.ban\"]\n\
         \n\
         [status.metrics]\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 2\n\
         request_timeout = \"30s\"\n\
         mode = \"per_request\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
        status_address = toml_string(&status_address),
    );
    std::fs::write(&config_path, config).expect("write the config");
    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    let Some(mut server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!("the prefork server with a worker-scope cache did not start");
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");
    wait_for_tree(&config_path, 2).expect("supervisor, manager and two workers");
    // The sidecar binds the reserved status port right after it starts; wait until it answers.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if std::net::TcpStream::connect(&status_address).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // Warm the cache across the workers: the fixture answers with the worker lane's own count, so a
    // per-worker pool serves a different body per worker and every request after the first worker
    // that filled its own pool is a hit there.
    let path = "/fanout-fixture-path";
    let mut filled = false;
    for _ in 0..24 {
        let response = http_get(&address, path);
        assert_eq!(response.status, 200);
        if response.header("x-volucer-cache") == Some("HIT") {
            filled = true;
            break;
        }
    }
    assert!(filled, "a worker stored and then served the entry");

    // The scrape sums the workers' cache pool gauges and reports the configured byte bound once.
    let scraped = http_get(&status_address, "/metrics");
    assert_eq!(scraped.status, 200, "GET /metrics: {}", scraped.text());
    let metrics = scraped.text();
    assert!(
        metrics
            .lines()
            .any(|line| line.starts_with("volucer_cache_entries{")
                && line
                    .rsplit_once(' ')
                    .is_some_and(|(_, value)| value.parse::<f64>().is_ok_and(|n| n >= 1.0))),
        "the worker-scope cache's entries are merged into the scrape:\n{metrics}"
    );
    assert!(
        metrics
            .lines()
            .any(|line| line.starts_with("volucer_cache_max_bytes{")
                && line.rsplit_once(' ').is_some_and(|(_, value)| value
                    .parse::<f64>()
                    .is_ok_and(|n| n == 16.0 * 1024.0 * 1024.0))),
        "the byte bound is reported once, not multiplied per worker:\n{metrics}"
    );

    // Every worker's cache reports through the fan-out.
    let report = http_get(&status_address, "/cache");
    assert_eq!(
        report.status,
        200,
        "GET /cache is answered: {}",
        report.text()
    );
    let document: serde_json::Value = serde_json::from_str(&report.text())
        .unwrap_or_else(|err| panic!("the cache document is JSON: {err}: {}", report.text()));
    let pools = document
        .get("pools")
        .and_then(|pools| pools.as_array())
        .expect("the document names pools");
    assert!(
        pools.len() >= 2,
        "one report per worker was merged ({pools:?})"
    );

    // A purge is broadcast to every worker. Both workers stored the entry (the loop above kept
    // asking until a hit, and the fixture's body is per-worker, so a second worker filled its own
    // pool on its first connection), so the purge reports at least one entry from each.
    let purge = http_request_with_body(
        &status_address,
        "POST",
        "/cache/purge",
        &format!("{{\"url\": \"{path}\"}}"),
    );
    assert_eq!(
        purge.status,
        200,
        "the purge reached the workers: {}",
        purge.text()
    );
    let purged: serde_json::Value = serde_json::from_str(&purge.text())
        .unwrap_or_else(|err| panic!("the purge answer is JSON: {err}: {}", purge.text()));
    let matched = purged
        .get("matched")
        .and_then(|matched| matched.as_u64())
        .unwrap_or(0);
    assert!(
        matched >= 1,
        "the purge reached a worker's copy ({matched} matched): {}",
        purge.text()
    );
    // Every worker's cache is empty right after the purge, as the merged report shows.
    let after = http_get(&status_address, "/cache");
    assert_eq!(after.status, 200, "GET /cache: {}", after.text());
    let after_doc: serde_json::Value =
        serde_json::from_str(&after.text()).expect("the report is JSON");
    for pool in after_doc
        .get("pools")
        .and_then(|pools| pools.as_array())
        .expect("the report names pools")
    {
        let entries = pool
            .get("entries")
            .and_then(|entries| entries.as_u64())
            .unwrap_or(0);
        assert_eq!(
            entries, 0,
            "every worker's pool is empty after the purge: {pool}"
        );
    }

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

/// The sidecar's scrape sums the workers' request and listener counters: each worker answers the
/// sidecar's `metrics` control request with its own exposition, and the sidecar merges the texts.
#[test]
fn a_prefork_scrape_sums_the_workers_request_and_listener_metrics() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    let root = scratch("metrics-scrape");
    let config_path = root.join("volucer.toml");
    let Some(status_port) = free_port_run(1) else {
        skip_or_fail!("no free port for the status listener");
    };
    let status_address = format!("127.0.0.1:{status_port}");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [status]\n\
         listen = {status_address}\n\
         \n\
         [status.metrics]\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 2\n\
         request_timeout = \"30s\"\n\
         mode = \"per_request\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
        status_address = toml_string(&status_address),
    );
    std::fs::write(&config_path, config).expect("write the config");
    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    let Some(mut server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!("the prefork server with status metrics did not start");
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");
    wait_for_tree(&config_path, 2).expect("supervisor, manager and two workers");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if std::net::TcpStream::connect(&status_address).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // The two workers are the sibling leaves of the manager. Picking "a leaf" instead would risk
    // the sidecar, which is also a leaf but is not replaced when killed. The tree may still be
    // filling in right after the readiness byte, so poll for both siblings.
    let (processes, worker) = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let processes = processes_naming(&config_path);
            let mut children: std::collections::HashMap<i32, Vec<i32>> =
                std::collections::HashMap::new();
            for process in &processes {
                if !processes.iter().any(|other| other.ppid == process.pid) {
                    children.entry(process.ppid).or_default().push(process.pid);
                }
            }
            if let Some(pids) = children.values().find(|pids| pids.len() >= 2) {
                break (processes, pids[0]);
            }
            assert!(
                Instant::now() < deadline,
                "the tree never showed two worker siblings: {:?}",
                processes
                    .iter()
                    .map(|process| (process.pid, process.ppid))
                    .collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    let requests = 6;
    for index in 0..requests {
        let response = http_get(&address, &format!("/metrics-fixture-{index}"));
        assert_eq!(response.status, 200, "request {index} was served");
    }

    let scraped = http_get(&status_address, "/metrics");
    assert_eq!(scraped.status, 200, "GET /metrics: {}", scraped.text());
    let body = scraped.text();
    let value = |series: &str| -> Option<f64> {
        body.lines().find_map(|line| {
            let (key, value) = line.rsplit_once(' ')?;
            (key == series).then(|| value.parse().ok()).flatten()
        })
    };
    assert!(
        value("volucer_backend_request_total{backend=\"app\",status=\"200\"}")
            .is_some_and(|count| count >= requests as f64),
        "the workers' request totals are summed into the scrape:\n{body}"
    );
    assert!(
        value("volucer_listener_requests_total{listener=\"http\"}")
            .is_some_and(|count| count >= requests as f64),
        "the workers' listener totals are summed into the scrape:\n{body}"
    );
    assert!(
        value("rr_http_embedded_lanes{backend=\"app\"}").is_some_and(|lanes| lanes >= 2.0),
        "both workers' lanes are summed:\n{body}"
    );
    assert!(
        body.lines()
            .any(|line| line.starts_with("rr_http_embedded_module_api{")
                && line
                    .rsplit_once(' ')
                    .is_some_and(|(_, value)| value.parse::<f64>().is_ok_and(|v| v > 0.0))),
        "the embedded module identity is published once (not multiplied by the worker count):\n{body}"
    );
    assert_eq!(
        body.lines()
            .filter(|line| line.starts_with("# TYPE volucer_backend_request_total "))
            .count(),
        1,
        "a merged family has one header:\n{body}"
    );

    // Kill a worker and let the manager replace it: its replacement's counters restart at zero,
    // and the merged total must keep going up rather than drop like a counter reset.
    let worker_parent = processes
        .iter()
        .find(|process| process.pid == worker)
        .map(|process| process.ppid)
        .expect("the worker has a parent");
    let before_kill: Vec<i32> = processes_naming(&config_path)
        .iter()
        .map(|process| process.pid)
        .collect();
    // SAFETY: kill(2) with a pid from the tree this test started.
    assert_eq!(unsafe { libc_kill(worker, libc::SIGKILL) }, 0);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let after = processes_naming(&config_path);
        let replaced = !after.iter().any(|process| process.pid == worker)
            && after.iter().any(|process| {
                process.ppid == worker_parent && !before_kill.contains(&process.pid)
            });
        if replaced {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the manager did not replace the killed worker; tree now: {:?}",
            processes_naming(&config_path)
                .iter()
                .map(|process| (process.pid, process.ppid))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let series = "volucer_backend_request_total{backend=\"app\",status=\"200\"}";
    let before_restart = value(series).expect("the series is in the first scrape");
    for index in 0..3 {
        let response = http_get(&address, &format!("/after-restart-{index}"));
        assert_eq!(response.status, 200, "request {index} after the restart");
    }
    let rescraped = http_get(&status_address, "/metrics");
    assert_eq!(rescraped.status, 200, "GET /metrics after restart");
    let after_body = rescraped.text();
    let after_restart = after_body
        .lines()
        .find_map(|line| {
            let (key, value) = line.rsplit_once(' ')?;
            (key == series).then(|| value.parse::<f64>().ok()).flatten()
        })
        .expect("the series is in the second scrape");
    assert!(
        after_restart >= before_restart + 3.0,
        "a replaced worker restarts at zero but the merged total keeps going: before \
         {before_restart}, after {after_restart}:\n{after_body}"
    );

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

/// `[telemetry.metrics]` under `embedded_prefork`: every worker pushes its own process's series
/// (each process export carries its own `service.instance.id`), with a fresh reading before each
/// snapshot — a worker nobody scrapes would otherwise push nothing at all.
#[test]
fn a_prefork_deployment_pushes_its_metrics_over_otlp() {
    use std::sync::atomic::{AtomicBool, Ordering};

    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    let root = scratch("otlp-metrics");
    let config_path = root.join("volucer.toml");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the collector");
    let collector_address = listener.local_addr().expect("collector address");
    listener
        .set_nonblocking(true)
        .expect("the collector listener is non-blocking");
    let received: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let collector_stop = Arc::new(AtomicBool::new(false));
    let collector = {
        let received = Arc::clone(&received);
        let stop = Arc::clone(&collector_stop);
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut raw = Vec::new();
                        let mut chunk = [0u8; 4096];
                        loop {
                            match stream.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => {
                                    raw.extend_from_slice(&chunk[..n]);
                                    if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        let head_end = raw
                            .windows(4)
                            .position(|window| window == b"\r\n\r\n")
                            .map(|position| position + 4)
                            .unwrap_or(raw.len());
                        let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
                        let content_length = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        while raw.len() < head_end + content_length {
                            match stream.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => raw.extend_from_slice(&chunk[..n]),
                                Err(_) => break,
                            }
                        }
                        let end = (head_end + content_length).min(raw.len());
                        let body = String::from_utf8_lossy(&raw[head_end..end]).to_string();
                        received
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(format!("{head}\n{body}"));
                        let response = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                                        Content-Length: 2\r\nConnection: close\r\n\r\n{}";
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        })
    };

    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [telemetry]\n\
         endpoint = \"http://{collector_address}\"\n\
         service_name = \"prefork-metrics-test\"\n\
         \n\
         [telemetry.metrics]\n\
         interval = \"100ms\"\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 2\n\
         request_timeout = \"30s\"\n\
         mode = \"per_request\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");
    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    let Some(mut server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!("the prefork server with telemetry metrics did not start");
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");
    wait_for_tree(&config_path, 2).expect("supervisor, manager and two workers");

    for index in 0..3 {
        let response = http_get(&address, &format!("/otlp-fixture-{index}"));
        assert_eq!(response.status, 200, "request {index} was served");
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut found = None;
    while Instant::now() < deadline {
        {
            let batches = received
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(batch) = batches.iter().find(|batch| {
                batch.starts_with("POST /v1/metrics")
                    && batch.contains("volucer_backend_request_total")
            }) {
                found = Some(batch.clone());
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    collector_stop.store(true, Ordering::Relaxed);
    let _ = collector.join();
    let batch = found.unwrap_or_else(|| {
        panic!(
            "no worker pushed its request totals to /v1/metrics; received: {:?}",
            received
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .map(|batch| batch.chars().take(120).collect::<String>())
                .collect::<Vec<_>>()
        )
    });
    assert!(
        batch.contains("service.instance.id"),
        "each process's push carries its own instance id: {batch}"
    );

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

/// A `scope = "shared"` cache under prefork lives in the sidecar, so the sidecar's scrape must
/// publish `volucer_cache_*` for it rather than refuse the names as undeclared.
#[cfg(target_os = "linux")]
#[test]
fn a_prefork_scrape_publishes_a_shared_caches_metrics() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    let root = scratch("shared-cache-metrics");
    let config_path = root.join("volucer.toml");
    let Some(status_port) = free_port_run(1) else {
        skip_or_fail!("no free port for the status listener");
    };
    let status_address = format!("127.0.0.1:{status_port}");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [server.cache]\n\
         enabled = true\n\
         scope = \"shared\"\n\
         diagnostic = true\n\
         max_bytes = \"16MiB\"\n\
         default_ttl = \"30s\"\n\
         \n\
         [status]\n\
         listen = {status_address}\n\
         \n\
         [status.metrics]\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 2\n\
         request_timeout = \"30s\"\n\
         mode = \"per_request\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
        status_address = toml_string(&status_address),
    );
    std::fs::write(&config_path, config).expect("write the config");
    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    let Some(mut server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!("the prefork server with a shared cache and status metrics did not start");
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");
    wait_for_tree(&config_path, 2).expect("supervisor, manager and two workers");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if std::net::TcpStream::connect(&status_address).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // One request stores an entry in the shared pool, so the scrape reports a live count.
    let stored = http_get(&address, "/shared-cache-metrics-path");
    assert_eq!(stored.status, 200, "the worker serves the request");

    let scraped = http_get(&status_address, "/metrics");
    assert_eq!(scraped.status, 200, "GET /metrics: {}", scraped.text());
    let metrics = scraped.text();
    let series_value = |prefix: &str| -> Option<f64> {
        metrics.lines().find_map(|line| {
            let (key, value) = line.rsplit_once(' ')?;
            (key.starts_with(prefix))
                .then(|| value.parse::<f64>().ok())
                .flatten()
        })
    };
    let entries = series_value("volucer_cache_entries{")
        .unwrap_or_else(|| panic!("the sidecar publishes the shared pool's entries:\n{metrics}"));
    assert!(
        entries >= 1.0,
        "the stored entry is visible through the sidecar ({entries} entries):\n{metrics}"
    );
    assert_eq!(
        series_value("volucer_cache_max_bytes{"),
        Some(16.0 * 1024.0 * 1024.0),
        "the shared pool's byte bound is published once:\n{metrics}"
    );

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

/// The sidecar owns the `[jobs]` consumers, so its scrape must publish
/// `volucer_jobs_processed_total` for them — even at zero, before the first job.
#[test]
fn a_prefork_scrape_publishes_the_job_consumers_processed_totals() {
    require_binary!(binary);
    require_php!(_php);
    require_sdk!();
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };
    let consumer = sdk_dir().join("example").join("consumer.php");
    assert!(
        consumer.is_file(),
        "the PHP SDK's example consumer is missing at {}",
        consumer.display()
    );

    let root = scratch("jobs-consumer-metrics");
    let config_path = root.join("volucer.toml");
    let Some(status_port) = free_port_run(1) else {
        skip_or_fail!("no free port for the status listener");
    };
    let status_address = format!("127.0.0.1:{status_port}");
    let command = toml_string(&format!("php \"{}\"", consumer.display()));
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [status]\n\
         listen = {status_address}\n\
         \n\
         [status.metrics]\n\
         \n\
         [jobs]\n\
         consume = [\"emails\"]\n\
         \n\
         [jobs.pipelines.emails]\n\
         driver = \"memory\"\n\
         \n\
         [jobs.pool]\n\
         command = {command}\n\
         workers = 1\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 2\n\
         request_timeout = \"30s\"\n\
         mode = \"per_request\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
        status_address = toml_string(&status_address),
    );
    std::fs::write(&config_path, config).expect("write the config");
    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    let Some(mut server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!("the prefork server with a jobs consumer and status metrics did not start");
    };
    wait_for_tree(&config_path, 2).expect("supervisor, manager and two workers");

    // The status listener binds before the consumers start, so poll until the consumer's series
    // appears rather than assuming the first scrape already sees it.
    let deadline = Instant::now() + Duration::from_secs(15);
    let metrics = loop {
        let scraped = http_get(&status_address, "/metrics");
        assert_eq!(scraped.status, 200, "GET /metrics: {}", scraped.text());
        let body = scraped.text();
        if body.contains("volucer_jobs_processed_total{") {
            break body;
        }
        assert!(
            Instant::now() < deadline,
            "the sidecar never published the job consumers' processed totals:\n{body}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    for outcome in ["acked", "requeued", "rejected"] {
        let series = format!("volucer_jobs_processed_total{{outcome=\"{outcome}\"}}");
        assert!(
            metrics.lines().any(|line| line == format!("{series} 0")),
            "the consumer's {outcome} total is published at zero before any job ({series}):\n{metrics}"
        );
    }
    assert!(
        metrics
            .lines()
            .any(|line| line.starts_with("volucer_jobs_queue_depth{pipeline=\"emails\"}")),
        "the consumed pipeline's queue depth is published:\n{metrics}"
    );

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

/// `http_request` with a body, for the `POST /cache/*` routes.
fn http_request_with_body(address: &str, method: &str, path: &str, body: &str) -> HttpResponse {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(address).expect("connect to the status listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .expect("write the request");
    stream.flush().expect("flush");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");
    parse_http_response(&raw)
}

/// A prefork roll applies `[server.cache.purge] on_roll`: after a completed generation swap a
/// shared pool is cleared, so an entry stored before the roll is a miss again.
#[cfg(target_os = "linux")]
#[test]
fn a_prefork_roll_applies_on_roll_to_a_shared_cache() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };
    let root = scratch("prefork-on-roll");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [server.cache]\n\
         enabled = true\n\
         scope = \"shared\"\n\
         diagnostic = true\n\
         max_bytes = \"16MiB\"\n\
         default_ttl = \"30s\"\n\
         \n\
         [server.cache.purge]\n\
         on_roll = \"clear\"\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 2\n\
         request_timeout = \"30s\"\n\
         mode = \"per_request\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");
    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    let Some(mut server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!("the prefork server with on_roll did not start");
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");
    wait_for_tree(&config_path, 2).expect("supervisor, manager and two workers");

    let path = "/on-roll-fixture-path";
    let first = http_get(&address, path);
    assert_eq!(first.status, 200);
    assert_eq!(first.header("x-volucer-cache"), Some("MISS"));
    let later = http_get(&address, path);
    assert_eq!(
        later.header("x-volucer-cache"),
        Some("HIT"),
        "the entry is stored in the shared pool"
    );

    // A plain SIGHUP reload is **not** a roll: the entries survive it. A probe can meet a closing
    // worker while the generation swaps and be reset, so wait for one successful answer.
    let sent = unsafe { libc_kill(server.child.id() as i32, signal_hangup()) };
    assert_eq!(sent, 0, "SIGHUP could not be delivered");
    std::thread::sleep(Duration::from_millis(1500));
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut hit_after_reload = false;
    while Instant::now() < deadline {
        if let Some(response) = try_http_get(&address, path) {
            hit_after_reload = response.header("x-volucer-cache") == Some("HIT");
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        hit_after_reload,
        "a config reload is not a roll, so on_roll must not clear the shared cache"
    );

    // SIGUSR2 rolls the generation: the supervisor swaps in a new manager and then applies
    // `on_roll = "clear"` to the shared pool.
    let sent = unsafe { libc_kill(server.child.id() as i32, signal_user2()) };
    assert_eq!(sent, 0, "SIGUSR2 could not be delivered");
    // Wait for the new generation to be serving: the roll replaces the manager and its workers, and
    // a request after it must miss the pool the clear emptied.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut cleared = false;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(150));
        if let Some(response) = try_http_get(&address, path) {
            if response.header("x-volucer-cache") == Some("MISS") {
                cleared = true;
                break;
            }
        }
    }
    assert!(
        cleared,
        "after the roll the shared cache was cleared, so the next request is a miss again"
    );

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(target_os = "linux")]
fn signal_hangup() -> i32 {
    // SIGHUP on Linux.
    1
}

#[cfg(target_os = "linux")]
fn signal_user2() -> i32 {
    // SIGUSR2 on Linux.
    12
}

/// One `GET` that answers `None` when the connection fails or resets, for a request that may race a
/// worker generation swap.
#[cfg(target_os = "linux")]
fn try_http_get(address: &str, path: &str) -> Option<HttpResponse> {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(address).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    stream.flush().ok()?;
    let mut raw = Vec::new();
    if stream.read_to_end(&mut raw).is_err() || raw.is_empty() {
        return None;
    }
    std::panic::catch_unwind(|| parse_http_response(&raw)).ok()
}

/// A prefork roll applies `[server.cache.purge] on_roll` to a `scope = "worker"` pool too: the
/// supervisor broadcasts the invalidation through the per-worker control sockets, so a worker's
/// per-worker memory (or `worker-<index>` disk) pool no longer serves the pre-roll entry.
#[cfg(target_os = "linux")]
#[test]
fn a_prefork_roll_applies_on_roll_to_a_worker_scope_cache() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };
    let root = scratch("prefork-on-roll-worker");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         \n\
         [server.cache]\n\
         enabled = true\n\
         scope = \"worker\"\n\
         driver = \"disk\"\n\
         path = \"var/cache\"\n\
         diagnostic = true\n\
         max_bytes = \"16MiB\"\n\
         default_ttl = \"30s\"\n\
         \n\
         [server.cache.purge]\n\
         on_roll = \"clear\"\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_prefork\"\n\
         module = {module}\n\
         processes = 2\n\
         request_timeout = \"30s\"\n\
         mode = \"per_request\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");
    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    let Some(mut server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!("the prefork server with worker-scope on_roll did not start");
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");
    wait_for_tree(&config_path, 2).expect("supervisor, manager and two workers");

    let path = "/on-roll-worker-fixture-path";
    // Fill one worker's disk pool: keep asking until a hit happens.
    let first = http_get(&address, path);
    assert_eq!(first.status, 200);
    assert_eq!(first.header("x-volucer-cache"), Some("MISS"));
    let mut hits = 0usize;
    for _ in 0..16 {
        let response = http_get(&address, path);
        if response.header("x-volucer-cache") == Some("HIT") {
            hits += 1;
            if hits >= 4 {
                break;
            }
        }
    }
    assert!(hits >= 1, "the per-worker disk pool stored the entry");

    // SIGUSR2 rolls the generation: the supervisor swaps in a new manager and then broadcasts
    // `on_roll = "clear"` to the workers' control sockets. Without the fan-out the new workers
    // would replay their `worker-<index>` directories and serve the pre-roll entry as a HIT.
    let sent = unsafe { libc_kill(server.child.id() as i32, signal_user2()) };
    assert_eq!(sent, 0, "SIGUSR2 could not be delivered");
    // A request racing the generation swap can meet a closing worker and be reset, and one that
    // reaches a new worker before the supervisor's clear lands can still be a HIT, so the probes
    // tolerate both and only a MISS ends the wait. Without the clear, every probe would stay a HIT
    // (the new generation replays its `worker-<index>` directory) and the wait would time out.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut cleared = false;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(150));
        if let Some(response) = try_http_get(&address, path) {
            if response.header("x-volucer-cache") == Some("MISS") {
                cleared = true;
                break;
            }
        }
    }
    assert!(
        cleared,
        "after the roll the worker-scope disk pool was cleared, so the next request is a miss \
         again; diagnostics:\n{}",
        server.diagnostics()
    );

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

/// A prefork worker answers WebSocket events as ordinary requests and its reply body becomes the
/// frame, on both reactors.
fn prefork_websocket_round_trip(name: &str, reactor: Option<&str>) {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    let root = scratch(name);
    let entrypoint = root.join("worker.php");
    std::fs::write(&entrypoint, "<?php\n").expect("write the entrypoint");
    let reactor_line = reactor
        .map(|reactor| format!("reactor = \"{reactor}\"\n"))
        .unwrap_or_default();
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
         entrypoint = {entrypoint}\n\
         {reactor_line}\
         [sites.example]\n\
         hosts = [\"example.test\"]\n\
         document_root = {root}\n\
         \n\
         [sites.example.websockets]\n\
         path = \"/ws\"\n\
         backend = \"app\"\n",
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
    let Some(mut server) =
        Server::spawn_args_with_env(&binary, &args, None, &[("VOLUCER_FIXTURE_UNSAFE", "1")])
    else {
        panic!("the prefork websocket server did not start");
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");
    wait_for_tree(&config_path, 2)
        .unwrap_or_else(|| panic!("expected a supervisor, manager and two workers for {address}"));

    // Two connections: a worker must give every connection its own id from its block.
    let (mut first, head) = websocket_handshake(&address, "/ws");
    assert!(
        head.starts_with("HTTP/1.1 101"),
        "the handshake is granted: {head}"
    );
    let (opcode, greeting) = websocket_frame(&mut first);
    assert_eq!(opcode, 0x1, "the open reply is a text frame");
    let greeting = String::from_utf8_lossy(&greeting).into_owned();
    assert!(
        greeting.contains("event=open"),
        "the open event reached a worker lane: {greeting:?}"
    );
    let first_id = websocket_connection(&greeting);

    let (mut second, head) = websocket_handshake(&address, "/ws");
    assert!(
        head.starts_with("HTTP/1.1 101"),
        "the handshake is granted: {head}"
    );
    let (opcode, second_greeting) = websocket_frame(&mut second);
    assert_eq!(opcode, 0x1);
    let second_greeting = String::from_utf8_lossy(&second_greeting).into_owned();
    let second_id = websocket_connection(&second_greeting);
    assert_ne!(
        first_id, second_id,
        "two connections must not share an id: {first_id} and {second_id}"
    );
    for id in [first_id, second_id] {
        let worker = id >> 32;
        assert!(
            worker < 2,
            "id {id} names worker {worker}, but the deployment has two"
        );
    }

    // A message's payload reaches the lane and its answer comes back as the reply frame.
    first
        .write_all(&websocket_masked(0x1, b"ping"))
        .expect("write a message");
    first.flush().expect("flush");
    let (opcode, echoed) = websocket_frame(&mut first);
    assert_eq!(opcode, 0x1, "the message reply is a text frame");
    let echoed = String::from_utf8_lossy(&echoed).into_owned();
    assert!(
        echoed.contains("event=message")
            && echoed.contains("binary=0")
            && echoed.contains("payload=ping"),
        "the message event carries the payload to the worker: {echoed:?}"
    );

    // A binary message keeps its frame type and reports the binary flag through the ABI.
    first
        .write_all(&websocket_masked(0x2, b"bin"))
        .expect("write a binary message");
    first.flush().expect("flush");
    let (opcode, echoed) = websocket_frame(&mut first);
    assert_eq!(
        opcode, 0x2,
        "a binary message is answered with a binary frame"
    );
    let echoed = String::from_utf8_lossy(&echoed).into_owned();
    assert!(
        echoed.contains("binary=1") && echoed.contains("payload=bin"),
        "the binary flag and payload cross the ABI: {echoed:?}"
    );

    for stream in [&mut first, &mut second] {
        stream
            .write_all(&websocket_masked(0x8, &1000u16.to_be_bytes()))
            .expect("write a close");
        stream.flush().expect("flush");
        let (opcode, _) = websocket_frame(stream);
        assert_eq!(opcode, 0x8, "a close must be answered with a close");
    }
    drop(first);
    drop(second);

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

/// Send one WebSocket handshake and read the response head, leaving the socket open. `None` when the
/// listener is not accepting yet.
fn attempt_websocket_handshake(address: &str, path: &str) -> Option<(std::net::TcpStream, String)> {
    let mut stream = std::net::TcpStream::connect(address).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .ok()?;
    let request = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: example.test\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\
         \r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    stream.flush().ok()?;
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => raw.push(byte[0]),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => return None,
        }
    }
    Some((stream, String::from_utf8_lossy(&raw).into_owned()))
}

/// Wait until a prefork worker answers the handshake with `101`.
fn websocket_handshake(address: &str, path: &str) -> (std::net::TcpStream, String) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last = String::new();
    loop {
        if let Some((stream, head)) = attempt_websocket_handshake(address, path) {
            if head.starts_with("HTTP/1.1 101") {
                return (stream, head);
            }
            last = head;
        }
        if Instant::now() >= deadline {
            panic!("the WebSocket handshake at {address} was not granted (last: {last:?})");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// One masked client-to-server frame, with a zero mask (legal, and keeps the payload readable).
fn websocket_masked(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len();
    let mut frame = Vec::with_capacity(len + 8);
    frame.push(0x80 | opcode);
    if len < 126 {
        frame.push(0x80 | len as u8);
    } else {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    }
    frame.extend_from_slice(&[0, 0, 0, 0]);
    frame.extend_from_slice(payload);
    frame
}

/// Read one unmasked server-to-client frame.
fn websocket_frame(stream: &mut std::net::TcpStream) -> (u8, Vec<u8>) {
    let mut header = [0u8; 2];
    stream.read_exact(&mut header).expect("a frame header");
    let opcode = header[0] & 0x0f;
    let len = match header[1] & 0x7f {
        126 => {
            let mut wide = [0u8; 2];
            stream.read_exact(&mut wide).expect("a 16-bit length");
            u16::from_be_bytes(wide) as usize
        }
        length => length as usize,
    };
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).expect("a frame payload");
    (opcode, payload)
}

/// The connection id the fixture reports in the open reply: `… connection=<id> …`.
fn websocket_connection(body: &str) -> u64 {
    body.split_whitespace()
        .find_map(|field| field.strip_prefix("connection="))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("the open reply names a connection id: {body:?}"))
}

#[test]
fn a_prefork_threaded_worker_serves_websocket_events() {
    prefork_websocket_round_trip("websocket-threaded", None);
}

#[test]
fn a_prefork_inline_worker_serves_websocket_events() {
    prefork_websocket_round_trip("websocket-inline", Some("inline"));
}

/// A module without the `WEBSOCKET_EVENT` capability gets only the legacy request prefix written to
/// its shorter `vm_worker_request`; the event still reaches its loop through the ordinary fields.
#[test]
fn an_older_module_without_the_websocket_capability_still_serves_events() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };
    let root = scratch("websocket-legacy");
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
         processes = 1\n\
         request_timeout = \"30s\"\n\
         mode = \"worker\"\n\
         entrypoint = {entrypoint}\n\
         \n\
         [sites.example]\n\
         hosts = [\"example.test\"]\n\
         document_root = {root}\n\
         \n\
         [sites.example.websockets]\n\
         path = \"/ws\"\n\
         backend = \"app\"\n",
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
    let Some(mut server) = Server::spawn_args_with_env(
        &binary,
        &args,
        None,
        &[
            ("VOLUCER_FIXTURE_UNSAFE", "1"),
            ("VOLUCER_FIXTURE_NO_WORKER_WEBSOCKET", "1"),
        ],
    ) else {
        panic!("the prefork legacy-websocket server did not start");
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");
    wait_for_tree(&config_path, 1)
        .unwrap_or_else(|| panic!("expected a supervisor, manager and worker for {address}"));

    let (mut stream, head) = websocket_handshake(&address, "/ws");
    assert!(
        head.starts_with("HTTP/1.1 101"),
        "the handshake is granted: {head}"
    );
    let (opcode, greeting) = websocket_frame(&mut stream);
    assert_eq!(opcode, 0x1);
    let greeting = String::from_utf8_lossy(&greeting).into_owned();
    assert!(
        greeting.contains("/ws") && !greeting.contains("event="),
        "without the capability the worker sees an ordinary request: {greeting:?}"
    );
    stream
        .write_all(&websocket_masked(0x1, b"ping"))
        .expect("write a message");
    stream.flush().expect("flush");
    let (opcode, echoed) = websocket_frame(&mut stream);
    assert_eq!(opcode, 0x1);
    let echoed = String::from_utf8_lossy(&echoed).into_owned();
    assert!(
        echoed.contains("/ws") && !echoed.contains("event="),
        "the message still reaches the lane: {echoed:?}"
    );
    stream
        .write_all(&websocket_masked(0x8, &1000u16.to_be_bytes()))
        .expect("write a close");
    stream.flush().expect("flush");
    let (opcode, _) = websocket_frame(&mut stream);
    assert_eq!(opcode, 0x8);
    drop(stream);

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

/// The NTS PHP module, when one was built: `VOLUCER_PHP_NTS_MODULE` names the shared object and
/// `VOLUCER_PHP_SDK` the `volucer-php-sdk` checkout whose `autoload.php` the worker requires.
fn php_nts_fixture() -> Option<(PathBuf, PathBuf)> {
    let module = PathBuf::from(std::env::var_os("VOLUCER_PHP_NTS_MODULE")?);
    let sdk = PathBuf::from(std::env::var_os("VOLUCER_PHP_SDK")?);
    (module.is_file() && sdk.join("autoload.php").is_file()).then_some((module, sdk))
}

/// The connection id in the script's open reply: `php open <id>`.
fn php_open_id(reply: &str) -> u64 {
    reply
        .strip_prefix("php open ")
        .and_then(|id| id.trim().parse().ok())
        .unwrap_or_else(|| panic!("the open reply names the connection: {reply:?}"))
}

/// A forked PHP worker joins connections to a channel and publishes to them over `[rpc]`; the
/// sidecar fans the publish out to every worker's registry and merges the counts.
///
/// The script reads the event from `WEBSOCKET_*` server variables and calls `Rpc::connect` with
/// the `VOLUCER_RPC` / `VOLUCER_RPC_TOKEN` parameters, because the embedded ABI carries no
/// structured WebSocket event yet.
///
/// Ignored because CI has no NTS PHP module: run it with `--ignored` after building one from
/// `volucer-php-plugin` and setting `VOLUCER_PHP_NTS_MODULE` and `VOLUCER_PHP_SDK`.
#[ignore = "needs an NTS PHP module (set VOLUCER_PHP_NTS_MODULE and VOLUCER_PHP_SDK)"]
#[test]
fn a_prefork_php_worker_publishes_to_websocket_connections_over_rpc() {
    require_binary!(binary);
    let Some((module, sdk)) = php_nts_fixture() else {
        skip_or_fail!(
            "no NTS PHP module is available; build one with `scripts/build-php-sdk.sh <php-src> \
             ~/php-sdk shared nts` and `PHP_SDK_PATH=~/php-sdk cargo build -p volucer-php-module`, \
             then set VOLUCER_PHP_NTS_MODULE to the .so and VOLUCER_PHP_SDK to the \
             volucer-php-sdk checkout"
        );
    };

    let root = scratch("php-websocket");
    let entrypoint = root.join("worker.php");
    let autoload = sdk.join("autoload.php");
    let php_path = format!(
        "'{}'",
        autoload
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('\'', "\\'")
    );
    let script = format!(
        r#"<?php
require {php_path};

while (($request = \Volucer\Worker\take_request()) !== null) {{
    $event = $request->websocket();
    if ($event === null) {{
        \Volucer\Worker\send_response(200, ['Content-Type' => 'text/plain'], 'not a websocket event');
        continue;
    }}
    $server = $request->serverVars();
    $connection = (int) $event['connection'];
    $rpc = \Volucer\Rpc::connect(
        $server['VOLUCER_RPC'] ?? null,
        $server['VOLUCER_RPC_TOKEN'] ?? null,
    );
    if ($event['event'] === 'open') {{
        $rpc->call('websocket.join', ['connection' => $connection, 'channel' => 'lobby']);
        \Volucer\Worker\send_response(200, ['Content-Type' => 'text/plain'], "php open {{$connection}}");
    }} elseif ($event['event'] === 'message') {{
        $body = $request->body();
        $answer = $rpc->websocket()->publish('lobby', 'broadcast: ' . $body, false, $connection);
        $delivered = is_array($answer) ? ($answer['delivered'] ?? -1) : -1;
        \Volucer\Worker\send_response(200, ['Content-Type' => 'text/plain'], "php echo {{$body}} delivered={{$delivered}}");
    }} else {{
        \Volucer\Worker\send_response(200, [], '');
    }}
}}
"#
    );
    std::fs::write(&entrypoint, script).expect("write the entrypoint");

    let Some(rpc_port) = free_port_run(1) else {
        skip_or_fail!("no free port for the rpc listener");
    };
    let rpc_address = format!("127.0.0.1:{rpc_port}");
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
         entrypoint = {entrypoint}\n\
         services = [\"websocket\"]\n\
         \n\
         [rpc]\n\
         listen = {rpc_address}\n\
         \n\
         [sites.example]\n\
         hosts = [\"example.test\"]\n\
         document_root = {root}\n\
         \n\
         [sites.example.websockets]\n\
         path = \"/ws\"\n\
         backend = \"app\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&module.display().to_string()),
        entrypoint = toml_string(&entrypoint.display().to_string()),
        rpc_address = toml_string(&rpc_address),
    );
    std::fs::write(&config_path, config).expect("write the config");
    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--config"),
        config_path.as_os_str(),
    ];
    let Some(mut server) = Server::spawn_args_with_env(&binary, &args, None, &[]) else {
        panic!("the prefork PHP websocket server did not start");
    };
    let address = server
        .http_address
        .clone()
        .expect("the banner names the inherited http listener");
    wait_for_tree(&config_path, 2)
        .unwrap_or_else(|| panic!("expected a supervisor, manager and two workers for {address}"));

    // Four connections, each joined to `lobby` by its open event through the worker's `[rpc]` call.
    let mut connections = Vec::new();
    let mut ids = Vec::new();
    for _ in 0..4 {
        let (mut stream, _) = websocket_handshake(&address, "/ws");
        let (opcode, open) = websocket_frame(&mut stream);
        assert_eq!(opcode, 0x1, "the open reply is a text frame");
        ids.push(php_open_id(&String::from_utf8_lossy(&open)));
        connections.push(stream);
    }
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 4, "every connection has its own id: {ids:?}");

    // A message on the first connection publishes from its worker to the other three, wherever
    // they were forked.
    connections[0]
        .write_all(&websocket_masked(0x1, b"ping"))
        .expect("write a message");
    connections[0].flush().expect("flush");
    let (opcode, reply) = websocket_frame(&mut connections[0]);
    assert_eq!(opcode, 0x1, "the message reply is a text frame");
    assert_eq!(
        String::from_utf8_lossy(&reply),
        "php echo ping delivered=3",
        "the publish reached the three other connections and merged the counts"
    );
    for stream in connections.iter_mut().skip(1) {
        let (opcode, broadcast) = websocket_frame(stream);
        assert_eq!(opcode, 0x1, "the broadcast is a text frame");
        assert_eq!(String::from_utf8_lossy(&broadcast), "broadcast: ping");
    }

    for stream in &mut connections {
        stream
            .write_all(&websocket_masked(0x8, &1000u16.to_be_bytes()))
            .expect("write a close");
        stream.flush().expect("flush");
        let (opcode, _) = websocket_frame(stream);
        assert_eq!(opcode, 0x8, "a close must be answered with a close");
    }
    drop(connections);

    let (status, _) = server.stop_gracefully(Duration::from_secs(15));
    assert!(status.success(), "a drained stop must exit 0");
    let _ = std::fs::remove_dir_all(&root);
}

extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, signal: i32) -> i32;
}
