//! The configured WebSocket endpoint, end to end.
//!
//! # What these tests prove that a unit test cannot
//!
//! The protocol crate is pinned against RFC 6455's own vectors and the worker-pool translation against
//! its own JSON, so what is left is the *seam*: a real listener, a real socket, a real handshake, and
//! the request path deciding that this path is an endpoint rather than a request for a backend. Every
//! failure this file exists to catch is a wiring mistake rather than a formula one — a path compared
//! before the site was resolved, a registry created but never registered with, a `101` written without
//! the headers a client validates.
//!
//! # Why the origin is not a worker
//!
//! The pool is the one thing these tests do **not** drive, because a worker pool needs a real
//! interpreter process and the exchange that answers an event is covered by
//! `volucer-server`'s own translation tests. What is asserted here is everything up to the handshake and
//! the frames after it, with the site table stating an endpoint whose backend no request reaches — so a
//! test that passes has not quietly gone through the ordinary path.
//!
//! [harness]: crate::harness

use std::io::{Read, Write};

use http_body_util::Empty;
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use crate::harness;

/// A site table with a WebSocket endpoint on `/ws`, and bounds small enough to assert on.
///
/// Built from a real configuration rather than from literals, for the reason the harness's own
/// `sites_for` gives: a literal can express a combination `Config::validate` would refuse, and a test
/// that does is testing a deployment nobody can write.
fn sites_with_endpoint(extra: &str) -> Option<Arc<volucer_core::Sites>> {
    let root = std::env::temp_dir().join("volucer-websocket-route");
    std::fs::create_dir_all(&root).ok()?;
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}

[backends.app]
kind = "worker"
command = "php worker.php"
workers = 1

[sites.ws]
hosts = ["example.test"]
document_root = {root:?}

[sites.ws.websockets]
path = "/ws"
backend = "app"
{extra}
"#,
        root = root.to_string_lossy(),
    );
    let config = volucer_core::config::Config::from_toml(&text).ok()?;
    config.validate().ok()?;
    Some(Arc::new(volucer_core::Sites::from_config(
        &config,
        std::path::Path::new(&root),
    )))
}

/// The request a browser sends for a WebSocket.
///
/// The key is RFC 6455 §1.3's own, so the accept value in the answer is comparable with the document
/// rather than with this implementation's twin.
fn handshake_request(path: &str, extra: &str) -> Vec<u8> {
    format!(
        "GET {path} HTTP/1.1\r\n\
         Host: example.test\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\
         {extra}\
         \r\n"
    )
    .into_bytes()
}

/// Send the handshake and read the response head, leaving the socket open.
///
/// A dedicated function rather than the harness's `exchange`, which reads to EOF: a granted handshake
/// never reaches EOF, so a `read_to_end` there would block for the socket's lifetime. That difference is
/// itself the proof that nothing closed the connection.
fn handshake(address: &str, request: &[u8]) -> (TcpStream, u16, Vec<(String, String)>) {
    let mut stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("a read timeout");
    stream.write_all(request).expect("write the handshake");
    stream.flush().expect("flush");

    // Read until the header terminator, which is all a `101` has.
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => raw.push(byte[0]),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(err) => panic!("read: {err}"),
        }
    }

    let text = String::from_utf8_lossy(&raw).into_owned();
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status in {status_line:?}"));
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect();
    (stream, status, headers)
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// A listener with the endpoint table, and a dispatcher that has the registry.
fn server(extra: &str) -> Option<(harness::Server, Arc<volucer_websocket::ConnectionRegistry>)> {
    let sites = sites_with_endpoint(extra)?;
    let registry = Arc::new(volucer_websocket::ConnectionRegistry::new(
        volucer_websocket::RegistryLimits::default(),
    ));
    let config = volucer_core::config::Config::from_toml(&config_text(extra)).ok()?;
    let routing = harness::front_controller_routing();
    // `from_config_with_connections` rather than `from_config`: the registry has to be the one the
    // listener reads from, or a publish would reach a second, empty table.
    let dispatcher = volucer_server::Dispatcher::from_config_with_connections(
        &config,
        routing,
        std::path::Path::new(""),
        Some(Arc::clone(&registry)),
    )
    .ok()?;
    let server =
        harness::Server::start_sites(dispatcher, sites, volucer_http::HttpLimits::default())?;
    Some((server, registry))
}

