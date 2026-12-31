use super::*;

/// The socket an HTTP listener bound, over either transport.
///
/// Two shapes and one accept loop: the front-end is reached at `host:port` by a client or at
/// `unix:/run/volucer.sock` by the reverse proxy it is benchmarked against, and every step after
/// `accept` — the TLS peek, the drain registry, site resolution, the static layer — is identical. A
/// second copy of that loop per transport is how a fix lands on a TCP socket and not on a unix one.
///
/// The unix arm is absent on Windows, where there is no unix socket to bind. The `Listener` config
/// type still parses the spelling, because a shared settings file has to be *readable* everywhere;
/// what changes is that `bind` refuses it here, with the message the operator needs.
///
/// `local_addr` is deliberately an `Option` rather than a sentinel: a unix socket has no port and no
/// IP, and both are read by something that must not see a fake. `sites.addresses`,
/// `redirect_to_https` and `SERVER_PORT` all derive from the local address, and a listener that
/// reported `0` would emit `https://host:0` to every client a redirect touched.
pub(super) enum BoundListener {
    Tcp(tokio::net::TcpListener),
    #[cfg(unix)]
    Unix(tokio::net::UnixListener, std::path::PathBuf),
}

impl BoundListener {
    /// Accept one connection, over whichever transport this listener bound.
    pub(super) async fn accept(&self) -> std::io::Result<Accepted> {
        match self {
            BoundListener::Tcp(listener) => listener
                .accept()
                .await
                .map(|(stream, _peer)| Accepted::from_tcp(stream)),
            #[cfg(unix)]
            BoundListener::Unix(listener, _) => listener
                .accept()
                .await
                .map(|(stream, _peer)| Accepted::from_unix(stream)),
        }
    }

    /// The port this listener answers on, when it has one.
    pub(super) fn port(&self) -> Option<u16> {
        match self {
            BoundListener::Tcp(listener) => {
                listener.local_addr().ok().map(|address| address.port())
            }
            #[cfg(unix)]
            BoundListener::Unix(..) => None,
        }
    }

    /// The local address, for a caller that asked for port 0 or wants to log where it bound.
    ///
    /// `None` for a unix socket. This is the same shape `crates/volucer-server/src/rpc.rs` uses, and
    /// for the same reason: there is no honest `SocketAddr` to return.
    pub(super) fn local_addr(&self) -> Option<SocketAddr> {
        match self {
            BoundListener::Tcp(listener) => listener.local_addr().ok(),
            #[cfg(unix)]
            BoundListener::Unix(..) => None,
        }
    }

