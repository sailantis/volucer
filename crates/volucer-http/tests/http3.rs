//! HTTP/3, driven by a real QUIC client against a real UDP listener.
//!
//! A transport cannot be asserted from the server side alone — the whole point of the layer is
//! what a peer receives — so these tests start a real [`RunningHttp3`] and speak real HTTP/3 to
//! it, the same rule `tls.rs` follows for the TLS handshake.
//!
//! **The amplification test is the reason this file exists.** `h3` 0.0.8 defaults
//! `max_field_section_size` to `VarInt::MAX` (hyperium/h3#379), which is a remotely triggerable
//! memory amplification. The mitigation is a configured cap, and a mitigation nobody exercises is
//! an assertion — so `an_oversized_header_section_is_answered_431_and_the_listener_survives`
//! sends a section past the cap and asserts the server refuses it *and* serves the next request.
//!
//! Certificates are generated at test time rather than committed, for the reason `tls.rs` gives: a
//! committed key ends up in someone's deployment.

#![cfg(feature = "http3")]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use bytes::Buf;
use http_body_util::BodyExt;
use volucer_core::config::Config;
use volucer_core::sites::Sites;
use volucer_http::{
    Http3Listener, HttpLimits, ListenerSettings, ReloadHandles, RunningHttp3, TlsSettings,
};
use volucer_server::Dispatcher;

/// Find `php` on `PATH`, for the gRPC fixtures.
///
/// The same search `frontend`'s harness does, and for the same reason: the gRPC handler in these
/// tests is the shipped PHP SDK's, so the test skips rather than passing vacuously on a machine
/// without an interpreter. `VOLUCER_E2E` turns that skip into a failure in CI.
fn find_php() -> Option<PathBuf> {
    #[cfg(windows)]
    let names: &[&str] = &["php.exe", "php"];
    #[cfg(not(windows))]
    let names: &[&str] = &["php"];

    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// The SDK checkout the example worker lives in, which is a repository of its own.
fn sdk_dir() -> PathBuf {
    match std::env::var_os("VOLUCER_SDK_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("..")
            .join("volucer-php-sdk"),
    }
}

/// Why a gRPC fixture cannot run here, if it cannot.
fn grpc_skip_reason() -> Option<String> {
    if find_php().is_none() {
        return Some("no php on PATH".to_string());
    }
    let script = sdk_dir().join("example").join("worker.php");
    if !script.is_file() {
        return Some(format!(
            "the SDK example worker is not at {} — set VOLUCER_SDK_DIR to a \
             volucer-php-sdk checkout",
            script.display()
        ));
    }
    None
}

/// Report that a gRPC fixture cannot run here, and fail if CI said it must.
///
/// libtest hides the stderr of a passing test, so a skip is invisible in an ordinary run — which is
/// the same reasoning, and the same `VOLUCER_E2E` switch, that the `frontend` harness uses.
fn report_skip(reason: String) {
    if std::env::var("VOLUCER_E2E").is_ok_and(|value| !value.is_empty() && value != "0") {
        panic!("VOLUCER_E2E is set, so a skipped test is a failure: {reason}");
    }
    eprintln!("skipping: {reason}");
}

/// A certificate pair on disk, named after the host it is for. The fixture `tls.rs` uses.
struct Cert {
    dir: PathBuf,
    /// The DER of the leaf, so a client can be told to trust exactly this one.
    leaf: Vec<u8>,
}

impl Cert {
    fn new(label: &str, name: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("volucer-h3-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("certs")).expect("create fixture dir");

        let generated = rcgen::generate_simple_self_signed(vec![name.to_string()])
            .expect("generate a self-signed certificate");
        let leaf = generated.cert.der().to_vec();
        std::fs::write(dir.join("certs/server.crt"), generated.cert.pem()).expect("write cert");
        std::fs::write(
            dir.join("certs/server.key"),
            generated.key_pair.serialize_pem(),
        )
        .expect("write key");

        Cert { dir, leaf }
    }

    fn dir(&self) -> &Path {
        &self.dir
    }

    fn leaf(&self) -> &[u8] {
        &self.leaf
    }
}

impl Drop for Cert {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A config with an `[server.http3]` table, on loopback port 0 so tests can run in parallel.
///
/// Written to disk because certificate paths resolve against the config file's directory, which is
/// part of what the listener under test does.
///
/// `serve_only = "static"` because there is no backend in this fixture: with the default (`all`) a
/// path naming no file falls through to a dispatch that cannot happen, which is a 500 — correct
/// behaviour, but not what these tests are about.
fn write_config(cert: &Cert, http3_keys: &str) -> Config {
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = '{}'
serve_only = "static"

[server.tls]
certificate = "certs/server.crt"
key = "certs/server.key"

[server.http3]
listen = "127.0.0.1:0"
{http3_keys}
"#,
        cert.dir().display()
    );
    std::fs::write(cert.dir().join("volucer.toml"), &text).expect("write config");
    let config = Config::from_toml(&text).expect("config parses");
    config.validate().expect("config validates");
    config
}

/// A config with one backend and no `serve_only`, so a request reaching it is dispatched.
///
/// A separate fixture rather than a flag on [`write_config`]: `serve_only = "static"` is what makes
/// the file-serving tests independent of the dispatcher, and a backend fixture that inherited it
/// would answer 404 for every path and look like a routing bug.
fn write_dispatching_config(cert: &Cert, backend: &str) -> Config {
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = '{}'

[server.tls]
certificate = "certs/server.crt"
key = "certs/server.key"

[server.http3]
listen = "127.0.0.1:0"

{backend}
"#,
        cert.dir().display()
    );
    std::fs::write(cert.dir().join("volucer.toml"), &text).expect("write config");
    let config = Config::from_toml(&text).expect("config parses");
    config.validate().expect("config validates");
    config
}

/// Start an HTTP/3 listener on its own runtime thread and return a handle to it.
///
/// `RunningHttp3` rather than a bare `Http3Listener` because that is the shape `serve` uses — own
/// runtime, own thread — so the test exercises the startup path an operator gets.
fn start(config: &Config, cert: &Cert) -> RunningHttp3 {
    let dir = cert.dir();
    let dispatcher = Arc::new(
        Dispatcher::from_config(config, volucer_fcgi::Routing::default()).expect("dispatcher"),
    );
    let registry = Arc::new(volucer_http::Registry::new(volucer_http::SharedState::new(
        Sites::from_config(config, dir),
    )));
    let resolver = Arc::new(volucer_http::SniResolver::from_config(config, dir).expect("resolver"));

    volucer_http::tls::install_crypto_provider();

    let address = config
        .server
        .http3
        .as_ref()
        .expect("the table is in the config")
        .listen
        .clone();

    RunningHttp3::start(
        &address,
        dispatcher,
        ReloadHandles::new(registry).with_tls(resolver),
        HttpLimits {
            max_connections: 8,
            max_body_bytes: 1024,
            max_stream_bytes: 1024,
            ..HttpLimits::default()
        },
        ListenerSettings {
            tls: Some(TlsSettings {
                config,
                config_dir: dir,
            }),
            https_port: None,
            alt_svc_port: None,
            shutdown_timeout: std::time::Duration::from_secs(30),
            threads: None,
        },
    )
    .expect("bind the HTTP/3 listener")
}

/// [`start`], without a validating configuration.
///
/// One test needs it: the extended-`CONNECT` branch is reached by a configuration `validate` refuses ?
/// an endpoint on an `upstream` ? and the point of that test is what `websocket_upgrade` does when it is
/// reached. The refusal is asserted first, so the two halves of the rule are both stated: an operator
/// cannot write the file, and a hand-built one is still refused at the handshake.
fn start_ignoring_validation(config: &Config, cert: &Cert) -> RunningHttp3 {
    let dir = cert.dir();
    let dispatcher = Arc::new(
        Dispatcher::from_config(config, volucer_fcgi::Routing::default()).expect("dispatcher"),
    );
    let registry = Arc::new(volucer_http::Registry::new(volucer_http::SharedState::new(
        Sites::from_config(config, dir),
    )));
    let resolver = Arc::new(volucer_http::SniResolver::from_config(config, dir).expect("resolver"));

    volucer_http::tls::install_crypto_provider();

    let address = config
        .server
        .http3
        .as_ref()
        .expect("the table is in the config")
        .listen
        .clone();

    RunningHttp3::start(
        &address,
        dispatcher,
        ReloadHandles::new(registry).with_tls(resolver),
        HttpLimits {
            max_connections: 8,
            max_body_bytes: 1024,
            max_stream_bytes: 1024,
            ..HttpLimits::default()
        },
        ListenerSettings {
            tls: Some(TlsSettings {
                config,
                config_dir: dir,
            }),
            https_port: None,
            alt_svc_port: None,
            shutdown_timeout: std::time::Duration::from_secs(30),
            threads: None,
        },
    )
    .expect("bind the HTTP/3 listener")
}

/// The `quinn` client configuration a test uses: trust exactly the fixture's leaf, ALPN `h3`.
fn client_config(cert: &Cert) -> quinn::ClientConfig {
    let mut roots = quinn::rustls::RootCertStore::empty();
    roots
        .add(quinn::rustls::pki_types::CertificateDer::from(
            cert.leaf().to_vec(),
        ))
        .expect("trust the fixture certificate");

    let mut tls = quinn::rustls::ClientConfig::builder_with_protocol_versions(&[
        &quinn::rustls::version::TLS13,
    ])
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];

    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
        .expect("a TLS 1.3 client config converts");
    quinn::ClientConfig::new(Arc::new(crypto))
}

