//! TLS, driven by a real client against a real listener.
//!
//! A handshake cannot be asserted from the server side alone: what matters is what the *client*
//! receives — which certificate was presented, and which protocol ALPN selected. So these tests
//! start a listener, connect with `rustls` as a client, and read the answer.
//!
//! Certificates are generated at test time rather than committed, because a committed key is a
//! key that ends up in someone's deployment. `rcgen` makes a distinct pair per test, which also
//! makes "the wrong certificate was presented" a visible failure rather than a coincidence.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use volucer_core::config::Config;
use volucer_core::sites::Sites;
use volucer_http::{HttpLimits, HttpListener, ListenerSettings, TlsSettings};
use volucer_server::Dispatcher;

/// A certificate pair on disk, named after the host it is for.
struct Cert {
    dir: PathBuf,
}

impl Cert {
    /// Generate a self-signed pair for `name` in its own directory.
    ///
    /// Its own directory because the config file is written beside the certificates, which is
    /// how a relative path is meant to resolve — so the test exercises that rule rather than
    /// working around it.
    fn new(label: &str, name: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("volucer-tls-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("certs")).expect("create fixture dir");

        let generated = rcgen::generate_simple_self_signed(vec![name.to_string()])
            .expect("generate a self-signed certificate");
        std::fs::write(dir.join("certs/server.crt"), generated.cert.pem()).expect("write cert");
        std::fs::write(
            dir.join("certs/server.key"),
            generated.key_pair.serialize_pem(),
        )
        .expect("write key");

        Cert { dir }
    }

    /// The config-file directory, which is what relative certificate paths resolve against.
    fn dir(&self) -> &Path {
        &self.dir
    }

    /// A second pair in the same directory, for the per-site (SNI) case.
    fn add(&self, file: &str, name: &str) {
        let generated = rcgen::generate_simple_self_signed(vec![name.to_string()])
            .expect("generate a self-signed certificate");
        std::fs::write(
            self.dir.join(format!("certs/{file}.crt")),
            generated.cert.pem(),
        )
        .expect("write cert");
        std::fs::write(
            self.dir.join(format!("certs/{file}.key")),
            generated.key_pair.serialize_pem(),
        )
        .expect("write key");
    }
}

impl Drop for Cert {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Write a config file beside the certificates, and return the parsed config.
///
/// Written to disk rather than built in memory because the path *resolution* is part of what is
/// under test: `certs/server.crt` must be read relative to this file's directory.
fn write_config(cert: &Cert, body: &str) -> Config {
    write_config_with(cert, "", body)
}

/// [`write_config`], with keys for `[server]` as a separate argument.
///
/// Two arguments because the redirect is a `[server]` key while `body` lands in `[server.tls]` —
/// appending it to the TLS table would make `redirect_to_https = true` a parse error rather than
/// the setting under test.
fn write_config_with(cert: &Cert, server: &str, body: &str) -> Config {
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = '{}'
{server}

[server.tls]
certificate = "certs/server.crt"
key = "certs/server.key"
{body}
"#,
        cert.dir().display()
    );
    std::fs::write(cert.dir().join("volucer.toml"), &text).expect("write config");
    let config = Config::from_toml(&text).expect("config parses");
    config.validate().expect("config validates");
    config
}

/// Start a listener in the background and return the address it bound.
///
/// The listener task owns the listener; only the address comes back, because `run` consumes it
/// and the task lives until the test's runtime shuts down.
async fn start(config: Config, config_dir: &Path) -> SocketAddr {
    start_keeping(config, config_dir).await.0
}

/// [`start`], keeping the handle that replaces what the running listener is serving.
///
/// The handle has to be taken *before* `run` consumes the listener, which is why both are
/// returned from one function rather than the caller binding and then asking.
async fn start_keeping(
    config: Config,
    config_dir: &Path,
) -> (SocketAddr, volucer_http::ReloadHandle) {
    let dispatcher = Arc::new(
        Dispatcher::from_config(&config, volucer_fcgi::Routing::default()).expect("dispatcher"),
    );

    let listener = HttpListener::bind_with_tls(
        "127.0.0.1:0",
        dispatcher,
        Arc::new(Sites::from_config(&config, config_dir)),
        HttpLimits::from_server(&config.server),
        ListenerSettings {
            tls: Some(TlsSettings {
                config: &config,
                config_dir,
            }),

            https_port: None,
            alt_svc_port: None,
            shutdown_timeout: std::time::Duration::from_secs(30),
            threads: None,
        },
    )
    .await
    .expect("bind with TLS");

    let addr = listener.local_addr().expect("bound address");
    let reload = listener.reload_handle();
    tokio::spawn(listener.run());
    (addr, reload)
}

/// Start a listener around a resolver the caller built, for the composition tests.
///
/// Distinct from [`start`] because that one builds its resolver from the configuration, and the
/// ACME dispatch is a question about *which* resolver answers — so the resolver has to be the
/// caller's.
async fn start_with_resolver(
    config: Config,
    config_dir: &Path,
    resolver: Arc<volucer_http::SniResolver>,
) -> SocketAddr {
    let dispatcher = Arc::new(
        Dispatcher::from_config(&config, volucer_fcgi::Routing::default()).expect("dispatcher"),
    );
    let registry = Arc::new(volucer_http::Registry::new(volucer_http::SharedState::new(
        Sites::from_config(&config, config_dir),
    )));

    let listener = HttpListener::bind_with_resolver(
        "127.0.0.1:0",
        dispatcher,
        volucer_http::ReloadHandles::new(registry).with_tls(resolver),
        HttpLimits::from_server(&config.server),
        ListenerSettings {
            tls: Some(TlsSettings {
                config: &config,
                config_dir,
            }),

            https_port: None,
            alt_svc_port: None,
            shutdown_timeout: std::time::Duration::from_secs(30),
            threads: None,
        },
    )
    .await
    .expect("bind with a resolver");

    let addr = listener.local_addr().expect("bound address");
    tokio::spawn(listener.run());
    addr
}

/// What a client saw on one connection.
struct Seen {
    /// The DER of the certificate the server presented.
    certificate: Vec<u8>,
    /// The protocol ALPN selected, empty when none was.
    alpn: Vec<u8>,
    /// The raw HTTP response, empty when the handshake failed.
    response: Vec<u8>,
}

/// Connect over TLS and report what came back.
async fn fetch(addr: SocketAddr, server_name: &str, alpn: &[&str]) -> Seen {
    fetch_with_prefix(addr, server_name, alpn, &[]).await
}

/// [`fetch`], after writing `prefix` on the raw connection — the PROXY protocol header, when the
/// listener requires one before the handshake.
async fn fetch_with_prefix(
    addr: SocketAddr,
    server_name: &str,
    alpn: &[&str],
    prefix: &[u8],
) -> Seen {
    use rustls::pki_types::ServerName;

    // A self-signed certificate is in no root store, so the verifier is replaced wholesale —
    // and the assertion is about *which* certificate arrived, not whether a chain validates,
    // so the certificate is compared byte for byte instead. `dangerous()` comes first in the
    // builder because it *replaces* the root-store step rather than following it.
    let mut config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAny))
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.as_bytes().to_vec()).collect();

    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    if !prefix.is_empty() {
        stream
            .write_all(prefix)
            .await
            .expect("write the connection prefix");
        stream.flush().await.expect("flush the connection prefix");
    }
    let name = ServerName::try_from(server_name.to_string()).expect("server name");
    let mut tls = connector
        .connect(name, stream)
        .await
        .expect("the TLS handshake must succeed");

    let (certificate, alpn_selected) = {
        let (_, session) = tls.get_ref();
        (
            session
                .peer_certificates()
                .and_then(|certs| certs.first())
                .map(|c| c.as_ref().to_vec())
                .expect("the server must present a certificate"),
            session.alpn_protocol().unwrap_or_default().to_vec(),
        )
    };

    tls.write_all(b"GET / HTTP/1.1\r\nHost: ignored\r\nConnection: close\r\n\r\n")
        .await
        .expect("write request");
    let mut response = Vec::new();
    // Read to the end and shut down, so the listener's task finishes and releases its slot.
    // Leaving the connection open would make the *next* request on the same listener see "too
    // many connections", which is a confusing way to fail.
    let _ = tls.read_to_end(&mut response).await;
    let _ = tls.shutdown().await;

    Seen {
        certificate,
        alpn: alpn_selected,
        response,
    }
}

/// Send cleartext to `addr` and report whether an **HTTP response** came back.
///
/// Deliberately not "did any bytes arrive": a TLS-only port answers a cleartext connection with
/// a TLS alert, which is bytes. The question that matters is whether the request was served, and
/// a served request begins with an HTTP status line.
async fn fetch_cleartext(addr: SocketAddr) -> Option<Vec<u8>> {
    fetch_cleartext_with_host(addr, "test").await
}

/// [`fetch_cleartext`], with a chosen `Host` header — which the redirect case needs, because the
/// redirect is built from the host the client asked for.
async fn fetch_cleartext_with_host(addr: SocketAddr, host: &str) -> Option<Vec<u8>> {
    fetch_cleartext_prefixed(addr, host, &[]).await
}

/// [`fetch_cleartext_with_host`], after writing `prefix` on the raw connection.
async fn fetch_cleartext_prefixed(addr: SocketAddr, host: &str, prefix: &[u8]) -> Option<Vec<u8>> {
    let mut stream = tokio::net::TcpStream::connect(addr).await.ok()?;
    if !prefix.is_empty() {
        stream.write_all(prefix).await.ok()?;
        stream.flush().await.ok()?;
    }
    stream
        .write_all(
            format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await
        .ok()?;
    let mut response = Vec::new();
    // Read to the end, so the connection is closed from this side and the listener's task
    // finishes and releases its slot. Returning early would leave the slot held, which the
    // next test in the same listener would see as "too many connections".
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream.read_to_end(&mut response),
    )
    .await;
    drop(stream);
    if response.starts_with(b"HTTP/") {
        Some(response)
    } else {
        None
    }
}