    /// Remove the socket file, once nothing is answering on it any more.
    pub(super) fn unlink(&self) {
        #[cfg(unix)]
        if let BoundListener::Unix(_, path) = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The first byte of a TLS record header: `ContentType: handshake`.
///
/// A plaintext HTTP request cannot begin with this byte — it begins with an ASCII method letter
/// (`G` = `0x47`, `P` = `0x50`, …) — so one byte separates the two protocols unambiguously.
/// This is the same test nginx's `ssl_preread` applies.
const TLS_HANDSHAKE_BYTE: u8 = 0x16;

/// The addresses that identify one connection's client.
///
/// `socket` is the TCP peer this server accepted — the load balancer when one forwards the
/// connection — and `proxied` is the source address a PROXY protocol header supplied, when the
/// deployment enabled one. They are kept apart because they answer different questions:
/// `[server.proxy].trusted_subnets` is evaluated against `socket` (the proxy's own address), while
/// `proxied` is the client the proxy reported and the fallback when no trusted forwarded header
/// resolves an address.
#[derive(Debug, Clone, Copy)]
pub(super) struct ConnectionPeer {
    pub socket: Option<SocketAddr>,
    pub proxied: Option<SocketAddr>,
}

impl ConnectionPeer {
    /// The connection's client address: the PROXY source when present, otherwise the socket peer.
    /// The per-IP connection limit and connection-level logs use this.
    pub(super) fn client(&self) -> Option<SocketAddr> {
        self.proxied.or(self.socket)
    }

    /// The socket peer's IP, which `[server.proxy].trusted_subnets` matches.
    pub(super) fn socket_ip(&self) -> Option<std::net::IpAddr> {
        self.socket.map(|peer| peer.ip())
    }

    /// The PROXY protocol source IP, when the connection carried one.
    pub(super) fn proxied_ip(&self) -> Option<std::net::IpAddr> {
        self.proxied.map(|peer| peer.ip())
    }
}

/// Decide the protocol for one accepted connection, then serve it.
///
/// With no TLS configured this is `serve_connection` on the raw stream — no peek, no branch,
/// no TLS value constructed, which is the whole of the claim that TLS costs nothing when it is
/// off.
///
/// With TLS configured and `plain` off, every connection is a TLS handshake: a client that
/// sends cleartext gets a handshake failure, which is what a TLS-only port should do.
///
/// With `plain` on, the first byte decides. That is a **detection, not a downgrade**: a
/// connection goes down one path or the other, and a client that offers TLS and fails the
/// handshake still fails. There is no retry as cleartext.
pub(super) async fn serve_accepted(
    mut stream: Accepted,
    tls: Option<Arc<tokio_rustls::TlsAcceptor>>,
    accept_plain: bool,
    #[cfg(unix)] acme_relay: Option<Arc<std::path::PathBuf>>,
    front_end: Arc<FrontEnd>,
    local: Option<std::net::IpAddr>,
    stop: tokio_util::sync::CancellationToken,
) {
    let socket_peer = stream.peer();
    // **PROXY protocol first, before the plaintext sniff and before TLS.** The reader consumes
    // exactly the header and nothing after it, so the ClientHello or request that follows is
    // still on the stream for the acceptor or `hyper`. A connection with a missing, truncated or
    // malformed header is closed here and counted; it never reaches an acceptor.
    // PROXY protocol is a TCP-only feature: a unix-socket listener has no address to replace and
    // its local clients never send the header. Reading it there would wait out the header timeout
    // and then close every connection.
    let proxied = if front_end.limits.proxy_protocol && stream.is_tcp() {
        match read_header(&mut stream, front_end.limits.header_read_timeout).await {
            Ok(header) => header.map(|header| header.src),
            Err(err) => {
                front_end
                    .stats
                    .proxy_protocol_failures
                    .fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    peer = ?socket_peer,
                    %err,
                    "rejecting a connection: no valid PROXY protocol header"
                );
                return;
            }
        }
    } else {
        None
    };
    let peer = ConnectionPeer {
        socket: socket_peer,
        proxied,
    };
    // **The per-IP ceiling, keyed on the resolved client peer** — the PROXY source when the
    // deployment enabled the protocol, otherwise the socket peer. Admission happens here rather
    // than in the accept loop because the PROXY header is what names the client for a proxied
    // connection, and it can only be read on the connection's own task. The guard is held for
    // the rest of this function's life (dropped on return, where the accept loop's task forgets
    // the connection and decrements the global count).
    let per_ip_limit = front_end.limits.max_connections_per_ip;
    let _peer_guard = match (per_ip_limit, peer.client()) {
        (0, _) | (_, None) => None,
        (limit, Some(client)) => {
            let ip = client.ip();
            match front_end.peer_connections.acquire(ip, limit) {
                Some(guard) => Some(guard),
                None => {
                    front_end.stats.rejected.fetch_add(1, Ordering::Relaxed);
                    if front_end.stats.should_report_rejection() {
                        let seen = front_end.stats.rejected.load(Ordering::Relaxed);
                        tracing::warn!(
                            %ip,
                            refused = seen,
                            limit,
                            "refusing an HTTP connection: per-IP limit reached"
                        );
                    }
                    return;
                }
            }
        }
    };
    let Some(acceptor) = tls else {
        if let Err(err) = serve_connection(stream, front_end, peer, local, true, None, stop).await {
            tracing::debug!(peer = ?peer.client(), %err, "http connection ended");
        }
        return;
    };

    if accept_plain {
        match tokio::time::timeout(
            front_end.limits.header_read_timeout,
            stream.starts_with_tls_handshake(),
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => {
                front_end
                    .stats
                    .plaintext_on_tls_port
                    .fetch_add(1, Ordering::Relaxed);
                if let Err(err) =
                    serve_connection(stream, front_end, peer, local, true, None, stop).await
                {
                    tracing::debug!(peer = ?peer.client(), %err, "http connection ended");
                }
                return;
            }
            Err(_) => {
                front_end
                    .stats
                    .handshake_failures
                    .fetch_add(1, Ordering::Relaxed);
                tracing::debug!(peer = ?peer.client(), "tls handshake timed out before a first byte");
                return;
            }
        }
    }

    // A forked prefork worker does not own the ACME state that holds the challenge key, so an
    // `acme-tls/1` validation handshake is forwarded, byte for byte, to the challenge listener in
    // the process that does. The ClientHello is read once here — which also decides the branch —
    // and a normal connection then completes its handshake from the same accepted bytes, so a client
    // that is not a validation sees no difference.
    #[cfg(unix)]
    if let Some(relay) = acme_relay {
        serve_tls_with_relay(acceptor, stream, relay, front_end, peer, local, stop).await;
        return;
    }

    let handshake = tokio::time::timeout(
        front_end.limits.header_read_timeout,
        acceptor.accept(stream),
    )
    .await;
    match handshake {
        Ok(Ok(tls_stream)) => {
            front_end.stats.handshakes.fetch_add(1, Ordering::Relaxed);
            // The certificate the handshake verified, if the listener asked for one. Read from
            // rustls' session before the stream is handed on, so every request on this connection
            // carries the same identity.
            let client_cert = tls_stream
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certificates| certificates.first())
                .and_then(|der| crate::tls::parse_client_cert(der.as_ref()));
            // `false`: this connection is already encrypted, so a redirect would loop it.
            if let Err(err) =
                serve_connection(tls_stream, front_end, peer, local, false, client_cert, stop).await
            {
                tracing::debug!(peer = ?peer.client(), %err, "https connection ended");
            }
        }
        // A failed handshake is not an error worth propagating: it is a client that could not
        // negotiate, and it is counted so a port that nothing can connect to is visible rather
        // than silent. A timeout is the same outcome: the connection is dropped.
        Ok(Err(err)) => {
            front_end
                .stats
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(peer = ?peer.client(), %err, "tls handshake failed");
        }
        Err(_) => {
            front_end
                .stats
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(peer = ?peer.client(), "tls handshake timed out");
        }
    }
}