/// The h3 client connection and its request sender, named once so `Client` can hold them.
///
/// **One `h3::client::new` per QUIC connection, held for the connection's life.** The call opens
/// the HTTP/3 control streams, so making it per request is invalid — a second call on the same QUIC
/// connection is answered with `H3_STREAM_CREATION_ERROR`, which is exactly what this scaffolding
/// got wrong first.
type H3Connection = h3::client::Connection<h3_quinn::Connection, bytes::Bytes>;
type H3SendRequest = h3::client::SendRequest<h3_quinn::OpenStreams, bytes::Bytes>;

/// One HTTP/3 client: an endpoint, one connection, and the h3 layer over it.
struct Client {
    endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    /// Held so the HTTP/3 control streams stay open for the test's duration: dropping this ends
    /// every request on the connection, so it must outlive them.
    _h3: H3Connection,
    send_request: H3SendRequest,
}

impl Client {
    async fn connect(cert: &Cert, server: SocketAddr) -> Self {
        let endpoint =
            quinn::Endpoint::client("127.0.0.1:0".parse().expect("a loopback client address"))
                .expect("client endpoint");

        let connection = endpoint
            .connect_with(client_config(cert), server, "a.test")
            .expect("connect")
            .await
            .expect("the QUIC handshake completes");

        let (h3, send_request) = h3::client::new(h3_quinn::Connection::new(connection.clone()))
            .await
            .expect("h3 client");

        Client {
            endpoint,
            connection,
            // `h3` is held so the connection stays alive for the test's duration — dropping it
            // closes the control streams, which ends every request on this connection.
            _h3: h3,
            send_request,
        }
    }

    /// Send one request and read the whole answer: status, headers, body.
    ///
    /// **Sending is allowed to fail; receiving is not.** A server that answers early — a 413 for a
    /// body over the limit, a 431 for a header section past the ceiling — then declines the rest of
    /// that body, and RFC 9114 lets it do so with `STOP_SENDING`. `h3` reports that as
    /// `RemoteTerminate` on the *send* half, so `send_data` and `finish` can both fail for a request
    /// the server handled correctly.
    ///
    /// This was a flake rather than a theory: the assertion is on the 413, but the helper panicked
    /// on `finish` whenever the server's answer arrived before the client finished writing. On Linux
    /// and macOS the client won that race; on Windows it did not, so one platform went red at
    /// random.
    async fn request(&mut self, method: &str, path: &str, body: Option<&[u8]>) -> Answer {
        self.send(method, path, None, body).await
    }

    /// [`Client::request`], with an `Authorization` header.
    async fn send(
        &mut self,
        method: &str,
        path: &str,
        authorization: Option<&str>,
        body: Option<&[u8]>,
    ) -> Answer {
        let mut request = hyper::Request::builder()
            .method(method)
            .uri(format!("https://a.test{path}"));
        if let Some(value) = authorization {
            request = request.header("authorization", value);
        }
        let mut stream = self
            .send_request
            .send_request(request.body(()).expect("a valid request"))
            .await
            .expect("send the request head");

        // Kept rather than discarded: if no response head arrives either, this is the only thing
        // that explains why, and a bare "a response head" would send a reader looking in the wrong
        // place.
        let mut send_error: Option<String> = None;
        if let Some(body) = body {
            if let Err(err) = stream.send_data(bytes::Bytes::copy_from_slice(body)).await {
                send_error = Some(format!("send the body: {err}"));
            }
        }
        if send_error.is_none() {
            if let Err(err) = stream.finish().await {
                send_error = Some(format!("finish the request: {err}"));
            }
        }

        let response = stream.recv_response().await.unwrap_or_else(|err| {
            panic!("no response head ({err}); the send half had {send_error:?}")
        });

        let mut collected = Vec::new();
        while let Some(mut chunk) = stream.recv_data().await.expect("a data frame") {
            while chunk.has_remaining() {
                let bytes = chunk.chunk().to_vec();
                collected.extend_from_slice(&bytes);
                chunk.advance(bytes.len());
            }
        }

        // Read after the body, and expected to succeed: a response with no trailer section
        // answers `None`, which is a fact about the response rather than a transport failure.
        let trailers = stream
            .recv_trailers()
            .await
            .expect("the trailer section to be readable");

        Answer {
            status: response.status().as_u16(),
            headers: response.headers().clone(),
            body: collected,
            trailers,
        }
    }