/// The PROXY protocol runs before TLS and before the plain sniff: the header is consumed, then
/// the next byte decides between TLS and cleartext exactly as it does without the protocol.
#[tokio::test]
async fn a_proxy_protocol_header_precedes_the_tls_handshake_and_plain_still_sniffs_after_it() {
    let cert = Cert::new("proxy-tls", "example.test");
    let config = write_config_with(&cert, "proxy_protocol = true", "plain = true");
    let addr = start(config, cert.dir()).await;

    let seen = fetch_with_prefix(
        addr,
        "example.test",
        &["http/1.1"],
        b"PROXY TCP4 203.0.113.7 127.0.0.1 40000 443\r\n",
    )
    .await;
    assert!(
        seen.response.starts_with(b"HTTP/1.1"),
        "the ClientHello after the PROXY header must handshake: {:?}",
        String::from_utf8_lossy(&seen.response)
    );

    let clear = fetch_cleartext_prefixed(
        addr,
        "example.test",
        b"PROXY TCP4 203.0.113.7 127.0.0.1 40000 80\r\n",
    )
    .await;
    assert!(
        clear.is_some_and(|response| response.starts_with(b"HTTP/")),
        "cleartext after the PROXY header must still be sniffed on a `plain = true` listener"
    );

    assert!(
        fetch_cleartext(addr).await.is_none(),
        "a connection with no PROXY header must be closed before the sniff or handshake"
    );
}

/// Accepts any certificate, for a self-signed fixture.
#[derive(Debug)]
struct AcceptAny;

impl rustls::client::danger::ServerCertVerifier for AcceptAny {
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

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_tls_listener_completes_a_handshake_and_serves_a_request() {
    let cert = Cert::new("basic", "example.test");
    let config = write_config(&cert, "");
    let addr = start(config, cert.dir()).await;

    let seen = fetch(addr, "example.test", &["http/1.1"]).await;

    assert!(
        seen.response.starts_with(b"HTTP/1.1"),
        "a request over TLS must be answered: {:?}",
        String::from_utf8_lossy(&seen.response)
    );
}

#[tokio::test]
async fn sni_selects_a_per_site_certificate() {
    // The point of the per-site table: two names, two certificates, one listener.
    let cert = Cert::new("sni", "default.test");
    cert.add("shop", "shop.test");

    // The two certificates are read back as DER, which is what the client receives. They must
    // differ, or the test could pass by presenting the wrong one.
    let default_der = der_of(&cert.dir().join("certs/server.crt"));
    let shop_der = der_of(&cert.dir().join("certs/shop.crt"));
    assert_ne!(
        default_der, shop_der,
        "the fixture must generate two different certificates, or the test is vacuous"
    );

    let config = write_config(
        &cert,
        r#"
[sites.shop]
hosts = ["shop.test"]
document_root = '/tmp'

[sites.shop.tls]
certificate = "certs/shop.crt"
key = "certs/shop.key"
"#,
    );
    let addr = start(config, cert.dir()).await;

    let shop = fetch(addr, "shop.test", &["http/1.1"]).await;
    assert_eq!(
        shop.certificate, shop_der,
        "the name in the handshake must select the site's own certificate"
    );

    // An unclaimed name falls back to the server's rather than failing the handshake: a client
    // that claims a name nobody configured is normal, not an error.
    let other = fetch(addr, "nothing.test", &["http/1.1"]).await;
    assert_eq!(
        other.certificate, default_der,
        "an unclaimed name must fall back to the server's certificate"
    );

    // The default name itself must also get the default certificate, not another site's.
    let named = fetch(addr, "default.test", &["http/1.1"]).await;
    assert_eq!(named.certificate, default_der);
}

#[tokio::test]
async fn alpn_negotiates_http2_then_http11() {
    // ALPN is how a browser reaches HTTP/2, and it arrives with TLS — so this is also the first
    // HTTP/2 negotiation test in the repository.
    let cert = Cert::new("alpn", "example.test");
    let config = write_config(&cert, "");
    let addr = start(config, cert.dir()).await;

    let h2 = fetch(addr, "example.test", &["h2", "http/1.1"]).await;
    assert_eq!(h2.alpn, b"h2", "h2 must win when both are offered");

    // A client that cannot do h2 must still connect. This is why `http/1.1` must not be dropped
    // from the default: with only `h2` offered, that handshake would fail instead of downgrading.
    let http1 = fetch(addr, "example.test", &["http/1.1"]).await;
    assert_eq!(http1.alpn, b"http/1.1");
    assert!(http1.response.starts_with(b"HTTP/1.1"));
}

#[tokio::test]
async fn a_tls_only_port_refuses_cleartext() {
    // `plain` defaults to false, so a cleartext connection must not be served: the client
    // believes this port is encrypted, and answering would be the wrong answer.
    let cert = Cert::new("noplain", "example.test");
    let config = write_config(&cert, "");
    let addr = start(config, cert.dir()).await;

    assert!(
        fetch_cleartext(addr).await.is_none(),
        "a TLS-only port must not answer a cleartext request"
    );
    // The control: the same port over TLS must work, so the refusal above is about the
    // protocol rather than a listener that is simply broken.
    let tls = fetch(addr, "example.test", &["http/1.1"]).await;
    assert!(tls.response.starts_with(b"HTTP/1.1"));
}

#[tokio::test]
async fn plain_true_serves_cleartext_and_tls_on_one_port() {
    // The same-port case: the first byte decides, which is what nginx's `ssl_preread` does.
    let cert = Cert::new("plain", "example.test");
    let config = write_config(&cert, "plain = true");
    let addr = start(config, cert.dir()).await;

    let cleartext = fetch_cleartext(addr)
        .await
        .expect("plain = true must answer a cleartext request on the TLS port");
    assert!(
        cleartext.starts_with(b"HTTP/1.1"),
        "the cleartext answer must be a real HTTP response: {:?}",
        String::from_utf8_lossy(&cleartext)
    );

    // And TLS on the same socket still works, which is the half that makes it a detection
    // rather than a replacement.
    let tls = fetch(addr, "example.test", &["http/1.1"]).await;
    assert!(tls.response.starts_with(b"HTTP/1.1"));
}

#[tokio::test]
async fn a_1_3_floor_still_serves_a_1_3_client() {
    // `min_version` is a floor. A 1.2-only client is covered by the unit tests on the version
    // list; what this pins is that the configuration is actually applied rather than accepted
    // and ignored.
    let cert = Cert::new("min13", "example.test");
    let config = write_config(&cert, "min_version = \"1.3\"");
    let addr = start(config, cert.dir()).await;

    let seen = fetch(addr, "example.test", &["http/1.1"]).await;
    assert!(seen.response.starts_with(b"HTTP/1.1"));
}

#[tokio::test]
async fn a_redirect_does_not_turn_a_plaintext_listener_into_a_tls_port() {
    // The bug this pins, found by running the split :80/:443 shape rather than by reading it:
    // the redirect was originally derived from the presence of TLS settings, so the plaintext
    // listener built an acceptor and stopped answering cleartext at all. A client would have
    // seen a connection that accepted and then hung or failed, with nothing in the log.
    //
    // The config states the split shape — `http` plaintext beside a dedicated `https` — because
    // that is the deployment a redirect on a plaintext listener belongs to, and validation now
    // requires one. Only the plaintext listener is started, which is the point: it must answer
    // cleartext despite redirecting.
    let cert = Cert::new("noregress", "example.test");
    let config = write_config_with(
        &cert,
        "https = \"127.0.0.1:1\"\nredirect_to_https = true",
        "",
    );
    let addr = start_plaintext_redirecting(config, cert.dir(), Some(443)).await;

    let response = fetch_cleartext_with_host(addr, "example.test")
        .await
        .expect("a plaintext listener with a redirect must still answer cleartext");
    let text = String::from_utf8_lossy(&response);
    assert!(
        text.starts_with("HTTP/1.1 301"),
        "and it must answer with the redirect, not a TLS alert: {text}"
    );
}

#[tokio::test]
async fn redirect_to_https_answers_cleartext_with_a_301() {
    // The redirect must name the https port, not the port the request arrived on — otherwise it
    // sends the client back to the plaintext port it just used, which is a loop.
    let cert = Cert::new("redirect", "example.test");
    let config = write_config_with(&cert, "redirect_to_https = true", "plain = true");
    let addr = start_redirecting(config, cert.dir()).await;

    let response = fetch_cleartext_with_host(addr, "example.test")
        .await
        .expect("a redirecting listener must answer");
    let text = String::from_utf8_lossy(&response);
    assert!(
        text.starts_with("HTTP/1.1 301"),
        "the answer must be a 301: {text}"
    );
    assert!(
        text.contains(&format!("location: https://example.test:{}/", addr.port())),
        "the redirect must name the https endpoint and keep the path: {text}"
    );

    // And TLS on the same port must NOT be redirected, which is the half that makes this safe:
    // a redirect on the TLS path would be an infinite loop, because the client would come back
    // over TLS and be redirected again.
    //
    // Asserted as "not a 301" rather than "200": this fixture has no backends, so a non-static
    // path legitimately answers 503. What matters is the status class, not the exact code.
    let tls = fetch(addr, "example.test", &["http/1.1"]).await;
    let text = String::from_utf8_lossy(&tls.response);
    assert!(
        !text.starts_with("HTTP/1.1 301"),
        "a TLS request must be served, not redirected to itself: {text}"
    );
    assert!(
        !text.contains("location:"),
        "a TLS answer must not carry a redirect: {text}"
    );
}

#[tokio::test]
async fn redirect_on_the_default_port_leaves_it_out_of_the_location() {
    // `:443` in a URL is noise, so a bare authority is what a client should be sent. The
    // listener cannot bind 443 without privileges, so the port is supplied directly — which is
    // also the shape a split :80/:443 deployment uses, where `https_port` is what matters.
    let cert = Cert::new("redirect443", "example.test");
    let config = write_config_with(&cert, "redirect_to_https = true", "plain = true");
    let addr = start_plaintext_redirecting(config, cert.dir(), Some(443)).await;

    let response = fetch_cleartext_with_host(addr, "example.test")
        .await
        .expect("answered");
    let text = String::from_utf8_lossy(&response);
    assert!(
        text.contains("location: https://example.test/"),
        "port 443 must be omitted from the location: {text}"
    );
}

#[tokio::test]
async fn a_redirect_keeps_the_path_and_query() {
    // A redirect that dropped the path would send every request to the front controller.
    let cert = Cert::new("redirectpath", "example.test");
    let config = write_config_with(&cert, "redirect_to_https = true", "plain = true");
    let addr = start_redirecting(config, cert.dir()).await;

    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    stream
        .write_all(
            b"GET /docs/page?x=1&y=2 HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("write");
    let mut response = Vec::new();
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream.read_to_end(&mut response),
    )
    .await;

    let text = String::from_utf8_lossy(&response);
    assert!(text.contains("HTTP/1.1 301"), "{text}");
    assert!(
        text.contains("/docs/page?x=1&y=2"),
        "the path and query must survive: {text}"
    );
}

#[tokio::test]
async fn a_site_that_states_redirect_to_https_false_is_not_redirected() {
    // The case the per-site key exists for: one deployment, a public site that redirects and an
    // internal one that is deliberately cleartext. A deployment-wide bool cannot express it, and
    // the internal site would be bounced to a scheme it does not serve.
    let cert = Cert::new("perSiteRedirect", "example.test");
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
https = "127.0.0.1:1"
document_root = '{}'
redirect_to_https = true

[server.tls]
certificate = "certs/server.crt"
key = "certs/server.key"

[sites.plain]
hosts = ["plain.test"]
document_root = '{}'
redirect_to_https = false
"#,
        cert.dir().display(),
        cert.dir().display()
    );
    std::fs::write(cert.dir().join("volucer.toml"), &text).expect("write config");
    let config = Config::from_toml(&text).expect("config parses");
    config.validate().expect("config validates");

