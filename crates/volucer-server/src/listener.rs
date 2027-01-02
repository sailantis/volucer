//! The listener loop: accept connections, serve requests, dispatch to backends.
//!
//! Deliberately thread-per-connection on blocking sockets rather than an async
//! runtime. The reason is the backend, not the front-end: `php-cgi` processes
//! requests sequentially and a slot serves one request at a time, so the
//! concurrency ceiling is the number of slots. Threads map onto that directly,
//! keep the code readable, and avoid an executor in a program whose real work is
//! process supervision.
//!
//! The dispatcher is shared without a lock of its own: each backend slot
//! synchronises internally, so a request to one worker does not hold up a
//! request to another. That is what makes `workers` mean parallelism as well as
//! recycling, and it is the change this comment used to say would be needed here
//! once the worker pool landed.
//!
//! Thread-per-connection is deliberate. Threads map onto the number of backend
//! slots directly, keep the code readable, and avoid an executor in a program
//! whose real work is process supervision.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use volucer_core::sites::Sites;
use volucer_observe::access_log::Record;
use volucer_observe::{Observability, RequestContext};
use volucer_watch::{Registry, Reloaded, SharedState, Swappable};

use crate::dispatch::Dispatcher;
use crate::error::{Result, ServerError};
use crate::frontend::fastcgi::{self, ServerErrorKind};

/// How long an idle keep-alive connection may sit before it is closed.
///
/// Without this a keep-alive connection from nginx would occupy a thread for
/// ever, and enough of them would exhaust the process's threads.
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(15);

/// How much of a request to read ahead of the codec.
///
/// A front-end sends the environment in records of up to `MAX_CONTENT_LEN`, but the common case
/// is a handful of small ones, and the codec asks for each record's header and content
/// separately. This is sized so an ordinary environment arrives in one fill; a larger one costs
/// one read per buffer rather than one per field.
const READ_BUFFER_LEN: usize = 8 * 1024;

/// Limits on concurrent connections, so a misbehaving client cannot make the
/// process allocate unboundedly many threads.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_connections: usize,
    /// The largest request body this listener will buffer.
    ///
    /// **Here rather than only on the HTTP listener**, which is the defect this field fixes:
    /// `read_next` used to extend a `Vec` for as long as `STDIN` records arrived, so a request
    /// arriving over FastCGI had no bound at all and the only thing limiting it was nginx's
    /// `client_max_body_size` on somebody else's configuration. The two front-ends now read the
    /// same `server.max_body_bytes`.
    pub max_body_bytes: usize,
    /// How many bytes of a backend's response may be buffered before it is relayed instead.
    ///
    /// **The other half of the same decision the HTTP front-end makes**, and it has to be here for
    /// the same reason `max_body_bytes` is: a deployment behind nginx almost never has
    /// `[server.http]` at all, so a threshold that only the HTTP listener honoured would leave the
    /// common deployment buffering every large response. FastCGI's framing makes the relay cheap —
    /// each arriving record becomes one `STDOUT` record — which is why this is a threshold on the
    /// bytes rather than on anything protocol-shaped.
    ///
    /// `0` means never relay.
    pub max_stream_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_connections: 512,
            // Through the one constant the HTTP front-end's `HttpLimits::default()` also uses, so
            // "the default" is a single number rather than two that agree today.
            max_body_bytes: volucer_core::config::DEFAULT_MAX_BODY_BYTES,
            max_stream_bytes: volucer_core::config::DEFAULT_STREAM_THRESHOLD_BYTES,
        }
    }
}

/// What the listener reports about its own behaviour.
#[derive(Debug, Default)]
pub struct Stats {
    pub connections: AtomicUsize,
    pub requests: AtomicUsize,
    pub rejected: AtomicUsize,
    pub failed: AtomicUsize,
}

/// Decrements the active-connection count when the handler thread ends.
struct ActiveConnection(Arc<AtomicUsize>);

impl Drop for ActiveConnection {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Stats {
    fn snapshot(&self) -> (usize, usize, usize, usize) {
        (
            self.connections.load(Ordering::Relaxed),
            self.requests.load(Ordering::Relaxed),
            self.rejected.load(Ordering::Relaxed),
            self.failed.load(Ordering::Relaxed),
        )
    }
}

/// A running FastCGI listener.
pub struct FastCgiListener {
    /// The endpoint as configured, for the startup line.
    ///
    /// Kept as a string rather than derived from the bound socket, because a unix path has no
    /// `SocketAddr` to derive it from — and a listener that reported `0.0.0.0:0` instead of the
    /// socket it actually bound would be a startup line an operator cannot match to their file.
    address: String,
    listener: Bound,
    dispatcher: Arc<Dispatcher>,
    /// The site table, shared with the HTTP front-end, so a reload moves both.
    ///
    /// Site selection behind nginx can only change the *backend*: nginx resolved
    /// `SCRIPT_FILENAME` before forwarding and the params are relayed verbatim, so the document
    /// root is already settled. That is still the difference between one pool and another — and
    /// it is why this must move with the HTTP listener rather than beside it. A reload that
    /// reached only one front-end took effect on one protocol, which reads as the other one being
    /// right and is invisible to any test that exercises a single front-end.
    sites: SharedState,
    /// The process's one registry, so this listener is reachable by a reload.
    ///
    /// Held rather than derived from `sites` because a reload has to rebuild the *derived* state of
    /// every front-end, and this listener resolves its site per request. Keeping the registry here
    /// is what lets `serve` hold one place that a trigger applies through.
    registry: Arc<Registry>,
    /// This listener's snapshot, so a reload reaches the tables it derived rather than only the
    /// site table itself.
    ///
    /// **Its own `Swappable` rather than a shared one**, for the reason the HTTP listener has one:
    /// the snapshot carries the error pages, and a page chosen for a request must come from the
    /// same generation the site did. Registered with the registry, so a `SIGHUP` moves it exactly
    /// like the HTTP front-ends' — before this, the only per-generation table this front-end had
    /// was the site table itself, which is why `[server.error_pages]` was silently inert behind
    /// nginx.
    state: Arc<Swappable<Reloaded>>,
    shutdown: Arc<AtomicBool>,
    stats: Arc<Stats>,
    /// Connections currently being served, decremented when each handler thread ends.
    active: Arc<AtomicUsize>,
    limits: Limits,
    /// Request identity and the access log, shared with the HTTP front-end.
    ///
    /// One `Arc` for the process rather than one per listener: a deployment behind nginx runs both
    /// front-ends, and two access logs would mean one application's requests appear in two files
    /// depending on which front-end received them. Defaults to disabled so every existing caller
    /// and test is unchanged — the "off by default costs nothing" rule, made structural.
    observe: Arc<volucer_observe::Observability>,
    /// The rate limit, when the deployment asked for one.
    ///
    /// The **same cell the HTTP front-end holds**, so a client's allowance does not depend on which
    /// protocol received its request *and* a reload that replaces the policy moves both. `None` when
    /// no `[server.rate_limit]` table exists, so an unconfigured deployment's request path does one
    /// pointer read and no work.
    rate_limit: Option<Arc<volucer_watch::RateLimitCell>>,
    /// Which client addresses may reach this server at all, when the deployment asked for a list.
    ///
    /// The **same cell both front-ends hold**, so a client refused over HTTP is refused here too. It
    /// is `Option` for the same reason `rate_limit` is: a caller that built a listener by hand has
    /// no list, and `None` costs one `Option` check per request rather than a cell load.
    access: Option<Arc<volucer_watch::AccessCell>>,
    /// Which peer may assert a client address, and through which headers.
    ///
    /// **The defect this field closes, found while answering a review comment.** This listener held
    /// `rate_limit` and `access` but no policy, so `[server.proxy]` was never consulted on the
    /// FastCGI path at all — grep for `client_ip` in this crate returned nothing. Two consequences
    /// followed, and neither is visible from a test that exercises one front-end:
    ///
    /// - `REMOTE_ADDR` reached a `worker` as whatever the front-end wrote, which behind nginx is
    ///   nginx's `$remote_addr` and is right — but for volucer's *own* worker backend, reached
    ///   directly, it was the socket peer, so a `[server.proxy]` table naming the real proxy was
    ///   silently inert.
    /// - `X-Forwarded-For` reached a worker as the client's claim with nothing after it, because this
    ///   path never wrote one. A `worker` behind nginx and an `upstream` behind nginx therefore
    ///   disagreed about who the client was, which is the divergence the phase exists to remove.
    ///
    /// Off by default and shared with the HTTP front-end, so one `[server.proxy]` table now covers
    /// both and a deployment cannot get two different answers for "who visited".
    client_ip: Arc<volucer_core::ClientIpPolicy>,
    /// The names a client may not assert, resolved per backend once at bind time.
    ///
    /// **Not inherited from `[server.proxy]` alone**, unlike the HTTP front-end's use of it: the
    /// FastCGI path receives an already-resolved `REMOTE_ADDR` from nginx, so the only thing this
    /// list does here is honour a backend's own `strip_headers` — a CDN header a client can send to
    /// nginx is exactly as forged when it reaches a worker.
    stripped_headers: Arc<std::collections::BTreeMap<String, Vec<String>>>,
    /// Forward-auth clients, one per `[forward_auth]` policy, built on first use.
    forward_auth: Arc<crate::forward_auth::ForwardAuthPool>,
}

impl FastCgiListener {
    /// Bind a listener.
    ///
    /// Binding happens here rather than inside `run`, so a port conflict is
    /// reported before any backend is started.
    ///
    /// The dispatcher arrives as an `Arc` because it is shared: the HTTP
    /// front-end serves the same backends, so there is one set of processes
    /// behind one routing decision, whichever protocol a request arrived on. It
    /// needs no lock because each backend synchronises internally.
    ///
    /// A listener on its own gets a registry of its own, so that a reload still
    /// has something to apply through.
    pub fn bind(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        sites: Arc<Sites>,
        limits: Limits,
    ) -> Result<Self> {
        let registry = Arc::new(Registry::new(SharedState::new((*sites).clone())));
        Self::bind_registered(address, dispatcher, registry, limits)
    }