    /// Send one gRPC call: a POST with a framed message, to a method path.
    ///
    /// `content-type: application/grpc` is what identifies a call — Volucer has no other test for
    /// "is this gRPC" — and `te: trailers` is the header gRPC's own protocol requires a server to
    /// be told, even though HTTP/3 has no hop-by-hop headers to forward.
    async fn grpc_call(&mut self, path: &str, message: &[u8]) -> Answer {
        let mut stream = self
            .send_request
            .send_request(
                hyper::Request::builder()
                    .method("POST")
                    .uri(format!("https://a.test{path}"))
                    .header("content-type", "application/grpc+proto")
                    .header("te", "trailers")
                    .body(())
                    .expect("a valid request"),
            )
            .await
            .expect("send the request head");

        stream
            .send_data(bytes::Bytes::copy_from_slice(message))
            .await
            .expect("send the grpc message");
        stream.finish().await.expect("finish the request");

        let response = stream.recv_response().await.expect("a response head");

        let mut collected = Vec::new();
        while let Some(mut chunk) = stream.recv_data().await.expect("a data frame") {
            while chunk.has_remaining() {
                let bytes = chunk.chunk().to_vec();
                collected.extend_from_slice(&bytes);
                chunk.advance(bytes.len());
            }
        }
        // The trailer section is the whole point of a gRPC response, so this is not optional here
        // the way it is in `request`: a call that produced no trailers is the failure under test.
        let trailers = stream
            .recv_trailers()
            .await
            .expect("the trailer section to be readable");

        Answer {
            status: response.status().as_u16(),
            headers: response.headers().clone(),
            body: collected,
            trailers,
        }
    }

    fn close(self) {
        self.connection.close(0u32.into(), b"");
        self.endpoint.close(0u32.into(), b"");
    }
}

/// What a client read from one response.
struct Answer {
    status: u16,
    headers: hyper::HeaderMap,
    body: Vec<u8>,
    /// The response's trailer section, when it had one. `None` for an ordinary response.
    trailers: Option<hyper::HeaderMap>,
}

impl Answer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// One trailer field, or `None` if the response carried no trailer section at all.
    fn trailer(&self, name: &str) -> Option<&str> {
        self.trailers
            .as_ref()?
            .get(name)
            .map(|value| value.to_str().expect("a printable trailer value"))
    }
}

/// Write a static file into the fixture's document root.
fn write_file(cert: &Cert, name: &str, contents: &str) {
    std::fs::write(cert.dir().join(name), contents).expect("write a static file");
}

/// The listener answers a real HTTP/3 request, with a `Date`, over the same static layer as TCP.
#[test]
fn an_http_3_request_is_answered_with_a_date_and_serves_a_static_file() {
    with_runtime(async {
        let cert = Cert::new("basic", "a.test");
        write_file(&cert, "index.html", "hello over quic");
        let config = write_config(&cert, "");
        let running = start(&config, &cert);
        let server = running.local_addr();

        let mut client = Client::connect(&cert, server).await;
        let answer = client.request("GET", "/index.html", None).await;

        assert_eq!(answer.status, 200, "body was {:?}", answer.text());
        assert_eq!(answer.text(), "hello over quic");
        // **`Date` is added by hand on this transport.** `hyper` adds it for h1/h2 and `h3` does
        // not, so without the injection the same response would differ by transport — a difference
        // a shared cache can see.
        assert!(
            answer.headers.contains_key(hyper::header::DATE),
            "an HTTP/3 response must carry `Date` exactly as an HTTP/1.1 one does: {:?}",
            answer.headers
        );

        client.close();
        running.stop();
    });
}

/// `[basic_auth]` applies to HTTP/3 as to the TCP transports.
#[test]
fn an_http_3_request_is_asked_for_a_password() {
    with_runtime(async {
        let cert = Cert::new("basic-auth", "a.test");
        write_file(&cert, "secret.txt", "behind the password");
        // `alice` / `open sesame`, at bcrypt's lowest cost.
        let table = "[server.basic_auth]\n\
                     users = { alice = \"$2y$04$XtwCfHXbprk6k8smDTpjfOw09urELyo9mREJ7u8lwzi9wEKqJFrSO\" }";
        let config = write_config(&cert, &format!("\n{table}"));
        let running = start(&config, &cert);

        let mut client = Client::connect(&cert, running.local_addr()).await;
        let refused = client.request("GET", "/secret.txt", None).await;
        assert_eq!(refused.status, 401, "body was {:?}", refused.text());
        assert!(refused
            .headers
            .contains_key(hyper::header::WWW_AUTHENTICATE));

        let admitted = client
            .send(
                "GET",
                "/secret.txt",
                Some("Basic YWxpY2U6b3BlbiBzZXNhbWU="),
                None,
            )
            .await;
        assert_eq!(admitted.status, 200, "body was {:?}", admitted.text());
        assert_eq!(admitted.text(), "behind the password");

        client.close();
        running.stop();
    });
}

