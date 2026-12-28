//! A real listener serving a real backend, over the real `volucer serve` binary.
//!
//! HTTP and FastCGI on one process, worker and CGI pools, a site bound to one address, the static
//! layer beside a route, and the two `unix`-socket listeners. What each of these proves is the same
//! thing: the shipped binary wires the layers together the way the library tests assume.

use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use volucer_fcgi::{message::BeginRequest, nvpair, protocol::RecordType, record};

use crate::harness::*;
#[cfg(unix)]
use crate::origins::TestOrigin;

#[test]
fn serve_answers_an_http_request_and_a_fastcgi_request_at_once() {
    require_binary!(binary);
    require_php!(_php);

    let root = std::env::temp_dir().join(format!("volucer-http-smoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");

    require_sdk!();

    let Some(server) = start_dual_listener_server(&binary, &root) else {
        eprintln!("skipping: the server did not start");
        return;
    };
    let Some(http_address) = server.http_address.clone() else {
        panic!("the HTTP listener did not report an address; the banner was not parsed");
    };

    // The HTTP front-end, over a real socket, against the shipped binary and the
    // shipped PHP SDK.
    let response = http_get(&http_address, "/health");
    assert_eq!(response.status, 200, "{response:?}");
    assert!(
        response.text().contains("ok"),
        "the worker's body did not arrive over HTTP: {}",
        response.text()
    );

    // The FastCGI listener on the same process must still serve, which is the
    // property the dual listener exists for: one dispatcher, two protocols.
    let body = b"";
    let params = params_for(&root, "/health", 0);
    let (status, _, fastcgi_body) =
        request(&server.address, &params, body).expect("the FastCGI request completed");
    // The worker backend has no front controller to resolve against the temp
    // root, so the environment is what matters here rather than the status: a
    // response proves the listener answered at all.
    assert!(
        status == 200 || status == 404 || status == 500,
        "the FastCGI listener produced no response: {status} {fastcgi_body}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A site bound to an address is not selectable by name from another one.
///
/// The end-to-end half of `a_bound_site_is_refused_by_name_on_another_address`: the rule is unit
/// tested, and this proves the listener feeds it the address the connection **actually arrived on**
/// rather than the configured one. A listener bound to `0.0.0.0` reports the wildcard from its
/// configuration, so a front-end that passed that through would make every binding useless on the
/// exact deployment the key exists for — which no unit test of `Sites` could catch.
///
/// Two loopback addresses rather than a real interface, because `127.0.0.2` is a distinct
/// destination on every platform this runs on and needs no privilege to use.
#[test]
fn a_site_bound_to_an_address_is_not_reachable_by_name_elsewhere() {
    require_second_loopback!();
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-site-binding-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("public")).expect("create the public root");
    std::fs::create_dir_all(root.join("internal")).expect("create the internal root");
    std::fs::write(root.join("public/index.html"), "PUBLIC").expect("write the public page");
    std::fs::write(root.join("internal/index.html"), "INTERNAL").expect("write the internal page");

    let root_toml = root.display().to_string().replace('\\', "/");
    let config = format!(
        r#"
[server]
http = "0.0.0.0:{port}"
document_root = "{root}/public"
static_files = true

[sites.internal]
hosts = ["internal.test"]
addresses = ["127.0.0.2"]
document_root = "{root}/internal"
"#,
        port = 19500 + (std::process::id() % 400),
        root = root_toml,
    );
    let config_path = root.join("volucer.toml");
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        return;
    };
    let Some(http_address) = server.http_address.clone() else {
        panic!("the HTTP listener did not report an address");
    };
    // The banner reports the configured wildcard; the port is what an address needs.
    let port = http_address
        .rsplit(':')
        .next()
        .expect("a port in the address");

    // The name on the address it is bound to: the site answers.
    let bound = http_get_with(
        &format!("127.0.0.2:{port}"),
        "/index.html",
        &[("Host", "internal.test")],
    );
    assert_eq!(bound.status, 200, "{bound:?}");
    assert_eq!(bound.text(), "INTERNAL");

    // The same name on the other address: refused, and the public site answers instead. This is
    // the assertion the whole feature exists for — a client that reaches the public address and
    // types the internal name must not be served the internal root.
    let other = http_get_with(
        &format!("127.0.0.1:{port}"),
        "/index.html",
        &[("Host", "internal.test")],
    );
    assert_eq!(other.status, 200, "{other:?}");
    assert_eq!(
        other.text(),
        "PUBLIC",
        "a bound site must not be selectable by name from an address it does not name"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// An address-only site answers an unclaimed name on its address.
#[test]
fn an_address_only_site_answers_on_its_address_alone() {
    require_second_loopback!();
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-address-only-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("public")).expect("create the public root");
    std::fs::create_dir_all(root.join("internal")).expect("create the internal root");
    std::fs::write(root.join("public/index.html"), "PUBLIC").expect("write the public page");
    std::fs::write(root.join("internal/index.html"), "INTERNAL").expect("write the internal page");

    let root_toml = root.display().to_string().replace('\\', "/");
    let config = format!(
        r#"
[server]
http = "0.0.0.0:{port}"
document_root = "{root}/public"
static_files = true

[sites.internal]
addresses = ["127.0.0.2"]
document_root = "{root}/internal"
"#,
        port = 19900 + (std::process::id() % 90),
        root = root_toml,
    );
    let config_path = root.join("volucer.toml");
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        return;
    };
    let Some(http_address) = server.http_address.clone() else {
        panic!("the HTTP listener did not report an address");
    };
    let port = http_address
        .rsplit(':')
        .next()
        .expect("a port in the address");

    // Nobody configured this name, so `default_server` semantics apply on the bound address.
    let bound = http_get_with(
        &format!("127.0.0.2:{port}"),
        "/index.html",
        &[("Host", "nothing.test")],
    );
    assert_eq!(bound.status, 200, "{bound:?}");
    assert_eq!(bound.text(), "INTERNAL");

    let other = http_get_with(
        &format!("127.0.0.1:{port}"),
        "/index.html",
        &[("Host", "nothing.test")],
    );
    assert_eq!(other.status, 200, "{other:?}");
    assert_eq!(other.text(), "PUBLIC");

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// A route's `policy` decides which layer answers, asserted from outside the process.
///
/// **The case is chosen so the two layers genuinely disagree.** `policy = "backend"` on a
/// subtree that contains a real file: without the policy the static layer serves the file, with
/// it the backend answers instead. The distinguishing evidence is therefore the *body*, not the
/// status ? a first version of this test used `policy = "static"` and a missing path, and the
/// falsification passed, because a `spawn_cgi` backend answers 404 for a path naming no script
/// whether or not the route told it to. Two paths agreeing is not a test of which one ran.
#[test]
fn a_route_policy_decides_which_layer_answers() {
    require_binary!(binary);
    require_php_cgi!(php_cgi);
    // Two *separate* runs of ports, not one shared value: the HTTP listener binds one and
    // `spawn_cgi` binds the next, so reusing the same number for both would have the backend
    // try to listen on the port the front-end already holds.
    let Some(http_port) = free_port_run(1) else {
        eprintln!("skipping: no free port");
        return;
    };
    let Some(base_port) = free_port_run(2) else {
        eprintln!("skipping: no run of two free ports");
        return;
    };

    let root = std::env::temp_dir().join(format!("volucer-policy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("assets")).expect("create the document root");
    std::fs::write(root.join("index.php"), "<?php echo 'APP';\n")
        .expect("write the front controller");
    // A real file under the subtree. Its presence is what makes the two policies differ.
    std::fs::write(root.join("assets").join("present.txt"), "A FILE").expect("write an asset");

    let port = http_port;
    let config_path = root.join("volucer.toml");
    let config = format!(
        r#"
[server]
default_backend = "cgi"
http = "127.0.0.1:{port}"
document_root = {root}
front_controller = "index.php"

[backends.cgi]
kind = "spawn_cgi"
binary = {php_cgi}
workers = 1
bind_host = "127.0.0.1"
base_port = {base_port}

[[server.routes]]
path_prefix = "/assets"
policy = "backend"
backend = "cgi"
"#,
        root = toml_string(&root.display().to_string()),
        php_cgi = toml_string(&php_cgi.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        let _ = std::fs::remove_dir_all(&root);
        return;
    };
    let address = server
        .http_address
        .clone()
        .expect("the configuration asked for an HTTP listener");

    // Inside the subtree the backend answers even though a file exists there. `spawn_cgi`
    // hands a non-script path to the front controller, so the body is the application's.
    let routed = http_get(&address, "/assets/present.txt");
    assert_eq!(200, routed.status, "the request is served");
    assert_eq!(
        b"APP".as_slice(),
        routed.body.as_slice(),
        "policy = backend must dispatch rather than serve the file that is sitting there"
    );

    // The control, and it has to be a case the two layers answer *differently* -- which is the
    // whole reason the assertion above means anything. A file outside the subtree is served by
    // the static layer, so the same server returns its bytes rather than the application's.
    std::fs::write(root.join("outside.txt"), "OUTSIDE").expect("write a file outside the route");
    let plain = http_get(&address, "/outside.txt");
    assert_eq!(
        200, plain.status,
        "outside the route the static layer answers"
    );
    assert_eq!(
        b"OUTSIDE".as_slice(),
        plain.body.as_slice(),
        "with the file's own bytes, not the front controller's output"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// Compression happens on the wire, and only when it should.
///
/// The assertions are chosen so each one fails if the feature is removed *or* if it is made
/// unconditional: a client that does not ask gets the plain bytes, a client that asks gets a
/// header matching a body that decodes back to the original, and a body under the threshold is
/// passed through even when asked for.
#[test]
fn a_backend_response_is_compressed_only_when_it_is_asked_for() {
    require_binary!(binary);
    require_php_cgi!(php_cgi);

    let root = std::env::temp_dir().join(format!("volucer-compress-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the document root");
    // A body large enough and repetitive enough to compress, and a second one below the
    // threshold so the pass-through path is asserted too.
    std::fs::write(
        root.join("index.php"),
        r#"<?php
$which = $_GET['which'] ?? 'big';
echo $which === 'big' ? str_repeat('volucer ', 4000) : 'small';
"#,
    )
    .expect("write the front controller");

    let config_path = root.join("volucer.toml");
    // The port and the pool's `base_port` both live *inside* the file, so a fresh range means a
    // fresh file — hence the closure rather than `start_server_on_a_free_port`. Without the retry,
    // a port taken between the probe and the bind is a run that fails at the first assertion with
    // a 502 and no explanation.
    let config_for = || {
        let base_port = free_port_run(2).expect("a free run of two ports");
        format!(
            r#"
[server]
default_backend = "cgi"
http = "127.0.0.1:{port}"
document_root = {root}
front_controller = "index.php"

[server.compression]
enabled = true

[backends.cgi]
kind = "spawn_cgi"
binary = {php_cgi}
workers = 1
bind_host = "127.0.0.1"
base_port = {base_port}
"#,
            // The listener takes the first port of the run and the pool starts at the second, so
            // reusing one number for both would have the backend bind what the front-end holds.
            port = base_port,
            root = toml_string(&root.display().to_string()),
            php_cgi = toml_string(&php_cgi.display().to_string()),
            base_port = base_port + 1,
        )
    };

    let mut server = start_server_with_config(
        &binary,
        &config_path,
        &config_for,
        "a compression configuration",
    );
    let address = server
        .http_address
        .clone()
        .expect("the configuration asked for an HTTP listener");

    // 1. No `Accept-Encoding`: the bytes are the application's own.
    let plain = http_get(&address, "/?which=big");
    assert_eq!(
        200,
        plain.status,
        "{}",
        server.failure(&format!("the plain request failed: {plain:?}"))
    );
    assert_eq!(
        None,
        plain.header("content-encoding"),
        "a client that did not ask must not be sent an encoded body"
    );
    let reference = plain.body.clone();

    // 2. gzip asked for, gzip sent, and it decodes back to exactly the plain bytes.
    let gzipped = http_get_with(&address, "/?which=big", &[("Accept-Encoding", "gzip")]);
    assert_eq!(200, gzipped.status);
    assert_eq!(
        Some("gzip"),
        gzipped.header("content-encoding"),
        "the client asked for gzip and the body is text"
    );
    assert!(
        gzipped.body.len() < reference.len(),
        "the compressed body must be smaller: {} vs {}",
        gzipped.body.len(),
        reference.len()
    );
    // `Vary` is what stops a cache handing these two answers to each other.
    assert!(
        gzipped
            .header("vary")
            .is_some_and(|value| value.to_ascii_lowercase().contains("accept-encoding")),
        "a compressed response must vary by accept-encoding: {:?}",
        gzipped.header("vary")
    );

    {
        use flate2::read::GzDecoder;
        let mut decoded = Vec::new();
        GzDecoder::new(&gzipped.body[..])
            .read_to_end(&mut decoded)
            .expect("the gzip body decodes");
        assert_eq!(
            reference, decoded,
            "the compressed body must decode to the bytes the other client got"
        );
    }

    // 3. A small body is passed through even though the client asked.
    //
    //     Note on what this does and does not pin: at *this* size two separate guards both
    //     hold ? `min_length`, and the post-hoc "did compressing actually help" check, since
    //     a 5-byte body gains a 20-byte gzip header. Removing either one alone still leaves
    //     the other, so this assertion is a statement about the outcome rather than about
    //     `min_length` specifically. `compress.rs`'s own unit tests pin the threshold in
    //     isolation, where a body can be built that is large enough that compression *would*
    //     help and still below the minimum.
    let tiny = http_get_with(&address, "/?which=small", &[("Accept-Encoding", "gzip")]);
    assert_eq!(200, tiny.status);
    assert_eq!(
        None,
        tiny.header("content-encoding"),
        "a body this small is not worth compressing"
    );
    assert_eq!(b"small".as_slice(), tiny.body.as_slice());

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn serve_answers_a_fastcgi_request_from_a_real_php_process() {
    require_binary!(binary);
    require_php_cgi!(php_cgi);
    let root = std::env::temp_dir().join(format!("volucer-smoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the document root");
    std::fs::write(
        root.join("index.php"),
        r#"<?php
header('X-Smoke: yes');
echo "URI=", $_SERVER['REQUEST_URI'] ?? '-', "\n";
echo "PATH=", $_SERVER['PATH_INFO'] ?? '-', "\n";
echo "BODY=", file_get_contents('php://input');
"#,
    )
    .expect("write the front controller");

    let server =
        start_server_on_a_free_port(&binary, &php_cgi, &root, 2).expect("the server started");
    assert!(!server.address.is_empty());

    let body = b"hello-body";
    let params = params_for(&root, "/deep/route?x=1", body.len());
    let (status, headers, response_body) =
        request(&server.address, &params, body).expect("the request completed");

    assert_eq!(status, 200, "{response_body}");
    assert!(
        headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("X-Smoke") && value == "yes"),
        "the script's header is missing: {headers:?}"
    );
    assert!(
        response_body.contains("URI=/deep/route?x=1"),
        "{response_body}"
    );
    assert!(
        response_body.contains("PATH=/deep/route"),
        "{response_body}"
    );
    assert!(response_body.contains("BODY=hello-body"), "{response_body}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn serve_keeps_serving_across_several_requests() {
    require_binary!(binary);
    require_php_cgi!(php_cgi);
    let root = std::env::temp_dir().join(format!("volucer-smoke-many-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the document root");
    std::fs::write(
        root.join("index.php"),
        r#"<?php echo "N="; echo file_get_contents('php://input');"#,
    )
    .expect("write the front controller");

    let server =
        start_server_on_a_free_port(&binary, &php_cgi, &root, 2).expect("the server started");

    for index in 0..6 {
        let body = format!("req{index}");
        let params = params_for(&root, "/", body.len());
        let (status, _, response_body) =
            request(&server.address, &params, body.as_bytes()).expect("the request completed");
        assert_eq!(status, 200, "{response_body}");
        assert!(
            response_body.contains(&format!("N=req{index}")),
            "{response_body}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_nginx_get_values_probe_is_answered_without_ending_the_connection() {
    require_binary!(binary);
    require_php_cgi!(php_cgi);
    let root = std::env::temp_dir().join(format!("volucer-smoke-probe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the document root");
    std::fs::write(root.join("index.php"), r#"<?php echo "OK";"#).expect("write the script");

    let server =
        start_server_on_a_free_port(&binary, &php_cgi, &root, 1).expect("the server started");

    // This is exactly what nginx does before deciding to use a FastCGI server.
    let mut stream = TcpStream::connect(&server.address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set timeout");

    let payload = nvpair::encode_pairs([(&b"max_connections"[..], &b""[..])]);
    let mut wire = Vec::new();
    record::write_records(&mut wire, RecordType::GetValues, 0, &payload, false)
        .expect("frame the probe");
    stream.write_all(&wire).expect("write the probe");
    stream.flush().expect("flush");

    let response = record::read_record(&mut stream)
        .map_err(io_err)
        .expect("a reply")
        .expect("a record");
    assert_eq!(
        response.record_type(),
        RecordType::GetValuesResult,
        "a probe must be answered with a result, never an END_REQUEST"
    );
    let values = nvpair::decode_pairs(&response.content).expect("decode the result");
    assert!(
        values.iter().any(|(name, _)| name == b"max_connections"),
        "the requested value should be present: {values:?}"
    );

    // The connection must still be usable for a real request afterwards, which
    // is the part that matters: a probe that closed the connection would make
    // nginx mark the server down.
    let params = params_for(&root, "/", 0);
    let mut wire = Vec::new();
    let header = record::Header::new(RecordType::BeginRequest, 1, 8);
    header.write(&mut wire).map_err(io_err).expect("header");
    wire.write_all(&BeginRequest::responder(true).encode())
        .expect("begin");
    let payload = nvpair::encode_pairs(
        params
            .iter()
            .map(|(name, value)| (name.as_slice(), value.as_slice())),
    );
    record::write_records(&mut wire, RecordType::Params, 1, &payload, true).expect("params");
    record::write_records(&mut wire, RecordType::Stdin, 1, b"", true).expect("stdin");
    stream.write_all(&wire).expect("write the request");
    stream.flush().expect("flush");

    let mut body = Vec::new();
    while let Some(record) = record::read_record(&mut stream)
        .map_err(io_err)
        .expect("a record")
    {
        match record.record_type() {
            RecordType::Stdout => body.extend_from_slice(&record.content),
            RecordType::EndRequest => break,
            _ => continue,
        }
    }
    let (status, _, text) = parse(&body);
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("OK"), "{text}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_missing_script_is_an_error_response_not_a_hang() {
    require_binary!(binary);
    require_php_cgi!(php_cgi);
    let root = std::env::temp_dir().join(format!("volucer-smoke-missing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the document root");

    let server =
        start_server_on_a_free_port(&binary, &php_cgi, &root, 1).expect("the server started");

    // No front controller exists in this root, so PHP cannot find the script.
    let params = params_for(&root, "/nope.php", 0);
    let (status, _, body) = request(&server.address, &params, b"").expect("the request completed");
    assert!(
        status == 404 || status == 500 || body.contains("No input file"),
        "expected an error, got {status}: {body}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The whole chain, with the worker pool in it:
///
/// ```text
/// FastCGI client (standing in for nginx)
///     ──FastCGI──► volucer front-end ──► dispatcher ──volucer protocol──► php worker
/// ```
///
/// This is the step-17 milestone: the shipped binary serves a request through the
/// persistent worker pool rather than through `php-cgi`, so the config parsing,
/// the command splitter, the pool, the handshake and the response rendering are
/// all exercised together.
#[test]
fn serve_reaches_a_persistent_php_worker_over_the_volucer_protocol() {
    require_binary!(binary);
    require_php!(_php);
    let worker = example_worker();
    if !worker.is_file() {
        eprintln!(
            "skipping: the SDK example worker is missing at {}",
            worker.display()
        );
        return;
    }

    let root = std::env::temp_dir().join(format!("volucer-smoke-worker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the document root");

    require_sdk!();

    let Some(server) = start_worker_server(&binary, &root) else {
        eprintln!("skipping: the worker-backed server did not start");
        return;
    };
    assert!(!server.address.is_empty());

    // The worker decides what to run, so the document root only has to exist for
    // the CGI environment to be built against it.
    let params = params_for(&root, "/health", 0);
    let (status, headers, body) =
        request(&server.address, &params, b"").expect("the request completed");
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("\"status\":\"ok\""),
        "the worker's JSON should have arrived: {body}"
    );
    // The worker's own `Content-Type` survives the translation into a Status
    // block, which is what proves the header list was rendered and not dropped.
    assert!(
        headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("content-type")
                && value.starts_with("application/json")),
        "the worker's Content-Type is missing: {headers:?}"
    );

    // A body in the request direction, and a second request to prove the worker
    // is reused rather than restarted per request.
    let marker = "over-the-pool";
    let params = params_for(&root, "/echo", marker.len());
    let (status, _, body) =
        request(&server.address, &params, marker.as_bytes()).expect("the request completed");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&format!("payload: {marker}")), "{body}");

    let _ = std::fs::remove_dir_all(&root);
}

/// The static layer, end to end through the shipped binary.
///
/// One config, two answers: a path that names a file is served from disk without
/// waking PHP, and a path that does not is still the front controller's. The
/// second half is what proves the layer is a *routing* decision and not a
/// replacement for the application.
#[test]
fn serve_serves_a_static_file_and_still_reaches_php_for_a_route() {
    require_binary!(binary);
    require_php!(_php);

    let root = std::env::temp_dir().join(format!("volucer-static-smoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the document root");
    std::fs::write(root.join("style.css"), "body { margin: 0 }").expect("write a static file");

    let Some(server) = start_static_server(&binary, &root) else {
        eprintln!("skipping: the server did not start");
        return;
    };
    let Some(http_address) = server.http_address.clone() else {
        panic!("the HTTP listener did not report an address; the banner was not parsed");
    };

    // A real file: served from disk, with the MIME type and the caching the
    // configuration asked for.
    let response = http_get(&http_address, "/style.css");
    assert_eq!(response.status, 200, "{response:?}");
    assert_eq!(response.text(), "body { margin: 0 }");
    assert!(
        response
            .header("content-type")
            .is_some_and(|value| value.starts_with("text/css")),
        "the file's type is missing: {response:?}"
    );
    assert_eq!(
        response.header("cache-control"),
        Some("public, max-age=60"),
        "the configured caching applies"
    );

    // Not a file: the front controller answers, so the worker's own body arrives
    // and the static layer has not swallowed the application.
    let response = http_get(&http_address, "/health");
    assert_eq!(response.status, 200, "{response:?}");
    assert!(
        response.text().contains("ok"),
        "the application is still reachable: {}",
        response.text()
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A front-controller document root with no asset loses the static layer, end to end.
///
/// The unit tests establish that `Sites::from_config` turns the layer off. This is the part
/// they cannot see: that the *listener* skips it, so a `GET /` that names no file reaches PHP
/// without a `stat`. The observable difference is a file in the root that the layer would have
/// served — and the assertion is that it is *not* served, because the layer is not running.
///
/// The two configurations differ in one key, which is what makes this attributable: the same
/// root and the same binary, with `enabled = true` written down and then left out.
#[test]
fn a_root_with_no_assets_serves_no_files_even_though_the_default_is_on() {
    require_binary!(binary);
    require_sdk!();
    require_php!(_php);

    let root = std::env::temp_dir().join(format!("volucer-auto-off-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the document root");
    std::fs::write(root.join("index.php"), "<?php echo 'APP';\n").expect("write the controller");

    // One backend and one controller: the shape that pays for a stat it cannot use. The
    // file is written *after* the root exists, and it is not an asset — a `.php` file is
    // what the layer refuses to serve — so the root still has nothing to serve.
    //
    // The configuration lives *outside* the document root, and not for tidiness: a
    // `volucer.toml` in the root is a file the layer would happily serve, which would make
    // this root one with an asset in it.
    let config_path = root
        .join("..")
        .join(format!("volucer-auto-off-{}.toml", std::process::id()));
    let command = toml_string(&format!("php \"{}\"", example_worker().display()));
    let document_root = toml_string(&root.display().to_string());
    let config = format!(
        "[server]\ndefault_backend = \"app\"\nhttp = \"127.0.0.1:0\"\ndocument_root = \
         {document_root}\n\n[backends.app]\nkind = \"worker\"\ncommand = {command}\nworkers = 2\n",
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        return;
    };
    let Some(http_address) = server.http_address.clone() else {
        panic!("the HTTP listener did not report an address; the banner was not parsed");
    };
    // The banner is the operator's notice that the layer is not the one the file describes.
    // Asserted here rather than left to `check`, because `serve` is what a deployment runs.
    assert!(
        server.banner_mentions("static files:     off"),
        "the banner must say the layer is off, not leave it to be inferred: {}",
        server.banner()
    );

    // The front controller answers, and the body is the worker's own — so the request reached
    // PHP rather than being answered by a layer that is not running.
    let response = http_get(&http_address, "/");
    assert_eq!(response.status, 200, "{response:?}");
    assert!(
        response.text().contains("volucer worker"),
        "the front controller answers, not the layer: {}",
        response.text()
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_file(&config_path);
}

/// A config that describes the whole deployment, and a flag that overrides part
/// of it — which is the rule the CLI documents.
///
#[test]
fn the_command_line_document_root_overrides_the_one_in_the_file() {
    require_binary!(binary);
    require_php_cgi!(php_cgi);
    let Some(base_port) = free_port_run(1) else {
        eprintln!("skipping: no free port");
        return;
    };

    let root = std::env::temp_dir().join(format!("volucer-override-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let from_file = root.join("from-file");
    let from_flag = root.join("from-flag");
    std::fs::create_dir_all(&from_file).expect("create the configured root");
    std::fs::create_dir_all(&from_flag).expect("create the override root");
    std::fs::write(from_file.join("index.php"), "<?php echo \"FILE\";")
        .expect("write the configured front controller");
    std::fs::write(from_flag.join("index.php"), "<?php echo \"FLAG\";")
        .expect("write the overriding front controller");

    let config_path = root.join("volucer.toml");
    let document_root = toml_string(&from_file.display().to_string());
    let config = format!(
        "[server]\ndefault_backend = \"cgi\"\nfastcgi = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\n[backends.cgi]\nkind = \"spawn_cgi\"\nbinary = {cgi:?}\nworkers = 1\nbind_host = \"127.0.0.1\"\nbase_port = {base_port}\n",
        cgi = php_cgi.display().to_string(),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start_with(
        &binary,
        &config_path,
        &["--document-root", &from_flag.display().to_string()],
    ) else {
        eprintln!("skipping: the server did not start");
        return;
    };

    let params = params_for(&from_flag, "/", 0);
    let (status, _, body) = request(&server.address, &params, b"").expect("the request completed");
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("FLAG"),
        "the flag's document root must answer, not the file's: {body}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `--front-controller=` really serves only real files, with a non-PHP path answered 404.
///
/// The empty flag is the documented spelling for "only real files" (`--fcgi` implies it too).
/// It used to be resolved twice: `serve` mapped the empty flag to `None`, then `Sites` resolved
/// `None` back to `index.php`, so `/nope.txt` reached the front controller despite the banner
/// saying there was none.
#[test]
fn an_empty_front_controller_flag_answers_non_files_with_404() {
    require_binary!(binary);
    require_php_cgi!(php_cgi);
    let Some(base_port) = free_port_run(2) else {
        eprintln!("skipping: no free port");
        return;
    };

    let root = std::env::temp_dir().join(format!("volucer-fc-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the document root");
    std::fs::write(root.join("index.php"), "<?php echo 'APP';")
        .expect("write the front controller");

    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\ndefault_backend = \"cgi\"\nhttp = \"127.0.0.1:{port}\"\ndocument_root = {root}\n\n\
         [backends.cgi]\nkind = \"spawn_cgi\"\nbinary = {cgi}\nworkers = 1\nbind_host = \"127.0.0.1\"\nbase_port = {base_port}\n",
        port = base_port + 1,
        root = toml_string(&root.display().to_string()),
        cgi = toml_string(&php_cgi.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start_with(&binary, &config_path, &["--front-controller="]) else {
        eprintln!("skipping: the server did not start");
        let _ = std::fs::remove_dir_all(&root);
        return;
    };
    let address = server
        .http_address
        .clone()
        .expect("the configuration asked for an HTTP listener");
    assert!(
        server
            .banner()
            .contains("(none: only real .php files are served)"),
        "the banner must say there is no front controller: {}",
        server.banner()
    );

    let missing = http_get(&address, "/nope.txt");
    assert_eq!(
        missing.status, 404,
        "a path naming no file must 404 when the front controller is empty: {missing:?}"
    );

    let real = http_get(&address, "/index.php");
    assert_eq!(
        real.status, 200,
        "the real script is still served: {real:?}"
    );
    assert_eq!(real.text(), "APP");

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// A relative document root must survive a *second* request.
///
/// This drives the **HTTP** listener on purpose. The FastCGI tests build their
/// own `SCRIPT_FILENAME` and hand it to volucer, so they cannot see a bug in
/// how volucer derives one — the value under test never comes from volucer
/// at all. The HTTP front-end computes it from the document root, which is where
/// the bug lived.
///
/// It also asks twice on purpose: `php-cgi` `chdir()`s into the script's
/// directory and the pool keeps the process, so a relative root only breaks once
/// a PHP request has already run. A single-request test passes either way.
#[test]
fn a_relative_document_root_keeps_working_after_the_first_request() {
    require_binary!(binary);
    require_php_cgi!(php_cgi);
    let Some(base_port) = free_port_run(1) else {
        eprintln!("skipping: no free port");
        return;
    };

    let root = std::env::temp_dir().join(format!("volucer-relative-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("public")).expect("create the document root");
    std::fs::write(
        root.join("public/index.php"),
        "<?php echo \"PATH_INFO=\", $_SERVER['PATH_INFO'] ?? '-';",
    )
    .expect("write the front controller");

    // Deliberately relative, and the server is started from the directory it is
    // relative to — exactly how an operator would write it. `Server::start_in`
    // sets the child's working directory, so `"public"` resolves against the
    // fixture rather than against wherever the test runner happens to be.
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\ndefault_backend = \"cgi\"\nhttp = \"127.0.0.1:0\"\ndocument_root = \"public\"\n\n[backends.cgi]\nkind = \"spawn_cgi\"\nbinary = {cgi:?}\nworkers = 1\nbind_host = \"127.0.0.1\"\nbase_port = {base_port}\n",
        cgi = php_cgi.display().to_string(),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start_in(&binary, &config_path, &root) else {
        eprintln!("skipping: the server did not start");
        return;
    };
    let Some(http_address) = server.http_address.clone() else {
        panic!("the HTTP listener did not report an address; the banner was not parsed");
    };

    // The same URL, three times: the first request is the one that makes the
    // difference, and the second is where a relative root would fail.
    for attempt in 1..=3 {
        let response = http_get(&http_address, "/some/route");
        assert_eq!(
            response.status, 200,
            "request {attempt} failed: {response:?}"
        );
        assert!(
            response.text().contains("PATH_INFO=/some/route"),
            "request {attempt} did not reach the front controller: {}",
            response.text()
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// **A `unix:` HTTP listener binds, serves a request, and removes its socket on stop.**
///
/// The last assertion is the one that makes a restart work: a socket path is a *file*, and one left
/// behind makes the next bind fail with `EADDRINUSE`. `serve` unlinks it after the drain finishes, so
/// a stop leaves nothing behind — asserted here rather than assumed, because the opposite is a
/// server that comes up once and then never again.
#[cfg(unix)]
#[test]
fn a_unix_http_listener_serves_a_request_and_cleans_up_its_socket() {
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-unix-http-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");
    std::fs::write(root.join("hello.txt"), "over a unix socket").expect("write the fixture");

    let socket = root.join("http.sock");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\nhttp = \"unix:{socket}\"\nserve_only = \"static\"\ndocument_root = {root}\n",
        socket = socket.display(),
        root = toml_string(&root.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(mut server) = Server::start(&binary, &config_path) else {
        panic!("the server must start with a unix http listener");
    };

    // The banner names the path, not an address: there is no port to print and inventing one would
    // be a line an operator could not match to their file.
    assert!(
        server.banner().contains(&socket.display().to_string()),
        "the banner must name the socket path:\n{}",
        server.banner()
    );
    assert!(
        socket.exists(),
        "the socket file must exist while the server is up: {}",
        socket.display()
    );

    let response = http_get_over_unix(&socket, "/hello.txt");
    assert_eq!(response.status, 200, "{response:?}");
    assert!(
        response.text().contains("over a unix socket"),
        "the request must be answered over the socket: {response:?}"
    );

    // A **graceful** stop, not `drop`: `Drop` is `SIGKILL`, which runs no shutdown path at all, so
    // asserting the unlink after one would assert what the kill made impossible. `unix` rather than
    // `linux` for the same reason as `stop_gracefully` — this assertion is exactly what failed on
    // macOS while the graceful half was skipped there.
    #[cfg(unix)]
    {
        let (status, summary) = server.stop_gracefully(Duration::from_secs(30));
        assert!(
            status.success(),
            "a clean stop must exit 0, got {status}\n{summary}"
        );
    }

    // Drop kills the child and waits; the socket must be gone afterwards, or the next start fails.
    drop(server);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && socket.exists() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !socket.exists(),
        "the socket path must be removed on a clean stop, or the next start fails with EADDRINUSE: \
         {}",
        socket.display()
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A stale socket path does not prevent a start.** The crash case, which is the one an operator
/// actually hits: a `SIGKILL`ed server leaves the file behind, and a server that refused to come up
/// afterwards would need manual intervention on every unclean shutdown.
#[cfg(unix)]
#[test]
fn a_stale_socket_path_is_replaced_rather_than_fatal() {
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-unix-stale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");
    std::fs::write(root.join("hello.txt"), "still here").expect("write the fixture");

    let socket = root.join("http.sock");
    // A plain file where the socket will go: the strongest form of "something is already there",
    // and what a crashed process's leftover socket looks like to `bind`.
    std::fs::write(&socket, "").expect("leave a stale path");

    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\nhttp = \"unix:{socket}\"\nserve_only = \"static\"\ndocument_root = {root}\n",
        socket = socket.display(),
        root = toml_string(&root.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        panic!("a stale socket path must not stop the server");
    };
    let response = http_get_over_unix(&socket, "/hello.txt");
    assert_eq!(response.status, 200, "{response:?}");
    assert!(
        response.text().contains("still here"),
        "the request must be served after replacing the stale path: {response:?}"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// A `unix:` FastCGI listener binds and answers a `GET_VALUES` probe over the socket.
///
/// The probe rather than a full request, because it needs no backend: `GET_VALUES` is answered by the
/// listener itself, so this asserts the transport without needing `php-cgi`.
#[cfg(unix)]
#[test]
fn a_unix_fastcgi_listener_answers_a_get_values_probe() {
    use std::os::unix::net::UnixStream;

    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-unix-fcgi-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");

    let socket = root.join("fcgi.sock");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\nfastcgi = \"unix:{socket}\"\nserve_only = \"static\"\ndocument_root = {root}\n",
        socket = socket.display(),
        root = toml_string(&root.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        panic!("the server must start with a unix fastcgi listener");
    };

    let mut stream = UnixStream::connect(&socket).expect("connect to the fastcgi socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("a read timeout");

    // A `GET_VALUES` probe: the request nginx sends to decide whether the server is usable. It is
    // answered by the listener with a result record and no END_REQUEST.
    let payload = nvpair::encode_pairs([(&b"max_connections"[..], &b""[..])]);
    let mut wire = Vec::new();
    record::write_records(&mut wire, RecordType::GetValues, 0, &payload, false)
        .expect("frame the probe");
    stream.write_all(&wire).expect("write the probe");
    stream.flush().expect("flush");

    let response = record::read_record(&mut stream)
        .map_err(io_err)
        .expect("a reply")
        .expect("a record");
    assert_eq!(
        response.record_type(),
        RecordType::GetValuesResult,
        "a probe must be answered with a result over a unix socket, never an END_REQUEST"
    );
    let values = nvpair::decode_pairs(&response.content).expect("decode the result");
    assert!(
        values.iter().any(|(name, _)| name == b"max_connections"),
        "the requested value should be present: {values:?}"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// **A stop finishes the request that is already running instead of truncating it.**
///
/// The defect this pins: leaving the accept loop used to *return*, which dropped the runtime on the
/// listener thread and cancelled every connection task. A response half-written at that instant
/// reached the client as `RemoteDisconnected` with no body, and the process still exited 0 — so a
/// rolling deploy looked clean while silently failing whatever was in flight.
///
/// The origin answers only after a delay, so the request is unambiguously *in flight* when `SIGTERM`
/// arrives: the client has sent everything, the server is waiting on the upstream, and nothing has
/// been written back yet. Draining means that request still completes; the old behaviour failed it
/// 100% of the time rather than intermittently, which is why this is a real assertion and not a
/// race.
#[cfg(unix)]
#[test]
fn a_stop_finishes_a_request_that_is_already_in_flight() {
    require_binary!(binary);

    let body = "the response that was in flight";
    let origin = TestOrigin::start_after(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 33\r\n\r\nthe response that was in flight",
        Duration::from_millis(1500),
    );

    let root = std::env::temp_dir().join(format!("volucer-drain-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the temp root");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {root}\ndefault_backend = \"origin\"\n\n\
         [backends.origin]\nkind = \"upstream\"\norigin = \"{url}\"\n",
        root = toml_string(&root.display().to_string()),
        url = origin.origin_url(),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(mut server) = Server::start(&binary, &config_path) else {
        panic!("the server must start against a reachable origin");
    };
    let address = server.http_address.clone().expect("a bound http listener");

    // The request in the background, so the stop can happen while it is unanswered.
    let in_flight = std::thread::spawn(move || {
        let mut stream =
            std::net::TcpStream::connect(&address).expect("connect to the http listener");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("a read timeout");
        stream
            .write_all(b"GET /report HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n")
            .expect("write the request");
        stream.flush().expect("flush");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read the response");
        raw
    });

    // Long enough that the origin has certainly received it and is certainly still sleeping: the
    // request is in the server, not in this process's scheduler queue.
    std::thread::sleep(Duration::from_millis(400));
    let (status, summary) = server.stop_gracefully(Duration::from_secs(30));
    assert!(
        status.success(),
        "a draining stop must still exit 0, got {status}\n{summary}"
    );
    // The summary is printed only after both listeners have drained, so its presence is the second
    // half of "the shutdown ran to the end" — an exit status alone cannot distinguish a drain from a
    // process that died after the last request.
    assert!(
        summary.contains("http:"),
        "the shutdown summary must be printed after the drain: {summary:?}"
    );
    assert!(
        !summary.contains("abandoned"),
        "the drain must not have hit its budget: {summary:?}"
    );

    let raw = in_flight.join().expect("the in-flight request thread");
    let text = String::from_utf8_lossy(&raw).into_owned();
    assert!(
        text.contains("200 OK"),
        "the in-flight request was not answered: {text:?}"
    );
    assert!(
        text.contains(body),
        "the in-flight response was truncated by the stop: {text:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
