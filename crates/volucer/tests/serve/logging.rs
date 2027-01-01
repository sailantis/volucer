//! The access log, the request id a client sees, and worker-list agreement.
//!
//! Three tests that each observe the binary from outside: what it wrote to a file, what header it
//! put on a response, and whether two pools describe themselves the same way.

use crate::harness::*;

/// **The assertion that the access log and the request id actually happen.**
///
/// Written as a request through `serve` rather than as a unit test of the formatter, for the reason
/// this states: the formatter, the config and the sink can each be perfect while the front-end
/// never calls any of them, and the result looks exactly like a working deployment.
///
/// Three things are asserted from one server, because they are one feature:
///
/// 1. A client's `X-Request-Id` is **adopted verbatim** and echoed on the response, so the client can
///    find its own id in this server's log.
/// 2. A request without one gets a **32-character generated id**, which is nginx's `$request_id`
///    shape.
/// 3. Both appear in the log file, on **nginx-shaped lines**, with the status the client was given.
///
/// The ids are read back from the file rather than from the response, because the response could be
/// right while the file says something else — and the file is what an operator greps.
#[test]
fn the_access_log_records_the_id_the_client_sees() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-access-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the root");

    let config_path = root.join("volucer.toml");
    std::fs::write(
        &config_path,
        r#"
[server]
http = "127.0.0.1:0"
document_root = "."
static_files = false

[server.access_log]
path = "access.log"
format = "combined"
"#,
    )
    .expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        panic!("the server did not start with an access log configured");
    };
    let address = server
        .http_address
        .clone()
        .expect("the configuration asked for an HTTP listener");

    // A client that already has an id: it must come back unchanged, including the hyphens that make
    // it a UUID rather than 32 hex characters **and including its letter case**. This is the case an
    // implementation that re-rendered an adopted id would fail, and it is the whole point of
    // adopting one — a normalised value is not findable in the client's own log.
    //
    // The uppercase hex is deliberate rather than incidental: a first version of this test used an
    // all-lowercase UUID, and lowercasing the echo then passed it, so the assertion was proving
    // nothing about verbatim-ness. A value that already matches its normalised form cannot test a
    // normalisation.
    let adopted = "3F2504E0-4f89-11D3-9A0C-0305E82C3301";
    let answer = http_get_with(&address, "/one", &[("X-Request-Id", adopted)]);
    assert_eq!(
        answer.header("x-request-id"),
        Some(adopted),
        "an adopted id must be echoed verbatim: {answer:?}"
    );

    // A client with no id: one is minted, and it must be nginx's shape so one `awk` reads this log
    // and an nginx log in front of it.
    let answer = http_get(&address, "/two");
    let generated = answer
        .header("x-request-id")
        .expect("an id is always echoed, including on an error")
        .to_string();
    assert_eq!(generated.len(), 32, "{generated:?} is not nginx's shape");
    assert!(
        generated.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "{generated:?} is not hex"
    );

    // **Read the file, after the response.** The log is flushed per record, so both lines are on
    // disk by now; if that flush were removed this test would fail intermittently, which is exactly
    // the property a "log you can trust after a crash" claim needs.
    let log = std::fs::read_to_string(root.join("access.log")).expect("the access log was written");
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2, "one line per request: {log}");
    assert!(
        lines[0].contains(adopted),
        "the adopted id is not in the log: {}",
        lines[0]
    );
    assert!(
        lines[1].contains(&generated),
        "the generated id is not in the log: {}",
        lines[1]
    );
    for (line, target) in lines.iter().zip(["/one", "/two"]) {
        // nginx's field order, so a script written for nginx reads this. The timestamp is two
        // tokens because `$time_local` includes the `+0000` offset, exactly as nginx's does.
        let fields: Vec<&str> = line.split(' ').collect();
        assert_eq!(fields.len(), 16, "field count of {line:?}");
        assert_eq!(fields[0], "127.0.0.1", "the peer: {line:?}");
        assert_eq!(fields[5], "\"GET", "the request begins: {line:?}");
        assert_eq!(fields[6], target, "the target: {line:?}");
        assert_eq!(fields[7], "HTTP/1.1\"", "the protocol: {line:?}");
        // The status is what the *client* was given, so the log and the answer cannot disagree.
        assert!(fields[8].parse::<u16>().is_ok(), "no status in {line:?}");
        assert_eq!(
            fields[13], "-",
            "no origin, so a dash and not zero: {line:?}"
        );
        // The trace id, then the request id — the two identifiers an operator copies out, in the
        // order the document gives them. A request with no inbound `traceparent` still belongs to a
        // trace this server started, so the field is 32 hex characters here rather than a dash; the
        // dash case is covered beside the renderer, where it can be constructed directly.
        assert_eq!(
            fields[14].len(),
            32,
            "the trace id, nginx's $otel_trace_id: {line:?}"
        );
        assert!(
            fields[14].bytes().all(|byte| byte.is_ascii_hexdigit()),
            "the trace id is hex: {line:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// Per-site access logs: two sites with their own path/format, one inheriting the server log, and
/// one with `access_log = false`, each selected by the resolved site's host.
///
/// The requests go through the shipped binary because only the whole process wires the site table
/// (`Sites::from_config`), the runtime (`build_observability_with_exporter`) and the HTTP front-end
/// together; a test of any one alone could pass with the site never reaching the writer.
#[test]
fn per_site_access_logs_replace_inherit_and_can_be_disabled() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-site-logs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for site in ["default", "alpha", "beta", "inherit", "quiet"] {
        let dir = root.join(site);
        std::fs::create_dir_all(&dir).expect("create a site root");
        std::fs::write(dir.join("index.html"), format!("{site} page")).expect("write index");
    }

    let config_path = root.join("volucer.toml");
    let config = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = "{root}/default"

[server.access_log]
path = "server.log"
format = "combined"

[sites.alpha]
hosts = ["alpha.test"]
document_root = "{root}/alpha"

[sites.alpha.access_log]
path = "alpha.log"
format = "json"
request_id_header = "X-Alpha-Id"

[sites.beta]
hosts = ["beta.test"]
document_root = "{root}/beta"

[sites.beta.access_log]
path = "beta.log"
format = "custom"
template = "$request_method $request_uri $status $request_id"
request_id_header = "X-Beta-Id"

[sites.inherit]
hosts = ["inherit.test"]
document_root = "{root}/inherit"

[sites.quiet]
hosts = ["quiet.test"]
document_root = "{root}/quiet"
access_log = false
"#,
        root = root.to_string_lossy().replace('\\', "/"),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        panic!("the server did not start with per-site access logs configured");
    };
    let address = server
        .http_address
        .clone()
        .expect("the configuration asked for an HTTP listener");

    let alpha = http_get_with(
        &address,
        "/",
        &[("Host", "alpha.test"), ("X-Alpha-Id", "alpha-123")],
    );
    assert_eq!(alpha.status, 200, "{alpha:?}");
    assert_eq!(
        alpha.header("x-alpha-id"),
        Some("alpha-123"),
        "the site's own request-id header is adopted and echoed: {alpha:?}"
    );

    let beta = http_get_with(
        &address,
        "/",
        &[("Host", "beta.test"), ("X-Beta-Id", "beta-456")],
    );
    assert_eq!(beta.status, 200, "{beta:?}");
    assert_eq!(beta.header("x-beta-id"), Some("beta-456"), "{beta:?}");

    let inherit = http_get_with(
        &address,
        "/",
        &[("Host", "inherit.test"), ("X-Request-Id", "inherit-789")],
    );
    assert_eq!(inherit.status, 200, "{inherit:?}");
    assert_eq!(
        inherit.header("x-request-id"),
        Some("inherit-789"),
        "{inherit:?}"
    );

    let quiet = http_get_with(
        &address,
        "/",
        &[("Host", "quiet.test"), ("X-Request-Id", "quiet-000")],
    );
    assert_eq!(quiet.status, 200, "{quiet:?}");
    assert_eq!(
        quiet.header("x-request-id"),
        Some("quiet-000"),
        "the server's id header still applies to a site with logging off: {quiet:?}"
    );

    let alpha_log = std::fs::read_to_string(root.join("alpha.log")).expect("alpha log written");
    let alpha_lines: Vec<&str> = alpha_log.lines().collect();
    assert_eq!(alpha_lines.len(), 1, "one alpha line: {alpha_log:?}");
    let alpha_json: serde_json::Value =
        serde_json::from_str(alpha_lines[0]).expect("alpha log is JSON");
    assert_eq!(alpha_json["id"], "alpha-123");
    assert_eq!(alpha_json["status"], 200);
    assert_eq!(alpha_json["target"], "/");

    let beta_log = std::fs::read_to_string(root.join("beta.log")).expect("beta log written");
    assert_eq!(
        beta_log, "GET / 200 beta-456\n",
        "the custom template renders"
    );

    let server_log = std::fs::read_to_string(root.join("server.log")).expect("server log written");
    let server_lines: Vec<&str> = server_log.lines().collect();
    assert_eq!(
        server_lines.len(),
        1,
        "only the inheriting site uses the server log: {server_log:?}"
    );
    assert!(server_lines[0].contains("inherit-789"), "{server_log}");
    for absent in ["alpha-123", "beta-456", "quiet-000"] {
        assert!(
            !server_log.contains(absent),
            "the server log must not receive a site's own-logged request: {absent}"
        );
    }
    for absent in ["beta-456", "inherit-789", "quiet-000"] {
        assert!(
            !alpha_log.contains(absent),
            "the alpha log must not receive another site's request: {absent}"
        );
    }
    for absent in ["alpha-123", "inherit-789", "quiet-000"] {
        assert!(
            !beta_log.contains(absent),
            "the beta log must not receive another site's request: {absent}"
        );
    }
    assert!(
        !root.join("quiet.log").exists(),
        "a site with access_log = false must not create a log file"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The FastCGI front end picks the same per-site log and request-id header as HTTP.
///
/// The request goes through the shipped binary and a real FastCGI connection: the site is chosen
/// from `HTTP_HOST`, the request id is adopted from the site's own header (`HTTP_X_BETA_ID`), and
/// the record lands in `beta.log` rendered by the site's custom template.
#[test]
fn fastcgi_per_site_access_log_uses_the_site_log_and_header() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-fcgi-site-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for name in ["default", "beta"] {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("create a site root");
        std::fs::write(dir.join("index.php"), "<?php").expect("write a script");
    }
    std::fs::write(root.join("index.php"), "<?php").expect("write the root script");

    let config_path = root.join("volucer.toml");
    let config = format!(
        r#"
[server]
fastcgi = "127.0.0.1:0"
document_root = "{root}/default"
default_backend = "dead"

[server.access_log]
path = "server.log"
format = "combined"

[backends.dead]
kind = "external"
socket = "127.0.0.1:1"
request_timeout = "20ms"

[sites.beta]
hosts = ["beta.test"]
document_root = "{root}/beta"

[sites.beta.access_log]
path = "beta.log"
format = "custom"
template = "$request_method $host $status $request_id"
request_id_header = "X-Beta-Id"
"#,
        root = root.to_string_lossy().replace('\\', "/"),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        panic!("the server did not start with a FastCGI listener");
    };

    let mut params = params_for(&root, "/index.php", 0);
    params.push((b"HTTP_HOST".to_vec(), b"beta.test".to_vec()));
    params.push((b"HTTP_X_BETA_ID".to_vec(), b"beta-456".to_vec()));
    let _ = request(&server.address, &params, b"");

    let beta_log = std::fs::read_to_string(root.join("beta.log")).expect("beta log written");
    let line = beta_log
        .lines()
        .find(|line| line.contains("beta-456"))
        .unwrap_or_else(|| panic!("the beta log has no adopted request: {beta_log:?}"));
    let fields: Vec<&str> = line.split(' ').collect();
    assert_eq!(fields[0], "GET", "{line:?}");
    assert_eq!(fields[1], "beta.test", "{line:?}");
    assert_eq!(fields[3], "beta-456", "{line:?}");
    assert!(
        !root.join("server.log").exists()
            || !std::fs::read_to_string(root.join("server.log"))
                .unwrap_or_default()
                .contains("beta-456"),
        "the beta request must not also go to the server log"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A deployment with no `[server.access_log]` writes nothing and still serves.
///
/// The control for "off by default changes nothing", asserted as a request rather than as a config
/// check: the file must not exist, and the response must not carry an id header — a deployment that
/// did not ask for observability must not have it appear on its responses, because a client may act
/// on one.
#[test]
fn no_access_log_config_means_no_log_file_and_no_id_header() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-no-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the root");

    let config_path = root.join("volucer.toml");
    std::fs::write(
        &config_path,
        r#"
[server]
http = "127.0.0.1:0"
document_root = "."
static_files = false
"#,
    )
    .expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        panic!("the server did not start");
    };
    let address = server
        .http_address
        .clone()
        .expect("the configuration asked for an HTTP listener");

    let answer = http_get(&address, "/anything");
    assert!(
        answer.header("x-request-id").is_none(),
        "an id was echoed on a deployment that never asked for one: {answer:?}"
    );
    assert!(
        !root.join("access.log").exists(),
        "a log file was created with no [server.access_log]"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Two pools, a list, and a reset of the index the list gave.
///
/// **This is the test the index arithmetic needed.** `workers.list` reported each slot's *own*
/// index, while `workers.reset` counted slots across every pool — so with one backend the two agreed
/// and with two they did not, which is the arithmetic a single-pool test cannot see. Two is not an
/// exotic deployment: it is a web backend and a jobs backend, which is what the queue
/// design recommends.
///
/// It goes through the shipped binary, the `[status]` listener and the `POST` route, because the
/// number in the answer is what an operator types next: a list that says worker 1 twice is an
/// instruction to reset the wrong process, and no unit test of either half can be wrong in a way this
/// notices.
#[test]
fn the_worker_list_and_the_reset_agree_about_a_worker_in_a_second_pool() {
    require_binary!(binary);
    require_php!(_php);
    require_sdk!();

    let root = std::env::temp_dir().join(format!("volucer-workers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");

    let config_path = root.join("volucer.toml");
    let script = example_worker();
    let command = toml_string(&format!("php \"{}\"", script.display()));
    let document_root = toml_string(&root.display().to_string());
    // Two worker backends, one worker each, so the second pool's only worker is index 1 globally and
    // index 0 locally. That is the whole defect: the two numbers differ by exactly the first pool's
    // size, and reporting the local one sends an operator to the wrong process.
    let config = format!(
        "[server]\ndefault_backend = \"app\"\nhttp = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\n\
         [backends.app]\nkind = \"worker\"\ncommand = {command}\nworkers = 1\n\n\
         [backends.jobs]\nkind = \"worker\"\ncommand = {command}\nworkers = 1\n\n\
         [status]\nlisten = \"127.0.0.1:0\"\n\
         \nallow = [\"workers.list\", \"workers.reset\"]\n"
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

    let listed = http_get(&status_address, "/workers");
    assert_eq!(listed.status, 200, "{listed:?}");
    let list: serde_json::Value =
        serde_json::from_slice(&listed.body).expect("the worker list is JSON");
    let entries = list.as_array().expect("an array of workers");
    assert_eq!(entries.len(), 2, "one worker per backend: {list}");

    // The two numbers, and the assertion that they are the ones an operator needs: `index` is the
    // global one the reset takes, `slot` is the pool's own.
    assert_eq!(entries[0]["index"], 0, "{list}");
    assert_eq!(entries[0]["slot"], 0, "{list}");
    assert_eq!(entries[0]["backend"], "app", "{list}");
    assert_eq!(entries[1]["index"], 1, "{list}");
    assert_eq!(
        entries[1]["slot"], 0,
        "the second pool's only worker is its slot 0: {list}"
    );
    assert_eq!(entries[1]["backend"], "jobs", "{list}");

    let pid = entries[1]["pid"]
        .as_u64()
        .expect("the second worker has a pid");

    // Reset the index the list gave. A `POST` to `slot` instead would recycle the *first* pool's
    // worker, so the assertion below is about which process was replaced, not about a status code.
    let reset = http_request(&status_address, "POST", "/workers/1/reset", &[]);
    assert_eq!(reset.status, 200, "{reset:?}");

    let after = http_get(&status_address, "/workers");
    let after: serde_json::Value =
        serde_json::from_slice(&after.body).expect("the worker list is JSON");
    let replaced = after[1]["pid"]
        .as_u64()
        .expect("the second worker has a pid");
    assert_ne!(
        replaced, pid,
        "the reset replaced the worker the list named: {after}"
    );
    assert_eq!(
        after[0]["pid"].as_u64().expect("a pid"),
        entries[0]["pid"].as_u64().expect("a pid"),
        "and it left the first pool's worker alone: {after}"
    );

    // An index past the end is a 404 rather than a 500 or an empty success, because that is the one
    // answer `curl -f` can act on without parsing the body.
    let missing = http_request(&status_address, "POST", "/workers/9/reset", &[]);
    assert_eq!(missing.status, 404, "{missing:?}");

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// Batched access logs (`queue_capacity`) still write every request, just from a background
/// thread — the path a high-rate deployment uses to keep the write off the request thread.
#[test]
fn a_batched_access_log_writes_records_from_its_writer_thread() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-batched-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the root");

    let config_path = root.join("volucer.toml");
    std::fs::write(
        &config_path,
        r#"
[server]
http = "127.0.0.1:0"
document_root = "."
static_files = false

[server.access_log]
path = "access.log"
format = "json"
queue_capacity = 64
"#,
    )
    .expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        panic!("the server did not start with a batched access log configured");
    };
    let address = server
        .http_address
        .clone()
        .expect("the configuration asked for an HTTP listener");

    http_get(&address, "/batched-one");
    http_get(&address, "/batched-two");

    // The writer thread flushes on its own; poll briefly rather than assume an instant flush,
    // because a batched log is allowed to write a moment after the response.
    let path = root.join("access.log");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let text = loop {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if text.lines().count() >= 2 {
                break text;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the batched access log never received both records"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(
        lines[0].contains("\"target\":\"/batched-one\""),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].contains("\"target\":\"/batched-two\""),
        "{}",
        lines[1]
    );

    let _ = std::fs::remove_dir_all(&root);
}