/// A response over QUIC must not advertise the endpoint it arrived on.
/// The h3 equivalent of the HTTP/1.1 and HTTP/2 switch tests: RFC 8441 over QUIC.
///
/// # What is different here, and why it is worth its own test
///
/// On a TCP transport a granted switch arrives as an `OnUpgrade` ? a future that resolves with the
/// socket. On HTTP/3 it does not exist: `h3` hands the application the request stream for *every*
/// request, so the tunnel is the stream this call is already holding. That is a different shape in
/// `http3.rs`, and this is what proves the branch runs: an extended `CONNECT` to a configured endpoint
/// is examined, and refused with the status the rule assigns ? which a broken branch could not produce,
/// because an unrecognised `CONNECT` would reach the ordinary request path and answer something else
/// entirely.
///
/// The refusal is the half worth testing without a worker: a `200` here would mean a switch was granted
/// by a backend that cannot serve one, and that is the failure this pins.
#[test]
fn an_extended_connect_to_a_configured_endpoint_is_refused_when_no_worker_advertises_it() {
    let cert = Cert::new("extended-connect", "a.test");

    // An **`upstream`** backend, and that is deliberate rather than convenient: it starts no process, so
    // this test needs no interpreter, and it is a kind `validate_websockets` refuses for an endpoint ? so
    // the configuration below is one an operator could not write. That is the point: `websocket_upgrade`
    // is what refuses it, which is the branch under test, and a configuration the validator accepted
    // would test the validator instead.
    let config = Config::from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = '{root}'

[server.tls]
certificate = "certs/server.crt"
key = "certs/server.key"

[server.http3]
listen = "127.0.0.1:0"

[backends.app]
kind = "upstream"
origin = "http://127.0.0.1:1"

[sites.ws]
hosts = ["a.test"]
document_root = '{root}'

[sites.ws.websockets]
path = "/ws"
backend = "app"
"#,
        root = cert.dir().display()
    ))
    .expect("the endpoint configuration parses");

    // **`validate` refuses it, which is the stronger statement** ? an `upstream` cannot hold a
    // connection, so an operator cannot write this file at all. The refusal names the fix. That is
    // asserted here rather than `expect`ed away, because the branch this test is about would otherwise
    // be the one that discovered it at handshake time.
    let refusal = config
        .validate()
        .expect_err("an upstream endpoint must be refused by validation");
    let refusal = refusal.to_string();
    assert!(
        refusal.contains("websocket")
            && (refusal.contains("worker protocol") || refusal.contains("origin")),
        "the refusal must name the endpoint and the reason: {refusal}"
    );

    // **The runtime is entered before the listener binds**, because `quinn` registers its endpoint with
    // the runtime that is current, and `RunningHttp3::start` binds from the test's own thread.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let guard = runtime.enter();
    let running = start_ignoring_validation(&config, &cert);
    drop(guard);

    runtime.block_on(async move {
        let mut client = Client::connect(&cert, running.local_addr()).await;
        let mut request = hyper::Request::builder()
            .method(hyper::Method::CONNECT)
            .uri("https://a.test/ws")
            // RFC 8441 ?5 keeps the key, so the accept value stays computable.
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .body(())
            .expect("an extended CONNECT");
        // **`:protocol` is a pseudo-header and cannot be spelled as one.** `h3` writes it from this
        // extension and reads it back into one on the server ? the same extension `hyper`'s h2 client
        // and server use, which is why one predicate recognises a switch on all three transports.
        request
            .extensions_mut()
            .insert(hyper::ext::Protocol::from_static("websocket"));

        let mut stream = client
            .send_request
            .send_request(request)
            .await
            .expect("send the extended CONNECT");

        // **The send half is finished, which is what makes this a *request*** rather than the start of
        // a tunnel: RFC 8441's extended `CONNECT` has no request body, and `h3`'s resolver does not
        // produce the `Request` until the client has stopped sending. Leaving it open is what an
        // earlier version of this test did, and the symptom was a 30-second timeout with no
        // server-side log line ? because the server had never been handed a request to answer.
        stream.finish().await.expect("finish the request");

        let response = stream.recv_response().await.expect("a response head");

        // **A refusal, not a grant.** An `upstream` has no worker protocol, so there is nothing to ask,
        // and `websocket_upgrade` refuses ? which is what a broken branch could not produce: an
        // unrecognised `CONNECT` would reach the ordinary request path and be *proxied* to the origin,
        // answering a `502` from an address that is not listening. Asserting both is what tells the two
        // apart.
        assert_ne!(
            response.status().as_u16(),
            200,
            "a backend with no worker protocol must not grant a switch"
        );
        assert_ne!(
            response.status().as_u16(),
            502,
            "a 502 means the request went to the ordinary path and was proxied, so the branch did not run"
        );
    });
}

#[test]
fn an_http_3_response_does_not_carry_alt_svc() {
    with_runtime(async {
        let cert = Cert::new("alt-svc", "a.test");
        write_file(&cert, "index.html", "x");
        let config = write_config(&cert, "");
        let running = start(&config, &cert);

        let mut client = Client::connect(&cert, running.local_addr()).await;
        let answer = client.request("GET", "/index.html", None).await;
        assert!(
            !answer.headers.contains_key("alt-svc"),
            "an HTTP/3 response must not advertise the connection it arrived on: {:?}",
            answer.headers
        );

        client.close();
        running.stop();
    });
}

/// **The amplification test: an oversized header section is refused and the listener survives.**
///
/// This is the point of the file. `h3` 0.0.8 has no finite default for `max_field_section_size`
/// (hyperium/h3#379), so the mitigation is a configured cap plus the crate's own 431. If either
/// half regresses — the cap back to `VarInt::MAX`, or the refusal into a dropped stream — a small
/// request becomes a large allocation and nothing else in this tree would notice.
#[test]
fn an_oversized_header_section_is_answered_431_and_the_listener_survives() {
    with_runtime(async {
        let cert = Cert::new("oversized", "a.test");
        write_file(&cert, "index.html", "still alive");
        // 1 KiB cap: far below the 16 KiB default, so the test does not have to send 16 KiB to
        // cross it — and small enough that the assertion is about the *rule* rather than the
        // arithmetic.
        let config = write_config(&cert, "max_field_section_size = 1024\n");
        let running = start(&config, &cert);

        let mut client = Client::connect(&cert, running.local_addr()).await;

        // Many ordinary headers: RFC 9114 §4.2.2 charges each field at least 32 bytes, so this
        // crosses a 1 KiB budget long before the fields are materialised. 600 distinct names is
        // ~8 KiB of field bytes against a 1 KiB cap.
        let mut request = hyper::Request::builder()
            .method("GET")
            .uri("https://a.test/index.html")
            .body(())
            .expect("a valid request");
        for index in 0..600 {
            request.headers_mut().append(
                hyper::header::HeaderName::from_bytes(format!("x-pad-{index}").as_bytes())
                    .expect("a valid header name"),
                hyper::header::HeaderValue::from_static("0123456789abcdef"),
            );
        }

        // **The same `h3` layer the client already holds**, not a second one: a second
        // `h3::client::new` on one QUIC connection is a stream-creation error, which is why the
        // reusable half has to be taken by reference here rather than re-created.
        let outcome = async {
            let mut stream = client.send_request.send_request(request).await?;
            stream.finish().await?;
            let response = stream.recv_response().await?;
            Ok::<_, h3::error::StreamError>(response.status().as_u16())
        }
        .await;

        // Either shape is a correct refusal: `h3` answers 431 when it can, or it resets the stream.
        // What must **not** happen is a panic, or the request being served.
        match outcome {
            Ok(status) => assert_eq!(
                status, 431,
                "an oversized header section must be answered 431, not served"
            ),
            Err(err) => {
                let text = err.to_string();
                assert!(
                    text.contains("too big")
                        || text.contains("HeaderTooBig")
                        || text.contains("431"),
                    "the refusal must be the header-section rule, not something else: {text}"
                );
            }
        }

        // **And the listener is still up.** A mitigation that OOMs the process or panics a runtime
        // worker would pass a 431 assertion and fail the deployment, so the next request is the
        // assertion that matters.
        let answer = client.request("GET", "/index.html", None).await;
        assert_eq!(
            answer.status,
            200,
            "the listener must serve normally after refusing an oversized section: {:?}",
            answer.text()
        );
        assert_eq!(answer.text(), "still alive");

        client.close();
        running.stop();
    });
}