    // Only the plaintext listener is started, which is the split `:80`/`:443` shape: `http`
    // carries the redirect with no acceptor of its own, and the `https` port is never bound.
    let addr = start_plaintext_redirecting(config, cert.dir(), Some(443)).await;

    // A name the deployment redirects, so the test cannot pass by nothing being configured.
    let redirected = fetch_cleartext_with_host(addr, "unknown.test")
        .await
        .expect("answered");
    let text = String::from_utf8_lossy(&redirected);
    assert!(
        text.starts_with("HTTP/1.1 301"),
        "the deployment's policy still applies to a site that says nothing: {text}"
    );

    // And the site that opted out is served, not redirected.
    let served = fetch_cleartext_with_host(addr, "plain.test")
        .await
        .expect("answered");
    let text = String::from_utf8_lossy(&served);
    assert!(
        !text.starts_with("HTTP/1.1 301") && !text.contains("location:"),
        "a site that turned the redirect off must not be bounced: {text}"
    );
}

#[tokio::test]
async fn hsts_is_sent_over_tls_and_never_over_cleartext() {
    // The rule this pins is RFC 6797 §7.2, and it is the one thing about HSTS a server can get
    // wrong by being helpful: the header is forbidden on a non-secure transport, so a
    // `plain = true` port must send it on the TLS half and never on the cleartext one.
    let cert = Cert::new("hsts", "example.test");
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = '{}'

[server.tls]
certificate = "certs/server.crt"
key = "certs/server.key"
plain = true

[server.hsts]
max_age = "600s"
include_subdomains = true
"#,
        cert.dir().display()
    );
    std::fs::write(cert.dir().join("volucer.toml"), &text).expect("write config");
    let config = Config::from_toml(&text).expect("config parses");
    config.validate().expect("config validates");
    let addr = start(config, cert.dir()).await;

    let tls = fetch(addr, "example.test", &["http/1.1"]).await;
    let text = String::from_utf8_lossy(&tls.response).to_ascii_lowercase();
    assert!(
        text.contains("strict-transport-security: max-age=600; includesubdomains"),
        "the policy must be on every TLS answer: {text}"
    );

    // The cleartext half of the same socket: no header, because §7.2 forbids it there.
    let cleartext = fetch_cleartext_with_host(addr, "example.test")
        .await
        .expect("answered");
    let text = String::from_utf8_lossy(&cleartext).to_ascii_lowercase();
    assert!(
        !text.contains("strict-transport-security"),
        "a cleartext answer must not carry the header: {text}"
    );
}

#[tokio::test]
async fn hsts_rides_on_error_answers_too() {
    // A policy belongs to the *name*, so a 404 tells the browser about it just as a 200 does —
    // this is `nginx`'s `add_header … always`, and the reason the header is applied where every
    // answer passes rather than at each success path.
    let cert = Cert::new("hstsError", "example.test");
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = '{}'

[server.tls]
certificate = "certs/server.crt"
key = "certs/server.key"

[server.hsts]
max_age = "600s"
"#,
        cert.dir().display()
    );
    std::fs::write(cert.dir().join("volucer.toml"), &text).expect("write config");
    let config = Config::from_toml(&text).expect("config parses");
    config.validate().expect("config validates");
    let addr = start(config, cert.dir()).await;

    // No static file and no backend, so this is a 404 or a 5xx — either way an error answer.
    let seen = fetch(addr, "example.test", &["http/1.1"]).await;
    let text = String::from_utf8_lossy(&seen.response).to_ascii_lowercase();
    assert!(
        !text.starts_with("http/1.1 200"),
        "the fixture must actually produce a non-200: {text}"
    );
    assert!(
        text.contains("strict-transport-security: max-age=600"),
        "an error answer must carry the policy as well: {text}"
    );
}

/// Start a listener that serves TLS **and** redirects cleartext on the same port.
///
/// The `plain = true` shape: one socket carries both protocols, and only the cleartext half is
/// redirected. Whether a given site redirects is its own key, so the config is what decides —
/// this helper now only supplies the shape of the socket.
async fn start_redirecting(config: Config, config_dir: &Path) -> SocketAddr {
    start_redirecting_to(config, config_dir, None, true).await
}

/// Start a plaintext-only listener that redirects, which is the split `:80`/`:443` shape.
///
/// No acceptor, deliberately: this listener must answer cleartext, and giving it TLS settings
/// would have made it a TLS port that no cleartext client could reach. That is the bug this
/// separate constructor exists to keep out of the tests.
async fn start_plaintext_redirecting(
    config: Config,
    config_dir: &Path,
    https_port: Option<u16>,
) -> SocketAddr {
    start_redirecting_to(config, config_dir, https_port, false).await
}

async fn start_redirecting_to(
    config: Config,
    config_dir: &Path,
    https_port: Option<u16>,
    with_tls: bool,
) -> SocketAddr {
    let dispatcher = Arc::new(
        Dispatcher::from_config(&config, volucer_fcgi::Routing::default()).expect("dispatcher"),
    );

    let listener = HttpListener::bind_with_tls(
        "127.0.0.1:0",
        dispatcher,
        Arc::new(Sites::from_config(&config, config_dir)),
        HttpLimits::default(),
        ListenerSettings {
            tls: with_tls.then_some(TlsSettings {
                config: &config,
                config_dir,
            }),

            https_port,
            alt_svc_port: None,
            shutdown_timeout: std::time::Duration::from_secs(30),
            threads: None,
        },
    )
    .await
    .expect("bind with redirect");

    let addr = listener.local_addr().expect("bound address");
    tokio::spawn(listener.run());
    addr
}