    /// [`FastCgiListener::bind`], around the process's one registry.
    ///
    /// The two-listener case, and the only way `serve` can give both front-ends one table. A
    /// listener that built its own would be the one still serving the old configuration after a
    /// reload, which reads as the *other* front-end being right and is invisible to any test that
    /// exercises one protocol — so this parameter prevents the defect rather than documenting it.
    ///
    /// The registry is taken rather than a bare table because a FastCGI listener needs the table
    /// *and* the reload path that moves it; passing only the table is how a reload came to reach
    /// this listener's data but not its configuration.
    pub fn bind_registered(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        registry: Arc<Registry>,
        limits: Limits,
    ) -> Result<Self> {
        let listener = bind(address)?;
        listener.set_nonblocking(true).map_err(ServerError::Io)?;
        // This listener's snapshot, built before it is registered so the first request already has
        // one — and registered here rather than by a builder, because a reload has to reach it the
        // same way it reaches an HTTP listener's. The pages start empty: `with_error_pages`
        // installs them through `replace`, which every registration already points at.
        let state = Arc::new(Swappable::new(Reloaded::from_sites(
            registry.shared().sites(),
            None,
            dispatcher.grpc_grants(),
            std::collections::BTreeMap::new(),
        )));
        registry.register(volucer_watch::RegisteredFrontEnd::new(
            Arc::clone(&state),
            listener.local_addr().map(|address| address.port()),
        ));

        Ok(FastCgiListener {
            address: address.to_string(),
            listener,
            dispatcher,
            sites: registry.shared().clone(),
            registry,
            state,
            shutdown: Arc::new(AtomicBool::new(false)),
            stats: Arc::new(Stats::default()),
            active: Arc::new(AtomicUsize::new(0)),
            limits,
            observe: Arc::new(volucer_observe::Observability::disabled()),
            rate_limit: None,
            access: None,
            client_ip: Arc::new(volucer_core::ClientIpPolicy::off()),
            stripped_headers: Arc::new(std::collections::BTreeMap::new()),
            forward_auth: Arc::new(crate::forward_auth::ForwardAuthPool::new()),
        })
    }

    /// The same listener with the per-backend header-removal lists.
    ///
    /// Builder-shaped like the others, and taken as the dispatcher's own map rather than rebuilt: a
    /// list that disagreed with the one the HTTP path applies would be a header stripped on one
    /// protocol and not the other.
    #[must_use]
    pub fn with_stripped_headers(
        mut self,
        stripped: Arc<std::collections::BTreeMap<String, Vec<String>>>,
    ) -> Self {
        self.stripped_headers = stripped;
        self
    }

    /// The same listener with a client-address policy.
    ///
    /// Builder-shaped for the same reason [`FastCgiListener::with_rate_limit`] is, and it takes the
    /// `Arc` the HTTP listener was given rather than building one: two policies would be two answers
    /// to "who visited" for one deployment, and the one an operator would find in their log would
    /// depend on which front-end answered.
    #[must_use]
    pub fn with_client_ip(mut self, client_ip: Arc<volucer_core::ClientIpPolicy>) -> Self {
        self.client_ip = client_ip;
        self
    }

    /// The same listener with request identity and an access log.
    ///
    /// A builder rather than another argument on [`FastCgiListener::bind_registered`], because the
    /// observability handle is a process-wide thing that only `serve` has: every existing caller
    /// and every test constructs a listener without one, and those must keep compiling and keep
    /// costing nothing.
    #[must_use]
    pub fn with_observability(mut self, observe: Arc<volucer_observe::Observability>) -> Self {
        self.observe = observe;
        self
    }

    /// The same listener with a rate limit.
    ///
    /// Builder-shaped for the same reason [`FastCgiListener::with_observability`] is, and it takes
    /// the `Arc` the HTTP listener was given rather than building one: two policies would be two
    /// allowances for one client.
    #[must_use]
    pub fn with_rate_limit(mut self, rate_limit: Arc<volucer_watch::RateLimitCell>) -> Self {
        self.rate_limit = Some(rate_limit);
        self
    }

    /// The same listener with an access list.
    ///
    /// Builder-shaped for the same reason [`FastCgiListener::with_rate_limit`] is, and it takes the
    /// cell the HTTP listener was given: two cells would be two lists, and a client refused on one
    /// protocol would be served on the other.
    #[must_use]
    pub fn with_access(mut self, access: Arc<volucer_watch::AccessCell>) -> Self {
        self.access = Some(access);
        self
    }

    /// The same listener with the deployment's error pages.
    ///
    /// The tables `serve` resolved, per site and already expanded — so a `404` this front-end
    /// answers carries the page the deployment wrote for it, instead of the `volucer: …` line that
    /// was the only thing an nginx deployment could ever produce. Builder-shaped for the reason the
    /// other two are: a listener a test binds has no pages, and must keep compiling without saying
    /// so.
    #[must_use]
    pub fn with_error_pages(
        self,
        pages: std::collections::BTreeMap<
            String,
            std::collections::BTreeMap<u16, std::path::PathBuf>,
        >,
    ) -> Self {
        // Rebuilt from the live site table through the same constructor a reload uses, so the
        // first generation and every later one resolve a site and its pages identically.
        let next = Reloaded::from_sites(
            self.registry.shared().sites(),
            None,
            self.dispatcher.grpc_grants(),
            pages,
        );
        let _previous = self.state.replace(next);
        self
    }

    /// The site table this listener serves from, shared with every other front-end.
    ///
    /// A clone of the handle rather than of the table, so replacing through it moves all of them.
    pub fn shared_state(&self) -> SharedState {
        self.sites.clone()
    }

    /// The process's one registry, which a reload applies through.
    pub fn registry(&self) -> Arc<Registry> {
        Arc::clone(&self.registry)
    }

    /// A handle that replaces what this listener is serving, without a restart.
    ///
    /// The process's registry, and that is the point: both front-ends hold one, so replacing
    /// through it moves both. There is deliberately no per-listener reload path, because
    /// per-listener is the bug.
    pub fn reload_handle(&self) -> Arc<Registry> {
        Arc::clone(&self.registry)
    }

    /// The address actually bound, which matters when port 0 was requested.
    ///
    /// `None` for a unix socket, which has no address to report — the caller's configured string
    /// is the answer there, and inventing `0.0.0.0:0` would print a port that does not exist.
    pub fn local_addr(&self) -> Option<std::net::SocketAddr> {
        self.listener.local_addr()
    }

    /// The endpoint as configured, which is what a unix socket has in place of an address.
    pub fn configured_address(&self) -> &str {
        &self.address
    }

    /// A handle that stops the listener from another thread.
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle {
            flag: Arc::clone(&self.shutdown),
        }
    }

    /// Statistics, for logging.
    pub fn stats(&self) -> Arc<Stats> {
        Arc::clone(&self.stats)
    }

    /// Accept and serve connections until [`ShutdownHandle::shutdown`] is called.
    pub fn run(self) -> Result<()> {
        // A read timeout on the listener would break accept; instead the flag is
        // checked between accepts, and the loop uses a short poll interval.
        self.listener
            .set_nonblocking(true)
            .map_err(ServerError::Io)?;

        let mut handlers = Vec::new();
        while !self.shutdown.load(Ordering::Relaxed) {
            match self.listener.accept() {
                Ok((stream, peer)) => {
                    self.stats.connections.fetch_add(1, Ordering::Relaxed);
                    let active = self.active.fetch_add(1, Ordering::Relaxed) + 1;
                    if active > self.limits.max_connections {
                        self.active.fetch_sub(1, Ordering::Relaxed);
                        self.stats.rejected.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(%peer, active, "refusing a connection: at the limit");
                        drop(stream);
                        continue;
                    }
                    let connection = ActiveConnection(Arc::clone(&self.active));
                    let dispatcher = Arc::clone(&self.dispatcher);
                    let state = Arc::clone(&self.state);
                    let stats = Arc::clone(&self.stats);
                    let shutdown = Arc::clone(&self.shutdown);
                    let limits = self.limits;
                    let observe = Arc::clone(&self.observe);
                    let rate_limit = self.rate_limit.clone();
                    let access = self.access.clone();
                    let client_ip = Arc::clone(&self.client_ip);
                    let stripped_headers = Arc::clone(&self.stripped_headers);
                    let forward_auth = Arc::clone(&self.forward_auth);
                    let shared = Shared {
                        dispatcher,
                        state,
                        stats,
                        shutdown,
                        observe,
                        forward_auth,
                    };
                    handlers.retain(|handle: &std::thread::JoinHandle<()>| !handle.is_finished());
                    handlers.push(std::thread::spawn(move || {
                        let _connection = connection;
                        let peer_text = peer.to_string();
                        if let Err(err) = serve_connection(
                            stream,
                            shared,
                            limits,
                            rate_limit,
                            access,
                            ClientIdentity {
                                policy: client_ip,
                                stripped: stripped_headers,
                                peer,
                            },
                        ) {
                            tracing::debug!(peer = %peer_text, %err, "connection ended");
                        }
                    }));
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(source) => {
                    // A transient accept failure should not kill the listener.
                    tracing::warn!(%source, "accept failed");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }

        tracing::info!("listener stopping");
        for handle in handlers {
            let _ = handle.join();
        }
        // After the last connection has finished, which is the only point a unix socket path may be
        // removed: unlinking earlier would make the socket unreachable while it is still answering.
        self.listener.unlink();
        let (connections, requests, rejected, failed) = self.stats.snapshot();
        tracing::info!(connections, requests, rejected, failed, "listener stopped");
        Ok(())
    }
}

/// Stops a listener from another thread.
#[derive(Clone)]
pub struct ShutdownHandle {
    flag: Arc<AtomicBool>,
}

impl ShutdownHandle {
    pub fn shutdown(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
}

/// Who a connection came from.
///
/// A unix socket peer has no address — the kernel reports none — so this is two shapes rather than a
/// `SocketAddr` with a stand-in. `0.0.0.0:0` would read as a real peer in a log, and the whole reason
/// a deployment puts nginx and volucer on one socket is that they are on one host.
enum Peer {
    Address(std::net::SocketAddr),
    /// A unix socket. Rendered as the transport, because there is no address to name.
    ///
    /// Only constructed on a unix host, because only `Bound::Unix` produces one — the variant is
    /// listed unconditionally so the `Display` impl below matches one shape rather than two.
    #[cfg_attr(not(unix), allow(dead_code))]
    Unix,
}

impl std::fmt::Display for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Peer::Address(address) => address.fmt(f),
            Peer::Unix => f.write_str("unix"),
        }
    }
}

/// The socket this listener bound, over either transport.
///
/// Two shapes and one accept loop: the FastCGI front-end is reached at `host:port` by a proxy or at
/// `unix:/run/volucer.sock` by the same proxy over a path, and every step after `accept` — the record
/// framing, the keep-alive loop, dispatch, the access log — is identical. A second copy of the loop
/// per transport is how a fix lands on a TCP socket and not on a unix one.
///
/// Deliberately local to this module, like [`crate::rpc`]'s equivalent: it exists to keep *this*
/// loop's signature honest, not to become a general transport abstraction.
enum Bound {
    Tcp(std::net::TcpListener),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixListener, std::path::PathBuf),
}