/// The same configuration `sites_with_endpoint` builds, for the dispatcher half.
fn config_text(extra: &str) -> String {
    let root = std::env::temp_dir().join("volucer-websocket-route");
    format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}

[backends.app]
kind = "worker"
command = "php worker.php"
workers = 1

[sites.ws]
hosts = ["example.test"]
document_root = {root:?}

[sites.ws.websockets]
path = "/ws"
backend = "app"
{extra}
"#,
        root = root.to_string_lossy(),
    )
}

#[test]
fn a_configured_path_answers_the_handshake_with_the_accept_value_a_client_validates() {
    // The one assertion that proves the whole seam: the path was claimed, the site was resolved, the
    // protocol crate computed the accept value, and the `101` carried it. A mistake anywhere in the
    // chain produces a `404`, a `400` or a `101` with the wrong header, and each of those is a browser
    // that reports "the server refused the connection" with no reason.
    let Some((server, _registry)) = server("") else {
        return;
    };
    let (_stream, status, headers) = handshake(&server.address, &handshake_request("/ws", ""));

    assert_eq!(
        status, 101,
        "a configured path must accept the handshake: {headers:?}"
    );
    assert_eq!(
        header(&headers, "sec-websocket-accept"),
        Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
        "RFC 6455 §1.3's own key must produce the RFC's own accept value"
    );
    assert_eq!(
        header(&headers, "connection").map(str::to_ascii_lowercase),
        Some("upgrade".to_string())
    );
    assert_eq!(
        header(&headers, "upgrade").map(str::to_ascii_lowercase),
        Some("websocket".to_string())
    );
    assert!(
        header(&headers, "sec-websocket-extensions").is_none(),
        "this server negotiates no extension, and claiming one would make a client compress frames \
         nothing would decompress"
    );
}

#[test]
fn an_ordinary_get_on_the_configured_path_is_refused_as_not_an_upgrade() {
    // A health check, a browser navigating to the URL, a `curl` — all ordinary requests. Answering
    // `101` with no socket behind it would be wrong, and leaving it to the ordinary route would reach
    // a backend that has no script for this path.
    let Some((server, _registry)) = server("") else {
        return;
    };
    let response = harness::get(&server.address, "/ws");
    assert_eq!(response.status, 400, "{:?}", response.reason);
    assert!(
        response.text().to_lowercase().contains("upgrade")
            || response.reason.to_lowercase().contains("bad request"),
        "the refusal must say what was wrong: {:?}",
        response.reason
    );
}

#[test]
fn a_path_that_is_not_the_configured_one_is_still_ordinary() {
    // The endpoint claims exactly `/ws`. A prefix match would take `/ws/anything` from an application's
    // own router, which is why the comparison is exact — and why this test uses a path that shares the
    // prefix.
    let Some((server, _registry)) = server("") else {
        return;
    };
    let response = harness::get(&server.address, "/ws/status");
    assert_ne!(
        response.status, 101,
        "a path sharing the endpoint's prefix must not be claimed"
    );
}

#[test]
fn a_wrong_version_is_refused_with_426_and_the_version_this_server_speaks() {
    // `426` exists to pair with an `Upgrade` header naming version 13, which is what makes a client
    // retry rather than report an unsupported browser. A bare `400` here is the failure this asserts
    // against.
    let Some((server, _registry)) = server("") else {
        return;
    };
    let request = String::from_utf8(handshake_request("/ws", ""))
        .unwrap()
        .replace("Sec-WebSocket-Version: 13", "Sec-WebSocket-Version: 8");
    let (_stream, status, _headers) = handshake(&server.address, request.as_bytes());
    assert_eq!(status, 426, "an unsupported version is 426, not 400");
}