/// How much of a ClientHello the relay branch may buffer before it gives up.
///
/// A TLS record carrying a ClientHello is bounded by the protocol (2^14 bytes) and, even with a
/// large post-quantum key share, well under this. The cap exists so a client cannot make the worker
/// hold memory by promising a record it never finishes.
#[cfg(unix)]
const MAX_CLIENT_HELLO_BYTES: usize = 64 * 1024;

/// Accept a TLS connection, forwarding an `acme-tls/1` validation handshake to the sidecar relay.
///
/// The ClientHello is read through [`RecordingStream`], which keeps the bytes as they are consumed
/// by rustls' `Acceptor`. That serves two purposes at once: the `Accepted` holds the parsed hello,
/// so a normal connection continues from it with no second read, and the recorded bytes are exactly
/// what the relay must forward when the hello turns out to be a validation. Neither branch can
/// disturb the other: a non-challenge connection is a plain `StartHandshake::into_stream`, which is
/// the same handshake `TlsAcceptor::accept` performs.
#[cfg(unix)]
async fn serve_tls_with_relay(
    acceptor: Arc<tokio_rustls::TlsAcceptor>,
    stream: Accepted,
    relay: Arc<std::path::PathBuf>,
    front_end: Arc<FrontEnd>,
    peer: ConnectionPeer,
    local: Option<std::net::IpAddr>,
    stop: tokio_util::sync::CancellationToken,
) {
    let stream = RecordingStream::new(stream);
    let handshake = match tokio::time::timeout(
        front_end.limits.header_read_timeout,
        tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream),
    )
    .await
    {
        Ok(Ok(handshake)) => handshake,
        Ok(Err(err)) => {
            front_end
                .stats
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(peer = ?peer.client(), %err, "tls handshake failed");
            return;
        }
        Err(_) => {
            front_end
                .stats
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(peer = ?peer.client(), "tls handshake timed out");
            return;
        }
    };

    if rustls_acme::is_tls_alpn_challenge(&handshake.client_hello()) {
        let hello = handshake.io.recorded().to_vec();
        let mut client = handshake.io.into_inner();
        if let Err(err) = relay_challenge(&relay, &mut client, &hello, peer).await {
            tracing::debug!(peer = ?peer.client(), %err, "an ACME challenge handshake could not be relayed");
        }
        return;
    }

    // Unwrap the recorder before handing the stream back to rustls: the handshake's second half
    // runs on `Accepted` directly, exactly like a listener with no relay.
    let io = handshake.io.into_inner();
    let handshake = tokio_rustls::StartHandshake::from_parts(handshake.accepted, io);
    let handshake = tokio::time::timeout(
        front_end.limits.header_read_timeout,
        handshake.into_stream(Arc::clone(acceptor.config())),
    )
    .await;
    match handshake {
        Ok(Ok(tls_stream)) => {
            front_end.stats.handshakes.fetch_add(1, Ordering::Relaxed);
            // The certificate the handshake verified, if the listener asked for one. Read from
            // rustls' session before the stream is handed on, so every request on this connection
            // carries the same identity.
            let client_cert = tls_stream
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certificates| certificates.first())
                .and_then(|der| crate::tls::parse_client_cert(der.as_ref()));
            // `false`: this connection is already encrypted, so a redirect would loop it.
            if let Err(err) =
                serve_connection(tls_stream, front_end, peer, local, false, client_cert, stop).await
            {
                tracing::debug!(peer = ?peer.client(), %err, "https connection ended");
            }
        }
        Ok(Err(err)) => {
            front_end
                .stats
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(peer = ?peer.client(), %err, "tls handshake failed");
        }
        Err(_) => {
            front_end
                .stats
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(peer = ?peer.client(), "tls handshake timed out");
        }
    }
}

/// Forward a validation handshake to the sidecar, then splice the two sockets together.
///
/// The sidecar answers the challenge and closes; `copy_bidirectional` carries only the remaining
/// handshake bytes and the sidecar's answer. The worker never interprets them, which is what makes
/// the challenge key never leave the process that owns it.
#[cfg(unix)]
async fn relay_challenge(
    relay: &std::path::Path,
    client: &mut Accepted,
    hello: &[u8],
    peer: ConnectionPeer,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let mut sidecar = tokio::net::UnixStream::connect(relay).await?;
    sidecar.write_all(hello).await?;
    sidecar.flush().await?;
    tracing::debug!(peer = ?peer.client(), "relaying an ACME TLS-ALPN-01 challenge handshake");
    tokio::io::copy_bidirectional(client, &mut sidecar).await?;
    Ok(())
}

/// A transport that records every byte it hands out, up to a cap.
///
/// Used only for the ClientHello read: the handshake future reads the record through this wrapper,
/// and the recorded prefix is what a relay needs to reproduce the exchange in another process.
#[cfg(unix)]
struct RecordingStream<S> {
    inner: S,
    recorded: Vec<u8>,
}