/// A body over `max_body_bytes` is refused with 413 rather than buffered.
#[test]
fn a_body_over_the_limit_is_refused_with_413() {
    with_runtime(async {
        let cert = Cert::new("toolarge", "a.test");
        write_file(&cert, "index.html", "x");
        // `start` sets `max_body_bytes: 1024`.
        let config = write_config(&cert, "");
        let running = start(&config, &cert);

        let mut client = Client::connect(&cert, running.local_addr()).await;
        let oversized = vec![b'x'; 4096];
        let answer = client
            .request("POST", "/index.html", Some(&oversized))
            .await;

        assert_eq!(
            answer.status,
            413,
            "a body past max_body_bytes must be refused, not buffered: {:?}",
            answer.text()
        );

        client.close();
        running.stop();
    });
}

/// A 413 carries the site's `[headers]` just like every other response: the body refusal goes
/// through the ordinary response path rather than being written raw.
#[test]
fn a_body_over_the_limit_carries_the_configured_response_headers() {
    with_runtime(async {
        let cert = Cert::new("toolarge-headers", "a.test");
        write_file(&cert, "index.html", "x");
        let text = format!(
            r#"
[server]
http = "127.0.0.1:0"
document_root = '{}'
serve_only = "static"

[server.tls]
certificate = "certs/server.crt"
key = "certs/server.key"

[server.http3]
listen = "127.0.0.1:0"

[server.headers]
set = {{ "X-Frame-Options" = "DENY" }}
"#,
            cert.dir().display()
        );
        std::fs::write(cert.dir().join("volucer.toml"), &text).expect("write config");
        let config = Config::from_toml(&text).expect("config parses");
        config.validate().expect("config validates");
        let running = start(&config, &cert);

        let mut client = Client::connect(&cert, running.local_addr()).await;
        let oversized = vec![b'x'; 4096];
        let answer = client
            .request("POST", "/index.html", Some(&oversized))
            .await;
        assert_eq!(answer.status, 413, "{:?}", answer.text());
        assert_eq!(
            answer
                .headers
                .get("x-frame-options")
                .and_then(|value| value.to_str().ok()),
            Some("DENY"),
            "a 413 must be finalised like every other response, with the site's headers"
        );

        client.close();
        running.stop();
    });
}

/// A path naming no file and no backend is the honest 404 — proof the request travelled the same
/// static layer the TCP path uses rather than being refused by this listener.
#[test]
fn a_missing_file_is_a_404_rather_than_a_dropped_stream() {
    with_runtime(async {
        let cert = Cert::new("miss", "a.test");
        let config = write_config(&cert, "");
        let running = start(&config, &cert);

        let mut client = Client::connect(&cert, running.local_addr()).await;
        let answer = client.request("GET", "/nope.txt", None).await;

        assert_eq!(
            answer.status,
            404,
            "a missing file must be a 404: {:?}",
            answer.text()
        );

        client.close();
        running.stop();
    });
}

/// The QUIC config really is TLS 1.3 only, asserted by making the call `quinn` makes later.
///
/// The trap this guards: `QuicServerConfig::try_from` accepts a TLS-1.2-only config and
/// `quinn-proto` then `unwrap`s the version check inside `start_session` — so the mistake is a
/// panic per handshake, not a build error.
#[test]
fn a_quic_config_is_built_tls_13_only() {
    volucer_http::tls::install_crypto_provider();
    let cert = Cert::new("tls13", "a.test");
    let config = write_config(&cert, "");
    let resolver =
        Arc::new(volucer_http::SniResolver::from_config(&config, cert.dir()).expect("resolver"));

    let built = volucer_http::http3::server_config(
        resolver,
        config
            .server
            .tls
            .as_ref()
            .expect("the fixture configures [server.tls]"),
        cert.dir(),
    )
    .expect("a QUIC config");
    assert_eq!(
        built.alpn_protocols,
        vec![b"h3".to_vec()],
        "QUIC's ALPN is `h3` by definition and is not read from [server.tls].alpn"
    );

    quinn::rustls::quic::ServerConnection::new(built, quinn::rustls::quic::Version::V1, Vec::new())
        .expect("a QUIC config built here must be TLS 1.3 capable");
}

/// **`Alt-Svc` reaches the TCP listener, and only over TLS.**
///
/// This is what makes the UDP endpoint discoverable at all — without the header no browser ever
/// tries QUIC, and the listener is "supported" rather than "used". The cleartext half is asserted
/// because a browser ignores `Alt-Svc` from a non-secure response, so writing it there is bytes
/// that teach nobody.
///
/// The port is supplied rather than discovered, because that is exactly what `serve` does: only a
/// bound socket knows its port, so the TCP listener is told. The value names the *UDP* endpoint, so
/// 8443 is not the port the header arrives on — that asymmetry is the point.
#[test]
fn alt_svc_is_sent_over_tls_and_never_over_cleartext() {
    with_runtime(async {
        let cert = Cert::new("altSvc", "a.test");
        let text = format!(
            r#"
[server]
http = "127.0.0.1:0"
document_root = '{}'
serve_only = "static"

[server.tls]
certificate = "certs/server.crt"
key = "certs/server.key"
plain = true

[server.http3]
listen = "127.0.0.1:8443"
alt_svc_max_age = "3600s"
"#,
            cert.dir().display()
        );
        std::fs::write(cert.dir().join("volucer.toml"), &text).expect("write config");
        let config = Config::from_toml(&text).expect("config parses");
        config.validate().expect("config validates");
        write_file(&cert, "index.html", "x");

        let addr = start_tcp_with_alt_svc(&config, &cert, Some(8443)).await;

        let over_tls = fetch_over_tcp(addr, "a.test", true).await;
        assert!(
            over_tls.contains("alt-svc: h3=\":8443\"; ma=3600"),
            "a TLS answer must advertise the QUIC endpoint or no browser finds it: {over_tls}"
        );

        let cleartext = fetch_over_tcp(addr, "a.test", false).await;
        assert!(
            !cleartext.contains("alt-svc"),
            "a cleartext answer must not carry `Alt-Svc`: no browser acts on it there: {cleartext}"
        );
    });
}

/// A deployment that serves no HTTP/3 must not tell clients to look for one.
///
/// A failed QUIC attempt is a visible delay for every visitor, so this is a correctness assertion
/// rather than tidiness — and it is the half a future refactor is most likely to break by making
/// the header unconditional.
#[test]
fn alt_svc_is_absent_without_an_http3_table() {
    with_runtime(async {
        let cert = Cert::new("altSvcNone", "a.test");
        write_file(&cert, "index.html", "x");
        // Written first, then the table removed: the fixture builder always emits one, and this
        // test is about a deployment that has none.
        write_config(&cert, "");
        let text = std::fs::read_to_string(cert.dir().join("volucer.toml")).expect("the fixture");
        let without = text.replace("[server.http3]\nlisten = \"127.0.0.1:0\"\n", "");
        let config = Config::from_toml(&without).expect("config parses");
        config
            .validate()
            .expect("a deployment without http3 validates");
        std::fs::write(cert.dir().join("volucer.toml"), &without).expect("write config");

        let addr = start_tcp_with_alt_svc(&config, &cert, None).await;
        let over_tls = fetch_over_tcp(addr, "a.test", true).await;
        assert!(
            !over_tls.contains("alt-svc"),
            "a deployment with no [server.http3] must not advertise one: {over_tls}"
        );
    });
}

