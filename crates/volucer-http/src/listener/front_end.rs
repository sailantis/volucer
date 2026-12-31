use super::*;

/// Every connection this listener is currently serving, and the signal that asks each one to finish.
///
/// # Why a registry rather than a `JoinSet`
///
/// A `JoinSet` can only be awaited to completion, which is the wrong shape here: a stop has a
/// **deadline**, so the two things needed are "ask every connection to finish politely" and "how
/// many are still open", both answerable at any instant. A `JoinSet` answers neither without
/// consuming the tasks.
///
/// # Why a `CancellationToken` per connection
///
/// `hyper-util`'s `Connection::graceful_shutdown` is `Pin`-based and must be driven from inside the
/// task that owns the connection future — it cannot be called from outside, because the future is
/// owned by the task. So the outside half is a signal the task selects on, and the task itself does
/// the graceful shutdown when it fires. `tokio_util::sync::CancellationToken` is already in the tree
/// under `tokio-util`'s `rt` feature, whose `io` half the static layer already uses for
/// `poll_read_buf`, so this is one workspace entry rather than a new dependency.
///
/// # What "graceful" means here, and what it does not
///
/// It stops the connection from accepting *new* requests and lets the one in flight finish. It does
/// **not** close an idle keep-alive connection immediately, which is deliberate: `hyper` finishes an
/// idle connection as soon as it observes the shutdown, so an idle client costs nothing to drain.
pub(crate) struct ConnectionRegistry {
    /// The tokens for connections that are still open, each with the id that identifies it.
    ///
    /// A `Mutex<Vec<(u64, CancellationToken)>>` rather than a map: the operations are "push one",
    /// "remove one" and "cancel all", all of which are O(n) on a `Vec` and all of which happen at
    /// most once per *connection* rather than once per request. A `HashMap` would allocate an entry
    /// per connection for no benefit here.
    ///
    /// The id exists because `CancellationToken` deliberately implements neither `PartialEq` nor a
    /// pointer-identity comparison — two tokens are distinct by construction, so there is no
    /// "same token" test to use. A counter is what makes "forget *this* one" expressible.
    open: std::sync::Mutex<Vec<(u64, tokio_util::sync::CancellationToken)>>,
    /// The next connection id. Monotonic and never reused, so a stale id cannot match a live one.
    next_id: AtomicU64,
}

impl ConnectionRegistry {
    pub(super) fn new() -> Self {
        ConnectionRegistry {
            open: std::sync::Mutex::new(Vec::new()),
            next_id: AtomicU64::new(0),
        }
    }

    /// Register a connection, returning its id and the token its task selects on.
    ///
    /// The token is cancelled immediately if a stop has already been requested, which is the race
    /// this has to get right: a connection accepted in the same instant the signal arrives must not
    /// be admitted to a listener that is draining.
    pub(super) fn register(
        &self,
        stopping: &AtomicBool,
    ) -> (u64, tokio_util::sync::CancellationToken) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let token = tokio_util::sync::CancellationToken::new();
        if stopping.load(Ordering::SeqCst) {
            token.cancel();
        }
        self.open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((id, token.clone()));
        (id, token)
    }

    /// Forget a connection that has finished. Idempotent.
    pub(super) fn forget(&self, id: u64) {
        let mut open = self
            .open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        open.retain(|(held, _)| *held != id);
    }

    /// Ask every open connection to finish its current request and stop.
    pub(super) fn cancel_all(&self) {
        let open = self
            .open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (_, token) in open.iter() {
            token.cancel();
        }
    }

    pub(super) fn open_count(&self) -> usize {
        self.open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

/// How many HTTP connections are open per client IP, for `max_connections_per_ip`.
///
/// **Shared across the `SO_REUSEPORT` accept loops through `Arc<FrontEnd>`.** A counter owned by
/// one runtime thread would let a client open one connection per thread — exceeding the limit by
/// the thread count — which is the same class of mistake the global `max_connections` counter
/// avoids by living on the shared `HttpStats`.
///
/// The map holds only addresses that currently have a connection, and an entry is removed when
/// its count reaches zero, so a long-running deployment does not accumulate every client address it
/// has ever seen. Nothing is recorded at all when the limit is off (`0`): the accept loop skips
/// this structure entirely, which is the unconfigured deployment's hot path.
pub(crate) struct PeerConnections {
    counts: std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, usize>>,
}

impl PeerConnections {
    pub(super) fn new() -> Self {
        PeerConnections {
            counts: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Reserve one slot for `ip` if it holds fewer than `limit` connections.
    ///
    /// `limit` must be non-zero; the caller checks `max_connections_per_ip != 0` so the disabled
    /// case never touches the map. Returns `None` when the limit is reached, and a guard that
    /// releases the slot when dropped on success.
    pub(crate) fn acquire(
        self: &Arc<Self>,
        ip: std::net::IpAddr,
        limit: usize,
    ) -> Option<PeerConnectionGuard> {
        let mut counts = self
            .counts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let count = counts.entry(ip).or_insert(0);
        if *count >= limit {
            return None;
        }
        *count += 1;
        Some(PeerConnectionGuard {
            connections: Arc::clone(self),
            ip,
        })
    }

    fn release(&self, ip: std::net::IpAddr) {
        let mut counts = self
            .counts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = counts.get_mut(&ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&ip);
            }
        }
    }

    /// The number of connections currently held for `ip`, for tests.
    #[cfg(test)]
    pub(crate) fn count(&self, ip: std::net::IpAddr) -> usize {
        self.counts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&ip)
            .copied()
            .unwrap_or(0)
    }
}

