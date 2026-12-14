//! `[server.reload]`: the watcher notices a change and runs a verb.
//!
//! **Cross-platform, unlike the rest of [`reloads`](crate::reloads).** Every other reload test
//! needs `SIGHUP` and is therefore `#[cfg(unix)]`; this one needs no signal at all, because the
//! trigger is a file on disk. That is a real property of the feature and not a testing convenience:
//! the watcher reaches `Verb::Reload` directly, so Windows gains a configuration-reload trigger it
//! has never had.
//!
//! # Why these assert on responses rather than on log lines
//!
//! The harness collects the server's stderr with `read_to_string`, which blocks until the process
//! exits — so a test cannot read a log line while the server is running, and one that tried would
//! assert against an empty buffer. Every test here therefore waits for an **observable effect**: a
//! response whose status can only be explained by the watcher having run. That is the stronger
//! assertion anyway, because a log line proves the loop fired and this proves the action is wired
//! to it.

use std::time::{Duration, Instant};

use crate::harness::*;

/// Poll `condition` until it holds, then fail with the server's diagnostics.
///
/// Polling rather than a fixed sleep: the interval and the action are both asynchronous, so a fixed
/// sleep is either flaky or slow and this is neither.
fn wait_until(
    server: &mut Server,
    what: &str,
    timeout: Duration,
    mut condition: impl FnMut() -> bool,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "timed out after {timeout:?} waiting for {what}\n\ndiagnostics:\n{}",
        server.diagnostics()
    );
}

fn stop(server: &mut Server) {
    let _ = server.child.kill();
    let _ = server.child.wait();
}

/// The configuration for one route whose mount is replaced by a reload.
fn config_with_mount(document_root: &str, mount: &str) -> String {
    format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\
         \n[server.static_files]\nenabled = true\n\
         \n[[server.routes]]\npath_prefix = \"/site\"\nroot = {mount}\npolicy = \"static\"\n\
         \n[server.reload]\ndirs = [\"app\"]\ninterval = \"100ms\"\non_change = \"reload\"\n"
    )
}

#[test]
fn a_changed_file_reloads_the_configuration_before_the_server_stops() {
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-reload-apply-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("app")).expect("create the tree");
    std::fs::create_dir_all(root.join("pages")).expect("create the pages directory");
    std::fs::create_dir_all(root.join("second")).expect("create the second mount");
    std::fs::write(root.join("app/Demo.php"), "<?php\n").expect("write the source");
    std::fs::write(root.join("pages/index.html"), "<h1>one</h1>").expect("write a page");
    std::fs::write(root.join("second/index.html"), "<h1>two</h1>").expect("write a page");

    let document_root = toml_string(&root.display().to_string());
    let config = config_with_mount(
        &document_root,
        &toml_string(&root.join("pages").display().to_string()),
    );
    let config_path = root.join("volucer.toml");
    std::fs::write(&config_path, &config).expect("write the config");

    let mut server = Server::start(&binary, &config_path).expect("the server starts");
    assert!(
        server.banner_mentions("reload:"),
        "the banner must say a watcher is running, or an operator cannot tell the feature is on:\n{}",
        server.banner
    );
    assert!(
        server.banner_mentions("100ms"),
        "and at what interval:\n{}",
        server.banner
    );
    let address = server
        .http_address
        .clone()
        .expect("the fixture configures an HTTP listener");

    // The route works before the change. A route that never worked would make the assertion after
    // it meaningless, because "still broken" would look like a pass.
    let before = http_get(&address, "/site/index.html");
    assert_eq!(before.status, 200, "the route must work first: {before:?}");
    assert_eq!(before.text(), "<h1>one</h1>");

    // Move the mount, so only the *configuration* being re-read can produce the new page.
    // Changing a file's contents would prove nothing: it is served from disk either way.
    //
    // The edit lands after the first tick has primed the snapshot, which is what makes it a change.
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(
        &config_path,
        config_with_mount(
            &document_root,
            &toml_string(&root.join("second").display().to_string()),
        ),
    )
    .expect("rewrite the config");
    std::fs::write(root.join("app/Demo.php"), "<?php\n// touched\n").expect("touch the source");

    wait_until(
        &mut server,
        "the new mount to be served",
        Duration::from_secs(20),
        || {
            let response = http_get(&address, "/site/index.html");
            response.status == 200 && response.text() == "<h1>two</h1>"
        },
    );

    stop(&mut server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_watcher_is_off_when_the_table_is_absent() {
    // The default must cost nothing and print nothing: "off" is `[reload]` absent, and a banner
    // line for a feature nobody configured is the noise `check` exists to avoid.
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-no-reload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the tree");
    std::fs::write(root.join("index.html"), "<h1>home</h1>").expect("write a page");

    let document_root = toml_string(&root.display().to_string());
    let config = format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\
         \n[server.static_files]\nenabled = true\n"
    );
    let config_path = root.join("volucer.toml");
    std::fs::write(&config_path, &config).expect("write the config");

    let mut server = Server::start(&binary, &config_path).expect("the server starts");
    assert!(
        !server.banner_mentions("reload:"),
        "no table means no watcher, and the banner must not claim one:\n{}",
        server.banner
    );

    stop(&mut server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_unknown_backend_is_a_startup_failure() {
    // `backends` is validated against the deployment's real names, so a typo is a refusal that
    // names it rather than a watcher that starts and silently rolls nothing.
    //
    // `check` rather than `serve`, because `check` resolves the same lists without starting a
    // worker — and the property under test is the *validation*, not the process's lifecycle. A
    // `serve` fixture would need a backend that boots, which would make the test about PHP instead.
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-reload-typo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("app")).expect("create the tree");
    std::fs::write(root.join("app/Demo.php"), "<?php\n").expect("write the source");

    let document_root = toml_string(&root.display().to_string());
    let config = format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\
         \n[backends.app]\nkind = \"worker\"\ncommand = \"php worker.php\"\n\
         \n[server.reload]\ndirs = [\"app\"]\nbackends = [\"nope\"]\n"
    );
    let config_path = root.join("volucer.toml");
    std::fs::write(&config_path, &config).expect("write the config");

    let output = run_to_exit(
        &binary,
        &["check", "-c", &config_path.display().to_string()],
    );
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "an unknown backend must be reported rather than accepted: {text}"
    );
    assert!(
        text.contains("nope"),
        "the refusal must name the backend that does not exist: {text}"
    );
    assert!(
        text.contains("app"),
        "and the ones that do, so the typo is fixable from the message: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