/// A gRPC call's outcome must arrive in the trailer section over QUIC.
///
/// **This is the assertion `temp/plan-h3.md` asked for and the file did not have.** gRPC reports its
/// result in the trailer section, so a transport that drops trailers turns every call into a
/// transport error while every other assertion in this file still passes — which is exactly the
/// shape of a silent regression, since `respond` has a `send_trailers` arm that nothing else
/// exercises.
///
/// The success path, and the two halves are asserted separately: the status is `200` with the
/// framed message in the body (what a gRPC client reads as a successful call), and `grpc-status: 0`
/// is in the trailers (what tells it the call *completed*). A body with no trailer section is a
/// call a client waits on for ever.
#[test]
fn a_grpc_call_over_http_3_reports_its_status_in_the_trailers() {
    let Some(reason) = grpc_skip_reason() else {
        return a_grpc_call_over_http_3_reports_its_status_in_the_trailers_inner();
    };
    report_skip(reason);
}

fn a_grpc_call_over_http_3_reports_its_status_in_the_trailers_inner() {
    with_runtime(async {
        let cert = Cert::new("grpc", "a.test");
        let php = find_php().expect("checked by `grpc_skip_reason`");
        let script = sdk_dir().join("example").join("worker.php");
        let config = write_dispatching_config(
            &cert,
            &format!(
                r#"
[backends.app]
kind = "worker"
command = '{} "{}"'
workers = 2
grpc_services = ["greeter.Greeter"]
"#,
                php.display(),
                script.display()
            ),
        );
        // The grant is read by the same code a deployment's file is read by, asserted here so a
        // fixture that admitted every service could not pass the rest of this test.
        assert!(config.serves_grpc("app", "/greeter.Greeter/SayHello"));

        let running = start(&config, &cert);
        let mut client = Client::connect(&cert, running.local_addr()).await;

        // One message, framed: compression flag 0, a big-endian length of 5, then five bytes.
        // Nothing in volucer parses this, which is the point — the assertion is that the bytes
        // come back.
        let answer = client
            .grpc_call("/greeter.Greeter/SayHello", b"\x00\x00\x00\x00\x05hello")
            .await;

        assert_eq!(answer.status, 200, "body was {:?}", answer.text());
        assert_eq!(
            answer.trailer("grpc-status"),
            Some("0"),
            "a gRPC call over QUIC must report OK in the trailer section; a client that gets no \
             trailers waits for an outcome that never arrives. Headers were {:?}, trailers {:?}",
            answer.headers,
            answer.trailers
        );
        assert!(
            answer.text().contains("hello from volucer's gRPC handler"),
            "the application's framed message must cross the QUIC hop unchanged: {:?}",
            answer.text()
        );

        client.close();
        running.stop();
    });
}

/// A gRPC call Volucer refuses must still be `200` with a status in the trailers, over QUIC too.
///
/// The other half of the pair, and it takes a *different* code path: a call to a service the backend
/// was not granted never reaches the application, so the trailer section is built by
/// `error_response` → `grpc_error` rather than by `grpc_answer`. An HTTP status there — `404`, or
/// the `403` a naive implementation would choose — is unreadable to a gRPC client, which reports
/// "unexpected HTTP status" and never retries.
#[test]
fn a_refused_grpc_call_over_http_3_is_a_200_with_unimplemented_in_the_trailers() {
    let Some(reason) = grpc_skip_reason() else {
        return a_refused_grpc_call_over_http_3_is_a_200_with_unimplemented_in_the_trailers_inner();
    };
    report_skip(reason);
}

fn a_refused_grpc_call_over_http_3_is_a_200_with_unimplemented_in_the_trailers_inner() {
    with_runtime(async {
        let cert = Cert::new("grpcRefused", "a.test");
        let php = find_php().expect("checked by `grpc_skip_reason`");
        let script = sdk_dir().join("example").join("worker.php");
        let config = write_dispatching_config(
            &cert,
            &format!(
                r#"
[backends.app]
kind = "worker"
command = '{} "{}"'
workers = 2
grpc_services = ["greeter.Greeter"]
"#,
                php.display(),
                script.display()
            ),
        );

        let running = start(&config, &cert);
        let mut client = Client::connect(&cert, running.local_addr()).await;
        let answer = client
            .grpc_call("/other.Service/SayHello", b"\x00\x00\x00\x00\x00")
            .await;

        assert_eq!(
            answer.status,
            200,
            "a gRPC refusal must be HTTP 200, because a client branches on the trailer status and \
             not on the HTTP one: {:?}",
            answer.text()
        );
        assert_eq!(
            answer.trailer("grpc-status"),
            Some("12"),
            "an ungranted service is UNIMPLEMENTED (12), which is gRPC's own code for a server \
             that does not implement it. Trailers were {:?}",
            answer.trailers
        );
        assert!(
            answer.body.is_empty(),
            "a failed call carries no message: {:?}",
            answer.text()
        );

        client.close();
        running.stop();
    });
}

/// The HTTP/3 front-end must carry an h2c origin's trailers through to a QUIC client.
///
/// The composition the other two tests do not reach: here the trailer section is produced by an
/// *origin* speaking HTTP/2 and preserved by `volucer-upstream`, rather than constructed by
/// `grpc_reply` from a worker's headers. It is the path where a body is passed through untouched, so
/// a future change that buffered or re-framed it would drop the trailers while the worker tests
/// stayed green.
///
/// The origin is a hand-written h2c server rather than a real gRPC implementation: what is under
/// test is the proxy's framing, and a fixture that needs no interpreter can be told to send exactly
/// one trailer pair. The status is `grpc-status: 0` because that is the field a client branches on.
#[test]
fn an_h2c_origins_trailers_reach_an_http_3_client() {
    with_runtime(async {
        let cert = Cert::new("grpcUpstream", "a.test");
        let origin = H2cOrigin::spawn();
        let config = write_dispatching_config(
            &cert,
            &format!(
                r#"
[backends.greeter]
kind = "upstream"
origin = "http://{}"
protocol = "h2c"
"#,
                origin.address()
            ),
        );

        let running = start(&config, &cert);
        let mut client = Client::connect(&cert, running.local_addr()).await;
        let answer = client
            .grpc_call("/greeter.Greeter/SayHello", b"\x00\x00\x00\x00\x05hello")
            .await;

        assert_eq!(answer.status, 200, "body was {:?}", answer.text());
        assert_eq!(
            answer.trailer("grpc-status"),
            Some("0"),
            "an origin's gRPC status must survive the h2c origin hop *and* the QUIC hop. Trailers \
             were {:?}",
            answer.trailers
        );
        assert_eq!(
            answer.text(),
            "from the h2c origin",
            "the origin's body must cross both hops unchanged"
        );

        client.close();
        running.stop();
    });
}