/// One connection's reservation in [`PeerConnections`], released on drop.
///
/// Held by the connection task for exactly as long as the connection is served, the same lifetime
/// as the `ConnectionRegistry` entry and the `stats.connections` increment — so a failed handshake
/// or a clean keep-alive close both return the slot by the same mechanism.
pub(crate) struct PeerConnectionGuard {
    connections: Arc<PeerConnections>,
    ip: std::net::IpAddr,
}

impl Drop for PeerConnectionGuard {
    fn drop(&mut self) {
        self.connections.release(self.ip);
    }
}

/// Everything one connection needs, shared across tasks.
///
/// `pub(crate)` because the HTTP/3 listener is a sibling module that must hand a request to the
/// same request path: a second copy of the fields there is a second `HttpStats` and therefore two
/// sets of counters for one process. The fields stay private to the module, and what the sibling
/// needs is reached through the accessors in `impl FrontEnd` below.
pub(crate) struct FrontEnd {
    /// Shared without a lock of its own: the dispatcher and its backends
    /// synchronise internally, per backend slot, so requests to different
    /// workers genuinely run at the same time.
    pub(super) dispatcher: Arc<Dispatcher>,
    /// The process's one registry, which a reload applies through.
    ///
    /// Held so this listener's [`ReloadHandle`] can move *every* front-end rather than only its
    /// own snapshot-holder. Without it a reload would be correct for one protocol and wrong for
    /// the other, which no single-protocol test can see.
    pub(super) registry: Arc<Registry>,
    /// Everything this listener derives from the table, behind **one** pointer.
    ///
    /// One handle rather than one per field, and that is the whole correctness of a reload
    /// under load: three separate swaps would let a request take the new site table and the
    /// old routing map, which is two answers to one question. The failure would not look
    /// like a race — it would look like a site serving the wrong document root, once, under
    /// load, and be blamed on the filesystem.
    ///
    /// See [`Reloaded`] for what is in it and [`FrontEnd::state`] for how the request path
    /// reads it.
    pub(super) state: Arc<Swappable<Reloaded>>,
    /// TLS, when this listener speaks it.
    ///
    /// The **resolver**, not the acceptor: rustls owns the acceptor and the
    /// [`rustls::ServerConfig`] inside it for the life of the listener, so those cannot be
    /// replaced. The resolver can, and it is what decides which certificate a handshake is
    /// served — so a certificate that arrives while the process is running is presented on the
    /// next handshake rather than the next restart. See [`crate::tls::SniResolver`].
    pub(super) tls: Option<Arc<crate::tls::SniResolver>>,
    pub(super) limits: HttpLimits,
    pub(super) stats: Arc<HttpStats>,
    pub(super) shutdown: Arc<AtomicBool>,
    /// The port this listener is bound to, for `SERVER_PORT` when the client
    /// sends no `Host`.
    ///
    /// `None` on a unix socket listener. See [`LocalAddress`].
    pub(super) server_port: Option<u16>,
    /// The port a redirect should name, when it differs from this listener's own.
    ///
    /// Here rather than resolved per request because it is a property of the socket: a redirect
    /// must name the endpoint that actually speaks TLS, and only the listener knows where that is.
    /// Whether any given request *is* redirected is a site's answer, not this one's.
    ///
    /// **`None` means this listener cannot redirect at all**, which is a unix socket's answer.
    pub(super) https_port: Option<Option<u16>>,
    /// Request identity and the access log, shared with the FastCGI front-end.
    ///
    /// One `Arc` for the process rather than one per listener, for the reason the site table is:
    /// a deployment behind nginx runs both front-ends, and two access logs would mean the same
    /// application's requests appear in two files depending on which front-end received them.
    pub(super) observe: Arc<volucer_observe::Observability>,
    /// Whose forwarded headers are believed. Off resolves every request to its own peer.
    ///
    /// Beside `observe` because it is the same kind of thing — a process-wide decision both
    /// front-ends share — and because the two are read at the same point in the request path: the
    /// address that is logged is the address the policy resolved.
    pub(super) client_ip: Arc<volucer_core::ClientIpPolicy>,
    /// The rate limit, when the deployment asked for one.
    ///
    /// **One instance for the process**, shared with the FastCGI front-end: two limiters would give
    /// a client twice the configured allowance depending on which protocol took the request. It is
    /// `None` — not a policy that allows everything — when no `[server.rate_limit]` table exists, so
    /// the request path does one `Option` check and touches no map, no clock and no lock.
    ///
    /// An [`RateLimitCell`] rather than a plain `Option<Arc<…>>` because the limit is **reloadable**
    /// — see [`ReloadHandles::rate_limit`]. The load is one pointer read, which is the same cost the
    /// `None` check had.
    pub(super) rate_limit: Arc<RateLimitCell>,
    /// Which client addresses may reach this server at all, when the deployment asked.
    ///
    /// **The same cell both front-ends hold**, and read before anything else in the request path —
    /// see [`AccessCell`] for why it is process-wide rather than per site. `None` when there is no
    /// `[server.access]` table, so an unconfigured deployment's request path costs one pointer read.
    pub(super) access: Arc<AccessCell>,
    /// The `Alt-Svc` header value that advertises this process's HTTP/3 endpoint, if there is one.
    ///
    /// **Without this header no browser ever finds the UDP listener.** A page served over
    /// TCP returns normally and the browser has no reason to try QUIC; `Alt-Svc` is the only
    /// mechanism that says "this name is also reachable at that address, over that protocol, for
    /// this long". So a `[server.http3]` table without it is a listener that exists and is never
    /// used — "supported" rather than "used".
    ///
    /// `None` on every deployment without `[server.http3]`, and on the HTTP/3 listener itself (a
    /// response over QUIC must not advertise the connection the client is already using).
    ///
    /// Stored as a rendered [`HeaderValue`] rather than as a port and a lifetime, because the value
    /// is written on every response and formatting it per request would allocate on the hot path
    /// for a string that never changes.
    pub(super) alt_svc: Option<HeaderValue>,
    /// Every connection this listener is serving, so a stop can ask them to finish.
    pub(super) connections: ConnectionRegistry,
    /// Connections currently open per client IP, for `[server] max_connections_per_ip`.
    pub(super) peer_connections: Arc<PeerConnections>,
    /// The listener-wide stop signal, for work that outlives a connection task.
    ///
    /// **A protocol switch needs this and a connection token cannot serve.** A splice is spawned by
    /// the request task and outlives it, so the token that task holds says "this connection is
    /// done" at exactly the moment the tunnel is *starting*. This one says "the listener is
    /// stopping", which is the event a tunnel actually needs to react to.
    ///
    /// Cancelled by [`drain_until`], in the same pass that cancels every connection: the drain asks
    /// the whole listener to stop, and both kinds of holder respond. A tunnel that starts after the
    /// stop was requested finds it already cancelled and closes at once, which is the right answer
    /// for a switch arriving during a drain.
    pub(super) stop: tokio_util::sync::CancellationToken,
    /// How long a stop may wait for those connections to finish.
    ///
    /// Here rather than read from the configuration at stop time, because the configuration a
    /// listener was built with is the one its drain budget was chosen from — and a reload cannot
    /// change a shutdown decision, which is the same rule the restart-only list states.
    /// Set by whichever runtime thread logs the shutdown summary, so N threads print one line.
    pub(super) stop_reported: AtomicBool,
    pub(super) shutdown_timeout: Duration,
    /// Forward-auth clients, one per `[forward_auth]` policy, built on first use.
    ///
    /// On the listener rather than in a request: a client owns a connection pool, so building one
    /// per request would dial the auth service's socket every time. Entries whose policy no site
    /// holds after a reload are pruned when the next client is added.
    pub(super) forward_auth: volucer_server::ForwardAuthPool,
}

