//! The commands beside `serve`, and the configuration layer they all read.
//!
//! `version`, `health`, `check`, the `--config` and `--override` grammar, and the include merge.
//! These are the tests that run the binary and read what it printed, which is the only way to
//! assert on a command-line surface at all.

#[cfg(unix)]
use std::path::Path;
use std::process::Command;
#[cfg(unix)]
use std::time::{Duration, Instant};

use crate::harness::*;

/// `version` reports the build's own facts, so an operator can check the PHP
/// floor from a shell without opening the documentation.
#[test]
fn version_prints_the_protocol_and_the_php_floor() {
    require_binary!(binary);

    let output = Command::new(&binary)
        .arg("version")
        .output()
        .expect("the version command runs");
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);

    assert!(text.contains("worker protocol"), "{text}");
    assert!(
        text.contains("php floor:        8.2"),
        "the floor a build claims must be the floor it has: {text}"
    );
    assert!(text.contains("FastCGI"), "{text}");
    assert!(
        text.contains("tls-alpn-01"),
        "the challenge a build performs must be advertised, because it is the difference between \
         a deployment that can be issued a certificate and one that cannot: {text}"
    );
    assert!(
        !text.contains("spawn_fpm"),
        "a removed backend must not be advertised: {text}"
    );
}

/// `health` is what a `HEALTHCHECK` runs, so its exit status is the interface.
///
/// The `scratch` image has no shell and no `curl`, which is the whole reason this subcommand
/// exists — and it means the only thing Docker reads is the exit code. Every case here is asserted
/// on the code rather than on the message, except where the message is what an operator would read
/// out of `docker inspect` afterwards.
#[test]
fn health_reads_its_target_from_the_configuration_and_exits_on_the_answer() {
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-health-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");
    std::fs::write(root.join("index.html"), "hello").expect("write a document");

    // A wildcard bind, because that is what a container uses and it is the case a naive probe gets
    // wrong: `0.0.0.0:2114` is not a destination, so `health` has to map it to loopback. The content
    // port is allocated by the OS; the status port is reserved here, because a probe reads the
    // *file* and `:0` means "the OS decides", which is a number no configuration can state.
    let document_root = toml_string(&root.display().to_string());
    let status_port = free_port_run(1).expect("a free port for the status listener");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\n\
         [status]\nlisten = \"127.0.0.1:{status_port}\"\n"
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        let _ = std::fs::remove_dir_all(&root);
        return;
    };
    let Some(status_address) = server.status_address.clone() else {
        panic!("the status listener did not report an address; the banner was not parsed");
    };
    assert!(
        status_address.ends_with(&format!(":{status_port}")),
        "the reserved port was taken between the probe and the bind ({status_address}); the \
         assertions below would probe a port nothing listens on"
    );

    let run = |args: &[&str]| {
        Command::new(&binary)
            .arg("health")
            .args(args)
            .output()
            .expect("the health command runs")
    };

    // The configuration names the listener, so a `HEALTHCHECK` in an image does not have to know
    // the port — and does not break when a deployment moves it.
    let healthy = run(&["--config", config_path.to_str().expect("a utf-8 path")]);
    assert!(
        healthy.status.success(),
        "a running server must answer /health: {healthy:?}"
    );

    // `/ready` is the traffic question, and a server with nothing to boot is ready. Its own flag
    // rather than a second subcommand, because the two are one probe with one different path.
    let ready = run(&[
        "--config",
        config_path.to_str().expect("a utf-8 path"),
        "--ready",
    ]);
    assert!(
        ready.status.success(),
        "a ready server answers /ready: {ready:?}"
    );

    // The same listener, addressed explicitly. This is the shape an operator debugging by hand
    // uses, and it must agree with the configuration-derived one.
    let url = format!("http://{status_address}/health");
    let by_url = run(&["--url", &url]);
    assert!(by_url.status.success(), "{by_url:?}");

    // A 404 is a failed probe, not a pass. `curl -f` is what a shell health check usually writes,
    // and the whole point of reproducing it is that a `200`-agnostic check would report an image
    // whose `[status]` table is missing as healthy.
    let missing = run(&["--url", &format!("http://{status_address}/nonexistent")]);
    assert!(
        !missing.status.success(),
        "a 404 must fail the probe: {missing:?}"
    );
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("404"),
        "the status code has to be in the health log, or `docker inspect` says only \
         `unhealthy`: {stderr}"
    );

    // Nothing listening. The timeout is short because the failure is a refusal here, not a hang.
    let refused = run(&["--url", "http://127.0.0.1:1/health", "--timeout-ms", "200"]);
    assert!(
        !refused.status.success(),
        "a closed port must fail the probe: {refused:?}"
    );

    // An `https://` probe against this plaintext listener fails at the handshake, and says so as
    // a TLS failure rather than as a timeout or a malformed response. (With `[status.tls]`
    // configured the probe reads `https://` and the trust anchor from the file; see the status
    // listener's own tests.)
    let tls = run(&["--url", &format!("https://{status_address}/health")]);
    assert!(!tls.status.success(), "{tls:?}");
    assert!(
        String::from_utf8_lossy(&tls.stderr).contains("TLS to"),
        "an https probe against a plaintext listener must fail at the handshake: {}",
        String::from_utf8_lossy(&tls.stderr)
    );

    // A scheme the probe does not speak is refused by name rather than attempted.
    let unsupported = run(&["--url", "ftp://127.0.0.1:2114/health"]);
    assert!(!unsupported.status.success(), "{unsupported:?}");
    assert!(
        String::from_utf8_lossy(&unsupported.stderr).contains("not an http:// or https:// URL"),
        "an unsupported scheme must be refused by name: {}",
        String::from_utf8_lossy(&unsupported.stderr)
    );

    // A configuration with no `[status]` serves no probe at all. That is a
    // failure and not a skip: a container built from such a file cannot be health checked, and
    // reporting it healthy would hide the misconfiguration behind a green status.
    let bare = root.join("bare.toml");
    std::fs::write(
        &bare,
        format!("[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {document_root}\n"),
    )
    .expect("write a config with no probe listener");
    let no_listener = run(&["--config", bare.to_str().expect("a utf-8 path")]);
    assert!(!no_listener.status.success(), "{no_listener:?}");
    assert!(
        String::from_utf8_lossy(&no_listener.stderr).contains("[status]"),
        "the message has to name the missing table: {}",
        String::from_utf8_lossy(&no_listener.stderr)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A wildcard listener is what a container actually binds, and it is not a destination.
///
/// `0.0.0.0:2114` and `[::]:2114` are what an image's configuration says when the listener has to
/// be reachable from outside the container. Connecting to them is not what a probe means, so
/// `health` maps them to loopback — and this asserts the mapping on the strings, because the
/// failure it prevents (a health check that passes on a developer's machine and fails in the
/// image) is otherwise only observable by building one.
#[test]
fn health_probes_loopback_for_a_wildcard_listener() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-health-wild-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");
    std::fs::write(root.join("index.html"), "hello").expect("write a document");

    // `127.0.0.1:0` for the content listener so the test does not depend on a free fixed port, and
    // a wildcard for the status listener because that is the case under test.
    let document_root = toml_string(&root.display().to_string());
    let port = free_port_run(1).expect("a free port for the status listener");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\n\
         [status]\nlisten = \"0.0.0.0:{port}\"\n"
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(_server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        let _ = std::fs::remove_dir_all(&root);
        return;
    };

    let output = Command::new(&binary)
        .arg("health")
        .arg("--config")
        .arg(&config_path)
        .output()
        .expect("the health command runs");
    assert!(
        output.status.success(),
        "a wildcard listener has to be probed on loopback, not on 0.0.0.0: {output:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `check` describes the sites a deployment will serve, and where a route still
/// checks the filesystem.
///
/// The route line is the point of the second half: `skip_stat` is inferred rather than
/// written, so the only way an operator can see the saving is if `check` prints it.
#[test]
fn check_describes_the_sites_and_the_routes_that_skip_the_stat() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-check-sites-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("a")).expect("create a site root");
    std::fs::create_dir_all(root.join("b")).expect("create a site root");

    let config_path = root.join("volucer.toml");
    let config = format!(
        r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
document_root = {root}

[backends.app]
kind = "worker"
command = "php worker.php"

[backends.cgi]
kind = "spawn_cgi"
binary = 'C:\php\php-cgi.exe'

[[server.routes]]
path_prefix = "/api"
backend = "app"

[[server.routes]]
path_prefix = "/legacy"
backend = "cgi"

[[server.routes]]
path_suffix = ".php"
backend = "cgi"

[sites.a]
hosts = ["a.test", "*.a.test"]
document_root = {a}
front_controller = false
serve_only = "static"

[sites.b]
hosts = ["b.test"]
document_root = {b}
default_backend = "cgi"
"#,
        root = toml_string(&root.display().to_string()),
        a = toml_string(&root.join("a").display().to_string()),
        b = toml_string(&root.join("b").display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let output = Command::new(&binary)
        .arg("check")
        .arg("--config")
        .arg(&config_path)
        .output()
        .expect("the check command runs");
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);

    // The site table, with each site's own settings rather than the server's.
    assert!(text.contains("sites:"), "{text}");
    assert!(text.contains("a: a.test, *.a.test"), "{text}");
    assert!(text.contains("b: b.test"), "{text}");
    assert!(
        text.contains("serve only:       static"),
        "a site's serve_only must be reported, not the server's: {text}"
    );
    assert!(
        text.contains("front controller: (none: only real .php files are served)"),
        "`front_controller = false` must be reported as such: {text}"
    );
    assert!(
        text.contains("default backend:  cgi"),
        "a site's own default backend must be reported: {text}"
    );

    // Three routes, two reasons to skip and one route that must not:
    // `/api` goes to a worker, which reads the path as metadata and never interprets it;
    // `.php` pins a script extension, so the file can only be PHP;
    // `/legacy` goes to `php-cgi` with a prefix, which proves nothing about the
    // extension — `/legacy/config.json` would be emitted verbatim — so the stat stays.
    assert!(
        text.contains("stat: skipped"),
        "the saving must be visible: {text}"
    );
    assert!(
        text.matches("stat: skipped").count() == 2,
        "the worker and suffix routes skip, the prefix route does not: {text}"
    );
    let legacy = text
        .lines()
        .position(|line| line.contains("/legacy") && line.contains("-> cgi"))
        .expect("the /legacy route is printed");
    assert!(
        !text
            .lines()
            .nth(legacy + 1)
            .unwrap_or("")
            .contains("stat: skipped"),
        "a prefix route proves nothing about the extension and must keep the stat: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A configuration spread across files is a configuration an operator can find their way around:
/// `check` names every file it merged, in merge order, and reports the values the *last* of them
/// left in force.
///
/// Asserted through the binary rather than through the loader because three things have to line
/// up and only two of them are in the loader: the merge, the report, and the fact that `check` and
/// `serve` load a file through the same path — a `check` that understood includes while `serve` did
/// not would report a deployment it would not start.
#[test]
fn check_names_the_files_it_merged() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-check-includes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("conf.d")).expect("create the drop-in directory");
    std::fs::write(root.join("index.html"), "hello").expect("write a document");

    let document_root = toml_string(&root.display().to_string());
    // The base file holds the listener the drop-in overrides, so the *reported* value proves the
    // drop-in was read after it rather than merely read.
    std::fs::write(
        root.join("conf.d/10-base.toml"),
        "[server]\nhttp = \"127.0.0.1:1111\"\n",
    )
    .expect("write the base file");
    std::fs::write(
        root.join("conf.d/50-server.toml"),
        "[server]\nhttp = \"127.0.0.1:8080\"\n",
    )
    .expect("write the drop-in");

    let config_path = root.join("volucer.toml");
    std::fs::write(
        &config_path,
        format!(
            "include = [\"conf.d\"]\n[server]\ndocument_root = {document_root}\n\
             [backends.app]\nkind = \"worker\"\ncommand = \"php worker.php\"\n"
        ),
    )
    .expect("write the config");

    let output = Command::new(&binary)
        .arg("check")
        .arg("--config")
        .arg(&config_path)
        .output()
        .expect("the check command runs");
    assert!(
        output.status.success(),
        "check must accept an included configuration: {output:?}"
    );
    let text = String::from_utf8_lossy(&output.stdout);

    // Every file, in merge order: the drop-in wins over the base, and the main file wins over both.
    let base = text
        .lines()
        .position(|line| line.contains("10-base.toml"))
        .unwrap_or_else(|| panic!("the base file must be named: {text}"));
    let drop_in = text
        .lines()
        .position(|line| line.contains("50-server.toml"))
        .unwrap_or_else(|| panic!("the drop-in must be named: {text}"));
    let main = text
        .lines()
        .position(|line| line.contains("volucer.toml (this file)"))
        .unwrap_or_else(|| panic!("the naming file must be marked: {text}"));
    assert!(
        base < drop_in && drop_in < main,
        "the files must be listed in the order they are merged: {text}"
    );
    assert!(
        text.contains("http:    127.0.0.1:8080"),
        "the last file to set the listener must be the one in force: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A single-file deployment's report is unchanged: no file list, because there is nothing to list.
///
/// The negative half of the test above, and worth stating: `check` is the command an operator runs
/// after every edit, and a new block of output on every deployment would be noise.
#[test]
fn check_prints_no_file_list_for_one_file() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-check-one-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");
    std::fs::write(root.join("index.html"), "hello").expect("write a document");

    let config_path = root.join("volucer.toml");
    std::fs::write(
        &config_path,
        format!(
            "[server]\nhttp = \"127.0.0.1:8080\"\ndocument_root = {}\n",
            toml_string(&root.display().to_string())
        ),
    )
    .expect("write the config");

    let output = Command::new(&binary)
        .arg("check")
        .arg("--config")
        .arg(&config_path)
        .output()
        .expect("the check command runs");
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        !text.contains("files (in merge order"),
        "a one-file deployment has no merge order to print: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The dotted default is what makes a configuration inside the document root safe to serve.
///
/// A `volucer.toml` written beside `document_root = "."` is a file the static layer would answer
/// for. Every fixture in this file keeps its configuration *outside* the root. With `.volucer.toml`
/// the same deployment is safe by default, because the static layer answers `404` for any dotfile.
///
/// Run through `check` rather than `serve`: the resolution rule is what is under test, and a test
/// that bound a port would fail for a port reason and say nothing about which file was read.
#[test]
fn a_dotfile_is_found_when_no_name_is_given() {
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-dotfile-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");
    std::fs::write(root.join("index.html"), "hello").expect("write a document");

    let dotfile = root.join(".volucer.toml");
    let config = format!(
        "[server]\nhttp = \"127.0.0.1:8080\"\ndocument_root = {}\n",
        toml_string(&root.display().to_string())
    );
    std::fs::write(&dotfile, &config).expect("write the dotfile");

    // No `--config`: the discovery order is what is under test, and it reads the working directory
    // — which is why this is the one place a test starts the child in a directory of its own.
    let found = Command::new(&binary)
        .arg("check")
        .current_dir(&root)
        .output()
        .expect("the check command runs");
    assert!(found.status.success(), "{found:?}");
    let text = String::from_utf8_lossy(&found.stdout);
    assert!(
        text.contains("configuration: .volucer.toml"),
        "the dotfile must be the file that was read: {text}"
    );

    // With both names present the documented one wins, so an existing deployment keeps reading the
    // file it already has rather than being switched to a different one by this change.
    let documented = root.join("volucer.toml");
    std::fs::write(
        &documented,
        config.replace("127.0.0.1:8080", "127.0.0.1:8081"),
    )
    .expect("write the documented name");

    let preferred = Command::new(&binary)
        .arg("check")
        .current_dir(&root)
        .output()
        .expect("the check command runs");
    assert!(preferred.status.success(), "{preferred:?}");
    let text = String::from_utf8_lossy(&preferred.stdout);
    assert!(
        text.contains("configuration: volucer.toml") && text.contains("127.0.0.1:8081"),
        "the documented name must win, and the listener it sets must be the one reported: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `VOLUCER_CONFIG` names the file when no `-c` does — including for the probes, which have no
/// other way to be pointed at a file a fixed `CMD` was not given.
///
/// `-c` still wins, which is the half that keeps a hand-run command honest when the variable was
/// exported in a shell days ago.
#[test]
fn the_environment_names_the_configuration_file() {
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-env-config-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");

    let named = root.join("custom.toml");
    std::fs::write(&named, "[server]\nhttp = \"127.0.0.1:8082\"\n").expect("write the config");
    let other = root.join("other.toml");
    std::fs::write(&other, "[server]\nhttp = \"127.0.0.1:8083\"\n")
        .expect("write the other config");

    let from_env = Command::new(&binary)
        .arg("check")
        .env("VOLUCER_CONFIG", &named)
        .current_dir(&root)
        .output()
        .expect("the check command runs");
    assert!(from_env.status.success(), "{from_env:?}");
    let text = String::from_utf8_lossy(&from_env.stdout);
    assert!(
        text.contains("127.0.0.1:8082"),
        "VOLUCER_CONFIG must be the file that was read: {text}"
    );

    let by_flag = Command::new(&binary)
        .arg("check")
        .arg("--config")
        .arg(&other)
        .env("VOLUCER_CONFIG", &named)
        .current_dir(&root)
        .output()
        .expect("the check command runs");
    assert!(by_flag.status.success(), "{by_flag:?}");
    let text = String::from_utf8_lossy(&by_flag.stdout);
    assert!(
        text.contains("127.0.0.1:8083"),
        "-c must win over the variable: {text}"
    );

    // A variable naming a file that is not there is an error rather than a silent fallback to the
    // defaults: an operator who exported a typo has said "read this file", exactly as `-c` does.
    let missing = Command::new(&binary)
        .arg("check")
        .env("VOLUCER_CONFIG", root.join("not-there.toml"))
        .current_dir(&root)
        .output()
        .expect("the check command runs");
    assert!(
        !missing.status.success(),
        "a named file that is missing must fail: {missing:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A cycle is refused by `check` and by `serve` alike, because they share the loader — and the
/// message names the chain rather than one file.
#[test]
fn check_refuses_an_include_cycle() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-check-cycle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");

    let config_path = root.join("volucer.toml");
    std::fs::write(&config_path, "include = [\"volucer.toml\"]\n").expect("write the config");

    let output = Command::new(&binary)
        .arg("check")
        .arg("--config")
        .arg(&config_path)
        .output()
        .expect("the check command runs");
    assert!(
        !output.status.success(),
        "a cycle must be an error: {output:?}"
    );
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(
        text.contains("returns to a file"),
        "the message must name the cycle: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A running server serves a configuration assembled from includes, and a `SIGHUP` picks up an
/// edit to an **included** file.
///
/// The reload half is the one worth asserting: reading the files once at startup and never again
/// would make `conf.d` a directory whose contents are frozen when the process starts, which is the
/// opposite of why anyone puts files there. Unix-only for the same reason every reload test here
/// is: the mechanism is a signal.
#[cfg(unix)]
#[test]
fn serve_and_reload_follow_includes() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-serve-includes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("conf.d")).expect("create the drop-in directory");
    let first = root.join("first");
    let second = root.join("second");
    for dir in [&first, &second] {
        std::fs::create_dir_all(dir).expect("create a document root");
    }
    std::fs::write(first.join("whoami.txt"), "first").expect("write the marker");
    std::fs::write(second.join("whoami.txt"), "second").expect("write the marker");

    // The document root lives in the *included* file, so what the server serves is evidence that
    // the include was read rather than evidence of a default.
    let drop_in = root.join("conf.d/50-server.toml");
    let drop_in_for = |dir: &Path| {
        format!(
            "[server]\ndocument_root = {}\n\n[server.static_files]\nenabled = true\n",
            toml_string(&dir.display().to_string())
        )
    };
    std::fs::write(&drop_in, drop_in_for(&first)).expect("write the drop-in");

    let config_path = root.join("volucer.toml");
    std::fs::write(
        &config_path,
        "include = [\"conf.d\"]\n\n[server]\nhttp = \"127.0.0.1:0\"\n",
    )
    .expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        let _ = std::fs::remove_dir_all(&root);
        return;
    };
    let address = server
        .http_address
        .clone()
        .expect("the config asks for an http listener");

    assert_eq!(
        http_get(&address, "/whoami.txt").text(),
        "first",
        "the document root must come from the included file"
    );

    // Edit the drop-in and reload: the new root has to be read from disk, which is what makes
    // `conf.d` worth having.
    std::fs::write(&drop_in, drop_in_for(&second)).expect("rewrite the drop-in");
    let Some(()) = signal(&server.child, SIGHUP) else {
        eprintln!("skipping: could not signal the server");
        return;
    };

    // Polled rather than slept on, like every other reload test here: the signal is delivered
    // asynchronously, and the answer *is* the observable.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut answer = String::new();
    while Instant::now() < deadline {
        answer = http_get(&address, "/whoami.txt").text();
        if answer == "second" {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        answer, "second",
        "a reload must re-read an included file, on the same listener"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// An upstream route skips the `stat`, and the per-request-reset line describes it honestly.
///
/// Both are *silent* failures: neither is a compile error, and each is a place the new backend
/// kind is accepted and then described wrongly. The `stat` one has a real consequence — an upstream
/// routes on the URL its own way, so volucer resolving the path to a script would check a file
/// nothing reads, and a path naming no file would be a 404 for a request the origin wanted.
///
/// Asserted through `check` rather than through the function, because the question the bug asked is
/// "what does an operator see", and because `check` is where the two readers of these rules meet.
#[test]
fn check_describes_an_upstream_and_skips_the_stat_for_its_routes() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-check-upstream-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the root");

    let config_path = root.join("volucer.toml");
    let config = format!(
        r#"
[server]
default_backend = "node"
http = "127.0.0.1:8080"
document_root = {root}

[backends.node]
kind = "upstream"
origin = "http://127.0.0.1:3000"

[backends.cgi]
kind = "spawn_cgi"
binary = 'C:\php\php-cgi.exe'

# A prefix route: it proves nothing about the extension, so a *CGI* backend keeps the stat.
[[server.routes]]
path_prefix = "/legacy"
backend = "cgi"

# The same shape pointed at the upstream: the path is the origin's business, so no stat.
[[server.routes]]
path_prefix = "/api"
backend = "node"
"#,
        root = toml_string(&root.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let output = Command::new(&binary)
        .arg("check")
        .arg("--config")
        .arg(&config_path)
        .output()
        .expect("the check command runs");
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);

    // 1. The kind is named, and the reset line does not claim either of the two things that
    //    existed before it.
    assert!(text.contains("node: upstream"), "{text}");
    assert!(
        text.contains("per-request reset: not applicable"),
        "an upstream owns its own request scope, and neither of the two older answers is true \
         of it: {text}"
    );
    // And the line that existed while this build could not serve an upstream is gone. It is
    // asserted as *absent* rather than deleted from the test, because "check tells the operator
    // nothing about a capability it has" is the property, and a later change that reintroduced a
    // permanent warning would be the same mistake in the other direction.
    assert!(
        !text.contains("not served yet"),
        "an upstream is served now, so `check` must not warn about it: {text}"
    );

    // 2. `/api` skips the stat, `/legacy` does not — the contrast is what makes this a test of
    //    the rule rather than of the word "skipped" appearing somewhere.
    let route_line = |prefix: &str, backend: &str| {
        text.lines()
            .position(|line| line.contains(prefix) && line.contains(&format!("-> {backend}")))
            .unwrap_or_else(|| panic!("the {prefix} route is printed: {text}"))
    };
    let api = route_line("/api", "node");
    assert!(
        text.lines()
            .nth(api + 1)
            .unwrap_or("")
            .contains("stat: skipped"),
        "an upstream does not read the path, so a route to one must skip the stat: {text}"
    );
    let legacy = route_line("/legacy", "cgi");
    assert!(
        !text
            .lines()
            .nth(legacy + 1)
            .unwrap_or("")
            .contains("stat: skipped"),
        "a prefix route to a CGI backend proves nothing about the extension, so the stat stays: \
         {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A whole deployment from the command line: no `volucer.toml` at all.
///
/// The failure this pins is the one that made the feature necessary — `Config::load` read a file
/// unconditionally, so a container that had a `CMD` and nothing to mount could not start. The
/// document root is given by `-o` and the listener by `--listen`, which is also the pair that
/// proves the two mechanisms cooperate rather than one shadowing the other.
#[test]
fn a_configuration_can_be_the_command_line_alone() {
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-no-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("public")).expect("create the document root");
    std::fs::write(root.join("public/hello.txt"), "from-the-command-line")
        .expect("write a document");

    // `--listen` with port 0, read back from the banner: the assertion is about configuration, not
    // about a port, and a reserved port would be one more thing to get wrong.
    let root_arg = format!("server.document_root={}", root.join("public").display());
    let args = [
        "serve",
        "--listen",
        "127.0.0.1:0",
        "-o",
        &root_arg,
        "-o",
        "server.static_files.enabled=true",
    ];
    let os_args: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
    let Some(server) = Server::spawn_args(&binary, &os_args, Some(&root)) else {
        eprintln!("skipping: the server did not start");
        let _ = std::fs::remove_dir_all(&root);
        return;
    };

    let address = server
        .http_address
        .clone()
        .expect("--listen configures an http listener");
    assert_eq!(
        http_get(&address, "/hello.txt").text(),
        "from-the-command-line",
        "-o server.document_root must reach the static layer"
    );
    assert!(
        !root.join("volucer.toml").exists(),
        "the test directory must have no configuration file, or it would prove nothing"
    );
    // Both default names, because the discovery order now has two: leaving the dotfile behind
    // would make this test pass for the wrong reason on a machine that happened to have one.
    assert!(
        !root.join(".volucer.toml").exists(),
        "the test directory must have no configuration file at either default name"
    );

    // `check` is the rehearsal of exactly that command line, so it has to accept it too — and to
    // say where the configuration came from, since a fileless deployment has no path to print.
    let check = run_to_exit(
        &binary,
        &[
            "check",
            "--listen",
            "127.0.0.1:0",
            "-o",
            &root_arg,
            "-o",
            "server.static_files.enabled=true",
        ],
    );
    assert!(check.status.success(), "{check:?}");
    let stdout = String::from_utf8_lossy(&check.stdout);
    assert!(
        stdout.contains("configuration: command line"),
        "a fileless deployment must be named as such: {stdout}"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// `-o` beats the file, and `-o` beats `--listen`.
///
/// The precedence rule has two halves and both are order-dependent in the code: the pairs are laid
/// on the file's table, and the sugar is placed before the `-o` list. A test that only checked "a
/// file may be overridden" would pass against an implementation where `-o` won by accident of
/// argument order on the command line, so `--listen` is given a port that would *fail to bind* if
/// it were the one used.
#[test]
fn an_override_wins_over_the_file_and_over_the_listen_sugar() {
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-override-wins-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let from_file = root.join("from-file");
    let from_flag = root.join("from-flag");
    for dir in [&from_file, &from_flag] {
        std::fs::create_dir_all(dir).expect("create a document root");
    }
    std::fs::write(from_file.join("whoami.txt"), "FILE").expect("write the marker");
    std::fs::write(from_flag.join("whoami.txt"), "FLAG").expect("write the marker");

    let Some(ports) = free_port_run(2) else {
        eprintln!("skipping: no two free ports");
        let _ = std::fs::remove_dir_all(&root);
        return;
    };
    let (sugar_port, override_port) = (ports, ports + 1);

    let config_path = root.join("volucer.toml");
    std::fs::write(
        &config_path,
        format!(
            "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {}\n\n\
             [server.static_files]\nenabled = true\n",
            toml_string(&from_file.display().to_string())
        ),
    )
    .expect("write the config");

    let document_root = format!("server.document_root={}", from_flag.display());
    let http = format!("server.http=127.0.0.1:{override_port}");
    let listen = format!("127.0.0.1:{sugar_port}");
    let server = Server::start_with(
        &binary,
        &config_path,
        &["--listen", &listen, "-o", &document_root, "-o", &http],
    );
    let Some(server) = server else {
        let _ = std::fs::remove_dir_all(&root);
        panic!("the server did not start; the banner would name the listener it chose");
    };

    assert!(
        server
            .http_address
            .as_deref()
            .is_some_and(|address| address.ends_with(&format!(":{override_port}"))),
        "-o server.http must win over --listen: the banner says {:?}",
        server.http_address
    );
    assert_eq!(
        http_get(&format!("127.0.0.1:{override_port}"), "/whoami.txt").text(),
        "FLAG",
        "-o server.document_root must win over the file's document_root"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// An index amendments or appends one element of an array of tables in the file.
///
/// **This is the case the syntax exists for.** `-o 'server.routes=[…]'` replaces the array, so
/// before indexing, a route that already existed could only be changed by editing the file — no
/// use to a container that mounts it read-only, or a unit file that wants one extra route. All
/// three effects are asserted on a running server: element 0 is untouched, element 1 keeps its
/// element but answers on a new prefix, and element 2 exists at all because the index appended it.
#[test]
fn an_override_index_amends_and_appends_routes_in_the_file() {
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-route-index-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let public = root.join("public");
    // A route's prefix is part of the path it resolves, so each route gets its own directory: what
    // makes "amended" visible is that `/two-amended` answers and, had element 1 kept its file
    // prefix, it would not.
    for (dir, file, body) in [
        ("one", "one.txt", "ONE"),
        ("two-amended", "amended.txt", "AMENDED"),
        ("three", "three.txt", "THREE"),
    ] {
        let dir = public.join(dir);
        std::fs::create_dir_all(&dir).expect("create a document root");
        std::fs::write(dir.join(file), body).expect("write the marker");
    }

    let Some(port) = free_port_run(1) else {
        eprintln!("skipping: no free port");
        let _ = std::fs::remove_dir_all(&root);
        return;
    };

    // Three prefixes, but only two routes: `/three` must not answer until an override adds it.
    let config_path = root.join("volucer.toml");
    std::fs::write(
        &config_path,
        format!(
            "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {}\n\n\
             [server.static_files]\nenabled = true\n\n\
             [[server.routes]]\npath_prefix = \"/one\"\npolicy = \"static\"\n\n\
             [[server.routes]]\npath_prefix = \"/two\"\npolicy = \"static\"\n",
            toml_string(&public.display().to_string())
        ),
    )
    .expect("write the config");

    let http = format!("server.http=127.0.0.1:{port}");
    let server = Server::start_with(
        &binary,
        &config_path,
        &[
            "-o",
            &http,
            "-o",
            "server.routes[1].path_prefix=/two-amended",
            "-o",
            "server.routes[2].path_prefix=/three",
            "-o",
            "server.routes[2].policy=static",
        ],
    );
    let Some(server) = server else {
        let _ = std::fs::remove_dir_all(&root);
        panic!("the server did not start");
    };

    let address = format!("127.0.0.1:{port}");
    assert_eq!(
        http_get(&address, "/one/one.txt").text(),
        "ONE",
        "element 0 must be untouched by an override that names element 1"
    );
    assert_eq!(
        http_get(&address, "/three/three.txt").text(),
        "THREE",
        "element 2 must be appended, since the file only had two"
    );
    assert_eq!(
        http_get(&address, "/two-amended/amended.txt").text(),
        "AMENDED",
        "element 1's own prefix must have been replaced by the override"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// An override the schema does not have is a startup error, exactly as a typo in the file is.
///
/// **This is the property the feature would be worse without.** A command line that accepted
/// `-o server.htpp=…` silently would be a deployment that looks configured, serves on the wrong
/// port, and gives an operator nothing to search for — which is why the override is laid onto a
/// *table* and deserialized by the same strict parser the file goes through.
#[test]
fn an_override_naming_an_unknown_key_is_refused() {
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-bad-key-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");

    // Via `serve`, which must refuse *before* it binds — the same `Source::load` `check` uses, and
    // the one an operator will actually run.
    let output = run_to_exit(
        &binary,
        &[
            "serve",
            "--listen",
            "127.0.0.1:0",
            "-o",
            "server.htpp=127.0.0.1:8080",
        ],
    );
    assert!(
        !output.status.success(),
        "a typo in an override must stop the server: {output:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("htpp"),
        "the refusal must name the key that is wrong: {stderr}"
    );

    // And the same through `check`, so the rehearsal cannot accept what the server refuses.
    let check = run_to_exit(&binary, &["check", "-o", "server.htpp=127.0.0.1:8080"]);
    assert!(!check.status.success(), "{check:?}");

    let _ = std::fs::remove_dir_all(&root);
}

/// A `-c` that names a file which is not there is still an error.
///
/// The distinction the fileless mode turns on: **no flag** means "the command line is my
/// configuration", while a flag naming a missing file means "I expected this file". Falling back
/// silently would turn a mistyped path into a server started from defaults, which is the failure a
/// typo most deserves to be caught as.
#[test]
fn an_explicit_config_that_does_not_exist_is_an_error() {
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-missing-c-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");
    let missing = root.join("nope.toml");

    for subcommand in ["serve", "check"] {
        let output = run_to_exit(
            &binary,
            &[
                subcommand,
                "--config",
                missing.to_str().expect("a utf-8 path"),
                "-o",
                "server.http=127.0.0.1:0",
            ],
        );
        assert!(
            !output.status.success(),
            "`{subcommand}` must refuse an explicitly named file that is not there: {output:?}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("nope.toml"),
            "the refusal must name the path it could not read: {stderr}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_https_only_configuration_starts_a_listener() {
    // `https` is an independently bound listener, so a configuration that states only
    // `https` has one. `serve` used to test `http` and `fastcgi` and refuse everything
    // else — while `validate` accepted an `https`-only file, so `volucer check` replied
    // `configuration OK` and `serve` then died with "no listener is configured". A
    // deployment whose whole point is to answer on :443 only could not start at all.
    //
    // The assertion is on the banner rather than on a request: the certificate here is
    // self-signed, and proving the handshake works is a different test. What this one
    // pins is that the listener exists, which is the fact that was wrong.
    require_binary!(binary);
    require_php_cgi!(php_cgi);

    let root = std::env::temp_dir().join(format!("volucer-https-only-{}", std::process::id()));
    std::fs::create_dir_all(root.join("public")).expect("create the document root");
    std::fs::write(
        root.join("public/index.php"),
        "<?php header('Content-Type: text/plain'); echo 'ok';",
    )
    .expect("write the front controller");

    // A certificate and key, generated with the same `openssl` a reader would use. Without
    // one, `[server.tls]` is a startup error, which would make this test pass for the
    // wrong reason.
    let certs = root.join("certs");
    std::fs::create_dir_all(&certs).expect("create the certificate directory");
    let made = Command::new("openssl")
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        ])
        .arg("-keyout")
        .arg(certs.join("default.key"))
        .arg("-out")
        .arg(certs.join("default.crt"))
        .args(["-subj", "/CN=localhost"])
        .output();
    match made {
        Ok(output) if output.status.success() => {}
        _ => {
            eprintln!("skipping: openssl is not available to make a certificate");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
    }

    let config = root.join("volucer.toml");
    let php_cgi = toml_string(&php_cgi.display().to_string());
    let config_path = config.clone();
    let config_for = move || {
        let port = free_port_run(1).expect("reserve a port");
        format!(
            "[server]\n\
             default_backend = \"cgi\"\n\
             https = \"127.0.0.1:{port}\"\n\
             document_root = \"./public\"\n\
             front_controller = \"index.php\"\n\
             \n\
             [server.tls]\n\
             certificate = \"certs/default.crt\"\n\
             key = \"certs/default.key\"\n\
             \n\
             [backends.cgi]\n\
             kind = \"spawn_cgi\"\n\
             binary = {php_cgi}\n\
             workers = 1\n"
        )
    };

    let server = start_server_with_config(&binary, &config_path, &config_for, "an https-only file");
    let banner = server.banner();
    assert!(
        banner.contains("https:") && banner.contains("(https)"),
        "the https listener was not announced; the banner says:\n{banner}"
    );
    assert!(
        banner.contains("http:             (disabled)"),
        "no plaintext listener was configured, so none should be announced:\n{banner}"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Unix-socket listeners.
//
// `unix:` used to be accepted by `parse_listener` — so `volucer check` passed — and then failed at
// bind with `invalid port value`, because both bind paths called `TcpListener::bind`. A settings file
// that validates and cannot start is the failure `check` exists to prevent, so the two halves are
// asserted together here: the socket binds, and a request reaches a backend over it.
//
// Unix only, because there is no unix socket on Windows. The *configuration* half is asserted on
// both platforms in `volucer-core`'s own tests, which is the half a Windows deployment can get wrong.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// The HTTP cache's report.
//
// The configuration half is asserted in `volucer-core`, where every rule and every inheritance path
// is a pure function of a file. What only the binary can answer is whether the *report* is a
// faithful statement of the resolved values — and a report that disagreed with the request path is
// the failure `check` exists to prevent, so this asserts the one number an operator compares against
// their own line.
// ---------------------------------------------------------------------------

/// `check` reports a site's cache as resolved, names an unused pool, and says a rule is unreachable.
///
/// Three things that appear nowhere in the file: the effective TTL a rule that states none inherits,
/// the shard count a pool got, and the fact that a pool no site names is memory nothing will fill.
#[test]
fn check_reports_the_cache_as_resolved() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-check-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("shop")).expect("create a site root");
    std::fs::create_dir_all(root.join("blog")).expect("create a site root");

    let config_path = root.join("volucer.toml");
    let config = format!(
        r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
document_root = {root}

[backends.app]
kind = "worker"
command = "php worker.php"

[server.cache]
enabled = true
max_bytes = "128MiB"
max_object_bytes = "1MiB"
default_ttl = "30s"
negative_ttl = "45s"

[server.cache.pools.tenant]
max_bytes = "64MiB"

[server.cache.pools.unused_pool]
max_bytes = "16MiB"

[sites.shop]
hosts = ["shop.test"]
document_root = {shop}
default_backend = "app"

[sites.shop.cache]
pool = "tenant"
default_ttl = "15s"

[[sites.shop.cache.rules]]
name = "catch-all"
paths = ["/*"]
ttl = "15s"

# **No `ttl`, deliberately.** The report has to say the number this rule inherits rather than the word
# "inherited", because the number is the answer an operator came for and it lives on a different line.
[[sites.shop.cache.rules]]
name = "inherits-the-default"
paths = ["/blog/*"]

[[sites.shop.cache.rules]]
name = "never-reached"
paths = ["/assets/*"]
ttl = "1h"
respect_origin_headers = false

[[sites.shop.cache.rules]]
name = "negative-caching"
status_codes = [404, 410]
ttl = "20s"

[sites.blog]
hosts = ["blog.test"]
document_root = {blog}
default_backend = "app"
"#,
        root = toml_string(&root.display().to_string()),
        shop = toml_string(&root.join("shop").display().to_string()),
        blog = toml_string(&root.join("blog").display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let output = Command::new(&binary)
        .arg("check")
        .arg("--config")
        .arg(&config_path)
        .output()
        .expect("the check command runs");
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);

    // The pools, with the bound each resolved to and the site each carries.
    assert!(text.contains("cache:"), "{text}");
    assert!(
        text.contains("pool default: 128 MiB"),
        "a bound is read back in the unit it was written in: {text}"
    );
    assert!(
        text.contains("pool tenant: 64 MiB"),
        "a second pool is its own line: {text}"
    );
    assert!(
        text.contains("no site selects this pool"),
        "a pool nothing fills is reported rather than sized silently: {text}"
    );

    // A site's own cache, with the inherited values it did not state made explicit.
    assert!(
        text.contains("shop.test") || text.contains("shop:"),
        "the site table names every site: {text}"
    );
    // The site's default_ttl, not the server's: this is the line that proves inheritance ran.
    assert!(
        text.contains("default ttl:     15s"),
        "a site's own default_ttl has to be what is reported: {text}"
    );
    assert!(
        text.contains("negative ttl:    45s"),
        "and a key the site did not state is inherited from the deployment: {text}"
    );
    // The status-only rule is described as such rather than as matching every request, which would
    // read as the opposite policy.
    assert!(
        text.contains("by response status"),
        "an overlay has to be described as one: {text}"
    );
    assert!(
        text.contains("UNREACHABLE"),
        "a rule an earlier one shadows must be reported: {text}"
    );
    assert!(text.contains("never-reached"), "and named: {text}");

    // **The lifetime a rule actually gets, not only the one it states.** "inherited" alone leaves the reader to
    // work out which number that is from another line — while the reason they are reading is to know what a
    // response will live for. The site's `default_ttl` is 15s and the catch-all is the only rule with an explicit
    // `ttl`, so `never-reached` is the one that must show an inherited value rather than the word alone.
    assert!(
        text.contains("ttl 15s (inherited)"),
        "a rule that states no ttl must show the number it inherits: {text}"
    );

    // **A rule that overrides `respect_origin_headers` has to say so on its own line.** The pool line above states
    // the pool's answer, and a reader would take it for every rule's: a rule whose `ttl` silently loses to an
    // origin's `Cache-Control` is the kind of surprise an operator cannot diagnose from a lifetime that does not
    // match what they wrote.
    assert!(
        text.contains("origin headers ignored"),
        "a rule that overrides the pool's answer must say so: {text}"
    );
    // And a rule that inherits stays quiet, so the line above is the only one that disagrees with the pool.
    assert_eq!(
        text.matches("origin headers ignored").count(),
        1,
        "only the rule that states the override is annotated: {text}"
    );

    // The two settings that change what a purge or a collapse *does*, both of which read as configured and behave
    // surprisingly if an operator assumes the other value.
    assert!(
        text.contains("purge mode:"),
        "the default purge mode has to be reported: {text}"
    );
    assert!(
        text.contains("hard — the entry is removed"),
        "and its effect, since soft and hard look identical from a purge's answer: {text}"
    );
    assert!(
        text.contains("collapse wait:"),
        "the one cache setting that can delay a request has to be reported: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A site that states a pool's bound is refused by name, before a type is built.
///
/// `deny_unknown_fields` would say `unknown field 'max_bytes'`, which is true and explains nothing:
/// the key exists, it belongs to the pool table. Asserted through the binary because the refusal is
/// what an operator sees, and a message is the whole value of this check.
#[test]
fn check_refuses_a_pool_bound_on_a_site() {
    require_binary!(binary);
    let root =
        std::env::temp_dir().join(format!("volucer-check-cache-site-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("shop")).expect("create a site root");

    let config_path = root.join("volucer.toml");
    let config = format!(
        r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
document_root = {root}

[backends.app]
kind = "worker"
command = "php worker.php"

[server.cache]
enabled = true

[sites.shop]
hosts = ["shop.test"]
document_root = {shop}
default_backend = "app"

[sites.shop.cache]
max_bytes = "1GiB"
"#,
        root = toml_string(&root.display().to_string()),
        shop = toml_string(&root.join("shop").display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let output = Command::new(&binary)
        .arg("check")
        .arg("--config")
        .arg(&config_path)
        .output()
        .expect("the check command runs");
    assert!(!output.status.success(), "the file must not be accepted");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        text.contains("sites.shop.cache.max_bytes is not a site key"),
        "the refusal has to name the site's own key: {text}"
    );
    assert!(
        text.contains("[server.cache]"),
        "and say where the key belongs: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A disk pool's report names its directory and still prints its own bound.
///
/// Storage and epoch are independent axes now: `driver = "disk"` moves entries to files while the
/// `[server.cache.epoch]` table decides whether invalidation is shared. `check` prints the resolved
/// directory against the configuration file, the pool's bound, and the shared epoch's settings.
#[test]
fn check_reports_a_disk_pool_and_a_shared_epoch_separately() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-check-disk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the root");

    let config_path = root.join("volucer.toml");
    let config = r#"
[server]
http = "127.0.0.1:8080"
document_root = "."

[server.cache]
enabled = true
driver = "disk"
path = "var/cache"
max_bytes = "64MiB"
eviction = "ttl-first"
max_object_bytes = "2MiB"

[server.cache.epoch]
driver = "local"

[server.cache.pools.assets]
max_object_bytes = "8MiB"
"#;
    std::fs::write(&config_path, config).expect("write the config");

    let output = Command::new(&binary)
        .arg("check")
        .arg("--config")
        .arg(&config_path)
        .output()
        .expect("the check command runs");
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);

    assert!(text.contains("driver:          disk"), "{text}");
    assert!(
        text.contains(&root.display().to_string()) && text.contains("var/cache"),
        "the disk path resolves against the configuration file: {text}"
    );
    assert!(
        text.contains("pool default: 64 MiB"),
        "a disk pool enforces its own byte bound: {text}"
    );
    assert!(
        text.contains("pool assets:"),
        "and so does a named disk pool: {text}"
    );
    assert!(
        text.contains("invalidation:    local"),
        "the epoch is reported separately from storage: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `check` reports the custom access-log template and per-site access-log tables, disabled sites,
/// and resolves site log paths against the configuration directory like the server's.
#[test]
fn check_reports_custom_and_per_site_access_logs() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-check-logs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the root");
    let config_path = root.join("volucer.toml");
    let config = r#"
[server]
http = "127.0.0.1:8080"
document_root = "."

[server.access_log]
path = "server.log"
format = "custom"
template = "$remote_addr $status"

[sites.alpha]
hosts = ["alpha.test"]
document_root = "alpha"

[sites.alpha.access_log]
path = "alpha.log"
format = "json"
request_id_header = "X-Alpha-Id"

[sites.quiet]
hosts = ["quiet.test"]
document_root = "quiet"
access_log = false
"#;
    std::fs::write(&config_path, config).expect("write config");
    for name in ["alpha", "quiet"] {
        std::fs::create_dir_all(root.join(name)).expect("create a site root");
    }

    let output = Command::new(&binary)
        .arg("check")
        .arg("--config")
        .arg(&config_path)
        .output()
        .expect("check runs");
    assert!(
        output.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("format: custom (the template below)"),
        "custom server format is named: {text}"
    );
    assert!(
        text.contains("template: $remote_addr $status"),
        "the custom template is printed: {text}"
    );
    assert!(text.contains("site access logs:"), "{text}");
    let alpha_line = format!("alpha: {}", root.join("alpha.log").display());
    assert!(
        text.contains(&alpha_line),
        "the site path resolves against the config directory ({alpha_line}): {text}"
    );
    assert!(
        text.contains("request id: adopt and echo X-Alpha-Id"),
        "{text}"
    );
    assert!(
        text.contains("quiet: disabled (false"),
        "a disabled site is reported as disabled: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