#[cfg(unix)]
impl<S> RecordingStream<S> {
    fn new(inner: S) -> Self {
        RecordingStream {
            inner,
            recorded: Vec::new(),
        }
    }

    fn recorded(&self) -> Vec<u8> {
        self.recorded.clone()
    }

    fn into_inner(self) -> S {
        self.inner
    }
}

#[cfg(unix)]
impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for RecordingStream<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let filled = buf.filled().len();
        let state = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &state {
            let just_read = &buf.filled()[filled..];
            let room = MAX_CLIENT_HELLO_BYTES.saturating_sub(self.recorded.len());
            self.recorded
                .extend_from_slice(&just_read[..just_read.len().min(room)]);
        }
        state
    }
}

#[cfg(unix)]
impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for RecordingStream<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }
}

/// A connection the accept loop produced, over either transport.
///
/// `peer` is an `Option` because a unix socket has no peer address: the kernel reports none, and a
/// client on the same host is not reachable at an address in the sense `REMOTE_ADDR` means. `None`
/// is threaded all the way to the CGI environment rather than filled with a stand-in, because
/// `0.0.0.0` would tell an application that a request came from a host that cannot exist — the same
/// reason [`LocalAddress::port`] is absent rather than zero.
pub(super) enum Accepted {
    Tcp(tokio::net::TcpStream),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

impl Accepted {
    /// From whichever socket the listener accepted.
    pub(super) fn from_tcp(stream: tokio::net::TcpStream) -> Self {
        Accepted::Tcp(stream)
    }

    #[cfg(unix)]
    pub(super) fn from_unix(stream: tokio::net::UnixStream) -> Self {
        Accepted::Unix(stream)
    }

    /// Whether this connection arrived over TCP, the only transport PROXY protocol applies to.
    pub(super) fn is_tcp(&self) -> bool {
        match self {
            Accepted::Tcp(_) => true,
            #[cfg(unix)]
            Accepted::Unix(_) => false,
        }
    }

    /// The peer's address, when the transport has one.
    pub(super) fn peer(&self) -> Option<SocketAddr> {
        match self {
            Accepted::Tcp(stream) => stream.peer_addr().ok(),
            // A unix socket peer is unnamed, and there is no address to report. This is not a
            // failure of `peer_addr` — there is nothing to fail to read.
            #[cfg(unix)]
            Accepted::Unix(_) => None,
        }
    }

    /// The local IP this connection arrived on, for a site's `addresses` binding.
    ///
    /// `None` for a unix socket, which has no IP. A site bound to an address then matches nothing,
    /// which is the truthful answer: the connection did not arrive on an address.
    pub(super) fn local_addr_ip(&self) -> Option<std::net::IpAddr> {
        match self {
            Accepted::Tcp(stream) => stream.local_addr().ok().map(|address| address.ip()),
            #[cfg(unix)]
            Accepted::Unix(_) => None,
        }
    }

    /// `TCP_NODELAY` where there is a TCP stack to set it on.
    ///
    /// A unix socket has none, and the option is `ENOPROTOOPT` there. Called before TLS wraps the
    /// stream, which is the only point it can be: a `TlsStream` has no `set_nodelay`.
    pub(super) fn set_nodelay(&self) {
        // `match` rather than `if let`: on Windows the `Unix` arm is compiled out, so an `if let`
        // would be an irrefutable pattern there and a warning on every build.
        match self {
            Accepted::Tcp(stream) => {
                let _ = stream.set_nodelay(true);
            }
            #[cfg(unix)]
            Accepted::Unix(_) => {}
        }
    }

    /// Whether the first byte is a TLS handshake record, without consuming it.
    pub(super) async fn starts_with_tls_handshake(&self) -> bool {
        let mut first = [0u8; 1];
        match self {
            Accepted::Tcp(stream) => {
                matches!(stream.peek(&mut first).await, Ok(1) if first[0] == TLS_HANDSHAKE_BYTE)
            }
            // Refused by `Config::validate` and by `bind_listener` before a socket exists, so this is
            // unreachable — written as `false` rather than `unreachable!()` so that loosening either
            // check could never become a panic inside a connection task.
            #[cfg(unix)]
            Accepted::Unix(_) => false,
        }
    }
}

impl tokio::io::AsyncRead for Accepted {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Accepted::Tcp(stream) => std::pin::Pin::new(stream).poll_read(cx, buf),
            #[cfg(unix)]
            Accepted::Unix(stream) => std::pin::Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for Accepted {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Accepted::Tcp(stream) => std::pin::Pin::new(stream).poll_write(cx, buf),
            #[cfg(unix)]
            Accepted::Unix(stream) => std::pin::Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Accepted::Tcp(stream) => std::pin::Pin::new(stream).poll_flush(cx),
            #[cfg(unix)]
            Accepted::Unix(stream) => std::pin::Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Accepted::Tcp(stream) => std::pin::Pin::new(stream).poll_shutdown(cx),
            #[cfg(unix)]
            Accepted::Unix(stream) => std::pin::Pin::new(stream).poll_shutdown(cx),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Accepted::Tcp(stream) => stream.is_write_vectored(),
            #[cfg(unix)]
            Accepted::Unix(stream) => stream.is_write_vectored(),
        }
    }

    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Accepted::Tcp(stream) => std::pin::Pin::new(stream).poll_write_vectored(cx, bufs),
            #[cfg(unix)]
            Accepted::Unix(stream) => std::pin::Pin::new(stream).poll_write_vectored(cx, bufs),
        }
    }
}

