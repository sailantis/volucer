//! The connector: how a URI becomes a connection.
//!
//! `hyper-util` ships one, and it does exactly one of the four shapes an origin can take. It is
//! hardcoded to TCP and, more decisively, **refuses any scheme that is not `http`** — `enforce_http`
//! defaults to `true` — so it cannot complete a TLS handshake and cannot reach a unix socket. That
//! is not a limitation to work around with a second client; it is the seam where a hand-written
//! `Service<Uri>` fits, because everything expensive — the pool, the HTTP/1.1 and HTTP/2 state
//! machines, the upgrade machinery — lives above this and none of it is reimplemented here.
//!
//! What the contract actually requires, read off `hyper-util`'s own `Connect` blanket impl:
//!
//! * `Service<Uri>` with `Response = T`, `T: Read + Write + Connection + Unpin + Send + 'static`
//! * `Error: Into<Box<dyn Error + Send + Sync>>`
//! * `Future: Unpin + Send`
//!
//! The `Unpin` bound is why the future is boxed: a future holding `async` blocks that borrow a
//! `TcpStream` and then a `TlsStream` is not `Unpin` on its own, and this project's dependency set
//! has no `pin-project` to hand. One boxed future per *new connection* — not per request, because
//! the pool reuses what it already has — is the honest price.
//!
//! # The `Connected` value is not bookkeeping
//!
//! `client-legacy` does `extra.set(res.extensions_mut())` from whatever the connector attached, and
//! `Connected::negotiated_h2()` is what tells the client to treat this connection as HTTP/2.
//! Without it, ALPN could negotiate `h2` on the wire and the client would still speak HTTP/1.1 over
//! it — a hang, not an error. So the ALPN result is read off the session after the handshake and
//! carried back.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use hyper::Uri;
use hyper_util::client::legacy::connect::{Connected, Connection};
use hyper_util::rt::TokioIo;
use rustls::pki_types::pem::{self, PemObject, SectionKind};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::error::{Result, UpstreamError};
use crate::origin::{Origin, UpstreamTls};

/// How long a connection attempt may take, dial and handshake together.
///
/// The FastCGI path has the same shape and for the same reason: without it a black-holed origin
/// holds a request slot until the operating system gives up, which reads as "the server is down"
/// rather than "one origin is unreachable". Five seconds is the value the FastCGI callers already
/// pass to `Endpoint::connect`, so a deployment has one number to reason about.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Builds connections to one origin.
///
/// Cloned per connection attempt, so everything in it is `Arc` or `Copy`.
#[derive(Clone, Debug)]
pub struct Connector {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    origin: Origin,
    /// Resolved once, at startup: a CA path typo must not become a 502 on the first request.
    tls: Option<Arc<ClientConfig>>,
    /// Whether this connector's connections may report themselves as HTTP/2.
    ///
    /// `false` for the one connector a protocol switch uses. It is what stops a plaintext
    /// `protocol = "h2c"` origin from being spoken to in HTTP/2 by a switch: ALPN cannot fix that
    /// case (there is no handshake), so the answer has to reach [`dial`], which is where the IO
    /// type — and therefore the `Connected` value — is chosen.
    offer_h2: bool,
}

impl Connector {
    /// Prepare a connector for an origin, loading a CA if one was named.
    pub fn new(origin: &Origin) -> Result<Self> {
        Self::with_alpn(origin, true)
    }