/// Send the HTTP/2 connection preface and report whether a SETTINGS frame came back.
///
/// A client that knows the server speaks h2 opens with this exact byte sequence and then an
/// empty SETTINGS frame; the server must answer with SETTINGS of its own. Asserted on the frame
/// *type* byte rather than its contents, because the contents are `hyper`'s business and change
/// between versions — what a caller of this server needs is that HTTP/2 is real rather than only
/// negotiated.
async fn preface_over_tls(addr: SocketAddr, server_name: &str) -> Option<u8> {
    use rustls::pki_types::ServerName;

    let mut config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAny))
        .with_no_client_auth();
    // h2 only, so a server that failed to act on ALPN cannot answer in HTTP/1.1 by accident.
    config.alpn_protocols = vec![b"h2".to_vec()];

    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let stream = tokio::net::TcpStream::connect(addr).await.ok()?;
    let name = ServerName::try_from(server_name.to_string()).ok()?;
    let mut tls = connector.connect(name, stream).await.ok()?;

    tls.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .await
        .ok()?;
    // An empty SETTINGS frame: 9-byte header, type 0x4, no flags, stream 0, zero-length payload.
    tls.write_all(&[0, 0, 0, 0x04, 0, 0, 0, 0, 0]).await.ok()?;
    tls.flush().await.ok()?;

    // The server's SETTINGS frame: length(3) type(1) flags(1) stream(4), then payload.
    let mut header = [0u8; 9];
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tls.read_exact(&mut header),
    )
    .await
    .ok()?
    .ok()?;
    Some(header[3])
}
#[tokio::test]
async fn a_certificate_that_cannot_load_fails_before_the_port_is_bound() {
    // The claim this pins, and why it is a test: the doc on `bind_with_tls` said "a certificate
    // that cannot load fails this call — before the port is bound", and the code bound the port
    // first. Only a *precedence* observation can tell the two orders apart — a call that binds
    // and then fails still returns the TLS error, and a call that checks the certificate first
    // returns the same error, so asserting on the error alone proves nothing.
    //
    // So the port is occupied before the call, and both faults are present at once. The order
    // decides which one is reported:
    //
    //   certificate checked first -> the certificate error (the port was never touched)
    //   port bound first          -> the bind error ("address already in use")
    //
    // This was written first as a race between two concurrent calls, and that version passed
    // against the bug: the first call bound, failed and released the port before the second one
    // reached its bind. An unforced race is not a test of an ordering.
    let cert = Cert::new("bindorder", "example.test");

    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = '{}'

[server.tls]
certificate = "certs/absent.crt"
key = "certs/absent.key"
"#,
        cert.dir().display()
    );
    let config = Config::from_toml(&text).expect("config parses");
    let config_dir = cert.dir().to_path_buf();

    // Hold the port, so a bind cannot succeed and `bind_with_tls` is forced to choose.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("a probe port");
    let address = occupied.local_addr().expect("address").to_string();

    let dispatcher = Arc::new(
        Dispatcher::from_config(&config, volucer_fcgi::Routing::default()).expect("dispatcher"),
    );

    let err = HttpListener::bind_with_tls(
        &address,
        dispatcher,
        Arc::new(Sites::from_config(&config, &config_dir)),
        HttpLimits::default(),
        ListenerSettings {
            tls: Some(TlsSettings {
                config: &config,
                config_dir: &config_dir,
            }),

            https_port: None,
            alt_svc_port: None,
            shutdown_timeout: std::time::Duration::from_secs(30),
            threads: None,
        },
    )
    .await
    .err()
    .expect("a certificate that cannot load must not bind");

    let message = err.to_string();
    assert!(
        message.contains("absent.crt"),
        "the certificate must be reported before the port is taken, so a bad certificate cannot \
         hide behind a busy port (or vice versa): {message}"
    );
    assert!(
        !message.contains("cannot bind"),
        "the port must not have been bound at all: {message}"
    );

    drop(occupied);
}
/// A certificate renewed on disk is presented on the next handshake, with no restart.
///
/// This is the property ACME depends on and the reason TLS was made replaceable at all: an
/// issuance happens while the process is running, and the very next client that connects has to
/// get the new certificate. Asserted the way a client sees it — the *same* address, the *same*
/// listener, a byte-different certificate after the swap — rather than by inspecting the table
/// that was installed.
#[tokio::test]
async fn a_certificate_reload_is_presented_on_the_next_handshake() {
    use volucer_http::{CertificateSet, ServerCertificate};

    let cert = Cert::new("reload", "example.test");
    let config = write_config(&cert, "");
    let (addr, reload) = start_keeping(config, cert.dir()).await;

    let first_der = der_of(&cert.dir().join("certs/server.crt"));
    let before = fetch(addr, "example.test", &["http/1.1"]).await;
    assert_eq!(
        before.certificate, first_der,
        "the fixture must serve the certificate it was started with"
    );

    // Replace the pair on disk, which is what a renewal does, and reload. The *file* is what
    // changed, so this also pins that a reload re-reads rather than reusing what it loaded at
    // startup — the mistake that would make an operator's renewal appear to do nothing.
    cert.add("server", "example.test");
    let renewed_der = der_of(&cert.dir().join("certs/server.crt"));
    assert_ne!(
        first_der, renewed_der,
        "the fixture must generate a different certificate, or the test is vacuous"
    );

    let resolver = reload
        .tls()
        .expect("a TLS listener must expose its resolver");
    let replaced = resolver
        .refresh(&CertificateSet {
            server: Some(ServerCertificate {
                names: vec!["example.test".to_string()],
                certificate: Some("certs/server.crt".into()),
                key: Some("certs/server.key".into()),
            }),
            sites: Vec::new(),
            generated_sites: Vec::new(),
            acme_domains: Vec::new(),
        })
        .expect("the renewed pair loads");

    // What was replaced, so a caller can report the change rather than the attempt.
    assert_eq!(
        replaced.named(),
        0,
        "the replaced table must be the one that was serving, not the one just installed"
    );

    let after = fetch(addr, "example.test", &["http/1.1"]).await;
    assert_eq!(
        after.certificate, renewed_der,
        "the next handshake must present the renewed certificate, on the same listener"
    );
}

/// A reload whose certificate cannot load installs **nothing** — neither half of the table.
///
/// The whole-or-nothing rule, at the level that matters. A half-applied table is worse than a
/// refused one: the names it dropped fail every handshake, and the failure looks like a network
/// problem rather than like a bad file. The set below names a perfectly good *server* pair and
/// an unreadable *site* pair, so a refresh that loaded what it could and reported what it could
/// not would install the server certificate and lose a site — and this test would see both.
///
/// That shape is deliberate rather than incidental: a test whose only assertion is that nothing
/// changed passes just as well against a `refresh` that does nothing at all. Naming a good
/// certificate in the refused set is what makes "nothing was applied" an observation.
#[tokio::test]
async fn a_certificate_reload_that_cannot_load_applies_neither_half() {
    use volucer_http::{CertificateSet, ServerCertificate, SiteCertificate, SiteCertificatePair};

    let cert = Cert::new("reload-partial", "default.test");
    cert.add("shop", "shop.test");
    let config = write_config(
        &cert,
        r#"
[sites.shop]
hosts = ["shop.test"]
document_root = '/tmp'

[sites.shop.tls]
certificate = "certs/shop.crt"
key = "certs/shop.key"
"#,
    );
    let (addr, reload) = start_keeping(config, cert.dir()).await;

    let server_der = der_of(&cert.dir().join("certs/server.crt"));
    let shop_der = der_of(&cert.dir().join("certs/shop.crt"));
    assert_eq!(
        fetch(addr, "default.test", &["http/1.1"]).await.certificate,
        server_der,
        "the fixture must serve the server certificate before the reload"
    );
    assert_eq!(
        fetch(addr, "shop.test", &["http/1.1"]).await.certificate,
        shop_der,
        "the fixture must serve the site certificate before the reload"
    );

    // A *different* server pair, so a partial install would be visible as a changed answer for
    // `default.test` rather than as an unchanged one.
    cert.add("renewed", "default.test");
    let renewed_der = der_of(&cert.dir().join("certs/renewed.crt"));
    assert_ne!(server_der, renewed_der, "the fixture must differ");

    let resolver = reload
        .tls()
        .expect("a TLS listener must expose its resolver");
    let err = resolver
        .refresh(&CertificateSet {
            // Valid, and must still not be installed.
            server: Some(ServerCertificate {
                names: vec!["example.test".to_string()],
                certificate: Some("certs/renewed.crt".into()),
                key: Some("certs/renewed.key".into()),
            }),
            sites: vec![SiteCertificate {
                name: "shop".into(),
                hosts: vec!["shop.test".into()],
                tls: SiteCertificatePair {
                    certificate: "certs/absent.crt".into(),
                    key: "certs/absent.key".into(),
                },
            }],
            generated_sites: Vec::new(),
            acme_domains: Vec::new(),
        })
        .expect_err("one unreadable certificate must refuse the set");

    let message = err.to_string();
    assert!(message.contains("sites.shop.tls"), "{message}");
    assert_eq!(
        fetch(addr, "default.test", &["http/1.1"]).await.certificate,
        server_der,
        "a refused reload must not install the half that *could* be read"
    );
    assert_eq!(
        fetch(addr, "shop.test", &["http/1.1"]).await.certificate,
        shop_der,
        "the site must keep the certificate it had, not lose it to a partial reload"
    );
}

/// A certificate with no config behind it is served as soon as it is replaced.
///
/// The in-memory path, which is the one ACME actually takes: the issued bytes never go through a
/// file this process wrote, so correctness must not depend on re-reading one. A resolver built
/// around a table that names nothing but a fallback is the shape a first issuance starts from.
#[tokio::test]
async fn an_in_memory_certificate_needs_no_file_and_no_config() {
    use volucer_http::Certs;

    let cert = Cert::new("inmemory", "example.test");
    let config = write_config(&cert, "");

    // The initial table names no host at all: every handshake gets the fallback. That is what a
    // deployment looks like before its first renewal.
    let first = load_pair(cert.dir(), "server");
    let original_der = der_of(&cert.dir().join("certs/server.crt"));

    let resolver = Arc::new(volucer_http::SniResolver::from_certs(
        Certs::new(first, std::iter::empty()),
        cert.dir(),
    ));

    let dispatcher = Arc::new(
        Dispatcher::from_config(&config, volucer_fcgi::Routing::default()).expect("dispatcher"),
    );
    // The listener is built around a resolver that already holds its certificate: **no
    // certificate file is read here at all**, because `bind_with_resolver` takes the table the
    // caller built. That is what lets a deployment whose certificate does not exist yet — the
    // ACME case — bind its port and start accepting.
    let registry = Arc::new(volucer_http::Registry::new(volucer_http::SharedState::new(
        Sites::from_config(&config, cert.dir()),
    )));
    let listener = HttpListener::bind_with_resolver(
        "127.0.0.1:0",
        dispatcher,
        volucer_http::ReloadHandles::new(registry).with_tls(Arc::clone(&resolver)),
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
    )
    .await
    .expect("bind with a caller-built resolver");
    let addr = listener.local_addr().expect("bound address");
    tokio::spawn(listener.run());

    // A name the table does not claim gets the fallback, which is `original_der`. The resolver
    // was handed its table directly, so this pins that `replace` is what a client sees.
    assert_eq!(
        fetch(addr, "unclaimed.test", &["http/1.1"])
            .await
            .certificate,
        original_der
    );

    cert.add("second", "example.test");
    let renewed = load_pair(cert.dir(), "second");
    let renewed_der = der_of(&cert.dir().join("certs/second.crt"));

    let table = resolver.current().with_host("example.test", renewed);
    let _ = resolver.replace(table);

    assert_eq!(
        fetch(addr, "example.test", &["http/1.1"]).await.certificate,
        renewed_der,
        "a certificate installed from memory must be presented on the next handshake"
    );

    // And nothing else moved: a name the new table still does not claim keeps the fallback.
    assert_eq!(
        fetch(addr, "unclaimed.test", &["http/1.1"])
            .await
            .certificate,
        original_der,
        "adding a name must not change what an unclaimed name is served"
    );
}

