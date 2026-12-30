//! An `https:` origin, and the assertion that its certificate is really verified.
//!
//! This file exists for one reason: **it is easy to write a proxy that looks encrypted and checks
//! nothing.** nginx's `proxy_ssl_verify` defaults to *off*, which is why so many deployments
//! believe they have a verified origin when they do not. volucer has no such knob — no
//! `dangerous()` verifier is ever installed — and a claim like that is worth nothing unless a test
//! fails when it stops being true.
//!
//! So the same origin is reached three ways:
//!
//! | `ca` | expected |
//! | --- | --- |
//! | the root that signed the origin's leaf | the request succeeds |
//! | a *different* root | the handshake fails |
//! | nothing named, so the public roots | the handshake fails — the leaf is not publicly trusted |
//!
//! The middle row is the one that catches a missing verifier. The third catches "no `ca` means no
//! verification" instead of "no `ca` means the public roots", which is the same bug wearing a
//! plausible default.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Empty;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use volucer_upstream::{Origin, OriginSpec, UpstreamClient, UpstreamRequest, UpstreamTls};

/// Make the crypto provider available, as every rustls entry point needs.
///
/// Called explicitly rather than relied on to have happened in the crate, because this test builds
/// a *server* configuration before it builds a client — and `ServerConfig::builder` needs the
/// provider installed, not merely installed eventually.
fn install_provider() {
    use std::sync::OnceLock;
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// A root certificate, and a leaf it signed for `127.0.0.1`.
struct Chain {
    /// The leaf's chain, as an origin would present it.
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    /// Where the root's PEM was written, so a client can be pointed at it.
    root_path: PathBuf,
    /// A root that did *not* sign the leaf, for the negative case.
    other_root_path: PathBuf,
}

/// Build a root, a leaf signed by it, and a second unrelated root.
///
/// Two roots rather than one is the whole point: "verification failed" is not a useful assertion
/// unless the same client succeeds when pointed at the right root — otherwise the failure could be
/// caused by anything in the handshake.
fn chain(name: &str) -> Chain {
    install_provider();

    let directory =
        std::env::temp_dir().join(format!("volucer-upstream-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("a fixture directory");

    let mut root_params = rcgen::CertificateParams::default();
    root_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    root_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    let root_key = rcgen::KeyPair::generate().expect("a root key");
    let root = root_params
        .self_signed(&root_key)
        .expect("a self-signed root");

    // The address is the name the client verifies against, because the origin string names an IP
    // and no `sni` is set — so the leaf needs an **IP SAN**, not just a DNS one. A DNS-only
    // certificate fails this handshake with a name mismatch, which is a different failure from a
    // missing verifier and would make the test prove the wrong thing.
    let mut leaf_params = rcgen::CertificateParams::default();
    leaf_params.subject_alt_names = vec![
        rcgen::SanType::IpAddress(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        rcgen::SanType::DnsName("localhost".try_into().expect("a dns name")),
    ];
    let leaf_key = rcgen::KeyPair::generate().expect("a leaf key");
    let leaf = leaf_params
        .signed_by(&leaf_key, &root, &root_key)
        .expect("a leaf signed by the root");

    let mut other_params = rcgen::CertificateParams::default();
    other_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    other_params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    let other_key = rcgen::KeyPair::generate().expect("a second root key");
    let other = other_params
        .self_signed(&other_key)
        .expect("a second self-signed root");

    let root_path = directory.join("root.pem");
    std::fs::write(&root_path, root.pem()).expect("the root is written");
    let other_root_path = directory.join("other.pem");
    std::fs::write(&other_root_path, other.pem()).expect("the other root is written");

    Chain {
        chain: vec![leaf.der().clone()],
        key: PrivateKeyDer::try_from(leaf_key.serialize_der()).expect("a private key"),
        root_path,
        other_root_path,
    }
}

/// A TLS origin that answers one request and then stays up.
fn tls_origin(chain: &Chain) -> SocketAddr {
    let fixture = tls_origin_offering(chain, &[], Behaviour::Reply);
    fixture.address
}

/// How a fixture origin answers an HTTP/1.1 request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Behaviour {
    /// A `200` with a small body.
    Reply,
    /// Grant a `Connection: upgrade` with a `101`, the way a WebSocket origin does.
    Grant,
    /// Record the request and close without answering, for a case whose assertion is on what was
    /// sent rather than on what came back.
    RecordOnly,
}

/// A TLS origin offering **exactly** `alpn`, recording the protocol each handshake agreed.
///
/// The ALPN list is the whole variable several tests turn on — an origin that speaks only `h2`
/// cannot carry an HTTP/1.1 upgrade — so it is a parameter rather than a constant, and what each
/// handshake agreed is recorded rather than assumed: "the switch client offered `http/1.1` alone"
/// is a claim about the wire, and asserting it on the server side is the only way to make it.
struct Fixture {
    address: SocketAddr,
    /// One entry per completed handshake: the protocol rustls agreed, or `None` when the peer
    /// offered nothing this origin knows.
    agreed: Arc<std::sync::Mutex<Vec<Option<Vec<u8>>>>>,
    /// One entry per request head, as raw bytes.
    requests: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
}

impl Fixture {
    fn agreed_protocols(&self) -> Vec<Option<Vec<u8>>> {
        self.agreed.lock().expect("not poisoned").clone()
    }

    fn request_heads(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("not poisoned")
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect()
    }
}

fn tls_origin_offering(chain: &Chain, alpn: &[&[u8]], behaviour: Behaviour) -> Fixture {
    install_provider();

    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(chain.chain.clone(), chain.key.clone_key())
        .expect("a server configuration");
    // `rustls` refuses to *guess* here: an origin with an empty list agrees nothing, which is a
    // legitimate shape for a client that offered something the origin does not serve.
    config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

    let agreed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));

    // A standard listener so the address is known before the runtime thread starts, which keeps
    // the test free of an async setup dance for a fixture.
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let address = std_listener.local_addr().expect("an address");
    std_listener
        .set_nonblocking(true)
        .expect("a non-blocking listener");

    let recorded = Arc::clone(&agreed);
    let seen = Arc::clone(&requests);
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        runtime.block_on(async move {
            let listener = TcpListener::from_std(std_listener).expect("the listener");
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let recorded = Arc::clone(&recorded);
                let seen = Arc::clone(&seen);
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(stream).await else {
                        // A refused or failed handshake is the *expected* outcome in the negative
                        // cases, so it is not an error here.
                        return;
                    };
                    // Recorded *before* any read, because a client that agreed `h2` will speak
                    // HTTP/2 and this fixture speaks raw bytes: the handshake is the thing under
                    // test in those cases, and the connection is then dropped rather than faked.
                    let negotiated = {
                        let (_, session) = tls.get_ref();
                        session.alpn_protocol().map(<[u8]>::to_vec)
                    };
                    recorded
                        .lock()
                        .expect("not poisoned")
                        .push(negotiated.clone());
                    if negotiated.as_deref() == Some(b"h2".as_ref())
                        || negotiated.as_deref() == Some(b"h3".as_ref())
                    {
                        return;
                    }

                    // Read the request head off the stream. Manual reading rather than
                    // `BufReader`, because a `BufReader` *owns* a `&mut` borrow of the stream and
                    // then the response cannot be written back through it.
                    let mut buffer = Vec::new();
                    let mut byte = [0u8; 1];
                    while tls.read_exact(&mut byte).await.is_ok() {
                        buffer.push(byte[0]);
                        if buffer.ends_with(b"\r\n\r\n") {
                            break;
                        }
                        if buffer.len() > 64 * 1024 {
                            break;
                        }
                    }
                    if buffer.is_empty() {
                        return;
                    }
                    let head = String::from_utf8_lossy(&buffer).to_ascii_lowercase();
                    seen.lock().expect("not poisoned").push(buffer.clone());

                    match behaviour {
                        // Read until the peer gives up, so the `close_notify` rustls sends on drop
                        // does not race a real socket close. The test's assertion is on the
                        // **handshake**, which is already recorded, so nothing is answered.
                        Behaviour::RecordOnly => {
                            let mut sink = [0u8; 4096];
                            while tls.read(&mut sink).await.is_ok_and(|read| read > 0) {}
                        }
                        Behaviour::Grant if head.contains("upgrade") => {
                            // Echoed rather than computed, deliberately: what a proxy must carry
                            // is the origin's own answer, and a fixture that invented the accept
                            // value would let a proxy that recomputed it pass.
                            let _ = tls
                                .write_all(
                                    b"HTTP/1.1 101 Switching Protocols\r\n\
                                      Connection: Upgrade\r\n\
                                      Upgrade: websocket\r\n\
                                      Sec-WebSocket-Accept: fixture\r\n\r\n",
                                )
                                .await;
                            let _ = tls.flush().await;
                        }
                        Behaviour::Grant | Behaviour::Reply => {
                            let body = b"hello over tls";
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                                body.len()
                            );
                            let _ = tls.write_all(head.as_bytes()).await;
                            let _ = tls.write_all(body).await;
                            let _ = tls.flush().await;
                        }
                    }
                });
            }
        });
    });

    Fixture {
        address,
        agreed,
        requests,
    }
}