    /// Dial and handshake once with this connector's ALPN list, then drop the connection.
    ///
    /// Used for a protocol switch to learn whether an `https:` origin accepts `http/1.1`: a
    /// `NoSharedAlpn` error means it speaks only `h2`, so the switch must be sent as RFC 8441's
    /// extended `CONNECT` over the h2-capable client instead. The probe is never pooled: it exists
    /// only to make that choice without consuming the request body the real attempt needs.
    pub async fn probe(&self) -> Result<()> {
        match tokio::time::timeout(CONNECT_TIMEOUT, dial(&self.inner)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(UpstreamError::Unreachable(message)))
                if message.contains("NoApplicationProtocol") =>
            {
                Err(UpstreamError::NoSharedAlpn {
                    origin: self.inner.origin.host_port().unwrap_or_default(),
                })
            }
            Ok(Err(err)) => Err(err),
            Err(_) => Err(UpstreamError::Timeout),
        }
    }

    /// A connector that offers **`http/1.1` alone**, on both transports.
    ///
    /// The one thing a protocol switch needs. Through `https:` it is ALPN that has to change: it is
    /// not enough to ask `client-legacy` for the HTTP/1.1 state machine, because ALPN has already
    /// agreed `h2` by then and RFC 9113 §3.1 makes speaking HTTP/1.1 over a connection that
    /// negotiated `h2` a protocol violation the origin is entitled to answer with a connection
    /// error. So the handshake must not offer `h2`, which means a second `ClientConfig` and
    /// therefore a second connector.
    ///
    /// A plaintext `protocol = "h2c"` origin has no handshake to narrow, so the same fact reaches
    /// [`dial`] instead: it gives a bare `TcpStream`, whose `Connected` impl is the empty one, so
    /// the h2 state machine is never selected.
    pub fn http1_only(origin: &Origin) -> Result<Self> {
        Self::with_alpn(origin, false)
    }

    fn with_alpn(origin: &Origin, offer_h2: bool) -> Result<Self> {
        let tls = match origin.tls() {
            Some(tls) => Some(client_config(origin, tls, offer_h2)?),
            None => None,
        };
        Ok(Self {
            inner: Arc::new(Inner {
                origin: origin.clone(),
                tls,
                offer_h2,
            }),
        })
    }
}

/// The rustls client configuration an `https:` origin is verified with.
///
/// `offer_h2` is `false` for the one connector a protocol switch uses — see
/// [`Connector::http1_only`] for why the handshake rather than the request has to change.
fn client_config(origin: &Origin, tls: &UpstreamTls, offer_h2: bool) -> Result<Arc<ClientConfig>> {
    // The provider must be installed before a `ClientConfig` exists. `volucer-http` does this for
    // the serving path, but this crate has to work when it is the only one linked — a unit test,
    // for instance. The install is idempotent and "already installed" is the state we want.
    install_crypto_provider();

    let mut roots = RootCertStore::empty();
    match &tls.ca {
        Some(path) => {
            let named = |reason: String| UpstreamError::Ca {
                path: path.display().to_string(),
                reason,
            };
            let file = std::fs::File::open(path).map_err(|source| named(source.to_string()))?;
            let mut reader = std::io::BufReader::new(file);
            let mut found = 0usize;
            for certificate in CertificateDer::pem_reader_iter(&mut reader) {
                let certificate = certificate.map_err(|source| named(source.to_string()))?;
                roots
                    .add(certificate)
                    .map_err(|source| named(source.to_string()))?;
                found += 1;
            }
            if found == 0 {
                return Err(named("the file contains no certificate".to_string()));
            }
        }
        None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    }

    let builder = ClientConfig::builder().with_root_certificates(roots);
    // A client certificate is presented only when the table names one. `with_client_auth_cert`
    // refuses a key that does not match the chain, which is a configuration mistake and belongs
    // here, at client construction, rather than as a handshake failure on the first request.
    let mut config = match (&tls.certificate, &tls.key) {
        (Some(certificate), Some(key)) => {
            let chain = read_client_chain(certificate)?;
            let key = read_client_key(key)?;
            builder
                .with_client_auth_cert(chain, key)
                .map_err(|source| UpstreamError::ClientCert {
                    path: certificate.display().to_string(),
                    reason: format!("the certificate and key were refused: {source}"),
                })?
        }
        // Half a pair names no policy: refusing it here as well as in `validate` means a
        // configuration built without validation cannot silently present no certificate.
        (Some(certificate), None) => {
            return Err(UpstreamError::ClientCert {
                path: certificate.display().to_string(),
                reason: "certificate is set but key is not; name both, or leave both out"
                    .to_string(),
            })
        }
        (None, Some(key)) => {
            return Err(UpstreamError::ClientCert {
                path: key.display().to_string(),
                reason: "key is set but certificate is not; name both, or leave both out"
                    .to_string(),
            })
        }
        (None, None) => builder.with_no_client_auth(),
    };
    // `h2` first: an origin that can multiplex should, and one that cannot picks `http/1.1`. Both
    // are offered, because offering only `h2` makes an HTTP/1.1-only origin fail the handshake
    // instead of downgrading.
    //
    // **`http2 = false` offers `http/1.1` alone**, and that is the one lever a deployment proxying
    // WebSockets has when an origin's HTTP/2 WebSocket support is unwanted or broken. A switch
    // prefers HTTP/1.1 when the origin accepts it, so the switch client offers `http/1.1` alone —
    // not offering `h2` in the first place, because RFC 9113 §3.1 makes speaking HTTP/1.1 over an
    // `h2` connection a protocol violation. `offer_h2` is the switch client's own override of the
    // same decision; an h2-only origin is reached with RFC 8441's extended `CONNECT` instead.
    config.alpn_protocols = if offer_h2 && tls.http2() {
        vec![b"h2".to_vec(), b"http/1.1".to_vec()]
    } else {
        vec![b"http/1.1".to_vec()]
    };
    // There is no `dangerous()` path here and no way to reach one: no verifier is ever installed,
    // so a chain that does not reach `roots` fails the handshake. Deliberate — see the crate docs.
    //
    // The verification *name* is checked here rather than at connect time: a typo in `sni` is a
    // configuration mistake, and a configuration mistake belongs at startup. The check is the same
    // one `hello_name` will make, asked of the resolved name so an IPv6 literal is unbracketed
    // before rustls sees it.
    let name = origin
        .verification_name()
        .ok_or_else(|| UpstreamError::InvalidOrigin {
            origin: origin.host_port().unwrap_or_default(),
            reason: "there is no name to verify the origin's certificate against".to_string(),
        })?;
    ServerName::try_from(name.clone()).map_err(|source| UpstreamError::InvalidOrigin {
        origin: name,
        reason: format!("the origin's host is not a name a certificate can carry: {source}"),
    })?;
    Ok(Arc::new(config))
}