/// One accepted connection, over either transport.
enum Connected {
    Tcp(std::net::TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl Connected {
    /// Undo the non-blocking mode an accepted socket inherits from its listener.
    ///
    /// On Windows `accept` returns a socket that is non-blocking when the *listener* is, so this must
    /// be reset explicitly; without it every read returns `WouldBlock` immediately and the connection
    /// is dropped right after the first record.
    fn set_nonblocking(&self, nonblocking: bool) -> std::io::Result<()> {
        match self {
            Connected::Tcp(stream) => stream.set_nonblocking(nonblocking),
            #[cfg(unix)]
            Connected::Unix(stream) => stream.set_nonblocking(nonblocking),
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            Connected::Tcp(stream) => stream.set_read_timeout(timeout),
            #[cfg(unix)]
            Connected::Unix(stream) => stream.set_read_timeout(timeout),
        }
    }

    /// `TCP_NODELAY` where there is a TCP stack to set it on.
    ///
    /// A unix socket has none, and the option is `ENOPROTOOPT` there — the same reason
    /// [`crate::rpc`]'s `Connected` says so about the same option.
    fn set_nodelay(&self) -> std::io::Result<()> {
        match self {
            Connected::Tcp(stream) => stream.set_nodelay(true),
            #[cfg(unix)]
            Connected::Unix(_) => Ok(()),
        }
    }
}

impl std::io::Read for Connected {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Connected::Tcp(stream) => stream.read(buf),
            #[cfg(unix)]
            Connected::Unix(stream) => stream.read(buf),
        }
    }
}

impl std::io::Write for Connected {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Connected::Tcp(stream) => stream.write(buf),
            #[cfg(unix)]
            Connected::Unix(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Connected::Tcp(stream) => stream.flush(),
            #[cfg(unix)]
            Connected::Unix(stream) => stream.flush(),
        }
    }
}

impl Bound {
    fn set_nonblocking(&self, nonblocking: bool) -> std::io::Result<()> {
        match self {
            Bound::Tcp(listener) => listener.set_nonblocking(nonblocking),
            #[cfg(unix)]
            Bound::Unix(listener, _) => listener.set_nonblocking(nonblocking),
        }
    }

    fn accept(&self) -> std::io::Result<(Connected, Peer)> {
        match self {
            Bound::Tcp(listener) => listener
                .accept()
                .map(|(stream, peer)| (Connected::Tcp(stream), Peer::Address(peer))),
            #[cfg(unix)]
            Bound::Unix(listener, _) => listener
                .accept()
                .map(|(stream, _)| (Connected::Unix(stream), Peer::Unix)),
        }
    }

    /// The bound address, for a caller that asked for port 0. `None` for a unix socket, which has no
    /// `SocketAddr` — the configured path is the answer there.
    fn local_addr(&self) -> Option<std::net::SocketAddr> {
        match self {
            Bound::Tcp(listener) => listener.local_addr().ok(),
            #[cfg(unix)]
            Bound::Unix(..) => None,
        }
    }

    /// Remove the socket file, so a restart does not meet a stale path.
    ///
    /// Called once the accept loop has ended *and* every connection thread has been joined: a path
    /// removed while the socket is still answering would leave the listener reachable by the
    /// descriptors already open to it and by nothing else.
    fn unlink(&self) {
        #[cfg(unix)]
        if let Bound::Unix(_, path) = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Bind a `unix:/path` or a `host:port` for the FastCGI front-end.
///
/// A unix socket path is a *file*, so a path left behind by a crash makes the next bind fail with
/// `EADDRINUSE` and the restarted server could never come up. It is unlinked first, which is safe
/// because this process is meant to be the only listener on that path: a live server would hold the
/// socket, and the unlink would not disturb it — the bind would fail instead, which is the honest
/// answer rather than two processes sharing one address.
fn bind(address: &str) -> Result<Bound> {
    let listener = volucer_core::config::parse_listener(address)
        .map_err(|reason| bind_failure(address, reason))?;
    match listener {
        volucer_core::config::Listener::Tcp(socket) => std::net::TcpListener::bind(socket)
            .map(Bound::Tcp)
            .map_err(|source| bind_failure(address, source.to_string())),
        volucer_core::config::Listener::Unix(path) => bind_unix(address, &path),
    }
}

/// The one shape a bind failure takes, so the message always names the endpoint as written.
fn bind_failure(address: &str, reason: impl std::fmt::Display) -> ServerError {
    ServerError::Misconfigured {
        backend: "<listener>".to_string(),
        reason: format!("cannot bind {address}: {reason}"),
    }
}

/// Bind a unix socket path.
#[cfg(unix)]
fn bind_unix(address: &str, path: &std::path::Path) -> Result<Bound> {
    // A stale path is unlinked first, for the reason the worker pool's socket bind documents: a
    // socket path is a *file*, and binding one that survives a crash fails with `EADDRINUSE`, so a
    // restarted server could never come up. Safe because this process is meant to be the only
    // listener on that path — a live server would hold the socket and the bind would fail rather
    // than two processes sharing an address.
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(unlink_failure(path, err)),
    }
    check_unix_path_length(address, path)?;
    std::os::unix::net::UnixListener::bind(path)
        .map(|listener| Bound::Unix(listener, path.to_path_buf()))
        .map_err(|source| bind_failure(address, source.to_string()))
}

/// A unix socket path on a platform without them.
#[cfg(not(unix))]
fn bind_unix(address: &str, path: &std::path::Path) -> Result<Bound> {
    let _ = path;
    Err(bind_failure(
        address,
        "unix sockets are not available on this platform; use a loopback address such as \
         127.0.0.1:9000",
    ))
}

/// Report a path that could not be unlinked before binding, naming what the operator can fix.
#[cfg(unix)]
fn unlink_failure(path: &std::path::Path, err: std::io::Error) -> ServerError {
    ServerError::Misconfigured {
        backend: "<listener>".to_string(),
        reason: format!(
            "cannot remove the stale socket {} before binding it: {err}; the directory must be \
             writable by the user running volucer",
            path.display()
        ),
    }
}

/// Refuse a path the kernel would truncate.
///
/// The kernel truncates a `sun_path` longer than the platform allows rather than failing, which would
/// bind a path nobody asked for — so a listener at a path an operator wrote and at one nobody asked
/// for are indistinguishable afterwards. Checked here as well as in `validate_cgi_socket` because the
/// two answer different questions: that one bounds a per-slot prefix, this one a finished path.
#[cfg(unix)]
fn check_unix_path_length(address: &str, path: &std::path::Path) -> Result<()> {
    let length = path.as_os_str().len();
    if length > volucer_core::config::UNIX_SOCKET_PATH_MAX {
        return Err(bind_failure(
            address,
            format!(
                "this path is {length} bytes, and the platform allows at most {}",
                volucer_core::config::UNIX_SOCKET_PATH_MAX
            ),
        ));
    }
    Ok(())
}

/// A request's CGI parameter, as text, if it is there and is valid UTF-8.
///
/// The environment is bytes, and a header value with an invalid byte is not a reason to refuse the
/// request — it just cannot be a request id or a trace context, so `None` is the honest answer and
/// the caller mints a fresh one.
fn param<'a>(params: &'a [(Vec<u8>, Vec<u8>)], name: &[u8]) -> Option<&'a str> {
    let (_, value) = params.iter().find(|(key, _)| key.as_slice() == name)?;
    std::str::from_utf8(value).ok()
}

/// Set a `PARAMS` value, replacing it rather than appending a second copy.
///
/// **Replacing is the point.** A CGI environment read by a backend resolves a duplicated name by
/// whichever entry the application finds first, so appending `REMOTE_ADDR` or `X-Forwarded-For`
/// alongside the front-end's value would make the answer depend on the reader — the same failure
/// `inject_rpc_params` avoids for the call plane, for the same reason.
fn set_param(request: &mut volucer_fcgi::Request, key: &[u8], value: &[u8]) {
    match request
        .params
        .iter_mut()
        .find(|(candidate, _)| candidate.as_slice() == key)
    {
        Some(pair) => pair.1 = value.to_vec(),
        None => request.params.push((key.to_vec(), value.to_vec())),
    }
}

/// What `[basic_auth]` made of one FastCGI request.
enum Gate {
    /// The path asks for no password.
    Open,
    /// The password is right. Carries the user name.
    Admitted(String),
    /// Answer `401` with this `WWW-Authenticate`.
    Challenge(String),
    /// This client has spent its attempts: retry after so many seconds.
    Limited(u64),
}

/// The spellings of a request's path that a protection is matched against.
struct RequestPaths {
    /// The client's own request URI.
    target: String,
    /// What the backend will be told it is serving, which a rewrite in `nginx` may have made differ
    /// from what the client asked for.
    script: String,
    document: String,
}

impl RequestPaths {
    fn of(request: &volucer_fcgi::Request) -> Self {
        // Lossy rather than skipped: a byte that is not UTF-8 must not make a path look like no
        // path.
        let text = |name: &[u8]| {
            String::from_utf8_lossy(
                request
                    .params
                    .iter()
                    .find(|(key, _)| key.as_slice() == name)
                    .map(|(_, value)| value.as_slice())
                    .unwrap_or_default(),
            )
            .into_owned()
        };
        RequestPaths {
            target: text(b"REQUEST_URI"),
            script: format!("{}{}", text(b"SCRIPT_NAME"), text(b"PATH_INFO")),
            document: text(b"DOCUMENT_URI"),
        }
    }

    fn others(&self) -> [&str; 2] {
        [&self.script, &self.document]
    }
}

/// Ask the site's `[basic_auth]` table about a request.
///
/// The same table the HTTP front-end asks, at the same point in the request: a deployment behind
/// `nginx` runs this listener instead, so a check made only there would be no check.
///
/// Blocks while a password is hashed, on the connection's own thread.
fn basic_auth_gate(
    site: &volucer_core::ResolvedSite,
    request: &volucer_fcgi::Request,
    paths: &RequestPaths,
    resolved_peer: Option<std::net::IpAddr>,
) -> Gate {
    let Some(auth) = &site.basic_auth else {
        return Gate::Open;
    };
    if !auth.covers_any(&paths.target, &paths.others(), &site.script_extensions) {
        return Gate::Open;
    }

    let limited = |retry_after: std::time::Duration| Gate::Limited(retry_after.as_secs().max(1));
    let authorization = request
        .params
        .iter()
        .find(|(key, _)| key.as_slice() == b"HTTP_AUTHORIZATION")
        .map(|(_, value)| value.as_slice());
    let user = match auth.begin(authorization, resolved_peer, Instant::now()) {
        volucer_core::AuthStep::Allowed(user) => Some(user),
        volucer_core::AuthStep::Challenge => None,
        volucer_core::AuthStep::Limited(retry_after) => return limited(retry_after),
        volucer_core::AuthStep::Verify(attempt) => attempt.verify(),
    };
    match user {
        Some(user) => Gate::Admitted(user),
        None => Gate::Challenge(auth.challenge()),
    }
}