/// A minimal h2c origin that answers one gRPC-shaped request with a body and a trailer section.
///
/// `hyper`'s own HTTP/2 server rather than a hand-rolled frame writer: the wire format of HTTP/2 is
/// not what this test is about, and reimplementing it would make the fixture the thing most likely
/// to be wrong. It answers every request the same way, because one call is all the test makes.
struct H2cOrigin {
    address: SocketAddr,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
}

impl H2cOrigin {
    fn spawn() -> Self {
        use hyper::service::service_fn;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let address = listener.local_addr().expect("a bound address");
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);

        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("origins runtime");
            runtime.block_on(async move {
                // **Non-blocking before adoption.** `tokio::net::TcpListener::from_std` documents
                // that the caller owns this property and does not set it, so a blocking listener
                // adopted here makes the accept loop spin or stall — and the failure surfaces on
                // the *other* side of the test as an unreachable origin.
                listener
                    .set_nonblocking(true)
                    .expect("a loopback listener can be made non-blocking");
                let listener = tokio::net::TcpListener::from_std(listener).expect("adopt listener");
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        // The service builds the answer itself so the trailers are a literal here,
                        // beside the assertion that reads them.
                        let service = service_fn(|_request| async {
                            let mut trailers = hyper::HeaderMap::new();
                            trailers.insert(
                                hyper::header::HeaderName::from_static("grpc-status"),
                                hyper::header::HeaderValue::from_static("0"),
                            );
                            let body = http_body_util::Full::new(bytes::Bytes::from_static(
                                b"from the h2c origin",
                            ))
                            .map_err(|never: std::convert::Infallible| match never {})
                            .with_trailers(async move {
                                Some(Ok::<_, std::convert::Infallible>(trailers))
                            });
                            Ok::<_, std::convert::Infallible>(
                                hyper::Response::builder()
                                    .status(200)
                                    .header("content-type", "application/grpc")
                                    .body(body)
                                    .expect("a valid response"),
                            )
                        });

                        let _ = hyper::server::conn::http2::Builder::new(
                            hyper_util::rt::TokioExecutor::new(),
                        )
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                    });
                }
            });
        });

        H2cOrigin { address, shutdown }
    }

    fn address(&self) -> SocketAddr {
        self.address
    }
}

impl Drop for H2cOrigin {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        // Wakes the accept loop, which would otherwise stay parked for the test binary's lifetime.
        let _ = std::net::TcpStream::connect(self.address);
    }
}

/// Start a **TCP** listener advertising an `Alt-Svc` port, which is the half `Alt-Svc` is about.
async fn start_tcp_with_alt_svc(
    config: &Config,
    cert: &Cert,
    alt_svc_port: Option<u16>,
) -> SocketAddr {
    let dir = cert.dir();
    let dispatcher = Arc::new(
        Dispatcher::from_config(config, volucer_fcgi::Routing::default()).expect("dispatcher"),
    );
    let resolver = Arc::new(volucer_http::SniResolver::from_config(config, dir).expect("resolver"));
    let registry = Arc::new(volucer_http::Registry::new(volucer_http::SharedState::new(
        Sites::from_config(config, dir),
    )));

    let listener = volucer_http::HttpListener::bind_with_resolver(
        "127.0.0.1:0",
        dispatcher,
        ReloadHandles::new(registry).with_tls(resolver),
        HttpLimits::default(),
        ListenerSettings {
            tls: Some(TlsSettings {
                config,
                config_dir: dir,
            }),
            https_port: None,
            alt_svc_port,
            shutdown_timeout: std::time::Duration::from_secs(30),
            threads: None,
        },
    )
    .await
    .expect("bind the TCP listener");

    let addr = listener.local_addr().expect("a bound address");
    tokio::spawn(listener.run());
    addr
}

/// One HTTP/1.1 request over TLS or cleartext, as lowercase text.
///
/// Hand-written rather than pulled from `tls.rs` because that file's helpers are private to its own
/// crate target — and the assertion here is about one header, so the smallest thing that reads a
/// response head is the right size.
///
/// **Reads until the end of the head, not to EOF.** A keep-alive connection stays open after the
/// response, so `read_to_end` would block for the full idle timeout — which is what made this test
/// take thirty seconds before it was fixed.
async fn fetch_over_tcp(addr: SocketAddr, name: &str, tls: bool) -> String {
    use tokio::io::AsyncWriteExt;

    let request = format!("GET /index.html HTTP/1.1\r\nHost: {name}\r\n\r\n");
    let mut buffer = Vec::new();

    if tls {
        let mut config = quinn::rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny))
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let mut stream = connector
            .connect(
                quinn::rustls::pki_types::ServerName::try_from(name.to_string()).expect("a name"),
                stream,
            )
            .await
            .expect("the TLS handshake");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write the request");
        read_head(&mut stream, &mut buffer).await;
    } else {
        let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write the request");
        read_head(&mut stream, &mut buffer).await;
    }

    String::from_utf8_lossy(&buffer).to_ascii_lowercase()
}

/// Read bytes until the blank line that ends a response head.
async fn read_head<S>(stream: &mut S, buffer: &mut Vec<u8>)
where
    S: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    let mut chunk = [0u8; 1024];
    while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    }
}

/// Accept any certificate, because these fixtures are self-signed and generated per test.
#[derive(Debug)]
struct AcceptAny;