/// A reload whose **server** certificate cannot load refuses, and names the layer.
///
/// The common failure in practice: a renewal wrote a file this process cannot read. Worth its
/// own case because the message is what an operator acts on, and because it is the failure a
/// first issuance produces — with the site table empty, which is a different shape from the
/// test above.
#[tokio::test]
async fn a_server_certificate_that_cannot_load_names_the_layer() {
    use volucer_http::{CertificateSet, ServerCertificate};

    let cert = Cert::new("reload-nofile", "example.test");
    let config = write_config(&cert, "");
    let (addr, reload) = start_keeping(config, cert.dir()).await;

    let serving_der = der_of(&cert.dir().join("certs/server.crt"));
    assert_eq!(
        fetch(addr, "example.test", &["http/1.1"]).await.certificate,
        serving_der
    );

    let resolver = reload
        .tls()
        .expect("a TLS listener must expose its resolver");
    let err = resolver
        .refresh(&CertificateSet {
            server: Some(ServerCertificate {
                names: vec!["example.test".to_string()],
                certificate: Some("certs/absent.crt".into()),
                key: Some("certs/absent.key".into()),
            }),
            sites: Vec::new(),
            generated_sites: Vec::new(),
            acme_domains: Vec::new(),
        })
        .expect_err("a certificate that is not there must not be installed");

    let message = err.to_string();
    assert!(message.contains("server.tls"), "{message}");
    assert!(message.contains("absent.crt"), "{message}");

    // Nothing may have moved. A refresh that swapped first and loaded afterwards would report
    // the same error and serve a broken table.
    assert_eq!(
        fetch(addr, "example.test", &["http/1.1"]).await.certificate,
        serving_der,
        "a refused reload must leave the previous certificate serving"
    );
}