/// Read the client certificate chain `[backends.<n>.tls].certificate` names, leaf first.
fn read_client_chain(path: &std::path::Path) -> Result<Vec<CertificateDer<'static>>> {
    let named = |reason: String| UpstreamError::ClientCert {
        path: path.display().to_string(),
        reason,
    };
    let file = std::fs::File::open(path).map_err(|source| named(source.to_string()))?;
    let mut reader = std::io::BufReader::new(file);
    let mut chain = Vec::new();
    for certificate in CertificateDer::pem_reader_iter(&mut reader) {
        let certificate = certificate.map_err(|source| named(source.to_string()))?;
        chain.push(certificate);
    }
    if chain.is_empty() {
        return Err(named("the file contains no certificate".to_string()));
    }
    Ok(chain)
}

/// Read the client private key `[backends.<n>.tls].key` names, accepting PKCS#8, PKCS#1 and SEC1.
fn read_client_key(path: &std::path::Path) -> Result<PrivateKeyDer<'static>> {
    let named = |reason: String| UpstreamError::ClientCert {
        path: path.display().to_string(),
        reason,
    };
    let file = std::fs::File::open(path).map_err(|source| named(source.to_string()))?;
    let mut reader = std::io::BufReader::new(file);
    loop {
        let Some((kind, der)) = pem::from_buf(&mut reader)
            .map_err(|source| named(format!("the PEM is malformed: {source}")))?
        else {
            return Err(named("the file contains no private key".to_string()));
        };
        let key = match kind {
            SectionKind::PrivateKey => {
                PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(der))
            }
            SectionKind::RsaPrivateKey => {
                PrivateKeyDer::Pkcs1(rustls::pki_types::PrivatePkcs1KeyDer::from(der))
            }
            SectionKind::EcPrivateKey => {
                PrivateKeyDer::Sec1(rustls::pki_types::PrivateSec1KeyDer::from(der))
            }
            // A certificate or public key in the same bundle: skip it and keep looking, so a
            // combined PEM can be pointed at for both keys.
            _ => continue,
        };
        return Ok(key);
    }
}