/// A backend's header block with the site's `[headers]` applied, and then, on a restricted path,
/// a shared cache's permission to keep the answer taken back.
fn finish_head(stdout: &[u8], rules: &volucer_core::ResponseHeaders, restricted: bool) -> Vec<u8> {
    volucer_fcgi::edit_response_headers(stdout, |headers| {
        rules.apply_to_cgi(headers);
        if restricted {
            keep_private(headers);
        }
    })
}

fn keep_private(headers: &mut Vec<(Vec<u8>, Vec<u8>)>) {
    let is_cache_control = |name: &[u8]| name.eq_ignore_ascii_case(b"cache-control");
    let stated: Vec<String> = headers
        .iter()
        .filter(|(name, _)| is_cache_control(name))
        .map(|(_, value)| String::from_utf8_lossy(value).into_owned())
        .collect();
    headers.retain(|(name, _)| {
        !is_cache_control(name)
            && !volucer_core::access::SHARED_CACHE_HEADERS
                .iter()
                .any(|shared| name.eq_ignore_ascii_case(shared.as_bytes()))
    });
    let value = volucer_core::access::private_cache_control(stated.iter().map(String::as_str));
    headers.push((b"Cache-Control".to_vec(), value.into_bytes()));
}

/// Remove the request headers a client may not assert, keeping everything else.
///
/// A thin wrapper over [`volucer_core::strip::remove_from_params`] that adds the debug line. The rule
/// itself lives in `volucer-core` because both front-ends apply it to the same names in the same CGI
/// spelling, and one implementation is what makes "stripped" mean the same thing on both protocols.
fn apply_stripped(request: &mut volucer_fcgi::Request, stripped: &[String]) {
    let removed = volucer_core::strip::remove_from_params(&mut request.params, stripped);
    if removed > 0 {
        tracing::debug!(
            removed,
            "dropped client-supplied request headers before dispatch"
        );
    }
}

/// The rate limit that applies to one FastCGI request: its matched route's, or its site's.
///
/// Matched with the same `select_route` the dispatcher uses, so a request routed to a backend and a
/// request limited by that route cannot disagree about which entry matched. `REQUEST_URI` is the
/// path the client asked for, which is what the route table matches on the HTTP path too.
fn route_limit<'a>(
    limits: &'a volucer_core::RouteLimits,
    site: &volucer_core::ResolvedSite,
    request: &volucer_fcgi::Request,
) -> Option<&'a volucer_core::RateLimitPolicy> {
    if limits.is_empty() {
        return None;
    }
    let path = param(request.params.as_slice(), b"REQUEST_URI")
        .and_then(|uri| uri.split('?').next())
        .unwrap_or("/");
    let host = param(request.params.as_slice(), b"HTTP_HOST");
    let index = volucer_core::config::select_route_indexed(&site.routes, host, path)
        .map(|(_, index)| index);
    limits.effective(site, index)
}

/// Ask one rate limit whether this FastCGI request may proceed, and say how to refuse it.
///
/// The identity is the address `[server.proxy]` **resolved**, passed in rather than read from a
/// param. That is the same identity the access list and the access log use, so one deployment cannot
/// have three answers to "who is this". Reading `REMOTE_ADDR` here — as this did before the policy
/// existed — meant the key was nginx's own statement, which is right behind nginx and wrong for a
/// `worker` reached directly, where the value is the socket peer.
fn limit_refusal(
    limit: &volucer_core::RateLimitPolicy,
    request: &volucer_fcgi::Request,
    resolved_peer: Option<std::net::IpAddr>,
) -> Option<(String, u64)> {
    let identity = match limit.key() {
        volucer_core::KeyMode::Global => Some(volucer_core::Identity::Global),
        volucer_core::KeyMode::Ip => resolved_peer.map(volucer_core::Identity::Address),
        volucer_core::KeyMode::Header => {
            // The CGI environment carries a request header as `HTTP_` + the name with `-` replaced
            // by `_` and upper-cased, which is the transformation nginx's own `fastcgi_params`
            // performs.
            let name = limit
                .header()
                .unwrap_or_default()
                .to_ascii_uppercase()
                .replace('-', "_");
            Some(volucer_core::Identity::Header(
                param(request.params.as_slice(), format!("HTTP_{name}").as_bytes())
                    .unwrap_or_default(),
            ))
        }
    }?;
    let volucer_core::Verdict::Limited { retry_after, .. } = limit.check(identity, Instant::now())
    else {
        return None;
    };
    Some((
        format!(
            "the {} rate limit refused this request; retry in {}s",
            limit.key().as_str(),
            retry_after.as_secs().max(1)
        ),
        retry_after.as_secs().max(1),
    ))
}

/// The status the client will see for a failed dispatch.
///
/// Read off the same classification the error response uses, so the log and the answer cannot
/// disagree. `AllBusy` is a 503 because a full pool is temporary; the rest are a 502, which is what
/// a gateway says when the thing behind it failed.
fn server_error_status(err: &ServerError) -> u16 {
    match err {
        ServerError::AllBusy { .. } => 503,
        ServerError::BodyTooLarge { .. } => 413,
        _ => 502,
    }
}

/// A configured page for a status, read and typed, or `None` when there is none to use.
///
/// Read per response rather than cached, like the HTTP path's: an operator fixes a broken page and
/// the next request uses it. A page that cannot be read is reported and then ignored — a `502`
/// whose page was deleted must still be a `502`, and the plain-text body is the fallback rather
/// than a second failure on the path that reports the first.
///
/// Returns the bytes rather than a borrowed [`fastcgi::Page`] because the reader owns them; the
/// caller turns this into a `Page` at the one point it writes the answer.
fn error_page_for(
    pages: &std::collections::BTreeMap<u16, std::path::PathBuf>,
    status: u16,
) -> Option<(Vec<u8>, &'static str)> {
    let page = pages.get(&status)?;
    match std::fs::read(page) {
        Ok(body) => Some((body, volucer_core::config::error_page_content_type(page))),
        Err(err) => {
            tracing::warn!(
                status,
                page = %page.display(),
                %err,
                "an error page could not be read; the plain-text body is sent instead"
            );
            None
        }
    }
}

/// The borrowed [`fastcgi::Page`] an [`error_page_for`] result describes.
fn as_page<'a>(page: Option<&'a (Vec<u8>, &'static str)>) -> Option<fastcgi::Page<'a>> {
    page.map(|(body, content_type)| fastcgi::Page { body, content_type })
}

/// Write one access-log record for a request that arrived over FastCGI.
///
/// A free function rather than a method: it needs the request environment, the context and the
/// elapsed time, none of which belong to the listener.
///
/// **`REMOTE_ADDR` here is nginx's address, not the client's**, and that is the correct thing to
/// log: this listener's peer really is nginx, and nginx's own access log carries the real client.
/// Writing the header nginx put in `X-Forwarded-For` instead would make this log assert a peer it
/// never saw, which is the one thing a log must not do.
///
/// **Checked against nginx's own `fastcgi_params`, and the conclusion is that `[server.proxy]` must
/// *not* be applied on this path.** nginx sets `REMOTE_ADDR = $remote_addr` — the address it saw the
/// client at, already resolved by nginx's own `real_ip` handling — so the *param* is the client's
/// address even though the socket belongs to nginx. The `HTTP_*` params beside it are the client's
/// own claims, relayed verbatim, which nginx has not vouched for. A policy that preferred a
/// relayed header over `REMOTE_ADDR` here would therefore replace a value the proxy established
/// with one the client asserted: the two front-ends look symmetric and are not, and the asymmetry is
/// this line rather than an oversight.
///
/// So the trust list is a property of the **HTTP** front-end, where the peer really is a proxy when
/// one is configured. If this listener is ever put behind something that forwards raw FastCGI
/// without setting `REMOTE_ADDR`, that deployment is unaddressed — and it would need the *socket*
/// peer to be trusted, which is a different check from the one `[server.proxy]` makes.
#[allow(clippy::too_many_arguments)]
fn record_fastcgi(
    observe: &Observability,
    site: &str,
    context: &RequestContext,
    request: &volucer_fcgi::Request,
    peer: Option<std::net::IpAddr>,
    status: u16,
    bytes_sent: u64,
    elapsed: std::time::Duration,
) {
    // The server span first, and from the same values the record below uses, so the two cannot
    // describe different requests. `elapsed` is a monotonic duration and the span needs a wall-clock
    // end, so the end is derived from the elapsed time rather than read again — which keeps the
    // span's duration and the log's `request_time` the *same number* instead of two readings of a
    // clock that can step between them.
    //
    // Recorded here rather than only on the success path so a 502 appears as an error span; an
    // exporter that only saw successful requests would be blind to exactly the traffic an operator
    // opens a trace view to find.
    let params = request.params.as_slice();
    observe.record_server_span(
        context,
        context.started_at,
        context.started_at + elapsed,
        volucer_observe::ServerSpanAttributes {
            method: param(params, b"REQUEST_METHOD").unwrap_or("-"),
            path: param(params, b"REQUEST_URI")
                .unwrap_or("-")
                .split('?')
                .next()
                .unwrap_or("-"),
            host: param(params, b"HTTP_HOST").or_else(|| param(params, b"SERVER_NAME")),
            status,
            name: "http.request",
            status_message: None,
            extra: &[],
        },
    );

    let id = context.id.as_str();
    // The access log is separately configured, so it is written only when the selected log — this
    // site's table, or the server's when it has none — is on. A site with `access_log = false` maps
    // to a disabled log and records nothing. The OTLP log export is its own sink, independent of
    // that table and excluded per site only by `otlp_logs = false`.
    let log = observe.access_log_for(Some(site));
    let exports_log = observe.exports_logs_for(Some(site));
    if log.is_enabled() || exports_log {
        // Rendered inside the guard, and from this hop's context rather than from the
        // `HTTP_TRACEPARENT` param: behind nginx that param is *nginx's*, where the span this record
        // describes is this hop's. Reading the param would log a trace this server's span does not
        // belong to whenever the two differ — which is exactly the deployment
        // `trace_context = "propagate"` exists for.
        let trace_id = context.trace.trace_id_hex();
        let span_id = context.trace.span_id_hex();
        let record = Record {
            id: &id,
            method: param(params, b"REQUEST_METHOD").unwrap_or("-"),
            target: param(params, b"REQUEST_URI").unwrap_or("-"),
            protocol: param(params, b"SERVER_PROTOCOL").unwrap_or("-"),
            peer,
            remote_user: param(params, b"REMOTE_USER").filter(|user| !user.is_empty()),
            host: param(params, b"HTTP_HOST").or_else(|| param(params, b"SERVER_NAME")),
            user_agent: param(params, b"HTTP_USER_AGENT"),
            referer: param(params, b"HTTP_REFERER"),
            status,
            total_seconds: elapsed.as_secs_f64(),
            // FastCGI has no separately-timed origin: the backend *is* the origin, and PHP's own
            // duration arrives in the worker protocol's `END` frame rather than as a header here.
            origin_seconds: None,
            bytes_sent,
            trace_id: Some(&trace_id),
            span_id: Some(&span_id),
        };
        if log.is_enabled() {
            log.record(&record);
        }
        if exports_log {
            if let Some(recorder) = observe.log_recorder() {
                recorder.record(&record, Some(site));
            }
        }
    }
}

/// A FastCGI request's headers, as the client-address policy sees them.
///
/// A newtype over the params for the same reason the HTTP side has one over `HeaderMap`: the trait is
/// ours and the map is not, and wrapping keeps the resolution rule in `volucer-core` with one set of
/// tests rather than a second copy per protocol.
///
/// **`REMOTE_ADDR` is deliberately not consulted.** It is the front-end's own statement — nginx sets
/// it from `$remote_addr`, the address *it* saw the client at — so treating it as a header would let
/// a raw-FastCGI front-end move the client by writing the parameter. The policy reads the `HTTP_*`
/// params, which are the ones a client can influence, and that is the same trust rule the HTTP path
/// applies to a `HeaderMap`.
struct FastcgiHeaders<'a>(&'a [(Vec<u8>, Vec<u8>)]);