/// Adopt one already-bound TCP listener for a forked worker.
#[cfg(unix)]
pub(in crate::listener) fn adopt_tcp_listener(
    listener: std::net::TcpListener,
) -> Result<BoundListener> {
    match listener.set_nonblocking(true) {
        Ok(()) => {}
        Err(source) => {
            return Err(HttpError::Bind {
                address: listener
                    .local_addr()
                    .map(|address| address.to_string())
                    .unwrap_or_default(),
                source,
            })
        }
    }
    let address = listener
        .local_addr()
        .map(|address| address.to_string())
        .unwrap_or_default();
    tokio::net::TcpListener::from_std(listener)
        .map(BoundListener::Tcp)
        .map_err(|source| HttpError::Bind { address, source })
}

/// Bind the endpoint a listener was configured with.
///
/// A unix path is a *file*: a path left behind by a crash makes the next bind fail with `EADDRINUSE`
/// and the restarted server could never come up, so it is unlinked first. That is safe because this
/// process is meant to be the only listener on that path — a live server holds the socket, and the
/// bind fails rather than two processes sharing one address.
///
/// TLS and HTTP/3 refuse `unix:` before this is reached, in `Config::validate`: neither has a
/// meaningful unix-socket story here, and refusing in the configuration is what keeps `volucer check`
/// honest.
/// Bind the listener, with `SO_REUSEPORT` when asked and when the platform has it.
pub(super) async fn bind_listener_with(address: &str, reuse_port: bool) -> Result<BoundListener> {
    let parsed =
        volucer_core::config::parse_listener(address).map_err(|reason| HttpError::Bind {
            address: address.to_string(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, reason),
        })?;
    match parsed {
        volucer_core::config::Listener::Tcp(socket) if reuse_port => {
            bind_tcp_reuse(address, socket).await
        }
        volucer_core::config::Listener::Tcp(socket) => tokio::net::TcpListener::bind(socket)
            .await
            .map(BoundListener::Tcp)
            .map_err(|source| HttpError::Bind {
                address: address.to_string(),
                source,
            }),
        volucer_core::config::Listener::Unix(path) => bind_unix_listener(address, &path).await,
    }
}

/// Bind one TCP socket with `SO_REUSEPORT` set before `bind`, so several listeners in one process
/// can accept on the same address.
///
/// `set_reuseport` is only available on unix platforms that have the option; elsewhere this is
/// the plain bind (and the caller's multi-runtime path is compiled out).
pub(super) async fn bind_tcp_reuse(address: &str, socket: SocketAddr) -> Result<BoundListener> {
    let bind_err = |source: std::io::Error| HttpError::Bind {
        address: address.to_string(),
        source,
    };
    let tcp = if socket.is_ipv4() {
        tokio::net::TcpSocket::new_v4()
    } else {
        tokio::net::TcpSocket::new_v6()
    }
    .map_err(bind_err)?;
    tcp.set_reuseaddr(true).map_err(bind_err)?;
    #[cfg(all(
        unix,
        not(any(
            target_os = "solaris",
            target_os = "illumos",
            target_os = "cygwin",
            target_os = "nuttx"
        ))
    ))]
    tcp.set_reuseport(true).map_err(bind_err)?;
    tcp.bind(socket).map_err(bind_err)?;
    tcp.listen(1024).map(BoundListener::Tcp).map_err(bind_err)
}

/// [`bind_tcp_reuse`] for an address already resolved to a socket — used by the additional
/// listeners that join the first one on the same port.
#[cfg(all(
    unix,
    not(any(
        target_os = "solaris",
        target_os = "illumos",
        target_os = "cygwin",
        target_os = "nuttx"
    ))
))]
pub(super) async fn bind_reuse_socket(address: &str, socket: SocketAddr) -> Result<BoundListener> {
    bind_tcp_reuse(address, socket).await
}
#[cfg(unix)]
pub(super) async fn bind_unix_listener(
    address: &str,
    path: &std::path::Path,
) -> Result<BoundListener> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(HttpError::Bind {
                address: address.to_string(),
                source,
            })
        }
    }
    // The kernel truncates a longer `sun_path` rather than failing, which would bind a path nobody
    // asked for — so the bound path and the written one would differ and the difference would be
    // invisible.
    let length = path.as_os_str().len();
    if length > volucer_core::config::UNIX_SOCKET_PATH_MAX {
        return Err(HttpError::Bind {
            address: address.to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "this path is {length} bytes and the platform allows at most {}",
                    volucer_core::config::UNIX_SOCKET_PATH_MAX
                ),
            ),
        });
    }
    tokio::net::UnixListener::bind(path)
        .map(|listener| BoundListener::Unix(listener, path.to_path_buf()))
        .map_err(|source| HttpError::Bind {
            address: address.to_string(),
            source,
        })
}

