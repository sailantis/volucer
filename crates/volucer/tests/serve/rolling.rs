//! Rolling a pool without dropping a request.
//!
//! `SIGUSR2` restarts a `spawn_cgi` pool and a targeted roll addresses one backend. Both are
//! `#[cfg(unix)]` for the same reason the reloads are: the signal is the interface.

use std::time::{Duration, Instant};

use crate::harness::*;

/// **A `spawn_cgi` pool can be listed and rolled through the status route, on every platform.**
///
/// The cross-platform twin of the signal test above, and the one that covers what this change added to
/// the *pool*: `spawn_cgi` slots now appear in `GET /workers` and are swept through the dispatcher, so
/// the same hand-over is reachable without a signal. It runs on Windows too, which the signal test
/// cannot — `SIGUSR2` does not exist there — and that is why it is a separate test rather than a
/// `#[cfg]` arm.
///
/// What it asserts is the two facts that were both false before: a `spawn_cgi` slot is **listed** with a
/// live master pid, and `POST /workers/restart` **replaces it without failing a request**.
#[test]
fn a_spawn_cgi_pool_is_listed_and_rolled_through_the_route() {
    require_binary!(binary);
    require_php_cgi!(php_cgi);
    let Some(base_port) = free_port_run(4) else {
        volucer_testkit::skip_transient("no run of free ports");
        return;
    };

    let root = std::env::temp_dir().join(format!("volucer-cgi-route-roll-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the document root");
    std::fs::write(
        root.join("index.php"),
        "<?php header('Content-Type: text/plain'); echo getmypid();",
    )
    .expect("write the script");

    let document_root = toml_string(&root.display().to_string());
    let config = format!(
        "[server]\ndefault_backend = \"cgi\"\nhttp = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\
         \n[status]\nlisten = \"127.0.0.1:0\"\nallow = [\"workers.list\", \"workers.restart\"]\n\
         \n[backends.cgi]\nkind = \"spawn_cgi\"\nbinary = {binary:?}\nworkers = 2\n\
         \nbind_host = \"127.0.0.1\"\nbase_port = {base_port}\n",
        binary = php_cgi.display().to_string(),
    );
    let config_path = root.join("volucer.toml");
    std::fs::write(&config_path, config).expect("write the config");
    let mut server = Server::start(&binary, &config_path).expect("the server starts");
    let status = server
        .status_address
        .clone()
        .expect("[status] was configured, so it has an address");

    // **A `spawn_cgi` slot is listed**, which it was not: `PoolDirectory` held `WorkerPool` handles only,
    // so `GET /workers` omitted every FastCGI slot and `workers.reset` could not address one.
    let listed = http_get(&status, "/workers");
    assert_eq!(listed.status, 200, "stderr:\n{}", server.diagnostics());
    let workers: serde_json::Value =
        serde_json::from_str(&listed.text()).expect("the worker list is JSON");
    let workers = workers.as_array().expect("a list of workers");
    assert_eq!(
        workers.len(),
        2,
        "both spawn_cgi slots are listed: {}",
        listed.text()
    );
    let pids_before: Vec<u64> = workers
        .iter()
        .map(|worker| {
            assert_eq!(worker["backend"], "cgi", "{}", listed.text());
            worker["pid"]
                .as_u64()
                .filter(|pid| *pid > 0)
                .unwrap_or_else(|| {
                    panic!("a listed spawn_cgi slot has a live pid: {}", listed.text())
                })
        })
        .collect();

    // The roll, through the route every platform has.
    let rolled = http_request(&status, "POST", "/workers/restart", &[]);
    assert!(
        rolled.status == 200 || rolled.status == 202,
        "the sweep was accepted or completed, got {}: {}",
        rolled.status,
        rolled.text()
    );

    // The pid changed, which is what "a new master" means; `/workers` is read again rather than the
    // process table, because on Windows there is no `ps`.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let listed = http_get(&status, "/workers");
        let workers: serde_json::Value =
            serde_json::from_str(&listed.text()).expect("the worker list is JSON");
        let pids_after: Vec<u64> = workers
            .as_array()
            .expect("a list")
            .iter()
            .filter_map(|worker| worker["pid"].as_u64())
            .filter(|pid| *pid > 0)
            .collect();
        if pids_after.len() == 2 && pids_after.iter().all(|pid| !pids_before.contains(pid)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the roll did not replace both masters: {pids_before:?} -> {pids_after:?}; stderr:\n{}",
            server.diagnostics()
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // And the pool still serves, which is the property the hand-over exists for.
    let answered = http_get(
        &server.http_address.clone().expect("an http listener"),
        "/index.php",
    );
    assert_eq!(
        answered.status,
        200,
        "the successor serves: {}; stderr:\n{}",
        answered.text(),
        server.diagnostics()
    );
    assert!(
        !answered.text().trim().is_empty(),
        "the application's own body, not an error page"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A targeted roll replaces only the backend it names.**
///
/// The point of a selector, and the reason an in-place deploy wants one: recycling the pool whose code
/// changed must not recycle every other application on the host, because that throws away their warm
/// OPcache for nothing. Two `spawn_cgi` backends, a roll of one, and the other's master pids read back
/// unchanged.
///
/// Driven through the route rather than a signal, so it runs on Windows as well — and because the
/// selector is a query parameter there rather than an argument.
#[test]
fn a_targeted_roll_leaves_the_other_backend_alone() {
    require_binary!(binary);
    require_php_cgi!(php_cgi);
    let Some(base_port) = free_port_run(8) else {
        volucer_testkit::skip_transient("no run of free ports");
        return;
    };

    let root = std::env::temp_dir().join(format!("volucer-targeted-roll-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the document root");
    std::fs::write(
        root.join("index.php"),
        "<?php header('Content-Type: text/plain'); echo getmypid();",
    )
    .expect("write the script");

    let document_root = toml_string(&root.display().to_string());
    // Two FastCGI backends, four ports apart: `first` takes `base..base+1`, `second` the next run, so a
    // successor's port (allocated above its own pool's range) cannot collide with the other backend.
    let config = format!(
        "[server]\ndefault_backend = \"first\"\nhttp = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\
         \n[status]\nlisten = \"127.0.0.1:0\"\nallow = [\"workers.list\", \"workers.restart\"]\n\
         \n[backends.first]\nkind = \"spawn_cgi\"\nbinary = {binary:?}\nworkers = 1\n\
         \nbind_host = \"127.0.0.1\"\nbase_port = {base_port}\n\
         \n[backends.second]\nkind = \"spawn_cgi\"\nbinary = {binary:?}\nworkers = 1\n\
         \nbind_host = \"127.0.0.1\"\nbase_port = {second}\n",
        binary = php_cgi.display().to_string(),
        second = base_port + 4,
    );
    let config_path = root.join("volucer.toml");
    std::fs::write(&config_path, config).expect("write the config");
    let mut server = Server::start(&binary, &config_path).expect("the server starts");
    let status = server
        .status_address
        .clone()
        .expect("[status] was configured, so it has an address");

    let pids_of = |backend: &str| -> Vec<u64> {
        let listed = http_get(&status, "/workers");
        let workers: serde_json::Value =
            serde_json::from_str(&listed.text()).expect("the worker list is JSON");
        workers
            .as_array()
            .expect("a list")
            .iter()
            .filter(|worker| worker["backend"] == backend)
            .filter_map(|worker| worker["pid"].as_u64())
            .filter(|pid| *pid > 0)
            .collect()
    };

    let first_before = pids_of("first");
    let second_before = pids_of("second");
    assert_eq!(first_before.len(), 1, "one slot in `first`");
    assert_eq!(second_before.len(), 1, "one slot in `second`");
    let rolled = http_request(&status, "POST", "/workers/restart?target=first", &[]);
    assert!(
        rolled.status == 200 || rolled.status == 202,
        "the sweep was accepted, got {}: {}",
        rolled.status,
        rolled.text()
    );

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let now = pids_of("first");
        if now.len() == 1 && !first_before.contains(&now[0]) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the targeted roll did not replace `first`: {first_before:?} -> {now:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // **The half that makes targeting worth having.** The backend nobody named still runs the master it
    // started with, so its application was not rebooted and its OPcache was not thrown away.
    assert_eq!(
        pids_of("second"),
        second_before,
        "a roll of `first` must not touch `second`; stderr:\n{}",
        server.diagnostics()
    );

    // **A slot selector has to survive the dispatcher's backend-level filter.** It asks
    // `selects(backend, None)` to decide whether a report belongs in the answer at all; a selector
    // that answered "no" there produced an empty report, and `volucer workers restart app.1`
    // printed "no worker pool reported" and **exited 0** having replaced a slot. Asserted on the
    // answer, because that is the half a pool cannot cover for.
    let rolled = http_request(&status, "POST", "/workers/restart?target=first.0", &[]);
    assert_eq!(rolled.status, 200, "{}", rolled.text());
    let report: serde_json::Value = serde_json::from_str(&rolled.text()).expect("JSON");
    let backends = report["backends"].as_array().expect("a list");
    assert_eq!(
        backends.len(),
        1,
        "a slot target must report the backend it names, and only it: {}",
        rolled.text()
    );
    assert_eq!(backends[0]["backend"], "first", "{}", rolled.text());
    assert_eq!(
        backends[0]["replaced"].as_array().map(Vec::len),
        Some(1),
        "the named slot was replaced: {}",
        rolled.text()
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **`SIGUSR2` rolls a `spawn_cgi` deployment: new masters, and not one failed request.**
///
/// The regression test for the two defects this change fixes, and the one only Unix can run — Windows
/// has no `SIGUSR2`, so this is the arm that proves the *signal* reaches a `spawn_cgi` pool. The
/// route-driven twins in this file run everywhere and cover the same hand-over by the other trigger.
///
/// 1. **The signal did not reach this backend kind at all.** `Roller` held the pool *directory*, which
///    contains `worker`/`attach` pools only, so a `spawn_cgi` deployment answered `SIGUSR2` with "no
///    worker pool" and replaced nothing.
/// 2. **A replacement used to stop the old process first**, leaving the slot's address with no listener
///    for as long as the application took to boot. A request admitted in that window was a `502`.
///
/// **The masters are read from `GET /workers`**, which is the pool's own answer and therefore immune to
/// the other `php-cgi` pools `cargo test` runs in parallel. The pid it reports is the master's, which is
/// the process a roll has to replace for the OPcache segment to be fresh.
///
/// The load is what makes the "no failed request" half mean anything: a roll on an idle pool has no
/// request to lose.
#[cfg(unix)]
#[test]
fn sigusr2_rolls_a_spawn_cgi_pool_without_failing_a_request() {
    require_binary!(binary);
    require_php_cgi!(php_cgi);
    let Some(base_port) = free_port_run(4) else {
        volucer_testkit::skip_transient("no run of free ports");
        return;
    };

    let root = std::env::temp_dir().join(format!("volucer-sigusr2-cgi-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the document root");
    // **Slow on purpose**: fifty milliseconds keeps several requests in flight across the hand-over,
    // which is the only state in which "no request was dropped" is a claim about anything.
    std::fs::write(
        root.join("index.php"),
        "<?php usleep(50000); header('Content-Type: text/plain'); echo getmypid();",
    )
    .expect("write the script");

    // `drain_timeout_ms` is bounded so a retiring generation cannot hold the sweep for the
    // `request_timeout_ms` default (30 s) that it would otherwise inherit. The 50 ms script needs
    // two seconds only for its in-flight requests.
    let document_root = toml_string(&root.display().to_string());
    let config = format!(
        "[server]\ndefault_backend = \"cgi\"\nhttp = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\
         \n[status]\nlisten = \"127.0.0.1:0\"\nallow = [\"workers.list\", \"workers.restart\"]\n\
         \n[backends.cgi]\nkind = \"spawn_cgi\"\nbinary = {binary:?}\nworkers = 2\n\
         \nbind_host = \"127.0.0.1\"\nbase_port = {base_port}\n\
         \ndrain_timeout = \"2000ms\"\n",
        binary = php_cgi.display().to_string(),
    );
    let config_path = root.join("volucer.toml");
    std::fs::write(&config_path, config).expect("write the config");

    let mut server = Server::start(&binary, &config_path).expect("the server starts");
    let address = server
        .http_address
        .clone()
        .expect("an http listener was asked for");
    let status = server
        .status_address
        .clone()
        .expect("[status] was configured, so it has an address");

    // The pool's own answer, so a neighbour's `php-cgi` cannot be mistaken for this one's.
    let masters = |server: &mut Server| -> Vec<u64> {
        let listed = http_get(&status, "/workers");
        let workers: serde_json::Value =
            serde_json::from_str(&listed.text()).unwrap_or_else(|err| {
                panic!(
                    "the worker list is JSON ({err}): {}; stderr:\n{}",
                    listed.text(),
                    server.diagnostics()
                )
            });
        let mut pids: Vec<u64> = workers
            .as_array()
            .expect("a list")
            .iter()
            .filter_map(|worker| worker["pid"].as_u64())
            .filter(|pid| *pid > 0)
            .collect();
        pids.sort_unstable();
        pids
    };

    let before = masters(&mut server);
    assert_eq!(before.len(), 2, "two slots should be running: {before:?}");

    // Load from a thread of its own, so it is genuinely concurrent with the sweep.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let load_stop = std::sync::Arc::clone(&stop);
    let load_address = address.clone();
    let load = std::thread::spawn(move || {
        let mut answered = 0usize;
        let mut failed = Vec::new();
        while !load_stop.load(std::sync::atomic::Ordering::Relaxed) {
            let response = http_request(&load_address, "GET", "/index.php", &[]);
            if response.status == 200 && !response.text().trim().is_empty() {
                answered += 1;
            } else {
                failed.push((response.status, response.text()));
                if failed.len() >= 8 {
                    break;
                }
            }
        }
        (answered, failed)
    });
    std::thread::sleep(Duration::from_millis(300));

    // A sweep is **one pass**, not a roll to completion: a slot holding a request is skipped and
    // reported as `skipped_busy`, and the next sweep closes that gap. With load running, the first
    // pass therefore replaces one slot and stops — so the test has to sweep again, which is what an
    // operator or a supervisor does. Sending only one signal made this assert a roll that the
    // design never promised, and it only passed when the second slot happened to be idle at the
    // instant the sweep reached it.
    let roll = |server: &mut Server| {
        // SAFETY: `kill` on a pid this test owns.
        let sent = unsafe { libc::kill(server.child.id() as libc::pid_t, libc::SIGUSR2) };
        assert_eq!(
            sent,
            0,
            "SIGUSR2 could not be delivered: {}",
            std::io::Error::last_os_error()
        );
    };

    roll(&mut server);

    // A liveness bound, not a performance claim: a roll that never finishes is the bug, and a
    // shared runner is entitled to be slow. Each pass is serial (`overlap_slots = 1`) and every
    // successor boots a PHP tree before its predecessor retires.
    let deadline = Instant::now() + Duration::from_secs(120);
    // Long enough that the previous pass has finished before the next signal, so this is a second
    // *sweep* and not a second trigger: a signal arriving mid-pass marks the slot mid-replacement
    // and the pass skips it, which is correct behaviour and no progress here.
    let mut next_sweep = Instant::now() + Duration::from_secs(2);
    loop {
        let now = masters(&mut server);
        if now.len() == 2 && now.iter().all(|pid| !before.contains(pid)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the roll did not replace both masters within 120 s: {before:?} -> {now:?}; stderr:\n{}",
            server.diagnostics()
        );
        if Instant::now() >= next_sweep {
            roll(&mut server);
            next_sweep = Instant::now() + Duration::from_secs(2);
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let (answered, failed) = load.join().expect("the load thread finished");

    // **The property the hand-over exists for.** A failure here is a request that arrived while the
    // slot's address had no listener — exactly what a stop-then-bind replacement caused.
    assert!(
        failed.is_empty(),
        "{} request(s) failed during the hand-over ({failed:?}); {answered} succeeded. A graceful \
         roll must not leave a slot's address unserved.",
        failed.len()
    );
    assert!(
        answered > 0,
        "no request was answered during the roll, so the load proves nothing"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A blue/green `upstream` pair cut over through the route, on every platform.**
///
/// The cross-platform twin of the signal tests in this module, and the one that covers the whole
/// feature rather than a part of it: two origins on two ports, a config that names both, a switch
/// through `POST /upstream/switch`, and an assertion that the *answer changed* — which is the only
/// evidence that a cut-over moved traffic rather than merely reporting success.
///
/// Both origins are real `TestOrigin`s, so neither side needs a Python, a Node or a PHP: the
/// origin is a stdlib listener that answers a fixed body, and the two bodies differ so the test can
/// tell which one a request reached.
#[test]
fn a_blue_green_upstream_pair_cuts_over_through_the_route() {
    require_binary!(binary);
    let Some(base_port) = free_port_run(2) else {
        volucer_testkit::skip_transient("no run of free ports");
        return;
    };

    // Two origins, two bodies. `blue` and `green` answer different bytes, which is the whole
    // measurement: a switch that flipped the target changes the body a client receives.
    let blue = crate::origins::TestOrigin::start(
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nblue",
    );
    let green = crate::origins::TestOrigin::start(
        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\ngreen",
    );
    let blue_url = toml_string(&blue.origin_url());
    let green_url = toml_string(&green.origin_url());

    let root = std::env::temp_dir().join(format!("volucer-upstream-switch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the working directory");
    let config = format!(
        "[server]\ndefault_backend = \"app\"\nhttp = \"127.0.0.1:{base_port}\"\n\
         document_root = {document_root}\n\
         \n[status]\nlisten = \"127.0.0.1:0\"\n\
         allow = [\"upstream.read\", \"upstream.switch\"]\n\
         \n[backends.app]\nkind = \"upstream\"\nactive = \"blue\"\n\
         \n[backends.app.blue]\norigin = {blue_url}\n\
         \n[backends.app.green]\norigin = {green_url}\n",
        document_root = toml_string(&root.display().to_string()),
    );
    let config_path = root.join("volucer.toml");
    std::fs::write(&config_path, config).expect("write the config");
    let mut server = Server::start(&binary, &config_path).expect("the server starts");
    let http = server
        .http_address
        .clone()
        .expect("the config asked for an HTTP listener");
    let status = server
        .status_address
        .clone()
        .expect("[status] was configured, so it has an address");

    // The pair is reported, and blue is the side the file started on.
    let listed = http_get(&status, "/upstream");
    assert_eq!(listed.status, 200, "stderr:\n{}", server.diagnostics());
    let listed: serde_json::Value =
        serde_json::from_str(&listed.text()).expect("the upstream list is JSON");
    let upstream = &listed["upstreams"][0];
    assert_eq!(upstream["backend"], "app");
    assert_eq!(upstream["pair"], true, "{}", listed);
    assert_eq!(upstream["active"], "blue");
    assert_eq!(upstream["sides"].as_array().map(Vec::len), Some(2));

    // Blue answers, which is the control for the switch below.
    let before = http_get(&http, "/");
    assert_eq!(before.status, 200, "stderr:\n{}", server.diagnostics());
    assert_eq!(before.text(), "blue", "the active side is the one serving");

    // The cut-over.
    let switched = http_request(&status, "POST", "/upstream/switch", &[]);
    assert_eq!(
        switched.status,
        200,
        "the cut-over completed: {} — stderr:\n{}",
        switched.text(),
        server.diagnostics()
    );
    let report: serde_json::Value = serde_json::from_str(&switched.text()).expect("JSON");
    assert_eq!(report["complete"], true, "{}", switched.text());

    // **The measurement: the same path now reaches the other origin.** A switch that only reported
    // success would leave this assertion answering "blue".
    let after = http_get(&http, "/");
    assert_eq!(after.status, 200, "stderr:\n{}", server.diagnostics());
    assert_eq!(
        after.text(),
        "green",
        "a request after the switch reaches the side it was switched to; stderr:\n{}",
        server.diagnostics()
    );

    // And the route agrees about which side that is, so the report and the traffic cannot disagree.
    let listed = http_get(&status, "/upstream");
    let listed: serde_json::Value =
        serde_json::from_str(&listed.text()).expect("the upstream list is JSON");
    assert_eq!(listed["upstreams"][0]["active"], "green");

    // Switching back is a rollback rather than a third state, which is what `other(other(x)) == x`
    // buys: without it a second switch would leave the pair in a side nobody named.
    let switched = http_request(&status, "POST", "/upstream/switch", &[]);
    assert_eq!(switched.status, 200, "{}", switched.text());
    let back = http_get(&http, "/");
    assert_eq!(
        back.text(),
        "blue",
        "a second switch returns to the first side"
    );

    // A target that names no upstream is a 400 rather than a success that moved nothing — the
    // failure a deploy pipeline must never be handed.
    std::fs::write(root.join("README"), "").expect("keep the directory");
    let refused = http_request(&status, "POST", "/upstream/switch?target=nope", &[]);
    assert_eq!(
        refused.status,
        400,
        "an unknown target is refused: {}",
        refused.text()
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// **An ungranted cut-over route does not exist**, which is the safety property the grant exists for.
///
/// A path the file never opened answers `404`, not `403` — the rule every mutation on this listener
/// follows, because an endpoint that exists and refuses is an endpoint an attacker can enumerate.
#[test]
fn an_ungranted_upstream_switch_is_a_404() {
    require_binary!(binary);
    let Some(base_port) = free_port_run(1) else {
        volucer_testkit::skip_transient("no run of free ports");
        return;
    };
    let origin = crate::origins::TestOrigin::start(
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
    );
    let root =
        std::env::temp_dir().join(format!("volucer-upstream-nogrant-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the working directory");
    let config = format!(
        "[server]\ndefault_backend = \"app\"\nhttp = \"127.0.0.1:{base_port}\"\n\
         document_root = {document_root}\n\
         \n[status]\nlisten = \"127.0.0.1:0\"\n\
         allow = [\"workers.list\"]\n\
         \n[backends.app]\nkind = \"upstream\"\norigin = {origin}\n",
        document_root = toml_string(&root.display().to_string()),
        origin = toml_string(&origin.origin_url()),
    );
    let config_path = root.join("volucer.toml");
    std::fs::write(&config_path, config).expect("write the config");
    let server = Server::start(&binary, &config_path).expect("the server starts");
    let status = server
        .status_address
        .clone()
        .expect("[status] was configured, so it has an address");

    // The route the grant does not name does not exist, in both directions and for both methods.
    for (method, path) in [("POST", "/upstream/switch"), ("GET", "/upstream")] {
        let answer = http_request(&status, method, path, &[]);
        assert_eq!(
            answer.status,
            404,
            "{method} {path} is ungranted and must not exist: {}",
            answer.text()
        );
    }

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}