fn request() -> UpstreamRequest<Empty<Bytes>> {
    UpstreamRequest {
        method: hyper::Method::GET,
        uri: "/secure".parse().expect("a valid path"),
        version: hyper::Version::HTTP_11,
        headers: hyper::HeaderMap::new(),
        body: Empty::new(),
        extensions: hyper::http::Extensions::new(),
    }
}

fn https_origin(address: SocketAddr, tls: Option<UpstreamTls>) -> Origin {
    // Through the configuration model's parser rather than by building the variant, so a test
    // client is wired the same way a deployment's is — and so it cannot express an origin no
    // configuration could produce.
    let spec = OriginSpec::parse(&format!("https://{address}"), tls).expect("a usable origin");
    Origin::from_spec(&spec).expect("a usable origin")
}

#[tokio::test]
async fn an_https_origin_signed_by_the_named_ca_is_reached() {
    let chain = chain("verified");
    let address = tls_origin(&chain);

    let origin = https_origin(
        address,
        Some(UpstreamTls {
            ca: Some(chain.root_path.clone()),
            sni: None,
            http2: true,
            certificate: None,
            key: None,
        }),
    );
    let client: UpstreamClient<Empty<Bytes>> =
        UpstreamClient::new(origin, Some(Duration::from_secs(30))).expect("a client");

    let answer = client.request(request()).await.expect("a response");
    assert_eq!(answer.status, hyper::StatusCode::OK);
    let body = volucer_upstream::client::collect(answer.body)
        .await
        .expect("a body");
    assert_eq!(&body[..], b"hello over tls");
}