/// A listener with no TLS has no resolver at all, and still reloads its sites.
///
/// The TLS-off invariant is the thing this front-end's design note is about — *"the whole of
/// the cost when TLS is off: no accept wrapping, no peek, no TLS type built"* — and making
/// certificates replaceable is exactly the kind of change that could smuggle a TLS value onto a
/// plaintext deployment. The assertion is the absence, which is what a handshake path cannot
/// have: `resolver()` is `None`, so there is no table to load and no branch to take.
///
/// The second half matters as much as the first: reloading sites must still work on that same
/// listener, so the reload mechanism is not accidentally tied to TLS being present.
#[tokio::test]
async fn a_plaintext_listener_has_no_resolver_and_still_reloads_sites() {
    let base = std::env::temp_dir().join(format!("volucer-no-tls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let before = base.join("before");
    let after = base.join("after");
    for root in [&before, &after] {
        std::fs::create_dir_all(root).expect("create a site root");
    }
    std::fs::write(before.join("whoami.txt"), "before").expect("write the marker");
    std::fs::write(after.join("whoami.txt"), "after").expect("write the marker");

    let config_for = |root: &Path| {
        let text = format!(
            r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
static_files = {{ enabled = true }}
"#,
            root = root.to_string_lossy(),
        );
        let config = Config::from_toml(&text).expect("config parses");
        config.validate().expect("config validates");
        config
    };

    let first = config_for(&before);
    let sites = Arc::new(Sites::from_config(&first, &before));
    let dispatcher = Arc::new(
        Dispatcher::from_config(&first, volucer_fcgi::Routing::default()).expect("dispatcher"),
    );
    let listener = HttpListener::bind("127.0.0.1:0", dispatcher, sites, HttpLimits::default())
        .await
        .expect("bind a plaintext listener");
    let reload = listener.reload_handle();

    assert!(
        reload.tls().is_none(),
        "a listener with no `[server.tls]` must not carry a certificate table at all"
    );

    let second = config_for(&after);
    let _ = reload.apply(
        Sites::from_config(&second, &after),
        std::sync::Arc::new(volucer_http::GrpcGrantsMap::new()),
        std::collections::BTreeMap::new(),
    );
    assert_eq!(
        reload
            .current()
            .sites()
            .default_site()
            .document_root
            .as_path(),
        after.as_path(),
        "site reloading must work on a plaintext listener too"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// A certificate resolver on a listener with no TLS settings is refused, not ignored.
///
/// The failure a caller cannot see otherwise: a resolver nothing consults is a certificate table
/// they believe is serving, and the symptom would be a handshake that presents a certificate
/// from the config rather than the one just loaded. Refusing at bind time turns that into one
/// error message instead of a mystery at 03:00.
#[tokio::test]
async fn a_resolver_without_tls_settings_is_refused() {
    let cert = Cert::new("no-tls-settings", "example.test");
    let config = write_config(&cert, "");
    let table = load_pair(cert.dir(), "server");
    let resolver = Arc::new(volucer_http::SniResolver::from_certs(
        volucer_http::Certs::new(table, std::iter::empty()),
        cert.dir(),
    ));

    let registry = Arc::new(volucer_http::Registry::new(volucer_http::SharedState::new(
        Sites::from_config(&config, cert.dir()),
    )));
    let dispatcher = Arc::new(
        Dispatcher::from_config(&config, volucer_fcgi::Routing::default()).expect("dispatcher"),
    );

    let err = HttpListener::bind_with_resolver(
        "127.0.0.1:0",
        dispatcher,
        volucer_http::ReloadHandles::new(registry).with_tls(resolver),
        HttpLimits::default(),
        ListenerSettings::default(),
    )
    .await
    .err()
    .expect("a resolver with no TLS settings must not bind");

    assert!(err.to_string().contains("no TLS settings"), "{err}");
}

/// **An HTTP/2 request has no `Host` header, and this server used to serve it the default site.**
///
/// `h2` converts `:authority` into `Uri::authority` and does not synthesise `Host`, so the request
/// path read `None` for the host and `resolve_request` fell through to `default`. Every browser
/// request over TLS therefore reached the wrong document root, and it was invisible because the
/// only assertion on this path was `alpn_h2_negotiates_a_real_http_2_connection` — which checks
/// that a SETTINGS frame arrives and never sends a real request.
///
/// Asserted end to end, over a real `h2` connection with no `Host` header at all, because that is
/// the only way to see the bug: the unit test on `request_host` proves the helper resolves an
/// authority, not that `prepare` uses it to pick a site.
#[tokio::test]
async fn an_http_2_request_with_only_an_authority_serves_the_named_site() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!("volucer-h2-site-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    for (name, body) in [("named", "site-named"), ("default", "site-default")] {
        std::fs::create_dir_all(base.join(name)).expect("create a site root");
        std::fs::write(base.join(name).join("whoami.txt"), body).expect("write the marker");
    }

    let cert = Cert::new("h2authority", "named.test");
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {default:?}
static_files = {{ enabled = true }}

[server.tls]
certificate = "certs/server.crt"
key = "certs/server.key"

[sites.named]
hosts = ["named.test"]
document_root = {named:?}
static_files = {{ enabled = true }}
"#,
        default = base.join("default").to_string_lossy(),
        named = base.join("named").to_string_lossy(),
    );
    std::fs::write(cert.dir().join("volucer.toml"), &text).expect("write config");
    let config = Config::from_toml(&text).expect("config parses");
    config.validate().expect("config validates");

    let addr = start(config, cert.dir()).await;

    let body = h2_get_without_host(addr, "named.test", "/whoami.txt")
        .await
        .expect("the server must answer an HTTP/2 request");

    assert_eq!(
        body, "site-named",
        "an h2 request carries the name in :authority; serving `site-default` is the bug"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// Send one `GET` over HTTP/2 with `:authority` and **no `Host` header**, and return the body.
///
/// A real client rather than a harness, because the shape being fixed is produced by `h2` itself:
/// hand-building a request with no `Host` and an authority is the only way to reproduce what a
/// browser sends. Frames are encoded by hand because `h2` is a server-side dependency here, and a
/// test-only client crate is a dependency this project does not need to prove one header.
async fn h2_get_without_host(addr: SocketAddr, authority: &str, path: &str) -> Option<String> {
    use rustls::pki_types::ServerName;

    let mut config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAny))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];

    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let stream = tokio::net::TcpStream::connect(addr).await.ok()?;
    let name = ServerName::try_from(authority.to_string()).ok()?;
    let mut tls = connector.connect(name, stream).await.ok()?;

    tls.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .await
        .ok()?;

    // An empty SETTINGS frame, so the server knows the client is real.
    tls.write_all(&[0, 0, 0, 0x04, 0, 0, 0, 0, 0]).await.ok()?;

    // A HEADERS frame on stream 1 carrying `:method`, `:scheme`, `:path` and `:authority` — and
    // deliberately no `host`. All four are literal (never indexed) so no HPACK encoder is needed;
    // the static-table name references are the standard ones.
    let mut block = Vec::new();
    let literal = |name_index: u8, value: &str, block: &mut Vec<u8>| {
        // 0000xxxx — literal header field without indexing, new name, 4-bit index.
        if name_index == 0 {
            block.push(0x00);
        } else {
            block.push(name_index);
        }
        block.push(value.len() as u8);
        block.extend_from_slice(value.as_bytes());
    };
    // 0x82 `:method GET`, 0x87 `:scheme https`, 0x84 `:path /` — full static-table matches.
    // Index 2 is GET (index 3 is POST), so 0x82 is the byte that makes this a `GET`.
    block.push(0x82);
    block.push(0x87);
    if path == "/" {
        block.push(0x84);
    } else {
        literal(0x04, path, &mut block);
    }
    // `:authority` is static index 1; sent as a literal with a name reference so the value can be
    // anything the test asks for. 0x01 is the 4-bit index for `:authority`.
    block.push(0x01);
    block.push(authority.len() as u8);
    block.extend_from_slice(authority.as_bytes());

    let mut headers = Vec::new();
    headers.extend_from_slice(&(block.len() as u32).to_be_bytes()[1..]);
    headers.push(0x01); // HEADERS
    headers.push(0x05); // END_HEADERS | END_STREAM
    headers.extend_from_slice(&[0, 0, 0, 1]); // stream 1
    headers.extend_from_slice(&block);
    tls.write_all(&headers).await.ok()?;
    tls.flush().await.ok()?;

    // Read frames until the response's DATA is complete. The server's SETTINGS arrive first, and
    // its own HEADERS frame precedes the body, so the loop cannot assume an order.
    let mut body = Vec::new();
    let deadline = std::time::Duration::from_secs(5);
    let read = async {
        loop {
            let mut header = [0u8; 9];
            tls.read_exact(&mut header).await.ok()?;
            let len = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
            let frame_type = header[3];
            let flags = header[4];
            let stream = u32::from_be_bytes([header[5], header[6], header[7], header[8]]);
            let mut payload = vec![0u8; len];
            tls.read_exact(&mut payload).await.ok()?;

            // DATA (0x00) on stream 1 carries the body; END_STREAM (0x01) ends it.
            if frame_type == 0x00 && stream == 1 {
                body.extend_from_slice(&payload);
                if flags & 0x01 != 0 {
                    return Some(());
                }
            }
            // A GOAWAY or a reset means the answer is not coming.
            if frame_type == 0x07 || frame_type == 0x03 {
                return None;
            }
        }
    };

    tokio::time::timeout(deadline, read).await.ok()??;
    Some(String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn alpn_h2_negotiates_a_real_http_2_connection() {
    // `alpn_negotiates_http2_then_http11` asserts which protocol ALPN *selected*. This asserts
    // the selected protocol actually works, which is the claim `volucer version` makes when it
    // prints "HTTP/2 (cleartext)": the preface is accepted and answered with a SETTINGS frame
    // rather than with an HTTP/1.1 status line or nothing at all.
    let cert = Cert::new("h2preface", "example.test");
    let config = write_config(&cert, "");
    let addr = start(config, cert.dir()).await;

    let frame_type = preface_over_tls(addr, "example.test")
        .await
        .expect("the server must answer the HTTP/2 preface");

    assert_eq!(
        frame_type, 0x04,
        "the first frame back must be SETTINGS (0x04), got {frame_type:#04x}"
    );
}

/// The wrapper is available and carries the restricted trait, not `ResolvesServerCert`.
///
/// An *absence* cannot be asserted in a passing test, so what is checked is what exists: the type
/// is constructible and implements `ChallengeSource`. The stronger property — that no public path
/// in `volucer-acme` hands out something implementing `ResolvesServerCert` — is enforced at the
/// composition site, where `SniResolver::with_acme` takes a `ChallengeSource` and the dispatch
/// order in `SniResolver::resolve` is asserted by
/// `the_acme_source_answers_only_an_exact_challenge_handshake`.
#[test]
fn the_acme_resolver_is_only_available_as_a_challenge_source() {
    fn takes_a_challenge_source<T: volucer_acme::ChallengeSource>() {}
    takes_a_challenge_source::<volucer_acme::ChallengeResolver>();
}
/// The ACME challenge source is consulted **only** for a validation handshake.
///
/// The composition this pins is the one place the site certificate table and the ACME state meet,
/// and getting it wrong is a security failure rather than a misconfiguration: `rustls-acme`'s
/// resolver holds one certificate and returns it for every non-challenge SNI name, so installing it
/// directly would let a site present another site's certificate (Gap 3).
///
/// So the assertion is on the **order** of the two questions, observed with a stub that records
/// what it was asked. A real client drives a real handshake in each of the three cases, and the
/// stub's record is what distinguishes "the site table answered" from "the ACME source answered
/// and happened to agree".
///
/// The middle case is the one worth the trouble. A client offering `h2` *and* `acme-tls/1` together
/// is **not** a validation attempt — `is_tls_alpn_challenge` is an exact match on the ALPN list, so
/// a client appending the challenge protocol to a normal offer must take the normal path. A naive
/// "does the offer contain `acme-tls/1`" would hand that client a validation certificate.
#[tokio::test]
async fn the_acme_source_answers_only_an_exact_challenge_handshake() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use volucer_acme::{ChallengeCert, ChallengeSource};

    /// A stand-in for the ACME state, which **delegates the gate to the real resolver** and records
    /// every ALPN offer it was asked about.
    ///
    /// Delegating rather than implementing the check itself is the point. A stub that decided
    /// "is this a challenge?" on its own would make this test pass against any dispatch logic at
    /// all: the falsification run — replacing rustls-acme's exact match with a substring check —
    /// **passed** while the stub owned the decision. So `is_challenge` goes through the real
    /// `ChallengeResolver`, which is where `is_tls_alpn_challenge`'s exact-match rule lives, and the
    /// recording is only the observation.
    #[derive(Debug)]
    struct Recording {
        /// The real challenge resolver, for the decision.
        real: volucer_acme::ChallengeResolver,
        /// Every ALPN offer the gate saw, in order.
        saw_alpn: Mutex<Vec<Vec<Vec<u8>>>>,
        /// How often the certificate was asked for — the second half of the decision, so a gate
        /// that said "challenge" and was then not consulted would be visible.
        answered: AtomicUsize,
    }

    impl ChallengeSource for Recording {
        fn is_challenge(&self, hello: &rustls::server::ClientHello<'_>) -> bool {
            // Recorded first, so the offer is captured even if the real gate says no.
            let offered: Vec<Vec<u8>> = match hello.alpn() {
                Some(list) => list.map(|name: &[u8]| name.to_vec()).collect(),
                None => Vec::new(),
            };
            self.saw_alpn.lock().expect("not poisoned").push(offered);
            // The real rule, not a copy of it.
            <volucer_acme::ChallengeResolver as ChallengeSource>::is_challenge(&self.real, hello)
        }

        fn challenge_cert(&self, hello: rustls::server::ClientHello<'_>) -> Option<ChallengeCert> {
            self.answered.fetch_add(1, Ordering::Relaxed);
            // The real resolver too: for a validation of a name its state is not working on, this
            // is `None`, which is what makes a real client see a *failed handshake* rather than
            // another site's certificate.
            <volucer_acme::ChallengeResolver as ChallengeSource>::challenge_cert(&self.real, hello)
        }
    }

    let cert = Cert::new("acme-dispatch", "example.test");
    let config = write_config(&cert, "");
    let table = load_pair(cert.dir(), "server");
    let site_der = der_of(&cert.dir().join("certs/server.crt"));

    let recording = Arc::new(Recording {
        real: volucer_acme::ChallengeResolver::new(
            // The resolver an `AcmeState` hands out, from an `AcmeConfig` with no cache and no
            // account. Nothing here reaches the network: this only needs a resolver whose
            // challenge data is empty, so its answer is `None` for every name — which is what makes
            // "the site table answered" the observable rather than "the ACME state happened to have
            // a certificate".
            rustls_acme::AcmeConfig::<std::convert::Infallible, std::convert::Infallible>::new([
                "example.test",
            ])
            .state()
            .resolver(),
        ),
        saw_alpn: Mutex::new(Vec::new()),
        answered: AtomicUsize::new(0),
    });
    let resolver = Arc::new(
        volucer_http::SniResolver::from_certs(
            volucer_http::Certs::new(table, std::iter::empty()),
            cert.dir(),
        )
        .with_acme(Arc::clone(&recording) as Arc<dyn ChallengeSource>),
    );
    assert!(
        resolver.has_acme(),
        "the fixture must actually have the source installed, or nothing below is dispatched"
    );

    let addr = start_with_resolver(config, cert.dir(), resolver).await;

    // A normal handshake: offered `h2`, `http/1.1`, and the source refused it, so the site table
    // answered. This is the claim — a normal client gets the site certificate and never reaches
    // the ACME source's certificate path.
    let plain = fetch(addr, "example.test", &["h2", "http/1.1"]).await;
    assert_eq!(
        plain.certificate, site_der,
        "a normal handshake must be answered by the site table"
    );
    assert_eq!(
        recording.answered.load(Ordering::Relaxed),
        0,
        "the ACME source's certificate must not be consulted for a normal handshake"
    );

    // The combination: `h2` **and** `acme-tls/1`. Not a validation, by the exact-match rule, so it
    // must also be the site table's — and this is where a substring check would go wrong.
    let mixed = fetch(addr, "example.test", &["h2", "acme-tls/1"]).await;
    assert_eq!(
        mixed.certificate, site_der,
        "a client offering the challenge protocol *alongside* a real one is not a validation and \
         must be answered by the site table"
    );
    assert_eq!(
        recording.answered.load(Ordering::Relaxed),
        0,
        "a combined offer must not reach the ACME source's certificate"
    );

    // Both were seen by the gate, so the count above is an observation rather than the source never
    // having been wired in at all.
    let seen = recording.saw_alpn.lock().expect("not poisoned").clone();
    assert_eq!(
        seen.len(),
        2,
        "the challenge gate must have been asked about both handshakes: {seen:?}"
    );
    assert!(
        seen[0].iter().any(|p| p == b"h2"),
        "the first offer should carry h2: {seen:?}"
    );
    assert!(
        seen[1].iter().any(|p| p == b"acme-tls/1"),
        "the second offer should carry acme-tls/1: {seen:?}"
    );

    let _ = std::fs::remove_dir_all(cert.dir());
}

/// An in-memory certificate reaches the **handshake**, and only its own names.
///
/// The seam an ACME issuance goes through, and the two claims worth separating:
///
/// 1. A certificate loaded from PEM *text* is served on the next handshake, on the same listener —
///    the "without a restart" property, which is the deliverable of the whole ACME phase.
/// 2. Installing one issued certificate **does not drop the others**. A deployment can serve several
///    sites from a per-site table plus a fallback, and a renewal of one name must leave them alone.
///    A `refresh`-style whole-or-nothing install would silently take away every other certificate,
///    which would surface as unrelated sites failing every handshake.
///
/// PEM text rather than a file, because that is what `rustls-acme` hands over and going through a
/// file would be the slower loop with more ways to fail that the whole design avoids.
#[tokio::test]
async fn an_issued_certificate_is_served_without_dropping_the_others() {
    let cert = Cert::new("issued", "default.test");
    cert.add("other", "other.test");
    let config = write_config(
        &cert,
        r#"
[sites.other]
hosts = ["other.test"]
document_root = '/tmp'

[sites.other.tls]
certificate = "certs/other.crt"
key = "certs/other.key"
"#,
    );
    let (addr, reload) = start_keeping(config, cert.dir()).await;

    let default_before = der_of(&cert.dir().join("certs/server.crt"));
    let other_before = der_of(&cert.dir().join("certs/other.crt"));
    assert_eq!(
        fetch(addr, "default.test", &["http/1.1"]).await.certificate,
        default_before,
        "the fixture must serve the server certificate first"
    );
    assert_eq!(
        fetch(addr, "other.test", &["http/1.1"]).await.certificate,
        other_before,
        "and the per-site certificate"
    );

    // The issued pair, as PEM text — the shape `rustls-acme` produces.
    let issued = rcgen::generate_simple_self_signed(vec!["renewed.test".to_string()])
        .expect("generate the issued certificate");
    let issued_pem = issued.cert.pem();
    let issued_key = issued.key_pair.serialize_pem();
    let issued_der = issued.cert.der().to_vec();
    assert_ne!(default_before, issued_der, "the fixture must differ");

    let resolver = reload
        .tls()
        .expect("a TLS listener must expose its resolver");
    let replaced = resolver
        .install_issued(
            issued_pem.as_bytes(),
            issued_key.as_bytes(),
            &["renewed.test".to_string()],
            true,
        )
        .expect("an issued certificate installs");

    // What was replaced held the two *previous* names, so a caller can report the change rather
    // than the attempt.
    assert_eq!(
        replaced.named(),
        1,
        "the replaced table must name the site certificate and nothing issued yet"
    );

    // The issued certificate is served for the name it covers...
    assert_eq!(
        fetch(addr, "renewed.test", &["http/1.1"]).await.certificate,
        issued_der,
        "an issued certificate must be served on the next handshake"
    );
    // ...and the site that had its own certificate still has it.
    assert_eq!(
        fetch(addr, "other.test", &["http/1.1"]).await.certificate,
        other_before,
        "installing an issued certificate must not drop a site's own certificate"
    );
    // And the fallback moved to the issued one, which is what makes an unknown name keep working.
    assert_eq!(
        fetch(addr, "anything.test", &["http/1.1"])
            .await
            .certificate,
        issued_der,
        "the issued certificate becomes the fallback, so an unlisted name keeps a valid handshake"
    );
}

/// A reload beside a named fallback pair keeps the issued certificate for names ACME still issues
/// for, and lets the named pair win again once ACME no longer manages them.
#[tokio::test]
async fn a_reload_keeps_an_issued_certificate_for_names_acme_still_issues_for() {
    let cert = Cert::new("acme-keep", "default.test");
    let config = write_config_with(
        &cert,
        "[server.acme]\ndomains = [\"default.test\"]\ncontact = [\"mailto:ops@example.test\"]\n",
        "",
    );
    let (addr, reload) = start_keeping(config, cert.dir()).await;
    let fallback_der = der_of(&cert.dir().join("certs/server.crt"));

    let issued =
        rcgen::generate_simple_self_signed(vec!["default.test".to_string()]).expect("issued");
    let issued_der = issued.cert.der().to_vec();
    assert_ne!(fallback_der, issued_der, "the fixture must differ");

    let resolver = reload
        .tls()
        .expect("a TLS listener must expose its resolver");
    resolver
        .install_issued(
            issued.cert.pem().as_bytes(),
            issued.key_pair.serialize_pem().as_bytes(),
            &["default.test".to_string()],
            true,
        )
        .expect("an issued certificate installs");

    let text = std::fs::read_to_string(cert.dir().join("volucer.toml")).expect("read config");
    let config = Config::from_toml(&text).expect("config parses");
    resolver
        .refresh(&volucer_http::CertificateSet::from_config(&config))
        .expect("the table refreshes");
    assert_eq!(
        fetch(addr, "default.test", &["http/1.1"]).await.certificate,
        issued_der,
        "a reload must keep the issued certificate while [server.acme] still issues for the name"
    );

    // Once ACME no longer manages the name, the configured pair displaces the carried entry.
    resolver
        .refresh(&volucer_http::CertificateSet {
            server: Some(volucer_http::ServerCertificate {
                names: vec!["default.test".to_string()],
                certificate: Some("certs/server.crt".into()),
                key: Some("certs/server.key".into()),
            }),
            sites: Vec::new(),
            generated_sites: Vec::new(),
            acme_domains: Vec::new(),
        })
        .expect("the table refreshes");
    assert_eq!(
        fetch(addr, "default.test", &["http/1.1"]).await.certificate,
        fallback_der,
        "without ACME managing the name the configured pair must win"
    );
}

/// A certificate pair on disk, loaded the way the resolver loads them.
///
/// Through `load_certified` rather than `CertifiedKey::from_der`, so a test that installs a
/// certificate in memory uses the same code path a config-driven reload does — a test that
/// hand-rolled the pairing could pass while the real one was broken.
fn load_pair(dir: &Path, file: &str) -> volucer_http::tls::LoadedCert {
    volucer_http::tls::load_certified(
        Path::new(&format!("certs/{file}.crt")),
        Path::new(&format!("certs/{file}.key")),
        dir,
        "test",
    )
    .expect("the fixture certificate loads")
}

/// The DER payload of a PEM certificate file.
fn der_of(path: &Path) -> Vec<u8> {
    let text = std::fs::read_to_string(path).expect("read certificate");
    let body: String = text
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    base64_decode(&body)
}

/// Base64, only as much of it as a certificate needs.
///
/// Hand-rolled to avoid a dependency for one call in one test.
fn base64_decode(input: &str) -> Vec<u8> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for byte in input.bytes() {
        let Some(value) = TABLE.iter().position(|&c| c == byte) else {
            continue;
        };
        acc = (acc << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

/// Start a TLS listener whose validation handshakes are relayed to `relay`.
///
/// The worker-side switch only: the listener itself has no challenge source and would fail an
/// `acme-tls/1` handshake, so anything that succeeds with the challenge certificate got there
/// through the relay.
#[cfg(unix)]
async fn start_with_relay(config: Config, config_dir: &Path, relay: PathBuf) -> SocketAddr {
    let dispatcher = Arc::new(
        Dispatcher::from_config(&config, volucer_fcgi::Routing::default()).expect("dispatcher"),
    );
    let resolver =
        Arc::new(volucer_http::SniResolver::from_config(&config, config_dir).expect("resolver"));
    let registry = Arc::new(volucer_http::Registry::new(volucer_http::SharedState::new(
        Sites::from_config(&config, config_dir),
    )));
    let listener = HttpListener::bind_with_resolver(
        "127.0.0.1:0",
        dispatcher,
        volucer_http::ReloadHandles::new(registry)
            .with_tls(resolver)
            .with_acme_relay(relay),
        HttpLimits::default(),
        ListenerSettings {
            tls: Some(TlsSettings {
                config: &config,
                config_dir,
            }),
            https_port: None,
            alt_svc_port: None,
            shutdown_timeout: std::time::Duration::from_secs(30),
            threads: None,
        },
    )
    .await
    .expect("bind with a resolver and relay");

    let addr = listener.local_addr().expect("bound address");
    tokio::spawn(listener.run());
    addr
}

/// A challenge source that answers one name with one certificate.
#[cfg(unix)]
#[derive(Debug)]
struct FixedChallenge {
    cert: volucer_http::tls::LoadedCert,
}

#[cfg(unix)]
impl volucer_acme::ChallengeSource for FixedChallenge {
    fn is_challenge(&self, hello: &rustls::server::ClientHello<'_>) -> bool {
        rustls_acme::is_tls_alpn_challenge(hello)
    }

    fn challenge_cert(
        &self,
        hello: rustls::server::ClientHello<'_>,
    ) -> Option<volucer_acme::ChallengeCert> {
        if !self.is_challenge(&hello) {
            return None;
        }
        match hello.server_name() {
            Some("example.test") => Some(Arc::clone(&self.cert)),
            _ => None,
        }
    }
}

/// A fake sidecar relay on `path`: a challenge-only TLS listener, plus a connection counter.
#[cfg(unix)]
async fn start_fake_relay(
    path: PathBuf,
    source: Arc<FixedChallenge>,
) -> (tokio::task::JoinHandle<()>, Arc<AtomicUsize>) {
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path).expect("bind the relay socket");
    let acceptor =
        tokio_rustls::TlsAcceptor::from(volucer_acme::ChallengeServerConfig::new(source).config());
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let _ = acceptor.accept(stream).await;
            });
        }
    });
    (task, accepted)
}

