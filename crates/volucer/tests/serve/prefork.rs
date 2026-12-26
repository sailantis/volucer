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
    let relay_socket = std::env::temp_dir()
        .join(format!("volucer-acme-{supervisor}"))
        .join("relay.sock");
    assert!(
        relay_socket.exists(),
        "a prefork deployment with ACME must bind the challenge relay socket at {}",
        relay_socket.display()
    );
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

extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, signal: i32) -> i32;
}