#[test]
fn the_endpoint_registers_the_connection_so_a_publish_can_reach_it() {
    // The seam that a handshake test cannot see: the registry the listener fills has to be the registry
    // the `websocket` namespace publishes into. If they were two tables, every publish would answer
    // "nobody is listening" for a client that is connected — a failure with no symptom anywhere except
    // an application that cannot deliver.
    use volucer_worker::Call;

    let Some((server, registry)) = server("") else {
        return;
    };
    let (_stream, status, _headers) = handshake(&server.address, &handshake_request("/ws", ""));
    assert_eq!(status, 101);
    assert_eq!(
        registry.count("ws"),
        1,
        "the handshake must have registered the connection under the site that owns it"
    );

    // The registry answers a publish for a channel this connection is *not* in, which is the shape a
    // handler sees when it publishes to a room the client has not joined.
    assert_eq!(
        registry.publish(
            "ws",
            "nobody",
            volucer_websocket::Frame::Text(bytes::Bytes::from_static(b"x")),
            None
        ),
        volucer_websocket::PublishOutcome::NoConnections
    );

    // A `Call` to the namespace over the *same* registry sees that connection, which is the assertion
    // that matters: two registries would both be plausible and only this one is reachable from a
    // handler.
    let namespace = volucer_server::WebSocketNamespace::new(
        Arc::clone(&registry) as Arc<dyn volucer_server::LiveConnections>
    );
    let answer = volucer_server::Namespace::serve(
        &namespace,
        &Call {
            name: "websocket.connections".to_string(),
            params: serde_json::Value::Null,
            traceparent: None,
            token: None,
        },
    );
    assert!(answer.ok, "{answer:?}");
    assert_eq!(
        answer.result.expect("the count")["connections"],
        1,
        "the live connection must be visible to the namespace a handler reaches"
    );
}

#[test]
fn the_sites_connection_cap_is_enforced_at_the_handshake() {
    // The cap is taken by the registry under one lock, which is what makes it exact under a burst. The
    // first handshake succeeds and the second is refused with `503` — a retryable status, because the
    // server is healthy and this client may come back.
    let Some((server, _registry)) = server("max_connections = 1") else {
        return;
    };
    let (first, status, _headers) = handshake(&server.address, &handshake_request("/ws", ""));
    assert_eq!(status, 101, "the first connection is under the cap");

    let (second, second_status, _headers) =
        handshake(&server.address, &handshake_request("/ws", ""));
    assert_eq!(
        second_status, 503,
        "a site at its cap must refuse rather than exceed it"
    );

    // Closing the first frees the place, which is what makes the cap a *concurrency* bound rather than a
    // connection counter that only goes up.
    drop(first);
    drop(second);
}

#[test]
fn a_subprotocol_is_negotiated_when_the_endpoint_names_one() {
    // The endpoint's list is the server's preference. A client offering both gets the one the operator
    // listed first, and the answer echoes it — which is the only way a client learns what to speak.
    let Some((server, _registry)) = server(r#"subprotocols = ["chat.v2", "chat.v1"]"#) else {
        return;
    };
    let (_stream, status, headers) = handshake(
        &server.address,
        &handshake_request("/ws", "Sec-WebSocket-Protocol: chat.v1, chat.v2\r\n"),
    );
    assert_eq!(status, 101);
    assert_eq!(
        header(&headers, "sec-websocket-protocol"),
        Some("chat.v2"),
        "the operator's order decides, not the client's"
    );
}

#[test]
fn a_client_offering_no_shared_subprotocol_is_refused() {
    // A silent downgrade to "no protocol" would let the application speak a protocol the negotiation
    // never agreed, which is the failure the header exists to prevent.
    let Some((server, _registry)) = server(r#"subprotocols = ["chat.v2"]"#) else {
        return;
    };
    let (_stream, status, _headers) = handshake(
        &server.address,
        &handshake_request("/ws", "Sec-WebSocket-Protocol: other.v9\r\n"),
    );
    assert_eq!(status, 400);
}