/// An `acme-tls/1` validation handshake reaches the sidecar, and a normal one does not.
///
/// Two failures this pins. Without the relay the worker's own serving table answers the
/// validation with the site certificate, the CA sees a name mismatch and the order never
/// completes. With a relay that forwarded *every* handshake, an ordinary browser connection would
/// be sent to a listener that offers nothing but `acme-tls/1` and fail. So both branches are
/// asserted, and a combined offer is the middle case: `is_tls_alpn_challenge` is an exact match, so
/// `h2` plus `acme-tls/1` must stay on the normal path.
#[cfg(unix)]
#[tokio::test]
async fn an_acme_challenge_is_relayed_and_a_normal_handshake_is_not() {
    let cert = Cert::new("relay", "example.test");
    let config = write_config(&cert, "");
    let site_der = der_of(&cert.dir().join("certs/server.crt"));

    // The challenge certificate the sidecar holds while an order is in flight. Different from the
    // site's, so "which certificate arrived" says which process answered.
    let challenge = rcgen::generate_simple_self_signed(vec!["example.test".to_string()])
        .expect("generate the challenge certificate");
    let challenge_der = challenge.cert.der().to_vec();
    assert_ne!(site_der, challenge_der, "the fixture must differ");
    let challenge_cert = volucer_http::tls::load_from_pem(
        challenge.cert.pem().as_bytes(),
        challenge.key_pair.serialize_pem().as_bytes(),
        "challenge",
    )
    .expect("the challenge pair loads");

    let relay_path = cert.dir().join("relay.sock");
    let (_relay, relayed) = start_fake_relay(
        relay_path.clone(),
        Arc::new(FixedChallenge {
            cert: challenge_cert,
        }),
    )
    .await;

    let addr = start_with_relay(config, cert.dir(), relay_path).await;

    // A validation handshake: exactly `acme-tls/1`, so it goes to the sidecar and gets the
    // challenge certificate.
    let challenge_client = challenge_handshake(addr, "example.test").await;
    assert_eq!(
        challenge_client, challenge_der,
        "an acme-tls/1 handshake must be answered with the sidecar's challenge certificate, not \
         the site certificate — the CA would reject the latter as a name mismatch"
    );
    assert_eq!(
        relayed.load(Ordering::SeqCst),
        1,
        "exactly the validation handshake must reach the relay"
    );

    // A normal handshake is served in the worker, with the site certificate and an HTTP answer.
    let plain = fetch(addr, "example.test", &["http/1.1"]).await;
    assert_eq!(
        plain.certificate, site_der,
        "a normal handshake must still be answered by the worker's own certificate table"
    );
    assert!(
        plain.response.starts_with(b"HTTP/1.1"),
        "and must go on to serve a request: {:?}",
        String::from_utf8_lossy(&plain.response)
    );
    assert_eq!(
        relayed.load(Ordering::SeqCst),
        1,
        "a normal handshake must not be relayed"
    );

    // `h2` **and** `acme-tls/1` is not a validation, by the exact-match rule.
    let mixed = fetch(addr, "example.test", &["h2", "acme-tls/1"]).await;
    assert_eq!(
        mixed.certificate, site_der,
        "a client offering the challenge protocol alongside a real one must take the normal path"
    );
    assert_eq!(
        relayed.load(Ordering::SeqCst),
        1,
        "a combined offer must not reach the relay"
    );

    let _ = std::fs::remove_dir_all(cert.dir());
}