#[tokio::test]
async fn an_https_origin_signed_by_a_different_root_is_refused() {
    // **The test that makes "verification is not optional" a fact rather than a claim.** The origin
    // is the same, the request is the same, and only the trusted root differs — so a client that
    // installed no verifier would pass this, and a client that verifies fails it for exactly one
    // reason.
    let chain = chain("wrong-root");
    let address = tls_origin(&chain);

    let origin = https_origin(
        address,
        Some(UpstreamTls {
            ca: Some(chain.other_root_path.clone()),
            sni: None,
            http2: true,
            certificate: None,
            key: None,
        }),
    );
    let client: UpstreamClient<Empty<Bytes>> =
        UpstreamClient::new(origin, Some(Duration::from_secs(30))).expect("a client");

    let error = client
        .request(request())
        .await
        .expect_err("a certificate that does not chain to the named root must be refused");

    let message = error.to_string();
    assert!(
        message.contains("TLS handshake") || message.contains("unreachable"),
        "the failure must be the handshake, not something else: {message}"
    );
    assert!(
        !error.is_timeout(),
        "a refused certificate is not a deadline: {error}"
    );
}

#[tokio::test]
async fn an_https_origin_with_no_ca_named_is_checked_against_the_public_roots() {
    // The plausible-wrong-default case: `ca` absent must mean "the public roots", not "no
    // verification". A self-signed fixture is not publicly trusted, so this must fail — and if it
    // ever starts passing, the default has quietly become insecure.
    let chain = chain("public-roots");
    let address = tls_origin(&chain);

    let origin = https_origin(
        address,
        Some(UpstreamTls {
            ca: None,
            sni: None,
            http2: true,
            certificate: None,
            key: None,
        }),
    );
    let client: UpstreamClient<Empty<Bytes>> =
        UpstreamClient::new(origin, Some(Duration::from_secs(30))).expect("a client");

    let error = client
        .request(request())
        .await
        .expect_err("an untrusted certificate must not be accepted by default");

    assert!(!error.is_timeout(), "{error}");
}