impl volucer_core::HeaderLookup for FastcgiHeaders<'_> {
    fn header_values(&self, name: &str) -> Vec<&str> {
        // A proxy may pass the same header as several params; keep them in wire order.
        let mut key = [0u8; 96];
        let prefix = b"HTTP_";
        if name.len() + prefix.len() > key.len() {
            return Vec::new();
        }
        key[..prefix.len()].copy_from_slice(prefix);
        for (index, byte) in name.bytes().enumerate() {
            key[prefix.len() + index] = match byte {
                b'-' => b'_',
                other => other.to_ascii_uppercase(),
            };
        }
        let key = &key[..prefix.len() + name.len()];
        self.0
            .iter()
            .filter(|(candidate, _)| candidate.as_slice() == key)
            .filter_map(|(_, value)| std::str::from_utf8(value).ok())
            .collect()
    }

    fn header(&self, name: &str) -> Option<&str> {
        // The CGI spelling nginx produces: `HTTP_` + the name upper-cased with `-` replaced by `_`.
        // Built into a stack buffer rather than a `String`: this runs once per configured header on
        // every request, and the name is a few dozen bytes at most.
        let mut key = [0u8; 96];
        let prefix = b"HTTP_";
        if name.len() + prefix.len() > key.len() {
            return None;
        }
        key[..prefix.len()].copy_from_slice(prefix);
        for (index, byte) in name.bytes().enumerate() {
            key[prefix.len() + index] = match byte {
                b'-' => b'_',
                other => other.to_ascii_uppercase(),
            };
        }
        let key = &key[..prefix.len() + name.len()];
        let (_, value) = self
            .0
            .iter()
            .find(|(candidate, _)| candidate.as_slice() == key)?;
        // Borrowed rather than lossily converted, and an invalid byte reads as absent: the value
        // cannot be an address, so "absent" is the honest answer and the one the HTTP side gives for
        // the same input. A `Cow` here would allocate on every lookup for a header that is almost
        // always an address.
        std::str::from_utf8(value).ok()
    }
}

/// What every connection on one listener shares.
/// Grouped rather than passed as five parameters, and the grouping is not cosmetic: `serve_connection`
/// had reached eight arguments when the rate limit was added, and the compiler's seven-argument limit
/// is a fair signal that the list had become "everything the listener owns". These are exactly the
/// handles cloned per accepted connection — all of them `Arc`s that outlive it — so they travel
/// together.
struct Shared {
    dispatcher: Arc<Dispatcher>,
    /// The generation this connection resolves each request against.
    ///
    /// The snapshot rather than the bare site table, because a request needs more than the table:
    /// its error pages travel in the same value, and taking them from anywhere else would let a
    /// reload land between "which site" and "which page".
    state: Arc<Swappable<Reloaded>>,
    stats: Arc<Stats>,
    shutdown: Arc<AtomicBool>,
    observe: Arc<volucer_observe::Observability>,
    forward_auth: Arc<crate::forward_auth::ForwardAuthPool>,
}

/// The client-address decisions, grouped so a connection carries them as one value.
///
/// Grouped rather than passed separately for the reason [`Shared`] is: `serve_connection` reached the
/// compiler's argument limit when these were added, and "the identity policy plus what it decides"
/// is one thing rather than three. All three are shared `Arc`s that outlive the connection.
struct ClientIdentity {
    /// Which peer may assert an address, and through which headers.
    policy: Arc<volucer_core::ClientIpPolicy>,
    /// Per backend, the header names a client may not assert.
    stripped: Arc<std::collections::BTreeMap<String, Vec<String>>>,
    /// The socket peer, when there is one. `Unix` has no address, which is a real state rather
    /// than a stand-in.
    peer: Peer,
}