/// Perform an `acme-tls/1` handshake and report the leaf certificate the server presented.
#[cfg(unix)]
async fn challenge_handshake(addr: SocketAddr, server_name: &str) -> Vec<u8> {
    use rustls::pki_types::ServerName;

    let mut config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAny))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"acme-tls/1".to_vec()];

    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let name = ServerName::try_from(server_name.to_string()).expect("server name");
    let tls = connector
        .connect(name, stream)
        .await
        .expect("the validation handshake must complete through the relay");
    let (_, session) = tls.get_ref();
    session
        .peer_certificates()
        .and_then(|certs| certs.first())
        .map(|cert| cert.as_ref().to_vec())
        .expect("the challenge listener presents a certificate")
}

// ------------------------------------------------------------ mutual TLS

/// A CA and a client certificate it signed, written to `cert`'s directory.
///
/// The CA's PEM goes to `certs/<label>-ca.pem` for the server's `client_ca`, and the client's chain
/// and key are returned for a rustls client to present.
fn client_ca_fixture(
    cert: &Cert,
    label: &str,
) -> (
    String,
    Vec<rustls::pki_types::CertificateDer<'static>>,
    rustls::pki_types::PrivateKeyDer<'static>,
) {
    let mut ca_params = rcgen::CertificateParams::default();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, format!("Client CA {label}"));
    let ca_key = rcgen::KeyPair::generate().expect("a CA key");
    let ca = ca_params.self_signed(&ca_key).expect("a self-signed CA");
    let ca_file = format!("{label}-ca.pem");
    std::fs::write(cert.dir().join("certs").join(&ca_file), ca.pem()).expect("write the CA");

    let mut params = rcgen::CertificateParams::default();
    params
        .distinguished_name
        .push(rcgen::DnType::CountryName, "DE");
    params
        .distinguished_name
        .push(rcgen::DnType::OrganizationName, "Example");
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "alice");
    let key = rcgen::KeyPair::generate().expect("a client key");
    let client = params
        .signed_by(&key, &ca, &ca_key)
        .expect("a client certificate signed by the CA");
    let chain = vec![client.der().clone()];
    let key_der =
        rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).expect("a private key");
    (ca_file, chain, key_der)
}

/// A FastCGI backend that reports the `SSL_CLIENT_*` variables it was given.
fn ssl_client_backend() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a backend port");
    let address = listener.local_addr().expect("address").to_string();
    std::thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            std::thread::spawn(move || {
                let mut reader = std::io::BufReader::new(stream);
                while let Ok(Some(request)) =
                    volucer_server::frontend::read_request(&mut reader, 1 << 20)
                {
                    let param = |name: &str| {
                        String::from_utf8_lossy(request.param(name).unwrap_or_default())
                            .into_owned()
                    };
                    let answer = format!(
                        "Status: 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n\
                         verify={} dn={} cn={}",
                        param("SSL_CLIENT_VERIFY"),
                        param("SSL_CLIENT_S_DN"),
                        param("SSL_CLIENT_S_DN_CN"),
                    );
                    // `write_response` frames a CGI answer; the body after the blank line is what
                    // the listener relays to the HTTP client.
                    let written = volucer_server::frontend::write_response(
                        reader.get_mut(),
                        1,
                        answer.as_bytes(),
                        b"",
                        true,
                    );
                    if written.is_err() || !request.keep_conn {
                        break;
                    }
                }
            });
        }
    });
    address
}

/// Connect over TLS, optionally presenting a client certificate, and read the response.
///
/// Returns `Err` for a failed handshake so the negative cases (no certificate, wrong CA) can be
/// asserted without panicking.
async fn fetch_mtls(
    addr: SocketAddr,
    server_name: &str,
    client: Option<(
        Vec<rustls::pki_types::CertificateDer<'static>>,
        rustls::pki_types::PrivateKeyDer<'static>,
    )>,
) -> Result<Vec<u8>, String> {
    use rustls::pki_types::ServerName;

    let builder = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAny));
    let mut config = match client {
        Some((chain, key)) => builder
            .with_client_auth_cert(chain, key)
            .map_err(|err| err.to_string())?,
        None => builder.with_no_client_auth(),
    };
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let stream = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(|err| err.to_string())?;
    let name = ServerName::try_from(server_name.to_string()).expect("server name");
    let mut tls = connector
        .connect(name, stream)
        .await
        .map_err(|err| err.to_string())?;
    tls.write_all(b"GET / HTTP/1.1\r\nHost: ignored\r\nConnection: close\r\n\r\n")
        .await
        .map_err(|err| err.to_string())?;
    let mut response = Vec::new();
    // **The alert for a refused certificate arrives after the client's handshake completes**, in
    // TLS 1.3, so the read — not the connect — is where the refusal surfaces.
    tls.read_to_end(&mut response)
        .await
        .map_err(|err| err.to_string())?;
    let _ = tls.shutdown().await;
    Ok(response)
}

fn backend_server(backend: &str) -> String {
    format!(
        "default_backend = \"echo\"\n\n[backends.echo]\nkind = \"external\"\nsocket = \"{backend}\"\n"
    )
}

#[tokio::test]
async fn mutual_tls_requires_a_trusted_client_certificate_when_required() {
    let cert = Cert::new("mtls-required", "localhost");
    let (ca_file, chain, key) = client_ca_fixture(&cert, "trusted");
    let (_other_ca, other_chain, other_key) = client_ca_fixture(&cert, "other");
    let backend = ssl_client_backend();
    let config = write_config_with(
        &cert,
        &backend_server(&backend),
        &format!("client_ca = \"certs/{ca_file}\"\nrequire_client_cert = true\n"),
    );
    let addr = start(config, cert.dir()).await;

    assert!(
        fetch_mtls(addr, "localhost", None).await.is_err(),
        "an origin that requires a client certificate must refuse a client that presents none"
    );
    assert!(
        fetch_mtls(addr, "localhost", Some((other_chain, other_key)))
            .await
            .is_err(),
        "a certificate signed by a CA the listener does not trust must be refused"
    );

    let response = fetch_mtls(addr, "localhost", Some((chain, key)))
        .await
        .expect("the trusted certificate is accepted");
    let text = String::from_utf8_lossy(&response);
    assert!(text.contains("200 OK"), "{text}");
    assert!(text.contains("verify=SUCCESS"), "{text}");
    assert!(text.contains("CN=alice"), "{text}");
    assert!(text.contains("cn=alice"), "{text}");
}

#[tokio::test]
async fn an_optional_client_certificate_is_verified_when_offered() {
    let cert = Cert::new("mtls-optional", "localhost");
    let (ca_file, chain, key) = client_ca_fixture(&cert, "trusted");
    let backend = ssl_client_backend();
    let config = write_config_with(
        &cert,
        &backend_server(&backend),
        &format!("client_ca = \"certs/{ca_file}\"\n"),
    );
    let addr = start(config, cert.dir()).await;

    let anonymous = fetch_mtls(addr, "localhost", None)
        .await
        .expect("a client without a certificate is admitted when none is required");
    let text = String::from_utf8_lossy(&anonymous);
    assert!(text.contains("200 OK"), "{text}");
    assert!(
        text.contains("verify= dn= cn="),
        "no certificate means no SSL_CLIENT_* identity: {text}"
    );

    let presented = fetch_mtls(addr, "localhost", Some((chain, key)))
        .await
        .expect("a certificate is verified when offered");
    let text = String::from_utf8_lossy(&presented);
    assert!(text.contains("200 OK"), "{text}");
    assert!(text.contains("verify=SUCCESS"), "{text}");
    assert!(text.contains("cn=alice"), "{text}");
}