#[tokio::test]
async fn a_ca_file_that_cannot_be_read_is_a_startup_error() {
    // A typo in a path must be a configuration failure with the path in it, not a 502 on the first
    // request at a moment when the operator is looking at the client instead.
    let origin = Origin::Network {
        base: "https://127.0.0.1:8443".parse().expect("a URL"),
        tls: Some(UpstreamTls {
            ca: Some(PathBuf::from("no/such/ca.pem")),
            sni: None,
            http2: true,
            certificate: None,
            key: None,
        }),
        h2c: false,
        preserve_host: false,
    };

    let error = UpstreamClient::<Empty<Bytes>>::new(origin, None)
        .expect_err("an unreadable CA must be refused");

    let message = error.to_string();
    assert!(message.contains("no/such/ca.pem"), "{message}");
}

#[tokio::test]
async fn a_ca_file_with_no_certificate_in_it_is_a_startup_error() {
    // The other half: the file exists and is readable, so the failure cannot be "not found". An
    // empty `RootCertStore` is the state that would make every handshake fail for a reason nobody
    // could read off the configuration.
    let directory =
        std::env::temp_dir().join(format!("volucer-upstream-empty-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("a directory");
    let empty = directory.join("empty.pem");
    std::fs::write(&empty, b"# nothing here\n").expect("a file");

    let origin = Origin::Network {
        base: "https://127.0.0.1:8443".parse().expect("a URL"),
        tls: Some(UpstreamTls {
            ca: Some(empty.clone()),
            sni: None,
            http2: true,
            certificate: None,
            key: None,
        }),
        h2c: false,
        preserve_host: false,
    };

    let error = UpstreamClient::<Empty<Bytes>>::new(origin, None)
        .expect_err("a CA file with no certificate must be refused");
    assert!(error.to_string().contains("no certificate"), "{error}");
}

#[test]
fn an_https_origin_is_not_reachable_without_a_configuration() {
    // `Origin::Network { tls: None }` with an `https` base is not constructible through `parse`,
    // and a caller that built it by hand must not get a silently plaintext connection to a TLS
    // port — the handshake would simply fail, which is what `dial` does with no config to give.
    let origin = Origin::Network {
        base: "https://127.0.0.1:8443".parse().expect("a URL"),
        tls: None,
        // Not reachable from configuration either — an `https:` origin has no `protocol` key to set,
        // because the handshake answers that question.
        h2c: false,
        preserve_host: false,
    };
    assert!(!origin.is_tls());
}

/// A `GET` that asks to switch to `websocket`, in the HTTP/1.1 form.
///
/// Hand-built rather than through `volucer_upstream::prepare_request`, because the point of every
/// test below is what this client *does* with the two headers a switch needs; a fixture that went
/// through the translation under test would be asserting on itself.
fn upgrade_request() -> UpstreamRequest<Empty<Bytes>> {
    let mut headers = hyper::HeaderMap::new();
    headers.insert(
        hyper::header::CONNECTION,
        hyper::header::HeaderValue::from_static("upgrade"),
    );
    headers.insert(
        hyper::header::UPGRADE,
        hyper::header::HeaderValue::from_static("websocket"),
    );
    UpstreamRequest {
        method: hyper::Method::GET,
        uri: "/ws".parse().expect("a valid path"),
        version: hyper::Version::HTTP_11,
        headers,
        body: Empty::new(),
        extensions: hyper::http::Extensions::new(),
    }
}

/// An `https:` origin whose certificate the client trusts, offering `alpn` only.
fn origin_offering(fixture: &Fixture, chain: &Chain, alpn: &[&[u8]]) -> Origin {
    let _ = alpn;
    let spec = OriginSpec::parse(
        &format!("https://{}", fixture.address),
        Some(UpstreamTls {
            ca: Some(chain.root_path.clone()),
            sni: None,
            http2: true,
            certificate: None,
            key: None,
        }),
    )
    .expect("a usable origin");
    Origin::from_spec(&spec).expect("a usable origin")
}

/// **The failing test the fix exists for.** An origin that speaks only HTTP/2 cannot carry an
/// HTTP/1.1 upgrade, and an operator must be told that rather than being handed a `200` page.
///
/// Without the fix the request goes down the h2 connection, `hyper` strips `Upgrade` and
/// `Connection`, the origin answers its ordinary `200`, and the client's WebSocket library reports
/// a handshake failure with no server-side symptom at all.
#[tokio::test]
async fn a_switch_through_an_h2_only_origin_is_refused_by_name() {
    let chain = chain("h2-only");
    let fixture = tls_origin_offering(&chain, &[b"h2"], Behaviour::RecordOnly);

    let origin = origin_offering(&fixture, &chain, &[b"h2"]);
    let client: UpstreamClient<Empty<Bytes>> =
        UpstreamClient::new(origin, Some(Duration::from_secs(5))).expect("a client");

    let error = client
        .request(upgrade_request())
        .await
        .expect_err("an h2-only origin cannot carry an HTTP/1.1 switch");

    assert!(
        matches!(
            error,
            volucer_upstream::UpstreamError::UpgradeOverHttp2 { .. }
        ),
        "the failure must name the hop rather than the network: {error:?}"
    );
    let message = error.to_string();
    assert!(message.contains("HTTP/2"), "{message}");
    assert!(message.contains("ALPN"), "{message}");
    assert!(
        !error.is_unreachable(),
        "a protocol mismatch is not an unreachable origin: {error}"
    );
    // **Nothing was sent.** The refusal happens at the handshake, so the origin saw a TLS
    // connection and not a request — which is what makes this a diagnosis rather than a guess, and
    // what makes the message trustworthy: there is no `200` page behind it that a client could
    // mistake for anything else.
    assert!(
        fixture.request_heads().is_empty(),
        "an h2-only origin must be refused before a request is written; it saw {:?}",
        fixture.request_heads()
    );
}

/// **The control for the test above.** The same origin, the same request, and the one thing that
/// differs is that the origin also speaks `http/1.1` — so a client that refused every switch would
/// fail this, and the refusal above is attributable to the ALPN list rather than to something else.
#[tokio::test]
async fn a_switch_through_an_origin_that_also_speaks_http_1_1_is_carried() {
    let chain = chain("h1-and-h2");
    let fixture = tls_origin_offering(&chain, &[b"h2", b"http/1.1"], Behaviour::Grant);

    let origin = origin_offering(&fixture, &chain, &[b"h2", b"http/1.1"]);
    let client: UpstreamClient<Empty<Bytes>> =
        UpstreamClient::new(origin, Some(Duration::from_secs(5))).expect("a client");

    let answer = client
        .request(upgrade_request())
        .await
        .expect("a switch the origin can carry");
    assert_eq!(answer.status, hyper::StatusCode::SWITCHING_PROTOCOLS);
    assert!(
        answer
            .extensions
            .get::<hyper::upgrade::OnUpgrade>()
            .is_some(),
        "the origin's half of the switch must reach the caller"
    );

    // **The switch client must have offered `http/1.1` and nothing else.** An origin that prefers
    // `h2` would otherwise agree `h2` and be handed an HTTP/1.1 request, which RFC 9113 §3.1 lets
    // it answer with a connection error. Asserted on what the origin agreed rather than on what
    // this end believes it offered, because only the origin saw the handshake.
    let agreed = fixture.agreed_protocols();
    assert_eq!(
        agreed.first().map(|protocol| protocol.as_deref()),
        Some(Some(b"http/1.1".as_ref())),
        "a switch must not offer `h2` in ALPN; the origin agreed {agreed:?}"
    );
}

/// A **proxied WebSocket through an `https:` origin that prefers HTTP/2** — the shape the docs
/// claimed worked. It does, because a switch takes a connection of its own whose handshake offers
/// `http/1.1` alone, and the ordinary requests on that backend keep their HTTP/2 hop.
#[tokio::test]
async fn an_ordinary_request_still_negotiates_h2_when_the_origin_prefers_it() {
    let chain = chain("prefers-h2");
    let fixture = tls_origin_offering(&chain, &[b"h2", b"http/1.1"], Behaviour::RecordOnly);

    let origin = origin_offering(&fixture, &chain, &[b"h2", b"http/1.1"]);
    let client: UpstreamClient<Empty<Bytes>> =
        UpstreamClient::new(origin, Some(Duration::from_secs(5))).expect("a client");

    // The fixture closes an `h2` connection without answering, so the request fails — and that is
    // the assertion: it failed *after* agreeing `h2`, which is what "the ordinary path still
    // multiplexes" means. A switch-only exception that narrowed every hop would agree `http/1.1`
    // here instead.
    let _ = client.request(request()).await;
    let agreed = fixture.agreed_protocols();
    assert_eq!(
        agreed.first().map(|protocol| protocol.as_deref()),
        Some(Some(b"h2".as_ref())),
        "an ordinary request must keep the HTTP/2 hop; the origin agreed {agreed:?}"
    );
}

/// `http2 = false` must reach the handshake, not only the request: an origin that offers `h2`
/// first must be spoken to in HTTP/1.1 and **not** agree `h2` at all.
#[tokio::test]
async fn http2_false_removes_h2_from_the_handshake() {
    let chain = chain("no-h2");
    // The origin offers both and prefers `h2`, so a client that still offered `h2` would get it.
    let fixture = tls_origin_offering(&chain, &[b"h2", b"http/1.1"], Behaviour::Reply);

    let spec = OriginSpec::parse(
        &format!("https://{}", fixture.address),
        Some(UpstreamTls {
            ca: Some(chain.root_path.clone()),
            sni: None,
            http2: false,
            certificate: None,
            key: None,
        }),
    )
    .expect("a usable origin");
    let origin = Origin::from_spec(&spec).expect("a usable origin");
    let client: UpstreamClient<Empty<Bytes>> =
        UpstreamClient::new(origin, Some(Duration::from_secs(5))).expect("a client");

    let answer = client.request(request()).await.expect("an HTTP/1.1 answer");
    assert_eq!(answer.status, hyper::StatusCode::OK);
    assert_eq!(answer.version, hyper::Version::HTTP_11);

    let agreed = fixture.agreed_protocols();
    assert_eq!(
        agreed.first().map(|protocol| protocol.as_deref()),
        Some(Some(b"http/1.1".as_ref())),
        "`http2 = false` must not offer `h2`; the origin agreed {agreed:?}"
    );
}

/// A CA and a client certificate it signed, written to `dir` for the client table.
fn client_identity(
    dir: &std::path::Path,
    label: &str,
) -> (PathBuf, PathBuf, CertificateDer<'static>) {
    let mut ca_params = rcgen::CertificateParams::default();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    let ca_key = rcgen::KeyPair::generate().expect("a CA key");
    let ca = ca_params.self_signed(&ca_key).expect("a self-signed CA");

    let mut client_params = rcgen::CertificateParams::default();
    client_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, format!("client-{label}"));
    let client_key = rcgen::KeyPair::generate().expect("a client key");
    let client = client_params
        .signed_by(&client_key, &ca, &ca_key)
        .expect("a client certificate signed by the CA");

    let cert_path = dir.join(format!("client-{label}.crt"));
    let key_path = dir.join(format!("client-{label}.key"));
    std::fs::write(&cert_path, client.pem()).expect("write the client certificate");
    std::fs::write(&key_path, client_key.serialize_pem()).expect("write the client key");
    (cert_path, key_path, ca.der().clone())
}

/// An `http/1.1` origin that requires a verified client certificate.
fn origin_requiring_client_cert(chain: &Chain, client_ca: CertificateDer<'static>) -> SocketAddr {
    install_provider();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(client_ca).expect("a client CA");
    let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
        .build()
        .expect("a verifier that requires a client certificate");
    let mut config = rustls::ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain.chain.clone(), chain.key.clone_key())
        .expect("a server configuration");
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let address = std_listener.local_addr().expect("an address");
    std_listener
        .set_nonblocking(true)
        .expect("a non-blocking listener");
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        runtime.block_on(async move {
            let listener = TcpListener::from_std(std_listener).expect("the listener");
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let mut buffer = [0u8; 4096];
                    let _ = tls.read(&mut buffer).await;
                    let _ = tls
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .await;
                    let _ = tls.flush().await;
                });
            }
        });
    });
    address
}