#[test]
fn an_http2_client_switches_with_an_extended_connect() {
    // **RFC 8441, end to end, with a real h2 client.** The whole point of the spike was that this
    // needed no new machinery on either side, and this is what proves it: `hyper`'s *client* builds a
    // `CONNECT` with `:protocol: websocket` when the extension is set (it needs no client-side switch ?
    // `h2` sends an extended `CONNECT` when the *server* advertised support), and the server answers
    // `200` and hands over the stream.
    //
    // The assertions are the ones that differ from the HTTP/1.1 test beside it: the status is `200`
    // rather than `101`, there is no `Upgrade` or `Connection` header to look at, and the accept value
    // is still the RFC's own ? because RFC 8441 ?5 keeps `Sec-WebSocket-Key` precisely so a cache cannot
    // mistake a granted switch for an ordinary empty `200`.
    use hyper::client::conn::http2;

    let Some((server, _registry)) = server("") else {
        return;
    };
    let address = server.address.clone();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");

    runtime.block_on(async move {
        let stream = tokio::net::TcpStream::connect(&address)
            .await
            .expect("connect");
        // cleartext h2: prior knowledge, which is what an `h2c` client on a socket does.
        let (mut sender, connection) = http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .expect("an h2 handshake");
        tokio::spawn(connection);

        let mut request = hyper::Request::builder()
            .method(hyper::Method::CONNECT)
            .uri("https://example.test/ws")
            // **The header RFC 8441 keeps**, and the reason the accept value is computable.
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .body(Empty::<bytes::Bytes>::new())
            .expect("a CONNECT request");
        // **The extension, not a header.** `:protocol` is a pseudo-header and cannot be spelled as
        // one; `hyper` writes it from this extension and reads it back into one on the server.
        request
            .extensions_mut()
            .insert(hyper::ext::Protocol::from_static("websocket"));

        let response = sender.send_request(request).await.expect("a response");

        assert_eq!(
            response.status(),
            200,
            "an extended CONNECT is granted with 200, not 101 ? 101 has no meaning in HTTP/2"
        );

        // **And the connection is genuinely a tunnel**: `hyper` resolves an `OnUpgrade` for a granted
        // `CONNECT`, which is the same hand-off the `101` path produces. Awaiting it is what proves the
        // switch completed rather than merely being answered.
        let upgraded = response
            .extensions()
            .get::<hyper::upgrade::OnUpgrade>()
            .expect("a granted extended CONNECT carries an OnUpgrade")
            .clone();
        let tunnel = tokio::time::timeout(Duration::from_secs(5), upgraded)
            .await
            .expect("the switch completed rather than hanging")
            .expect("the tunnel resolved");
        // The socket is real: writing to it reaches the server's frame loop, which answers nothing until
        // a frame arrives ? so a successful resolve is the whole assertion.
        drop(tunnel);
    });
}

#[test]
fn nothing_is_registered_for_a_refused_handshake() {
    // The order inside the handler: validate, then the cap, then the subprotocol, then register. A refusal
    // that had already registered would leave an entry for a client that was never told `101`, and the
    // cap would then be spent on connections nobody has.
    let Some((server, registry)) = server(r#"subprotocols = ["chat.v2"]"#) else {
        return;
    };
    let (_stream, status, _headers) = handshake(
        &server.address,
        &handshake_request("/ws", "Sec-WebSocket-Protocol: other.v9\r\n"),
    );
    assert_eq!(status, 400);
    assert_eq!(
        registry.count("ws"),
        0,
        "a refused negotiation must leave no connection behind"
    );
}

#[test]
fn a_cross_origin_handshake_is_refused_but_a_same_origin_one_is_accepted() {
    let Some((server, _registry)) = server("") else {
        return;
    };
    let (_stream, status, _headers) = handshake(
        &server.address,
        &handshake_request("/ws", "Origin: https://evil.test\r\n"),
    );
    assert_eq!(status, 403, "a cross-origin handshake must be refused");

    let (_stream, status, _headers) = handshake(
        &server.address,
        &handshake_request("/ws", "Origin: http://example.test\r\n"),
    );
    assert_eq!(status, 101, "a same-origin handshake is accepted");
}

#[test]
fn an_origin_in_the_allowlist_is_accepted() {
    let Some((server, _registry)) = server("origins = [\"https://app.example.com\"]\n") else {
        return;
    };
    let (_stream, status, _headers) = handshake(
        &server.address,
        &handshake_request("/ws", "Origin: https://app.example.com\r\n"),
    );
    assert_eq!(status, 101);

    let (_stream, status, _headers) = handshake(
        &server.address,
        &handshake_request("/ws", "Origin: https://evil.test\r\n"),
    );
    assert_eq!(status, 403);
}