impl FrontEnd {
    /// The client address a request on this listener resolves to: the socket peer, with the
    /// trusted forwarded headers of `[server.proxy]` applied. One function so TCP, FastCGI and
    /// HTTP/3 cannot resolve the same request to different clients.
    #[cfg(feature = "http3")]
    pub(crate) fn resolve_client(
        &self,
        peer: std::net::IpAddr,
        headers: &hyper::HeaderMap,
    ) -> std::net::IpAddr {
        self.client_ip
            .resolve(peer, None, &super::request::HttpHeaders(headers))
    }

    /// Everything one listener needs, assembled in one place.
    ///
    /// A constructor rather than a struct literal because there are now two listeners — TCP and
    /// QUIC — and a literal in each would let one be given the other's port, or a field be added
    /// to one and forgotten in the other. The two differences that *should* exist are arguments
    /// here: `https_port` is `None` on QUIC (a redirect is a cleartext answer and QUIC has no
    /// cleartext), and `tls` is always `Some` there (QUIC is TLS 1.3 by definition).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        dispatcher: Arc<Dispatcher>,
        registry: Arc<Registry>,
        state: Arc<Swappable<Reloaded>>,
        tls: Option<Arc<crate::tls::SniResolver>>,
        limits: HttpLimits,
        local: LocalAddress,
        observe: Arc<volucer_observe::Observability>,
        client_ip: Arc<volucer_core::ClientIpPolicy>,
        rate_limit: Arc<RateLimitCell>,
        access: Arc<AccessCell>,
        alt_svc: Option<HeaderValue>,
        shutdown_timeout: Duration,
    ) -> Self {
        FrontEnd {
            dispatcher,
            registry,
            state,
            tls,
            limits,
            stats: Arc::new(HttpStats::default()),
            shutdown: Arc::new(AtomicBool::new(false)),
            server_port: local.port,
            https_port: local.https_port,
            observe,
            client_ip,
            rate_limit,
            access,
            alt_svc,
            connections: ConnectionRegistry::new(),
            peer_connections: Arc::new(PeerConnections::new()),
            stop: tokio_util::sync::CancellationToken::new(),
            stop_reported: AtomicBool::new(false),
            shutdown_timeout,
            forward_auth: volucer_server::ForwardAuthPool::new(),
        }
    }

    /// The listener-wide stop token, for a splice that outlives its connection task.
    pub(crate) fn shutdown_token(&self) -> tokio_util::sync::CancellationToken {
        self.stop.clone()
    }

    /// A snapshot of the reloadable state, taken once per request.
    ///
    /// The single load is the point: everything downstream — site resolution, the routing
    /// map, the static layer — reads from the value this returns, so a request is served
    /// under exactly one configuration even if a reload lands while it is in flight. A
    /// reload therefore affects the *next* request, which is the only ordering that can be
    /// explained to an operator.
    pub(crate) fn state(&self) -> Arc<Reloaded> {
        self.state.load()
    }

    /// The statistics handle, shared with the accept loops.
    ///
    /// An `Arc` rather than a `&HttpStats` because both accept loops hand a clone to the per-
    /// connection task, and the HTTP/3 listener keeps one to report at shutdown.
    #[cfg(feature = "http3")]
    pub(crate) fn stats(&self) -> Arc<HttpStats> {
        Arc::clone(&self.stats)
    }

    /// The connection counter, for the accept loops to increment and decrement.
    #[cfg(feature = "http3")]
    pub(crate) fn connections(&self) -> &AtomicUsize {
        &self.stats.connections
    }

    /// The refused-connection counter.
    #[cfg(feature = "http3")]
    pub(crate) fn rejected(&self) -> &AtomicUsize {
        &self.stats.rejected
    }

    /// The listener's limits, for the HTTP/3 accept loop.
    #[cfg(feature = "http3")]
    pub(crate) fn limits(&self) -> HttpLimits {
        self.limits
    }

    /// The per-IP connection counter, for the HTTP/3 accept loop.
    #[cfg(feature = "http3")]
    pub(crate) fn peer_connections(&self) -> &Arc<PeerConnections> {
        &self.peer_connections
    }

    /// A stop handle for this front-end, so a second listener shares the process's one signal.
    #[cfg(feature = "http3")]
    pub(crate) fn shutdown_handle(&self) -> HttpShutdown {
        HttpShutdown {
            flag: Arc::clone(&self.shutdown),
        }
    }
}