/// Install rustls' default crypto provider, once.
///
/// Deliberately similar to `volucer-http`'s equivalent rather than shared: this crate must not
/// depend on the listener, and the function is five lines of `OnceLock`. A second call with a
/// different provider is an error rustls reports, and this ignores it — the first install already
/// won, and re-reporting it would turn a working deployment into a failing one.
fn install_crypto_provider() {
    use std::sync::OnceLock;
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// An IO the pool can use, whatever it was built from.
///
/// Boxed rather than generic: a connector's `Response` type is fixed, and the three shapes here are
/// three different concrete types. Boxing costs one indirection per read and write on a path that
/// does a syscall per read and write anyway.
pub struct ConnIo(Box<dyn Io>);

trait Io: tokio::io::AsyncRead + tokio::io::AsyncWrite + Connection + Unpin + Send + 'static {}

impl<T> Io for T where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Connection + Unpin + Send + 'static
{
}

impl std::fmt::Debug for ConnIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ConnIo")
    }
}

impl tokio::io::AsyncRead for ConnIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for ConnIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0).poll_shutdown(cx)
    }
}

impl Connection for ConnIo {
    fn connected(&self) -> Connected {
        self.0.connected()
    }
}

impl tower_service::Service<Uri> for Connector {
    type Response = TokioIo<ConnIo>;
    type Error = UpstreamError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: Uri) -> Self::Future {
        // Nothing is read off the URI: a connector belongs to exactly one origin, which is what
        // makes the TLS name and the socket path stable across every connection it makes. The pool
        // asks with the same URI every time (`client.rs`'s `domain_as_uri`), so there is nothing to
        // vary on anyway.
        let inner = self.inner.clone();
        Box::pin(async move {
            // `timeout` rather than `select!`: the same bound, without needing `tokio`'s `macros`
            // feature for a join of exactly two futures.
            match tokio::time::timeout(CONNECT_TIMEOUT, dial(&inner)).await {
                Ok(connected) => connected.map(|io| TokioIo::new(ConnIo(io))),
                Err(_) => Err(UpstreamError::Timeout),
            }
        })
    }
}

/// Dial the origin, handshaking when it is `https:`. The result is the IO itself rather than a
/// [`ConnIo`], so the caller decides what the connection reports about its protocol.
async fn dial(inner: &Inner) -> Result<Box<dyn Io>> {
    match &inner.origin {
        Origin::Network { tls: None, .. } => {
            let stream = TcpStream::connect(host_port(&inner.origin)).await?;
            // Set once per *connection*, not per request: the pool reuses this for many requests,
            // and a small request behind Nagle's algorithm is a latency bug.
            let _ = stream.set_nodelay(true);
            // A plaintext origin's protocol is the configuration's whole answer: there is no
            // handshake to negotiate one and no upgrade a gRPC client would perform, so a claimed
            // h2c origin is spoken to in HTTP/2 `hyper` never even asks about — **except on the
            // connector a protocol switch uses**, where `offer_h2` is `false` and the bare stream's
            // empty `Connected` is exactly what a `101` needs.
            if inner.origin.speaks_h2() && inner.offer_h2 {
                return Ok(Box::new(PlainH2Io(stream)));
            }
            Ok(Box::new(stream))
        }
        Origin::Network { tls: Some(_), .. } => {
            let config = inner
                .tls
                .clone()
                .expect("a TLS origin was built with a config");
            let stream = TcpStream::connect(host_port(&inner.origin)).await?;
            let _ = stream.set_nodelay(true);

            let settings = inner.origin.tls().expect("a TLS origin has settings");
            let hello = hello_name(&inner.origin, settings)?;
            let stream = TlsConnector::from(config)
                .connect(hello, stream)
                .await
                .map_err(|source| UpstreamError::Unreachable(format!("TLS handshake: {source}")))?;

            // Read *after* the handshake: this is what makes an ALPN-negotiated HTTP/2 connection
            // actually be spoken as HTTP/2. Missing it is a hang rather than an error.
            let negotiated_h2 = {
                let (_, session) = stream.get_ref();
                session.alpn_protocol() == Some(b"h2".as_ref())
            };
            Ok(Box::new(TlsIo {
                stream,
                negotiated_h2,
            }))
        }
        #[cfg(unix)]
        Origin::Socket { path, .. } => {
            let stream = tokio::net::UnixStream::connect(path).await?;
            Ok(Box::new(UnixIo {
                stream,
                h2c: inner.origin.speaks_h2(),
            }))
        }
    }
}