impl quinn::rustls::client::danger::ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _end_entity: &quinn::rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[quinn::rustls::pki_types::CertificateDer<'_>],
        _server_name: &quinn::rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: quinn::rustls::pki_types::UnixTime,
    ) -> std::result::Result<quinn::rustls::client::danger::ServerCertVerified, quinn::rustls::Error>
    {
        Ok(quinn::rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &quinn::rustls::pki_types::CertificateDer<'_>,
        _dss: &quinn::rustls::DigitallySignedStruct,
    ) -> std::result::Result<
        quinn::rustls::client::danger::HandshakeSignatureValid,
        quinn::rustls::Error,
    > {
        Ok(quinn::rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &quinn::rustls::pki_types::CertificateDer<'_>,
        _dss: &quinn::rustls::DigitallySignedStruct,
    ) -> std::result::Result<
        quinn::rustls::client::danger::HandshakeSignatureValid,
        quinn::rustls::Error,
    > {
        Ok(quinn::rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<quinn::rustls::SignatureScheme> {
        use quinn::rustls::crypto::CryptoProvider;
        CryptoProvider::get_default()
            .expect("a provider is installed by start()")
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// A `[server.http3]` table is only bindable when a certificate resolver was supplied.
#[test]
fn binding_without_a_certificate_resolver_is_refused() {
    let cert = Cert::new("notls", "a.test");
    let config = write_config(&cert, "");
    let dispatcher = Arc::new(
        Dispatcher::from_config(&config, volucer_fcgi::Routing::default()).expect("dispatcher"),
    );
    let registry = Arc::new(volucer_http::Registry::new(volucer_http::SharedState::new(
        Sites::from_config(&config, cert.dir()),
    )));

    // No `with_tls`, which is what a caller would have if `[server.tls]` were absent — refused by
    // `validate_http3` in a real deployment, and refused here for a library caller.
    let outcome = Http3Listener::bind(
        "127.0.0.1:0",
        dispatcher,
        ReloadHandles::new(registry),
        HttpLimits::default(),
        ListenerSettings {
            tls: Some(TlsSettings {
                config: &config,
                config_dir: cert.dir(),
            }),
            https_port: None,
            alt_svc_port: None,
            shutdown_timeout: std::time::Duration::from_secs(30),
            threads: None,
        },
    );
    let err = match outcome {
        Ok(_) => panic!("a QUIC listener with no certificate cannot present anything"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("[server.tls]"),
        "the refusal must name the missing table: {err}"
    );
}

/// Drive an async test body on a fresh multi-threaded runtime.
///
/// A helper rather than `#[tokio::test]` because the listener owns a runtime of its own on its own
/// thread, and a current-thread test runtime would deadlock the moment the client waited on work
/// only the listener could progress.
fn with_runtime<F>(body: F)
where
    F: std::future::Future<Output = ()>,
{
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(body);
}

/// A CA and a client certificate it signed, written to `certs/clients.pem`.
fn client_ca_fixture(
    cert: &Cert,
) -> (
    Vec<quinn::rustls::pki_types::CertificateDer<'static>>,
    quinn::rustls::pki_types::PrivateKeyDer<'static>,
) {
    let mut ca_params = rcgen::CertificateParams::default();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    let ca_key = rcgen::KeyPair::generate().expect("a CA key");
    let ca = ca_params.self_signed(&ca_key).expect("a self-signed CA");
    std::fs::write(cert.dir().join("certs/clients.pem"), ca.pem()).expect("write the CA");

    let mut params = rcgen::CertificateParams::default();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "quic-client");
    let key = rcgen::KeyPair::generate().expect("a client key");
    let client = params
        .signed_by(&key, &ca, &ca_key)
        .expect("a client certificate signed by the CA");
    let chain = vec![client.der().clone()];
    let key_der = quinn::rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der())
        .expect("a private key");
    (chain, key_der)
}

/// The QUIC client configuration, with or without a client certificate.
fn client_config_with_identity(
    cert: &Cert,
    identity: Option<(
        Vec<quinn::rustls::pki_types::CertificateDer<'static>>,
        quinn::rustls::pki_types::PrivateKeyDer<'static>,
    )>,
) -> quinn::ClientConfig {
    let mut roots = quinn::rustls::RootCertStore::empty();
    roots
        .add(quinn::rustls::pki_types::CertificateDer::from(
            cert.leaf().to_vec(),
        ))
        .expect("trust the fixture certificate");
    let builder = quinn::rustls::ClientConfig::builder_with_protocol_versions(&[
        &quinn::rustls::version::TLS13,
    ])
    .with_root_certificates(roots);
    let mut tls = match identity {
        Some((chain, key)) => builder
            .with_client_auth_cert(chain, key)
            .expect("a client auth configuration"),
        None => builder.with_no_client_auth(),
    };
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
        .expect("a TLS 1.3 client config converts");
    quinn::ClientConfig::new(Arc::new(crypto))
}

/// **The mTLS rule reaches QUIC too.** An HTTP/3 listener without the client-certificate verifier
/// would be an endpoint that is authenticated over TCP and anonymous over UDP.
#[test]
fn http3_requires_a_trusted_client_certificate_when_mutual_tls_is_required() {
    with_runtime(async {
        let cert = Cert::new("h3-mtls", "a.test");
        let identity = client_ca_fixture(&cert);
        let text = format!(
            r#"
[server]
http = "127.0.0.1:0"
document_root = '{}'
serve_only = "static"

[server.tls]
certificate = "certs/server.crt"
key = "certs/server.key"
client_ca = "certs/clients.pem"
require_client_cert = true

[server.http3]
listen = "127.0.0.1:0"
"#,
            cert.dir().display()
        );
        std::fs::write(cert.dir().join("volucer.toml"), &text).expect("write config");
        let config = Config::from_toml(&text).expect("config parses");
        config.validate().expect("config validates");
        let running = start(&config, &cert);
        let server = running.local_addr();

        // Without a certificate the QUIC handshake is refused.
        let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().expect("a loopback address"))
            .expect("client endpoint");
        let connecting = endpoint
            .connect_with(client_config_with_identity(&cert, None), server, "a.test")
            .expect("connect");
        // In TLS 1.3 the client can finish its half of the handshake before the server has looked
        // at the client's (absent) certificate, so the refusal arrives either as a failed handshake
        // or as the server closing the connection straight afterwards.
        if let Ok(connection) = connecting.await {
            let error =
                tokio::time::timeout(std::time::Duration::from_secs(5), connection.closed())
                    .await
                    .expect("the server closes the connection after refusing the handshake");
            assert!(
                matches!(error, quinn::ConnectionError::ConnectionClosed(_)),
                "the refusal must arrive as a connection close from the server: {error:?}"
            );
        }
        endpoint.close(0u32.into(), b"");

        // With the trusted certificate the handshake completes and the request is answered.
        let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().expect("a loopback address"))
            .expect("client endpoint");
        let connection = endpoint
            .connect_with(
                client_config_with_identity(&cert, Some(identity)),
                server,
                "a.test",
            )
            .expect("connect")
            .await
            .expect("the handshake with a trusted certificate completes");
        let (_h3, mut send_request) =
            h3::client::new(h3_quinn::Connection::new(connection.clone()))
                .await
                .expect("h3 client");
        let mut stream = send_request
            .send_request(
                hyper::Request::builder()
                    .method("GET")
                    .uri("https://a.test/")
                    .body(())
                    .expect("a valid request"),
            )
            .await
            .expect("send the request head");
        stream.finish().await.expect("finish the request");
        let response = stream.recv_response().await.expect("a response head");
        assert_eq!(
            response.status().as_u16(),
            404,
            "the listener answered only after the verified handshake"
        );
        connection.close(0u32.into(), b"");
        endpoint.close(0u32.into(), b"");
    });
}