/// Serve requests on one connection until the peer closes or keep-alive ends.
fn serve_connection(
    stream: Connected,
    shared: Shared,
    limits: Limits,
    rate_limit: Option<Arc<volucer_watch::RateLimitCell>>,
    access: Option<Arc<volucer_watch::AccessCell>>,
    identity: ClientIdentity,
) -> Result<()> {
    let ClientIdentity {
        policy: client_ip,
        stripped: stripped_headers,
        peer,
    } = identity;
    let Shared {
        dispatcher,
        state,
        stats,
        shutdown,
        observe,
        forward_auth,
    } = shared;
    // On Windows an accepted socket inherits the listener's non-blocking mode,
    // so this must be reset explicitly. Without it every read returns
    // WSAEWOULDBLOCK immediately and the connection is dropped right after the
    // first record — which is exactly what happened before this line existed.
    stream.set_nonblocking(false).map_err(ServerError::Io)?;

    // The keep-alive timeout is what stops an idle connection holding a thread.
    stream
        .set_read_timeout(Some(KEEPALIVE_TIMEOUT))
        .map_err(ServerError::Io)?;
    let _ = stream.set_nodelay();

    // Buffered, because every record the front-end sends is a header followed by a content
    // payload and the codec asks for the two separately: unbuffered, a request whose environment
    // arrives as a dozen small records costs about three `read(2)`s each, and every one of them
    // is a syscall the previous one could have answered. Measured: 40 reads for a 12-record
    // request, 7 for the same request in one record. Writes go to the buffered stream itself, so a
    // response still leaves in its records rather than being held back, and the read half stays
    // buffered.
    let mut stream = std::io::BufReader::with_capacity(READ_BUFFER_LEN, stream);
    let max_connections_string = limits.max_connections.to_string();
    let mut requests_string = String::new();

    loop {
        if shutdown.load(Ordering::Relaxed) {
            return Ok(());
        }

        let next = match fastcgi::read_next(&mut stream, limits.max_body_bytes) {
            Ok(Some(next)) => next,
            // Clean end of stream: the peer closed between requests.
            Ok(None) => return Ok(()),
            // **A body over the limit is answered, not just logged.** It reaches here rather than
            // the dispatch branch because the refusal happens while the request is being read, so
            // there is no dispatch result to map — and a listener that dropped the connection
            // instead would leave nginx reporting an upstream failure rather than a 413.
            Err(ServerError::BodyTooLarge { limit }) => {
                stats.failed.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    limit,
                    "refusing a request: the body is over server.max_body_bytes"
                );
                fastcgi::write_error(
                    stream.get_mut(),
                    volucer_fcgi::REQUEST_ID,
                    &ServerError::BodyTooLarge { limit }.to_string(),
                    ServerErrorKind::BodyTooLarge,
                )?;
                // A keep-alive connection cannot be reused after this: the rest of the oversized
                // body is still on the wire, and reading it to find the next request would be
                // exactly the buffering the limit exists to refuse. Closing is the only correct
                // answer, and it is what nginx does too.
                return Ok(());
            }
            Err(err) => return Err(err),
        };

        // A `GET_VALUES` probe is not a request: it must be answered with a
        // result record, never an END_REQUEST. nginx uses it to decide whether
        // this server is usable.
        let incoming = match next {
            fastcgi::NextRequest::GetValues(names) => {
                tracing::debug!(count = names.len(), "answering a GET_VALUES probe");
                let values = [
                    ("max_connections", max_connections_string.as_str()),
                    ("requests", requests_string.as_str()),
                ];
                fastcgi::write_get_values(stream.get_mut(), &values)?;
                continue;
            }
            fastcgi::NextRequest::Request(incoming) => incoming,
        };

        if incoming.aborted {
            // The client gave up before we produced anything, so there is
            // nothing to write.
            tracing::debug!("a request was aborted before it was served");
            continue;
        }

        let keep_conn = incoming.keep_conn;
        let request_id = incoming.request_id;

        // Routed, not `dispatch_to_default`. A request arriving from nginx still has a route
        // table, and a route naming a host or a path is the operator's way of saying which pool
        // serves it; bypassing the table meant the two front-ends chose differently for the same
        // request. The site is resolved from `HTTP_HOST` first, then `SERVER_NAME`, because a
        // client that sent no `Host` must not lose its site to nginx's `fastcgi_param`.
        //
        // What site selection *cannot* change behind nginx is the document root: nginx resolved
        // `SCRIPT_FILENAME` before forwarding and the params are relayed verbatim. So this
        // reaches the backend and nothing else, which is still the difference between one pool
        // and another.
        let request = incoming.into_backend_request();

        // **The client's address, resolved once, and the one thing all four readers agree on.**
        //
        // The four are the access list, the rate limit, the access log and `REMOTE_ADDR` as the
        // backend receives it. Resolving it twice is how a deployment ends up with a limit that
        // throttles one client and a log that names another, so it is one value, here.
        //
        // # Why the param wins, and when the table is consulted at all
        //
        // Behind nginx, `REMOTE_ADDR` is `$remote_addr` — the address nginx saw the client at, already
        // resolved by nginx's own `real_ip` handling — so the param is the client even though the
        // socket belongs to nginx. **It is the front-end's statement, not the client's**: an HTTP
        // client cannot set `REMOTE_ADDR`, only the process speaking FastCGI to us can, so preferring
        // it is not the spoofing hole that preferring `HTTP_X_FORWARDED_FOR` would be.
        //
        // That is why the param is taken whenever it is present, whatever `[server.proxy]` says. The
        // table is consulted for the case the param cannot answer: a front-end that forwards raw
        // FastCGI without setting it. Then the socket peer decides — `resolve` walks the headers only
        // if that peer is in `trusted_subnets`, and otherwise returns the peer itself — so an
        // untrusted front-end's headers are ignored and an absent param stays absent on a unix socket.
        //
        // A unix socket has no peer, so the fallback yields `None`: an application reading
        // `REMOTE_ADDR` sees that there is no address rather than a value it might parse.
        let relayed = param(request.params.as_slice(), b"REMOTE_ADDR")
            .and_then(|value| value.trim().parse::<std::net::IpAddr>().ok());
        let socket_peer = match peer {
            Peer::Address(address) => Some(address.ip()),
            Peer::Unix => None,
        };
        let resolved_peer = relayed.or_else(|| {
            let headers = FastcgiHeaders(request.params.as_slice());
            socket_peer.map(|address| client_ip.resolve(address, None, &headers))
        });

        let host = request
            .params
            .iter()
            .find(|(key, _)| key.as_slice() == b"HTTP_HOST")
            .or_else(|| {
                request
                    .params
                    .iter()
                    .find(|(key, _)| key.as_slice() == b"SERVER_NAME")
            })
            .map(|(_, value)| String::from_utf8_lossy(value).into_owned());
        // One snapshot for the request, so the site is resolved against one generation of the
        // table even if a reload lands here — the same rule the HTTP front-end follows. Taken
        // *per request* rather than per connection: nginx keeps its upstream alive, so the request
        // that arrives after a reload very often arrives on a connection accepted before it, and a
        // per-connection snapshot would serve the old configuration for the life of that
        // connection. That is what this line was written to fix, and the test pins it.
        let snapshot = state.load();
        // The local address a FastCGI request arrived on, for a site's `addresses` binding.
        //
        // **`SERVER_ADDR`, which nginx sets from `$server_addr` in its own `fastcgi_params`**, is the
        // address the client reached — the same fact `getsockname` gives this process on a socket it
        // owns. It is not a client's claim: nginx fills it in from the socket it accepted, so it has
        // the same standing as the HTTP path's `getsockname`.
        //
        // The socket's own address is the fallback for a proxy that forwards raw FastCGI without
        // `SERVER_ADDR` — but that is *nginx's* peer address, not the client's destination, so it is
        // only right when volucer is the thing being reached directly. A deployment that binds sites
        // to addresses behind a proxy has to let the proxy tell it which address was reached, and
        // this is the parameter it does that with.
        let local = param(request.params.as_slice(), b"SERVER_ADDR")
            .and_then(|value| value.trim().parse::<std::net::IpAddr>().ok());
        let site =
            snapshot.resolve_request(host.as_deref(), local, volucer_core::SiteProtocol::Fastcgi);
        // This site's pages for this generation. Borrowed from the snapshot rather than looked up at
        // each failure, so a page and the site it belongs to cannot come from two generations — the
        // same rule the HTTP path follows.
        let pages = site.error_pages;
        // **Identity is resolved per request, here, on the request path.** nginx keeps its upstream
        // alive, so the next request very often arrives on a connection accepted long before it; a
        // per-connection id would give two requests the same id, which is worse than no id at all
        // because it looks like correlation and is not.
        let id_header = observe.id_header_for_site(Some(&site.site.name));
        let id_param =
            id_header.map(|name| format!("HTTP_{}", name.to_ascii_uppercase().replace('-', "_")));
        let context = observe.begin_with_header(
            id_header,
            || {
                id_param
                    .as_deref()
                    .and_then(|name| param(request.params.as_slice(), name.as_bytes()))
            },
            || param(request.params.as_slice(), b"HTTP_TRACEPARENT"),
        );
        let started = Instant::now();

        // **The second rate-limit gate, placed so both front-ends agree.** The process-wide limit is
        // consulted below; a site's or a route's limit is named by *routing*, so it can only be
        // applied once this site is known — and it is applied here, still before the access list and
        // the dispatch, because a limit exists to stop the work rather than to run beside it.
        //
        // A deployment behind nginx runs **both** front-ends, so a limit honoured by one and ignored
        // by the other is not a partial limit: it is a bypass, and the protocol a client chose would
        // decide whether it was throttled. `route_limit` selects with the same `select_route` the
        // dispatcher uses, so a request routed to a backend and limited by that route cannot disagree
        // about which entry matched.
        if let Some(limit) = route_limit(snapshot.route_limits(), site.site, &request) {
            if let Some((reason, retry_after)) = limit_refusal(limit, &request, resolved_peer) {
                stats.failed.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(%reason, "refusing a request");
                if observe.is_active() {
                    record_fastcgi(
                        &observe,
                        &site.site.name,
                        &context,
                        &request,
                        resolved_peer,
                        429,
                        0,
                        started.elapsed(),
                    );
                }
                fastcgi::write_rate_limited(
                    stream.get_mut(),
                    request_id,
                    &reason,
                    retry_after,
                    &site.site.headers,
                )?;
                if !keep_conn {
                    return Ok(());
                }
                continue;
            }
        }

        // **The access list is consulted before the rate limit, and for the reason it is on the HTTP
        // path too**: a rate limit says "not yet" and an access list says "never", so checking the
        // limit first would spend a token out of a bucket the caller can never use and answer a
        // retryable 429 to a client that has been permanently refused.
        //
        // The client is `resolved_peer`: `REMOTE_ADDR` when the front end sent it, otherwise the
        // socket peer with trusted forwarded headers — the same value path access, passwords, the
        // log and the backend use. Re-parsing `REMOTE_ADDR` here would silently ignore a request
        // that carried no such param.
        if let Some(cell) = &access {
            let policy = cell.load();
            let policy = policy.as_ref().as_ref();
            if let Some(policy) = policy {
                if !policy.is_empty() || policy.default_action() == volucer_core::Action::Deny {
                    if let Some(refusal) = policy.refusal(resolved_peer) {
                        stats.failed.fetch_add(1, Ordering::Relaxed);
                        let reason = refusal.to_string();
                        tracing::debug!(%reason, "refusing a request");
                        // Logged *before* the answer, like the rate-limited refusal beside it: there
                        // is no backend answer to wait for, and the alternative is a request an
                        // operator can see arrive and never see answered.
                        if observe.is_active() {
                            record_fastcgi(
                                &observe,
                                &site.site.name,
                                &context,
                                &request,
                                resolved_peer,
                                403,
                                0,
                                started.elapsed(),
                            );
                        }
                        let page = error_page_for(pages, 403);
                        fastcgi::write_forbidden_page(
                            stream.get_mut(),
                            request_id,
                            &reason,
                            as_page(page.as_ref()),
                            &site.site.headers,
                        )?;
                        if !keep_conn {
                            return Ok(());
                        }
                        continue;
                    }
                }
            }
        }

        // **The rate limit, before the site is resolved and before any backend is reached.** It is
        // deliberately later than on the HTTP path — a `PARAMS` block has to arrive before a request
        // exists at all, so this is the earliest point — but it is still before the dispatch, which
        // is the work the limit exists to protect.
        //
        // The identity is `resolved_peer`, the one client address resolved for this request (see
        // above); a request with no address at all resolves to `None` and gets no IP bucket rather
        // than a shared one. A header-keyed limit has no such gap: a missing header is the empty
        // value, the same identity the HTTP path counts.
        if let Some(cell) = &rate_limit {
            // Loaded once per request, from the shared cell, so a reload that replaces the policy is
            // visible to the next request and never to one in flight.
            let policy = cell.load();
            let policy = policy.as_ref().as_ref();
            let identity = policy.and_then(|limit| match limit.key() {
                volucer_core::KeyMode::Global => Some(volucer_core::Identity::Global),
                volucer_core::KeyMode::Ip => resolved_peer.map(volucer_core::Identity::Address),
                volucer_core::KeyMode::Header => {
                    // The CGI environment carries a request header as `HTTP_` + the name with `-`
                    // replaced by `_` and upper-cased, which is the transformation nginx's own
                    // `fastcgi_params` performs. Built here rather than stored so the policy holds
                    // one spelling of the name rather than two.
                    let name = limit
                        .header()
                        .unwrap_or_default()
                        .to_ascii_uppercase()
                        .replace('-', "_");
                    Some(volucer_core::Identity::Header(
                        param(request.params.as_slice(), format!("HTTP_{name}").as_bytes())
                            .unwrap_or_default(),
                    ))
                }
            });
            if let (Some(limit), Some(identity)) = (policy, identity) {
                if let volucer_core::Verdict::Limited { retry_after, .. } =
                    limit.check(identity, Instant::now())
                {
                    stats.failed.fetch_add(1, Ordering::Relaxed);
                    let reason = format!(
                        "the {} rate limit refused this request; retry in {}s",
                        limit.key().as_str(),
                        retry_after.as_secs().max(1)
                    );
                    tracing::debug!(%reason, "refusing a request");
                    // Logged with the status the client will see, like every other refusal — and the
                    // record is written *before* the answer here rather than after, because there is
                    // no backend answer to wait for and the alternative is a request an operator can
                    // see arrive and never see answered.
                    if observe.is_active() {
                        record_fastcgi(
                            &observe,
                            &site.site.name,
                            &context,
                            &request,
                            resolved_peer,
                            429,
                            0,
                            started.elapsed(),
                        );
                    }
                    fastcgi::write_rate_limited(
                        stream.get_mut(),
                        request_id,
                        &reason,
                        retry_after.as_secs().max(1),
                        &site.site.headers,
                    )?;
                    if !keep_conn {
                        return Ok(());
                    }
                    continue;
                }
            }
        }

        // **Where from, and who may ask**, at the same point and by the same rule as the HTTP
        // front end: `access::decide` holds the `satisfy` rule for both front ends. An address the
        // rules refuse is refused before a password is asked under `satisfy = "all"`; under
        // `"any"` either the address or a covering authenticator admits.
        let paths = RequestPaths::of(&request);
        let auth_covers = volucer_core::access::AuthCoverage {
            basic_auth: site.site.basic_auth.as_ref().is_some_and(|auth| {
                auth.covers_any(&paths.target, &paths.others(), &site.site.script_extensions)
            }),
            forward_auth: site.site.forward_auth.as_ref().is_some_and(|forward| {
                forward.covers_any(&paths.target, &paths.others(), &site.site.script_extensions)
            }),
        };
        let access = volucer_core::access::decide(
            site.site.path_access.as_deref(),
            &paths.target,
            &paths.others(),
            &site.site.script_extensions,
            resolved_peer,
            auth_covers,
        );
        let mut restricted = access.restricted;
        if let Some(refusal) = &access.refusal {
            stats.failed.fetch_add(1, Ordering::Relaxed);
            let reason = refusal.to_string();
            tracing::debug!(%reason, "refusing a request");
            if observe.is_active() {
                record_fastcgi(
                    &observe,
                    &site.site.name,
                    &context,
                    &request,
                    resolved_peer,
                    403,
                    0,
                    started.elapsed(),
                );
            }
            let page = error_page_for(pages, 403);
            fastcgi::write_forbidden_page(
                stream.get_mut(),
                request_id,
                &reason,
                as_page(page.as_ref()),
                &site.site.headers,
            )?;
            if !keep_conn {
                return Ok(());
            }
            continue;
        }

        // **Who may ask**, after the limits so that a refused client costs no password hash, and
        // before the redirect and the dispatch, which are both answers.
        let mut remote_user = None;
        if access.authenticate {
            match basic_auth_gate(site.site, &request, &paths, resolved_peer) {
                Gate::Open => {}
                Gate::Admitted(user) => {
                    restricted = true;
                    remote_user = Some(user);
                }
                Gate::Challenge(challenge) => {
                    stats.failed.fetch_add(1, Ordering::Relaxed);
                    if observe.is_active() {
                        record_fastcgi(
                            &observe,
                            &site.site.name,
                            &context,
                            &request,
                            resolved_peer,
                            401,
                            0,
                            started.elapsed(),
                        );
                    }
                    let page = error_page_for(pages, 401);
                    fastcgi::write_unauthorized(
                        stream.get_mut(),
                        request_id,
                        &challenge,
                        as_page(page.as_ref()),
                        &site.site.headers,
                    )?;
                    if !keep_conn {
                        return Ok(());
                    }
                    continue;
                }
                Gate::Limited(retry_after) => {
                    stats.failed.fetch_add(1, Ordering::Relaxed);
                    let reason = format!("too many password attempts; retry in {retry_after}s");
                    tracing::debug!(%reason, "refusing a request");
                    if observe.is_active() {
                        record_fastcgi(
                            &observe,
                            &site.site.name,
                            &context,
                            &request,
                            resolved_peer,
                            429,
                            0,
                            started.elapsed(),
                        );
                    }
                    fastcgi::write_rate_limited(
                        stream.get_mut(),
                        request_id,
                        &reason,
                        retry_after,
                        &site.site.headers,
                    )?;
                    if !keep_conn {
                        return Ok(());
                    }
                    continue;
                }
            }
        }

        // **External authentication**, after the password and before the redirect and dispatch —
        // the same position as the HTTP front end, so a path covered on one protocol is covered on
        // both. The subrequest runs synchronously here, on the small runtime created for it the
        // first time a FastCGI request needs one.
        let mut auth_type = "Basic";
        let mut copied_headers: Vec<(String, hyper::header::HeaderValue)> = Vec::new();
        if access.authenticate && auth_covers.forward_auth {
            if let Some(forward) = &site.site.forward_auth {
                restricted = true;
                let mut headers = hyper::header::HeaderMap::new();
                for (param_name, header_name) in [
                    (b"HTTP_COOKIE".as_slice(), hyper::header::COOKIE),
                    (
                        b"HTTP_AUTHORIZATION".as_slice(),
                        hyper::header::AUTHORIZATION,
                    ),
                ] {
                    if let Some(value) = param(request.params.as_slice(), param_name) {
                        if let Ok(value) = hyper::header::HeaderValue::from_str(value) {
                            headers.insert(header_name, value);
                        }
                    }
                }
                let https = param(request.params.as_slice(), b"HTTPS")
                    .is_some_and(|value| value.eq_ignore_ascii_case("on"));
                let method = param(request.params.as_slice(), b"REQUEST_METHOD").unwrap_or("GET");
                let client = forward_auth.client_for(forward);
                let decision = client.check_blocking(&crate::forward_auth::ForwardAuthContext {
                    headers: &headers,
                    method,
                    target: &paths.target,
                    host: host.as_deref(),
                    peer: resolved_peer,
                    cleartext: !https,
                });
                match decision {
                    crate::forward_auth::ForwardAuthDecision::Admitted { user, copied } => {
                        copied_headers = copied;
                        if let Some(user) = user {
                            remote_user = Some(user);
                            auth_type = "Forward";
                        }
                    }
                    crate::forward_auth::ForwardAuthDecision::Unauthorized { challenge } => {
                        stats.failed.fetch_add(1, Ordering::Relaxed);
                        if observe.is_active() {
                            record_fastcgi(
                                &observe,
                                &site.site.name,
                                &context,
                                &request,
                                resolved_peer,
                                401,
                                0,
                                started.elapsed(),
                            );
                        }
                        let page = error_page_for(pages, 401);
                        fastcgi::write_unauthorized(
                            stream.get_mut(),
                            request_id,
                            challenge.as_deref().unwrap_or(""),
                            as_page(page.as_ref()),
                            &site.site.headers,
                        )?;
                        if !keep_conn {
                            return Ok(());
                        }
                        continue;
                    }
                    crate::forward_auth::ForwardAuthDecision::Forbidden { reason } => {
                        stats.failed.fetch_add(1, Ordering::Relaxed);
                        let reason = if reason.is_empty() {
                            "forbidden by the auth service".to_string()
                        } else {
                            reason
                        };
                        tracing::debug!(%reason, "refusing a request");
                        if observe.is_active() {
                            record_fastcgi(
                                &observe,
                                &site.site.name,
                                &context,
                                &request,
                                resolved_peer,
                                403,
                                0,
                                started.elapsed(),
                            );
                        }
                        let page = error_page_for(pages, 403);
                        fastcgi::write_forbidden_page(
                            stream.get_mut(),
                            request_id,
                            &reason,
                            as_page(page.as_ref()),
                            &site.site.headers,
                        )?;
                        if !keep_conn {
                            return Ok(());
                        }
                        continue;
                    }
                    crate::forward_auth::ForwardAuthDecision::Limited { retry_after } => {
                        stats.failed.fetch_add(1, Ordering::Relaxed);
                        let retry_after = retry_after.unwrap_or(1);
                        let reason = format!(
                            "the auth service rate-limited this request; retry in {retry_after}s"
                        );
                        tracing::debug!(%reason, "refusing a request");
                        if observe.is_active() {
                            record_fastcgi(
                                &observe,
                                &site.site.name,
                                &context,
                                &request,
                                resolved_peer,
                                429,
                                0,
                                started.elapsed(),
                            );
                        }
                        fastcgi::write_rate_limited(
                            stream.get_mut(),
                            request_id,
                            &reason,
                            retry_after,
                            &site.site.headers,
                        )?;
                        if !keep_conn {
                            return Ok(());
                        }
                        continue;
                    }
                    crate::forward_auth::ForwardAuthDecision::Unavailable { reason } => {
                        stats.failed.fetch_add(1, Ordering::Relaxed);
                        let reason = format!("forward auth: {reason}");
                        tracing::warn!(%reason, "refusing a request");
                        if observe.is_active() {
                            record_fastcgi(
                                &observe,
                                &site.site.name,
                                &context,
                                &request,
                                resolved_peer,
                                502,
                                0,
                                started.elapsed(),
                            );
                        }
                        let page = error_page_for(pages, 502);
                        fastcgi::write_error_page(
                            stream.get_mut(),
                            request_id,
                            &reason,
                            ServerErrorKind::Backend,
                            None,
                            as_page(page.as_ref()),
                            &site.site.headers,
                        )?;
                        if !keep_conn {
                            return Ok(());
                        }
                        continue;
                    }
                }
            }
        }

        // **The context this front-end minted is what a backend must be told about**, when
        // propagation is on. Behind nginx the params carry whatever *nginx* put in
        // `HTTP_TRACEPARENT`, and relaying it verbatim would make this hop's span a sibling of the
        // backend's rather than its parent — the exact breakage `propagate` exists to prevent, one
        // hop further down. `begin` above has already decided whether the caller's header was read
        // at all, so this cannot disagree with it.
        let mut request = request;
        // Over whatever `nginx` sent: this server checked the credential, so this is who it is. On
        // a site with `basic_auth` or `forward_auth`, a path neither checked has no user —
        // `nginx`'s `$remote_user` is whatever name the client claimed.
        if let Some(user) = &remote_user {
            set_param(&mut request, b"AUTH_TYPE", auth_type.as_bytes());
            set_param(&mut request, b"REMOTE_USER", user.as_bytes());
        } else if site.site.basic_auth.is_some() || site.site.forward_auth.is_some() {
            request
                .params
                .retain(|(key, _)| key != b"AUTH_TYPE" && key != b"REMOTE_USER");
        }
        // Headers the auth service named travel to the backend as CGI headers, the same spelling
        // nginx would give them.
        for (name, value) in &copied_headers {
            let key = format!("HTTP_{}", name.to_ascii_uppercase().replace('-', "_"));
            set_param(&mut request, key.as_bytes(), value.as_bytes());
        }
        if let Some(traceparent) = observe.outbound_traceparent(&context) {
            match request
                .params
                .iter_mut()
                .find(|(key, _)| key.as_slice() == b"HTTP_TRACEPARENT")
            {
                Some(pair) => pair.1 = traceparent.into_bytes(),
                None => request
                    .params
                    .push((b"HTTP_TRACEPARENT".to_vec(), traceparent.into_bytes())),
            }
        }
        // And the call plane's address, for a backend whose application may reach it. Resolved
        // against the backend the *route table* selects, so a request routed away from the default
        // cannot inherit its token. `None` for a deployment without `[rpc]`, and for a backend that
        // granted nothing — which is the whole of the rule: an application that is not granted
        // anything is not told where the socket is.
        let default_backend = site
            .site
            .default_backend
            .as_deref()
            .unwrap_or_else(|| dispatcher.default_backend());
        let selected = dispatcher
            .backend_for_routes_or(&site.site.routes, &request, default_backend)
            .to_string();

        // **The path a backend reads, rewritten once the route has decided.** The same rule as the
        // HTTP front-end's, reached from a `PARAMS` block: `REQUEST_URI` is what the client asked
        // for and `PATH_INFO` is what the application dispatches on, and both move together so an
        // application that builds a link from one and routes on the other cannot disagree.
        //
        // `SCRIPT_FILENAME`/`SCRIPT_NAME` are untouched, and `Config::validate` is what guarantees
        // that is safe: `strip_prefix` is refused beside a backend that resolves scripts, so a
        // deployment that reached here named nothing for the router to have resolved.
        //
        // Resolved here rather than applied immediately: the redirect below and the route limit
        // above both read the client's path, and they must keep seeing it. Only the backend does.
        let strip_target = volucer_core::config::select_route(
            &site.site.routes,
            host.as_deref(),
            param(request.params.as_slice(), b"REQUEST_URI")
                .and_then(|uri| uri.split('?').next())
                .unwrap_or("/"),
        )
        .filter(|route| route.strip_prefix)
        .and_then(|route| {
            let target = param(request.params.as_slice(), b"REQUEST_URI").unwrap_or("/");
            volucer_core::config::strip_route_prefix(target, route.path_prefix.as_deref())
        });

        // **A redirect answers before anything is dispatched**, and it is answered here rather than
        // on the HTTP path alone because a deployment behind nginx almost never has `[server.http]`
        // at all: a redirect written in the route table would otherwise be unreachable in exactly
        // the deployment that needs it most.
        //
        // `REQUEST_URI` is what the client asked for, including the query, so `{path}` expands to the
        // same thing it does on the HTTP path — nginx's `fastcgi_params` sets it from `$request_uri`,
        // which is the raw request line's target rather than a decoded path.
        if let Some((redirect, prefix)) = volucer_core::config::select_route(
            &site.site.routes,
            host.as_deref(),
            param(request.params.as_slice(), b"REQUEST_URI")
                .and_then(|uri| uri.split('?').next())
                .unwrap_or("/"),
        )
        .and_then(|route| {
            route
                .redirect
                .as_ref()
                .map(|redirect| (redirect, route.path_prefix.as_deref()))
        }) {
            let path = param(request.params.as_slice(), b"REQUEST_URI")
                .map(|uri| uri.to_string())
                .unwrap_or_else(|| "/".to_string());
            let target = redirect.location_for(&path, prefix);
            stats.requests.fetch_add(1, Ordering::Relaxed);
            if observe.is_active() {
                // The record is written before the answer, like the refusals above and unlike a
                // backend's: there is no backend answer to wait for, so an order that waited for
                // one would log nothing.
                record_fastcgi(
                    &observe,
                    &site.site.name,
                    &context,
                    &request,
                    resolved_peer,
                    redirect.status,
                    0,
                    started.elapsed(),
                );
            }
            fastcgi::write_redirect(
                stream.get_mut(),
                request_id,
                redirect.status,
                &target,
                keep_conn,
                restricted,
                &site.site.headers,
            )?;
            requests_string = stats.requests.load(Ordering::Relaxed).to_string();
            if !keep_conn {
                return Ok(());
            }
            continue;
        }

        // **The rewritten path, applied to the backend's copy of the request.** Before the
        // `REMOTE_ADDR` write below rather than after it, so nothing this server sets is affected by
        // the removal list — the list is about what a *client* asserted.
        if let Some(target) = &strip_target {
            set_param(&mut request, b"REQUEST_URI", target.as_bytes());
            // The path half only: `PATH_INFO` is not a URI, and an application that appends it to a
            // link would otherwise produce `/api/send?x=1?y=2`.
            let path_only = target.split('?').next().unwrap_or(target);
            set_param(&mut request, b"PATH_INFO", path_only.as_bytes());
        }

        // **The client address the backend is told, from the same value everything else uses.**
        //
        // `REMOTE_ADDR` is what a worker or SAPI application reads as the client. The front-end's
        // own value is either nginx's statement or — for volucer's own worker backend — the socket
        // peer, so writing the resolved address makes it the same one the access log records and
        // the rate limit keys on. A deployment cannot then have three answers to "who visited".
        //
        // `None` (a unix socket) leaves the relayed value alone rather than erasing it: a socket
        // belongs to one host, so the front-end's param is the only address there is.
        if let Some(address) = resolved_peer {
            set_param(&mut request, b"REMOTE_ADDR", address.to_string().as_bytes());
        }

        // **The header is written once, from that same value** — the other half of the divergence
        // this phase exists to remove. A worker behind nginx used to receive the client's claim with
        // nothing after it, while an upstream behind the same nginx received claim-then-real: two
        // different answers for one configuration.
        //
        // Under `append` the front-end's chain is kept and ours follows, which is the rule a correct
        // origin reads. Under `replace` the chain is dropped first, so an origin that reads
        // left-most cannot be fooled by the client's own claim sitting in front.
        if let Some(address) = resolved_peer {
            let mut chain: Vec<u8> = Vec::new();
            if dispatcher.forwarded_for().keeps_the_clients_value() {
                if let Some(existing) = param(request.params.as_slice(), b"HTTP_X_FORWARDED_FOR") {
                    if !existing.trim().is_empty() {
                        chain.extend_from_slice(existing.trim().as_bytes());
                        chain.extend_from_slice(b", ");
                    }
                }
            }
            chain.extend_from_slice(address.to_string().as_bytes());
            set_param(&mut request, b"HTTP_X_FORWARDED_FOR", &chain);
        }

        // **A header a client may not assert, dropped before the backend reads it.** After the
        // write above rather than before it, so a name the operator stripped is not resurrected by
        // this server's own value: the list says the backend must not receive it at all.
        let stripped: &[String] = stripped_headers
            .get(&selected)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        apply_stripped(&mut request, stripped);

        dispatcher.inject_rpc_params(&selected, &mut request);

        let response = dispatcher.dispatch_to_relayed(
            &selected,
            &request,
            limits.max_stream_bytes,
            volucer_fcgi::Relay::for_threshold(limits.max_stream_bytes),
        );
        match response {
            Ok(crate::pool::Delivery::Buffered(mut response)) => {
                if restricted || !site.site.headers.is_empty() {
                    response.stdout = finish_head(&response.stdout, &site.site.headers, restricted);
                }
                stats.requests.fetch_add(1, Ordering::Relaxed);
                requests_string = stats.requests.load(Ordering::Relaxed).to_string();
                if !response.stderr.is_empty() {
                    // nginx puts this in its error log, which is where a
                    // developer looks first when PHP complains.
                    tracing::debug!(
                        stderr = %String::from_utf8_lossy(&response.stderr).trim_end(),
                        "backend wrote to STDERR"
                    );
                }
                fastcgi::write_response(
                    stream.get_mut(),
                    request_id,
                    &response.stdout,
                    &response.stderr,
                    keep_conn,
                )?;
                // **Logged after the answer is written, and that order is a decision.** A record
                // written before the bytes leave would claim a delivery that a failed write then
                // contradicts, and the write is the part that can fail. The status is the one the
                // backend actually sent — the same `parse` this front-end relies on, so the log
                // cannot disagree with what the client was told.
                let active = observe.is_active();
                let counted = dispatcher.request_metrics_enabled();
                if active || counted {
                    let elapsed = started.elapsed();
                    let (status, _, body) = response.parse();
                    if active {
                        record_fastcgi(
                            &observe,
                            &site.site.name,
                            &context,
                            &request,
                            resolved_peer,
                            status,
                            body.len() as u64,
                            elapsed,
                        );
                    }
                    if counted {
                        dispatcher.record_request(&selected, status, elapsed.as_secs_f64());
                    }
                }
            }
            Ok(crate::pool::Delivery::Relayed(mut relayed)) => {
                stats.requests.fetch_add(1, Ordering::Relaxed);
                requests_string = stats.requests.load(Ordering::Relaxed).to_string();
                let stderr = relayed.stderr();
                if !stderr.is_empty() {
                    tracing::debug!(
                        stderr = %String::from_utf8_lossy(&stderr).trim_end(),
                        "backend wrote to STDERR"
                    );
                }
                // The status and the header block are read from the head *before* the body is
                // relayed, so the access record can name the status the client will read without
                // waiting for a 1 GB response to finish. The byte count is the one the access log
                // already reports as `0` for a body of unknown size.
                if restricted || !site.site.headers.is_empty() {
                    relayed.head = finish_head(&relayed.head, &site.site.headers, restricted);
                }
                let (status, _) = relayed.parse();
                let (relayed_status, relayed_len) =
                    fastcgi::write_relayed(stream.get_mut(), request_id, &mut relayed)?;
                debug_assert_eq!(relayed_status, status);
                let active = observe.is_active();
                let counted = dispatcher.request_metrics_enabled();
                if active || counted {
                    let elapsed = started.elapsed();
                    if active {
                        record_fastcgi(
                            &observe,
                            &site.site.name,
                            &context,
                            &request,
                            resolved_peer,
                            status,
                            relayed_len,
                            elapsed,
                        );
                    }
                    if counted {
                        dispatcher.record_request(&selected, status, elapsed.as_secs_f64());
                    }
                }
            }
            Err(err) => {
                stats.failed.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(%err, "dispatch failed");
                // A failed request is logged too, and with the status the *client* will see. An
                // access log that only records successes is the one an operator needs least: the
                // 502s are why they are reading it.
                let status = server_error_status(&err);
                let active = observe.is_active();
                let counted = dispatcher.request_metrics_enabled();
                if active || counted {
                    let elapsed = started.elapsed();
                    if active {
                        record_fastcgi(
                            &observe,
                            &site.site.name,
                            &context,
                            &request,
                            resolved_peer,
                            status,
                            0,
                            elapsed,
                        );
                    }
                    if counted {
                        dispatcher.record_request(&selected, status, elapsed.as_secs_f64());
                    }
                }
                fastcgi::write_error_page(
                    stream.get_mut(),
                    request_id,
                    &err.to_string(),
                    match err {
                        ServerError::BodyTooLarge { .. } => ServerErrorKind::BodyTooLarge,
                        _ => ServerErrorKind::Backend,
                    },
                    None,
                    as_page(error_page_for(pages, server_error_status(&err)).as_ref()),
                    &site.site.headers,
                )?;
            }
        }

        if !keep_conn {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn limits_have_a_sane_default() {
        assert!(Limits::default().max_connections > 0);
    }

    #[test]
    fn a_shutdown_handle_stops_the_listener() {
        let flag = Arc::new(AtomicBool::new(false));
        let handle = ShutdownHandle {
            flag: Arc::clone(&flag),
        };
        assert!(!handle.is_shutting_down());
        handle.shutdown();
        assert!(handle.is_shutting_down());
        assert!(flag.load(Ordering::Relaxed));
    }

    #[test]
    fn binding_a_used_port_is_a_misconfiguration_not_a_panic() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = held.local_addr().expect("address").to_string();

        let config = volucer_core::config::Config {
            server: volucer_core::config::ServerConfig {
                fastcgi: Some(address.clone()),
                default_backend: Some("fpm".to_string()),
                routes: Vec::new(),
                ..Default::default()
            },
            // Nothing here has to start: the dispatcher is built but never used,
            // because binding fails first. An `external` backend pointing at a
            // port nothing listens on costs nothing and starts no process.
            backends: [(
                "fpm".to_string(),
                volucer_core::config::BackendConfig::External(
                    volucer_core::config::ExternalConfig {
                        active: None,
                        blue: None,
                        green: None,
                        socket: "127.0.0.1:1".to_string(),
                        max_connections: None,
                        request_timeout: None,
                        services: Vec::new(),
                        reload: None,
                        reload_timeout: None,
                        strip_headers: Vec::new(),
                    },
                ),
            )]
            .into_iter()
            .collect(),
            sites: BTreeMap::new(),
            ..volucer_core::config::Config::default()
        };
        let dispatcher =
            Dispatcher::from_config(&config, volucer_fcgi::Routing::default()).expect("dispatcher");

        let err = FastCgiListener::bind(
            &address,
            std::sync::Arc::new(dispatcher),
            std::sync::Arc::new(Sites::from_config(&config, std::path::Path::new("."))),
            Limits::default(),
        )
        .err()
        .unwrap_or_else(|| panic!("binding {address} should have failed"));
        assert!(matches!(err, ServerError::Misconfigured { .. }), "{err}");
        assert!(err.to_string().contains("cannot bind"), "{err}");
    }

    #[test]
    fn stats_start_at_zero() {
        let stats = Stats::default();
        assert_eq!(stats.snapshot(), (0, 0, 0, 0));
    }
}