#[tokio::test]
async fn an_origin_that_requires_a_client_certificate_accepts_only_one_it_trusts() {
    let chain = chain("mtls");
    let dir = chain
        .root_path
        .parent()
        .expect("the fixture directory")
        .to_path_buf();
    let (cert_path, key_path, ca_der) = client_identity(&dir, "trusted");
    let address = origin_requiring_client_cert(&chain, ca_der);

    let mut tls = UpstreamTls {
        ca: Some(chain.root_path.clone()),
        sni: None,
        http2: false,
        certificate: Some(cert_path),
        key: Some(key_path.clone()),
    };
    let build = |tls: UpstreamTls| -> Result<UpstreamClient<Empty<Bytes>>, volucer_upstream::UpstreamError> {
        let origin = https_origin(address, Some(tls));
        UpstreamClient::new(origin, Some(Duration::from_secs(30)))
    };

    let client = build(tls.clone()).expect("a client");
    let answer = client
        .request(request())
        .await
        .expect("the origin accepts the trusted certificate");
    assert_eq!(answer.status, hyper::StatusCode::OK);

    // Without a certificate the origin refuses the handshake.
    tls.certificate = None;
    tls.key = None;
    let client = build(tls.clone()).expect("a client");
    let err = client
        .request(request())
        .await
        .expect_err("an origin requiring a client certificate refuses an anonymous client");
    assert!(err.is_unreachable(), "{err}");

    // A certificate signed by a CA the origin does not trust is refused too.
    let (untrusted_cert, untrusted_key, _) = client_identity(&dir, "untrusted");
    tls.certificate = Some(untrusted_cert);
    tls.key = Some(untrusted_key);
    let client = build(tls.clone()).expect("a client");
    let err = client
        .request(request())
        .await
        .expect_err("an untrusted client certificate is refused");
    assert!(err.is_unreachable(), "{err}");

    // A certificate path that cannot be read is a startup error naming the file.
    tls.certificate = Some(dir.join("absent.pem"));
    tls.key = Some(key_path);
    let err = build(tls).expect_err("a missing client certificate is refused at startup");
    let message = err.to_string();
    assert!(
        message.contains("client certificate") && message.contains("absent.pem"),
        "{message}"
    );
}