fn host_port(origin: &Origin) -> String {
    // Resolved by the configuration model, so a port-less origin dials its scheme's default rather
    // than a string that happens to contain no colon.
    origin
        .host_port()
        .unwrap_or_else(|| "127.0.0.1:80".to_string())
}

/// The name the origin's certificate is verified against.
fn hello_name(origin: &Origin, tls: &UpstreamTls) -> Result<ServerName<'static>> {
    let name = origin
        .verification_name()
        .ok_or_else(|| UpstreamError::InvalidOrigin {
            origin: origin.host_port().unwrap_or_default(),
            reason: "there is no name to verify the origin's certificate against".to_string(),
        })?;
    let _ = tls;
    ServerName::try_from(name.clone()).map_err(|source| UpstreamError::InvalidOrigin {
        origin: name,
        reason: format!("it is not a name a certificate can carry: {source}"),
    })
}

/// A TLS stream, remembering what ALPN agreed.
struct TlsIo {
    stream: tokio_rustls::client::TlsStream<TcpStream>,
    negotiated_h2: bool,
}

impl tokio::io::AsyncRead for TlsIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for TlsIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl Connection for TlsIo {
    fn connected(&self) -> Connected {
        let connected = Connected::new();
        if self.negotiated_h2 {
            connected.negotiated_h2()
        } else {
            connected
        }
    }
}

/// A plaintext TCP stream that claims to speak HTTP/2.
///
/// A newtype rather than a flag on the origin read at `connected()` time, because `Connected` is
/// produced by the *IO type* and a wrapper is the only place the claim can be attached without
/// reaching back into the connector. The alternative — an `Io` impl that asks the origin — would make
/// every `poll_read` depend on configuration, which is both slower and a second place for the answer
/// to live.
///
/// Only constructed for a plaintext origin that was declared to speak h2c; the ordinary plaintext
/// origin is a bare `TcpStream`, whose own `Connected` impl is the empty one. That is deliberate: a
/// wrapper that returned `Connected::new()` for `h2c: false` would make "the configuration said HTTP/2"
/// and "this type always claims h2" indistinguishable, and the h2c test's negative case would then
/// pass for the wrong reason.
struct PlainH2Io(TcpStream);

impl tokio::io::AsyncRead for PlainH2Io {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for PlainH2Io {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl Connection for PlainH2Io {
    fn connected(&self) -> Connected {
        // The one line the whole h2c path is: measured in `tests/h2c.rs`, this is what makes
        // `hyper-util`'s client open with the HTTP/2 connection preface instead of an HTTP/1.1
        // request line.
        Connected::new().negotiated_h2()
    }
}

/// A unix socket, with the `Connected` value `hyper-util` gives that type itself.
#[cfg(unix)]
struct UnixIo {
    stream: tokio::net::UnixStream,
    /// Whether this socket was declared to speak h2c. See [`Origin::speaks_h2`].
    h2c: bool,
}

#[cfg(unix)]
impl tokio::io::AsyncRead for UnixIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

#[cfg(unix)]
impl tokio::io::AsyncWrite for UnixIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(unix)]
impl Connection for UnixIo {
    fn connected(&self) -> Connected {
        // `hyper-util`'s own impl for `tokio::net::UnixStream` returns an empty `Connected`; this is
        // the same value, spelled out because the impl reached through `ConnIo` would not be — plus
        // the one bit that makes a gRPC origin on a socket reachable at all.
        let connected = Connected::new();
        if self.h2c {
            connected.negotiated_h2()
        } else {
            connected
        }
    }
}
