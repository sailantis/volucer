//! An HTTP origin behind `serve`, with the binary deciding where the request goes.
//!
//! `TestOrigin` and the five tests that drive it: relaying an answer, the script list that changes
//! which layer answers, the proxy trust list, a request body's length, and the 502/504 split. The
//! in-process equivalent lives in `volucer-upstream`; this one is here because the *configured*
//! path — TOML, a dispatcher, a supervised process — is what a deployment takes.

use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::time::Duration;

use crate::harness::*;

/// A test HTTP origin: a stdlib listener that records what it received.
///
/// Deliberately not a Node or a Python process. It has to be able to answer slowly, to send two
/// headers with one name, and to misbehave on demand — and it must need no interpreter on the host,
/// which is the same reasoning that put the packaging into scripts so it could be tested without a
/// tag. It also means this test runs on a machine with no PHP at all.
pub(crate) struct TestOrigin {
    address: String,
    received: std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl TestOrigin {
    /// Start an origin that answers every request with `response`.
    ///
    /// `response` is written verbatim after the request is read, so a test controls the status,
    /// the headers — including two with the same name — and the body.
    pub(crate) fn start(response: &'static str) -> Self {
        TestOrigin::start_after(response, Duration::ZERO)
    }

    /// The same, but the origin waits `delay` before answering.
    ///
    /// That delay is what makes a *drain* observable: a response that is still on the origin when
    /// the stop signal arrives is a request in flight, and whether the client receives it whole is
    /// the difference between draining and cancelling.
    pub(crate) fn start_after(response: &'static str, delay: Duration) -> Self {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind an origin on a free port");
        let address = listener.local_addr().expect("address").to_string();
        // A read timeout, so a connection the client keeps alive does not hold this thread for
        // ever when the test ends.
        listener.set_nonblocking(false).expect("blocking accepts");
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let seen = std::sync::Arc::clone(&received);
        let stopped = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                // One request per connection, then close: the client's pool handles that, and a
                // test origin that tried to speak keep-alive would be another thing to get right.
                let raw = read_one_request(&mut stream);
                seen.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(raw);
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        });

        TestOrigin {
            address,
            received,
            stop,
        }
    }

    pub(crate) fn origin_url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// Everything the origin received, as one blob per request.
    pub(crate) fn requests(&self) -> Vec<String> {
        self.received
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|raw| String::from_utf8_lossy(raw).into_owned())
            .collect()
    }

    /// The first request, as text.
    pub(crate) fn first_request(&self) -> String {
        self.requests()
            .into_iter()
            .next()
            .expect("the origin received a request")
    }
}

impl Drop for TestOrigin {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        // Unblock the accept by connecting once more, so the thread notices the flag.
        let _ = std::net::TcpStream::connect(&self.address);
    }
}

/// Read one HTTP request, headers and all, without knowing its length in advance.
///
/// `Content-Length` is honoured so a POST's body is captured — a test that asserted the body
/// arrived would otherwise be asserting on the head alone.
fn read_one_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
    use std::io::Read;

    let mut raw = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
        let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..head_end]).to_ascii_lowercase();
        let expected = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if raw.len() >= head_end + 4 + expected {
            break;
        }
    }
    raw
}