/// Refuse a unix socket on a platform that has none, naming the alternative.
#[cfg(not(unix))]
async fn bind_unix_listener(address: &str, path: &std::path::Path) -> Result<BoundListener> {
    let _ = path;
    Err(HttpError::Bind {
        address: address.to_string(),
        source: std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unix sockets are not available on this platform; use a loopback address such as \
             127.0.0.1:8080",
        ),
    })
}

/// A transport wrapper that fails a write (or flush) that makes no progress within `timeout`.
///
/// **Progress, not total size.** A long download or an SSE stream that the client is reading keeps
/// completing writes, and each one clears the timer, so it is never cut off however long it lasts.
/// A client that stops reading fills the kernel send buffer and leaves the next write `Pending` —
/// that is the wait this bounds. Nothing being written means no timer runs at all, so an idle
/// keep-alive connection or a response that has not started yet is unaffected.
///
/// The timeout is enforced here rather than through socket options because a socket write timeout
/// is not portable and, on the platforms that have one, applies to the whole send buffer rather
/// than to a single stalled poll. Wrapping the stream under `hyper`'s `TokioIo` means every write
/// the connection makes is covered: HTTP/1 framing and response bodies alike.
pub(super) struct TimeoutIo<S> {
    inner: S,
    timeout: Duration,
    /// The sleep for the write currently waiting on the socket. Armed on the first `Pending` poll
    /// of a write or flush, cleared whenever one completes.
    sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
}

impl<S> TimeoutIo<S> {
    pub(super) fn new(inner: S, timeout: Duration) -> Self {
        TimeoutIo {
            inner,
            timeout,
            sleep: None,
        }
    }

    /// Arm the timer if a write is still waiting and report whether it has expired.
    ///
    /// `None` means the caller returns `Pending`; `Some(error)` means the timeout fired and the
    /// write must fail with `TimedOut`.
    fn stalled(&mut self, cx: &mut std::task::Context<'_>) -> Option<std::io::Error> {
        let timeout = self.timeout;
        let sleep = self
            .sleep
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        match std::future::Future::poll(sleep.as_mut(), cx) {
            std::task::Poll::Pending => None,
            std::task::Poll::Ready(()) => {
                self.sleep = None;
                Some(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("a write to the client made no progress for {timeout:?}"),
                ))
            }
        }
    }
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for TimeoutIo<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for TimeoutIo<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.as_mut().get_mut();
        match std::pin::Pin::new(&mut this.inner).poll_write(cx, buf) {
            std::task::Poll::Ready(result) => {
                this.sleep = None;
                std::task::Poll::Ready(result)
            }
            std::task::Poll::Pending => match this.stalled(cx) {
                Some(err) => std::task::Poll::Ready(Err(err)),
                None => std::task::Poll::Pending,
            },
        }
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.as_mut().get_mut();
        match std::pin::Pin::new(&mut this.inner).poll_flush(cx) {
            std::task::Poll::Ready(result) => {
                this.sleep = None;
                std::task::Poll::Ready(result)
            }
            std::task::Poll::Pending => match this.stalled(cx) {
                Some(err) => std::task::Poll::Ready(Err(err)),
                None => std::task::Poll::Pending,
            },
        }
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.as_mut().get_mut();
        match std::pin::Pin::new(&mut this.inner).poll_write_vectored(cx, bufs) {
            std::task::Poll::Ready(result) => {
                this.sleep = None;
                std::task::Poll::Ready(result)
            }
            std::task::Poll::Pending => match this.stalled(cx) {
                Some(err) => std::task::Poll::Ready(Err(err)),
                None => std::task::Poll::Pending,
            },
        }
    }
}