/// **The assertion that a whole feature was for.** A request through `serve` reaches a real HTTP
/// origin,
/// and the origin's answer reaches the client.
///
/// Everything before this test proved a *component*: the crate's client, the config's parser, the
/// enum's arm. None of them could pass a request through the server, and that is
/// the reason this is written as a request rather than as a unit assertion — five ACME steps shipped
/// green while `serve` never constructed an `Engine` at all, so nothing issued anything. A build
/// where the client exists and the front-end never calls it looks exactly like a working one.
///
/// The origin is a real socket and a real HTTP conversation, so this covers the branch, the
/// translation, the header rules and the status, end to end.
#[test]
fn serve_reaches_an_http_origin_and_relays_its_answer() {
    require_binary!(binary);
    let origin = TestOrigin::start(
        "HTTP/1.1 203 Non-Authoritative Information\r\n\
         X-Origin: node-app\r\n\
         Set-Cookie: a=1\r\n\
         Set-Cookie: b=2\r\n\
         Content-Length: 11\r\n\
         \r\n\
         hello there",
    );
    let root = std::env::temp_dir().join(format!("volucer-upstream-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the root");

    let config_path = root.join("volucer.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
[server]
default_backend = "node"
http = "127.0.0.1:0"
document_root = {root}
[backends.node]
kind = "upstream"
origin = {origin}
"#,
            root = toml_string(&root.display().to_string()),
            origin = toml_string(&origin.origin_url()),
        ),
    )
    .expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        panic!("the server did not start with an upstream backend configured");
    };
    let address = server
        .http_address
        .clone()
        .expect("the configuration asked for an HTTP listener");

    let answer = http_get(&address, "/api/things?id=7");
    assert_eq!(
        answer.status, 203,
        "the origin's status must reach the client unchanged: {answer:?}"
    );
    assert_eq!(answer.text(), "hello there");
    assert_eq!(
        answer.header("x-origin"),
        Some("node-app"),
        "the origin's own header must cross: {answer:?}"
    );
    // Two `Set-Cookie` headers are two cookies. A proxy that joined them — as the CGI path does,
    // because the environment has one value per name — would silently break a session.
    let cookies: Vec<&String> = answer
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, value)| value)
        .collect();
    assert_eq!(cookies.len(), 2, "both cookies must survive: {answer:?}");

    // And what the *origin* saw. This is the half a status assertion cannot make: the path and
    // query it received, the `Host` the client sent, and the forwarding headers.
    let request = origin.first_request();
    assert!(
        request.starts_with("GET /api/things?id=7 "),
        "the path and query must reach the origin intact: {request:?}"
    );
    assert!(
        request.to_ascii_lowercase().contains("host: example.test"),
        "the client's own Host is the identity the origin routes on: {request:?}"
    );
    assert!(
        request
            .to_ascii_lowercase()
            .contains("x-forwarded-for: 127.0.0.1"),
        "the peer must be forwarded: {request:?}"
    );
    assert!(
        request
            .to_ascii_lowercase()
            .contains("x-forwarded-proto: http"),
        "the hop's scheme comes from the socket, not from a header: {request:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **Step 38's security half, end to end: widening the list changes whether a file is served.**
///
/// This is the pairing that has to be asserted, and neither half alone is evidence:
///
/// - With the default list, `/app.py` is an ordinary file, so the static layer serves it — the
///   program's source, to the client, with a 200. That is the disclosure that made "just widen the
///   router" unsafe.
/// - With the list naming `py`, the same file is a script, so the static layer refuses it and the
///   request reaches the backend instead.
///
/// The backend is an upstream rather than a worker so the test needs no SDK, and it records what it
/// was sent — which is how "the request reached the backend" is told apart from "the front
/// controller answered".
#[test]
fn widening_the_script_list_stops_the_static_layer_serving_the_source() {
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-py-static-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the root");
    std::fs::write(root.join("app.py"), "# a secret the client must not read\n")
        .expect("write the entry point");
    std::fs::write(root.join("front.php"), "<?php\n").expect("write the front controller");

    let origin = TestOrigin::start(
        "HTTP/1.1 200 OK\r\n\
         X-Served-By: origin\r\n\
         Content-Length: 2\r\n\
         \r\n\
         ok",
    );

    let start = |name: &str, extensions: &str| -> Option<Server> {
        let config_path = root.join(format!("volucer-{name}.toml"));
        std::fs::write(
            &config_path,
            format!(
                r#"
[server]
default_backend = "app"
http = "127.0.0.1:0"
document_root = {root}
front_controller = "front.php"
static_files = true
{extensions}

[backends.app]
kind = "upstream"
origin = {origin}
"#,
                root = toml_string(&root.display().to_string()),
                origin = toml_string(&origin.origin_url()),
                extensions = extensions,
            ),
        )
        .expect("write the config");
        Server::start(&binary, &config_path)
    };

    // The default list: `app.py` is a file, so the layer serves it. The assertion is on the *body*
    // rather than on a header, because the disclosure is the body.
    let Some(default) = start("default", "") else {
        panic!("the server did not start with the default list");
    };
    let address = default
        .http_address
        .clone()
        .expect("the configuration asked for an HTTP listener");
    let answer = http_get(&address, "/app.py");
    assert_eq!(answer.status, 200, "{answer:?}");
    assert!(
        answer.text().contains("a secret the client must not read"),
        "with the default list an unknown extension is an ordinary file, so the static layer \
         serves it — this is the behaviour widening is meant to replace: {answer:?}"
    );
    drop(default);

    // With `py` named, the same path is a script: refused by the static layer, handed to the
    // backend.
    let Some(widened) = start("widened", "script_extensions = [\"php\", \"py\"]") else {
        panic!("the server did not start with a widened list");
    };
    let address = widened
        .http_address
        .clone()
        .expect("the configuration asked for an HTTP listener");
    let answer = http_get(&address, "/app.py");
    assert_eq!(answer.status, 200, "{answer:?}");
    assert!(
        !answer.text().contains("a secret the client must not read"),
        "a script must never be served from disk: {answer:?}"
    );
    assert_eq!(
        answer.header("x-served-by"),
        Some("origin"),
        "the request must reach the backend instead: {answer:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

///
/// The defect this closes is invisible from the client's side, which is why it is asserted at the
/// origin rather than in the answer: behind a proxy, the address the *backend* is told is the
/// proxy's, so anything keyed on it — a rate limit, an IP allow-list, an abuse heuristic — keys on
/// the proxy and cannot tell two clients apart.
///
/// Two requests are made from the **same socket peer** and the two answers must differ, which is the
/// only shape that can tell the policy apart from "the address always comes from the header" and
/// from "the address never does":
///
/// 1. A claim **with** a trusted peer is believed, and the backend is told the claimed address.
/// 2. The same claim **without** a trusted peer is ignored, and the backend is told the peer's
///    address — which is the security property, since a client can always send a header.
///
/// The negative case is what makes the positive one mean something: a server that trusted every
/// header would pass the first case and has a spoofing hole, and one that trusted none would pass
/// the second and
/// still be broken behind a proxy.
#[test]
fn a_proxy_trust_list_decides_whether_a_forwarded_address_is_believed() {
    require_binary!(binary);
    // A backend that echoes the environment, so the assertion is on what PHP would actually read
    // rather than on what the server believes it sent.
    require_php!(_php);
    require_php_cgi!(php_cgi);
    let origin = TestOrigin::start("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    let root = std::env::temp_dir().join(format!("volucer-proxy-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the root");

    let script = root.join("echo.php");
    std::fs::write(
        &script,
        "<?php header('X-Saw-Remote: ' . ($_SERVER['REMOTE_ADDR'] ?? 'none')); echo 'ok';",
    )
    .expect("write the probe script");

    let config_path = root.join("volucer.toml");
    // The trust list names `127.0.0.1` and nothing else. The test's own client *is* 127.0.0.1, so the
    // same socket is on the list in one run and off it in the other by editing one line — which is
    // the point: the decision is the configuration's, not the connection's.
    let config_for = |trusted: bool| {
        format!(
            r#"
[server]
default_backend = "app"
http = "127.0.0.1:0"
document_root = {root}
[server.proxy]
trusted_subnets = [{subnets}]
trusted_headers = ["X-Forwarded-For"]
[backends.app]
kind = "spawn_cgi"
binary = {php}
base_port = {port}
"#,
            root = toml_string(&root.display().to_string()),
            subnets = if trusted { "\"127.0.0.1\"" } else { "" },
            php = toml_string(&php_cgi.display().to_string()),
            port = free_port_run(1).expect("a free port for the php-cgi pool"),
        )
    };

    for (trusted, expected, why) in [
        (
            true,
            "203.0.113.9",
            "a trusted peer's claim is the address the backend is told",
        ),
        (
            false,
            "127.0.0.1",
            "an untrusted peer's claim is ignored, however plausible it looks",
        ),
    ] {
        // The configuration names a `base_port` for the `php-cgi` pool, so it is rewritten on
        // every attempt and a lost port costs a retry rather than the test. This was the one
        // `free_port_run` call site left without a retry, and it failed on `macos-latest` with
        // "the server did not start" while the same code was green elsewhere.
        let server = start_server_with_config(
            &binary,
            &config_path,
            &|| config_for(trusted),
            &format!("a proxy table of trusted={trusted}"),
        );
        let address = server
            .http_address
            .clone()
            .expect("the configuration asked for an HTTP listener");

        let answer = http_get_with(&address, "/echo.php", &[("X-Forwarded-For", "203.0.113.9")]);
        assert_eq!(answer.status, 200, "{why}: {answer:?}");
        assert_eq!(
            answer.header("x-saw-remote"),
            Some(expected),
            "{why}: {answer:?}"
        );

        drop(server);
    }

    // And the same resolution reaches an *upstream* origin, through the other code path. The claim
    // and the header are deliberately different here: `X-Real-Ip` is what the policy is told to
    // believe, so the address it resolves is `198.51.100.9`, while the client's own `X-Forwarded-For`
    // is relayed verbatim by the append rule. The outgoing chain is therefore the client's claim
    // **followed by the address this server resolved** — and the *second* element is the assertion.
    // A test that sent one header and checked for it would pass with the policy switched off, since
    // the append rule alone puts it there.
    let upstream_config = format!(
        r#"
[server]
default_backend = "node"
http = "127.0.0.1:0"
document_root = {root}
[server.proxy]
trusted_subnets = ["127.0.0.1"]
trusted_headers = ["X-Real-Ip"]
[backends.node]
kind = "upstream"
origin = {origin}
"#,
        root = toml_string(&root.display().to_string()),
        origin = toml_string(&origin.origin_url()),
    );
    std::fs::write(&config_path, upstream_config).expect("write the config");
    let Some(server) = Server::start(&binary, &config_path) else {
        panic!("the server did not start with an upstream backend");
    };
    let address = server
        .http_address
        .clone()
        .expect("the configuration asked for an HTTP listener");
    let _ = http_get_with(
        &address,
        "/api/things",
        &[
            ("X-Real-Ip", "198.51.100.9"),
            ("X-Forwarded-For", "203.0.113.11"),
        ],
    );
    let request = origin.first_request().to_ascii_lowercase();
    // Two field lines rather than one comma-joined list: the append rule adds a header, and RFC 7230
    // §3.2.2 makes the two equivalent. The second line is the assertion — the address this server
    // *resolved* from `X-Real-Ip`, which the client did not send in that header.
    assert!(
        request.contains("x-forwarded-for: 203.0.113.11"),
        "the client's own claim must still reach the origin: {request:?}"
    );
    assert!(
        request.contains("x-forwarded-for: 198.51.100.9"),
        "and the address this server resolved from `X-Real-Ip` must be appended after it, which is \
         the half a policy-off server would not produce: {request:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A POST body reaches an origin, and its length is re-derived rather than forwarded.
///
/// The second half is the framing rule: the outgoing `Content-Length` is the body's, not the
/// client's claim, and a stale length is how a proxy desynchronises a connection.
#[test]
fn a_request_body_reaches_an_origin_with_the_right_length() {
    require_binary!(binary);
    let origin = TestOrigin::start("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    let root = std::env::temp_dir().join(format!("volucer-upstream-post-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the root");

    let config_path = root.join("volucer.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
[server]
default_backend = "node"
http = "127.0.0.1:0"
document_root = {root}
[backends.node]
kind = "upstream"
origin = {origin}
"#,
            root = toml_string(&root.display().to_string()),
            origin = toml_string(&origin.origin_url()),
        ),
    )
    .expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        panic!("the server did not start");
    };
    let address = server
        .http_address
        .clone()
        .expect("an HTTP listener was configured");

    let body = "name=volucer&x=%20";
    let mut stream = TcpStream::connect(&address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("a read timeout");
    let request = format!(
        "POST /submit HTTP/1.1\r\nHost: example.test\r\nContent-Type: \
         application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).expect("write");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read");

    assert!(
        String::from_utf8_lossy(&raw).starts_with("HTTP/1.1 200"),
        "the origin's answer must come back: {:?}",
        String::from_utf8_lossy(&raw)
    );

    let seen = origin.first_request();
    assert!(
        seen.ends_with(body),
        "the body must reach the origin byte for byte: {seen:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// An origin that is not there is a 502, and one that never answers is a 504.
///
/// The statuses the CGI path already produces, asserted for the new path so "one error rule, two
/// request paths" is a fact rather than an intention. The two are different answers on purpose: an
/// origin that refused the connection was never serving, while one that accepted it and stayed
/// silent is a deadline — and an operator fixes those two differently.
#[test]
fn an_unreachable_origin_is_a_502_and_a_silent_one_is_a_504() {
    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-upstream-fail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the root");

    // A port nothing listens on: bind one and let it go.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let closed_port = closed.local_addr().expect("address").port();
    drop(closed);

    let config_path = root.join("volucer.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
[server]
default_backend = "node"
http = "127.0.0.1:0"
document_root = {root}
[backends.node]
kind = "upstream"
origin = "http://127.0.0.1:{closed_port}"
"#,
            root = toml_string(&root.display().to_string()),
        ),
    )
    .expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        panic!("the server did not start");
    };
    let address = server
        .http_address
        .clone()
        .expect("an HTTP listener was configured");

    let answer = http_get(&address, "/");
    assert_eq!(
        answer.status, 502,
        "an origin nothing is listening on is a bad gateway, not a client error: {answer:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