/// Serve every request on one connection until it closes.
///
/// Generic over the stream so that one code path serves both protocols. The TLS handshake is
/// the caller's business: by the time a stream arrives here it is already decrypted (or was
/// never encrypted), and everything below — the request loop, dispatch, site resolution, the
/// static layer — is identical. `hyper`'s auto-detection still picks HTTP/2 from the ALPN
/// result, which it reads off the `TlsStream` through the `TokioIo` wrapper.
async fn serve_connection<S>(
    stream: S,
    front_end: Arc<FrontEnd>,
    peer: ConnectionPeer,
    local: Option<std::net::IpAddr>,
    cleartext: bool,
    // The client certificate the TLS handshake verified, when the listener asked for one. Every
    // request on the connection carries it as an extension; `None` on a plaintext connection.
    client_cert: Option<volucer_worker::message::ClientCert>,
    stop: tokio_util::sync::CancellationToken,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // The peer address as the client's, which is the answer whenever no trust list is configured —
    // and the answer for a peer that is not on the list, whatever the list says. Only the IP is kept
    // and not the port: the policy is about the *host*, and the client's port is not sent to the
    // backend at all, so a `REMOTE_PORT` that was really the proxy's is a reader this deliberately
    // does not create.
    //
    // `None` on a unix socket: there is no peer address, so there is no address to trust and no
    // header to read — the policy resolves to itself, and "itself" does not exist. That is the
    // honest answer, and it is why the value travels as an `Option` all the way to the CGI
    // environment instead of being defaulted to a loopback address an application would believe.
    let socket_peer_ip = peer.socket_ip();
    let proxied_peer_ip = peer.proxied_ip();
    // Read before `front_end` moves into the service closure below: the connection's protocol and
    // IO settings are applied to the builder and the stream after the service is built.
    let limits = front_end.limits;
    // **The switch, if this connection grants one.** Set by the service closure while answering and
    // read after the connection future resolves — which is exactly one `101` per connection, since
    // `hyper` finishes framing the connection when it writes one.
    //
    // A `Mutex` rather than an `Arc<AtomicBool>`-plus-storage because there are exactly two accesses
    // on one task and the value is not `Copy`. Contention is impossible: the closure runs on this
    // task's own poll and the read is after the future has completed.
    let switched: Arc<std::sync::Mutex<Option<Tunnel>>> = Arc::new(std::sync::Mutex::new(None));
    let switched_for_service = Arc::clone(&switched);
    // A handle of its own: `front_end` is moved into the service closure below, and the splice needs
    // the stats, the shutdown token and the registry after the connection future has finished.
    let front_end_for_splice = Arc::clone(&front_end);
    let service = service_fn(move |mut request: Request<Incoming>| {
        let front_end = Arc::clone(&front_end);
        // Cloned per request because the closure is `Fn`: it runs once per request on a keep-alive
        // connection, so a captured `Arc` moved out on the first call would not compile — and the
        // clone is a refcount bump.
        let switched = Arc::clone(&switched_for_service);
        let client_cert = client_cert.clone();
        // Infallible because a failure is turned into an error page, not
        // propagated: a 502 the client can read beats a dropped connection.
        async move {
            // The handshake's client certificate, when there was one, travels as a request
            // extension from here to the CGI environment and the worker head.
            if let Some(cert) = client_cert {
                request.extensions_mut().insert(cert);
            }
            // **Resolved here, once, from the request's own headers.** Two readers depend on the
            // answer — `REMOTE_ADDR` for the backend and the access log's `peer` — and resolving them
            // separately is how the two come to disagree, which is a log that contradicts what the
            // application was told. It is inside the closure rather than outside because the headers
            // are what it reads.
            //
            // `Option`: a unix socket has no peer address, so there is nothing to trust and no
            // forwarded header this server may believe. The policy is only consulted when there is a
            // peer to consult it about — which is the same answer it would give for an untrusted
            // peer, arrived at without pretending an address exists.
            let resolved = socket_peer_ip.map(|socket_peer_ip| {
                front_end.client_ip.resolve(
                    socket_peer_ip,
                    proxied_peer_ip,
                    &HttpHeaders(request.headers()),
                )
            });
            // The one place this transport's body is named. `hyper`'s server accepts any body
            // type, so `Incoming` reaching `handle` would have been fine too — it is wrapped so
            // that the request path below has exactly one body type to be written against.
            //
            // **The upgrade half is taken out before the body is replaced.** `OnUpgrade` is a
            // request extension and `.map()` discards the extensions along with the type, so a
            // switch whose half was left in place would arrive at `prepare` with nothing to
            // complete. `hyper` inserts it only for a request that set `Connection: upgrade`, so
            // this is `None` for every ordinary one and costs a map lookup.
            let upgrade = request.extensions().get::<OnUpgrade>().cloned();
            let request = request.map(Payload::Streamed);
            let mut response =
                handle(request, front_end, resolved, local, cleartext, upgrade).await;
            // **Taken out of the response here rather than in `handle`**, so the extension never
            // travels on a response the client sees and the ordering is explicit: the closure
            // answers, the connection future finishes writing the `101`, then this task splices.
            if let Some(tunnel) = response.extensions_mut().remove::<Tunnel>() {
                *switched
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(tunnel);
            }
            Ok::<_, Infallible>(response)
        }
    });
    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    // **The date is written by volucer, not by hyper.** `hyper` calls `T::update_date()` on every
    // poll of the connection future, and its implementation reads `SystemTime::now()` each time —
    // six or so clock reads per request on a machine where a clock read lands in the kernel.
    // `auto_date_header(false)` stops hyper *writing* the header but not that unconditional
    // `update_date()` call (2% of this front-end's CPU in perf), so the header is written by
    // `handle_over` from a value refreshed once a second.
    builder.http1().auto_date_header(false);
    builder.http2().auto_date_header(false);
    // **HTTP/1's bound covers every wait for a request head, not only the first.** `hyper` arms
    // `header_read_timeout` whenever it is waiting for the next head (`poll_read_head`), which is
    // the state a keep-alive connection sits in between requests — so a partial header *and* an
    // idle keep-alive connection are both closed after the configured interval. (An earlier comment
    // here said an idle keep-alive connection was bounded by `max_connections` instead; that was
    // wrong: `max_connections` bounds how many sit idle, not how long.)
    //
    // The timer is not decoration: once any deadline is configured `hyper` panics with "no timer"
    // rather than silently not applying it, so the timer is what makes the timeout real.
    builder
        .http1()
        .timer(volucer_upstream::fast_timer::timer())
        .keep_alive(true)
        .header_read_timeout(Some(limits.header_read_timeout));
    // **HTTP/2 has no header-read timeout; its liveness check is a PING.** After
    // `http2_keepalive_interval` with no frame from the client the server pings it, and closes the
    // connection when no acknowledgement arrives within `http2_keepalive_timeout`. The sleep lives
    // on the h2 builder's own timer — `http1().timer(...)` does not configure it. An interval of
    // `None` (configuration `0`) disables the pings, which is what this server did before the keys
    // existed.
    builder
        .http2()
        .timer(volucer_upstream::fast_timer::timer())
        .keep_alive_interval(limits.http2_keepalive_interval)
        .keep_alive_timeout(limits.http2_keepalive_timeout);

    // **RFC 8441: an HTTP/2 client may ask for a WebSocket with `CONNECT` and `:protocol`.** One
    // builder call is the whole of the server's consent ? it makes the connection advertise
    // `SETTINGS_ENABLE_CONNECT_PROTOCOL`, which is what tells a client the extended form is on
    // offer. Without it a browser that supports RFC 8441 would not even try.
    //
    // The handshake itself is unchanged: `hyper` resolves a granted `CONNECT` into the same
    // `OnUpgrade` a `101` produces, so `websocket_upgrade` and the frame loop serve it with no branch
    // of their own. Only the *status* differs ? an h2 switch is a `200`, because RFC 8441 ?4 defines
    // it that way, and `101` has no meaning in HTTP/2.
    builder.http2().enable_connect_protocol();

    // **`serve_connection_with_upgrades`, not `serve_connection`.** A protocol switch is completed
    // by `hyper` handing the raw IO back through `OnUpgrade`, and only the upgrade-capable future
    // drives that: plain `serve_connection` sees a `101` and ends the connection without resolving
    // the half the caller is waiting on. It is the same gap this crate's docs record for `h2c`,
    // and the reason the offer is now accepted for a switch rather than ignored.
    //
    // Everything else is unchanged — keep-alive, the header timeout and the drain all apply, and
    // `graceful_shutdown` exists on both connection types.
    //
    // The send timeout wraps the stream **under `TokioIo`**, so `hyper` still sees the same IO
    // traits and the timer applies to every write the connection makes, HTTP/1 framing bytes and
    // response bodies alike.
    let stream = TimeoutIo::new(stream, limits.send_timeout);
    let mut connection =
        std::pin::pin!(builder.serve_connection_with_upgrades(TokioIo::new(stream), service));

    // **The drain, from the inside.** This future is owned by this task, so the graceful shutdown
    // can only be initiated here — that is why the registry hands out a token rather than cancelling
    // the connection from outside. `select!` is the whole mechanism: whichever finishes first ends
    // the connection, and the loop exits normally either way.
    //
    // `graceful_shutdown` stops the connection accepting *new* requests and lets the one already
    // in flight write its entire response. Without this the token would only be a way to notice the
    // stop, and the response would still be cut — which is the bug this exists to fix.
    let outcome = {
        let shutdown = &mut connection;
        tokio::select! {
            biased;
            () = stop.cancelled() => {
                shutdown.as_mut().graceful_shutdown();
                // Polled to completion *after* asking: a connection whose in-flight response is
                // already finished resolves on the next poll, and one that is mid-write runs until
                // the write completes. The outer drain deadline is what bounds this, because the
                // runtime is dropped when it expires.
                shutdown.await
            }
            outcome = shutdown.as_mut() => outcome,
        }
    };

    outcome.map_err(|source| HttpError::BadGateway(format!("connection failed: {source}")))?;

    // **The splice runs here, after the connection future, and that placement is the accounting.**
    // A granted switch resolves `connection` the moment the `101` is written, so this is the
    // earliest point the two halves can be joined — and because `serve_connection` is the future
    // the accept loop owns, awaiting the tunnel *here* is what keeps the connection's slot
    // (`stats.connections`, the registry entry, one unit of `max_connections`) for its whole life.
    //
    // A tunnel is one connection, not one per frame, which is the property a deployment's capacity
    // plan depends on: 512 by default bounds sockets rather than messages.
    let switched = switched
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(tunnel) = switched {
        let front_end = &front_end_for_splice;
        front_end
            .stats
            .websocket_upgrades
            .fetch_add(1, Ordering::Relaxed);
        splice(
            tunnel,
            front_end.shutdown_token(),
            Arc::clone(&front_end.stats),
        )
        .await;
    }

    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_tcp_transport_accepts_a_proxy_header() {
        let (unix, _other) = tokio::net::UnixStream::pair().expect("a unix socket pair");
        assert!(!Accepted::from_unix(unix).is_tcp());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let client = tokio::spawn(async move { tokio::net::TcpStream::connect(address).await });
        let (stream, _) = listener.accept().await.expect("accept");
        assert!(Accepted::from_tcp(stream).is_tcp());
        let _ = client.await;
    }
}
