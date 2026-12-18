use super::*;

/// The key the default site's routing is stored under.
///
/// A name that cannot collide with a site's own, because a site name comes from a TOML
/// table key and `<>` is not valid in a bare TOML key.
pub const DEFAULT_SITE_KEY: &str = "<default>";

/// A running HTTP listener.
pub struct HttpListener {
    /// The endpoint as configured, for the startup line and for the case a unix socket path
    /// describes better than any address could.
    address: String,
    listener: BoundListener,
    front_end: Arc<FrontEnd>,
    /// TLS, when `[server.tls]` is configured. `None` is a plaintext listener, and that is
    /// the whole of the cost when TLS is off: no accept wrapping, no peek, no TLS type built.
    tls: Option<Arc<tokio_rustls::TlsAcceptor>>,
    /// Also answer cleartext on the TLS port (`[server.tls].plain`).
    ///
    /// Only ever true with `tls` set. The first byte decides which of the two paths a
    /// connection takes, which is what nginx's `ssl_preread` does — a TLS record always begins
    /// `0x16`, a plaintext request begins an ASCII method letter.
    accept_plain: bool,
}

/// What a listener's own socket says about the requests arriving on it.
///
/// Grouped rather than passed as three arguments, because the three travel together and one of them
/// changes shape: a TCP listener has a port and a reachable IP, and a unix socket has neither. A
/// request served over a socket with no port must not be told a port — `SERVER_PORT` reaching PHP as
/// an invented number is the kind of value an application builds an absolute URL from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalAddress {
    /// The port this listener is bound to, for `SERVER_PORT` and for a redirect's authority.
    ///
    /// `None` on a unix socket. It is threaded through as an `Option` all the way to
    /// [`split_host`] rather than defaulted, because the fallback for a request that sent no `Host`
    /// is `localhost`, and `localhost:` with no port is the truthful answer for a socket that has
    /// none.
    pub(crate) port: Option<u16>,
    /// The port a redirect should name, when it differs from this listener's own.
    ///
    /// `None` here means "this listener cannot redirect at all", which is the unix socket's answer:
    /// there is no `https://` endpoint on a path, so a cleartext request to a site that asks for TLS
    /// has nowhere to be sent. `Some(None)` would be a third state with no meaning, so the outer
    /// `Option` is the listener's capability and the inner one is the target port.
    pub(crate) https_port: Option<Option<u16>>,
}

/// A running HTTP listener on a dedicated runtime thread.
///
/// This is how a blocking caller — `volucer serve`, whose FastCGI listener owns
/// the main thread — runs an HTTP front-end: the runtime is created here, lives on
/// a thread that exists only for it, and is torn down by [`RunningHttp::stop`].
/// The alternative would be an async `main`, which drags the whole program into
/// the runtime instead of leaving it at this boundary.
///
/// The runtime is deliberately *not* stored: it is moved onto the listener's
/// thread and dropped there, which is what the runtime requires. The handle kept
/// here is the shutdown flag and the threads, which is all a caller needs.
pub struct RunningHttp {
    shutdown: HttpShutdown,
    /// One join handle per runtime thread. `serve` runs one per `threads` when the listener can
    /// give each its own `SO_REUSEPORT` socket (see [`RunningHttp::start_with_tls`]), and one
    /// multi-threaded runtime otherwise.
    threads: Vec<std::thread::JoinHandle<()>>,
    /// The bound TCP address, or `None` for a unix socket.
    address: Option<SocketAddr>,
    /// The endpoint as configured, which is what a unix socket has in place of an address.
    ///
    /// Kept rather than derived, because a socket path is not an address: `serve` prints this when
    /// `address` is absent, and inventing a `SocketAddr` to print instead would name a port that
    /// does not exist.
    configured: String,
    stats: Arc<HttpStats>,
    /// What a reload replaces, taken before the listener moved onto its thread.
    reload: ReloadHandle,
}

impl RunningHttp {
    /// Bind a listener and start it on a dedicated runtime thread.
    ///
    /// Returns once the listener is bound and the thread is accepting, so a port
    /// conflict is reported to the caller rather than to a thread.
    ///
    /// A listener on its own still gets a registry of its own, because that is what a reload
    /// applies through — a reload is a property of the process, not of having two listeners.
    pub fn start(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        sites: Arc<Sites>,
        limits: HttpLimits,
    ) -> Result<Self> {
        let registry = Arc::new(Registry::new(SharedState::new((*sites).clone())));
        Self::start_with_tls(
            address,
            dispatcher,
            ReloadHandles::new(registry),
            limits,
            ListenerSettings::default(),
        )
    }

    /// [`RunningHttp::start`], with TLS and/or a redirect.
    ///
    /// The handles are the process's reload path, passed in rather than built here: a listener
    /// that built its own registry would be one no reload reaches.
    pub fn start_with_tls(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        handles: ReloadHandles,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
    ) -> Result<Self> {
        // **On unix, with a thread count `tokio` would have run as a multi-threaded pool, the
        // front-end runs one single-threaded runtime per thread, each with its own `SO_REUSEPORT`
        // socket bound to the same address.**
        //
        // This is the architecture fix for the two measured costs of the multi-threaded runtime:
        // every request's client task and its pooled upstream connection task could be scheduled
        // on different worker threads, and the wake between them is a futex each way (four per
        // request at c=128); and the timers both tasks use share one driver whose handle lock
        // contended. On a current-thread runtime every task and its I/O live on the same thread,
        // so neither wake crosses a thread, and `threads` threads still write to `threads` sockets
        // in parallel — the same shape nginx's worker processes have.
        //
        // `threads` is read from the settings; `None` (the default, and `TOKIO_WORKER_THREADS`'s
        // path) keeps the single multi-threaded runtime `tokio` sizes itself, and a unix-socket
        // listener cannot share one path across sockets, so it keeps that shape too.
        #[cfg(all(
            unix,
            not(any(
                target_os = "solaris",
                target_os = "illumos",
                target_os = "cygwin",
                target_os = "nuttx"
            ))
        ))]
        if let Some(threads) = settings.threads.filter(|threads| *threads > 1) {
            if let Ok(volucer_core::config::Listener::Tcp(bound)) =
                volucer_core::config::parse_listener(address)
            {
                return Self::start_one_runtime_per_thread(
                    address, bound, dispatcher, handles, limits, settings, threads,
                );
            }
        }

        // **`worker_threads` is set only when the deployment asked.** Passing it unconditionally
        // would replace `tokio`'s own `available_parallelism()` default with a number this crate
        // chose, and the two agree only on a machine with no cgroup quota and no affinity mask —
        // which is exactly the case the key exists for, so the default has to stay `tokio`'s.
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.enable_all();
        if let Some(threads) = settings.threads {
            builder.worker_threads(threads);
        }
        let runtime = builder.build().map_err(HttpError::Runtime)?;

        let listener = runtime.block_on(HttpListener::bind_with_resolver(
            address, dispatcher, handles, limits, settings,
        ))?;
        // The configured endpoint, and the bound address beside it: a unix socket has the former and
        // not the latter, and reporting `(unix:/run/volucer.sock)` where a `SocketAddr` is expected
        // would be a number nobody could match to their file.
        let configured = listener.configured_address().to_string();
        let bound = listener.local_addr();
        let shutdown = listener.shutdown_handle();
        let stats = listener.stats();
        // Before `run` consumes the listener, and that is the only moment it can be taken.
        let reload = listener.reload_handle();

        let thread = std::thread::spawn(move || {
            // The runtime is owned by this thread and dropped when the listener
            // stops, which is the order `tokio` requires.
            if let Err(err) = runtime.block_on(listener.run()) {
                tracing::warn!(%err, "http listener stopped with an error");
            }
        });

        Ok(RunningHttp {
            shutdown,
            threads: vec![thread],
            address: bound,
            configured,
            stats,
            reload,
        })
    }

    /// One single-threaded runtime per thread, each accepting on its own `SO_REUSEPORT` socket.
    ///
    /// The front-end — stats, connection registry, shutdown flag, reloadable state — is built
    /// **once**, by the first listener, and every other socket shares it through an `Arc`, so
    /// `max_connections`, the drain and the statistics are process-wide exactly as they were on
    /// one runtime.
    ///
    /// Every socket is bound inside the runtime that will poll it: a `tokio` listener's
    /// registration belongs to the runtime that created it.
    #[cfg(all(
        unix,
        not(any(
            target_os = "solaris",
            target_os = "illumos",
            target_os = "cygwin",
            target_os = "nuttx"
        ))
    ))]
    fn start_one_runtime_per_thread(
        address: &str,
        bound: SocketAddr,
        dispatcher: Arc<Dispatcher>,
        handles: ReloadHandles,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
        threads: usize,
    ) -> Result<Self> {
        let build = || -> Result<tokio::runtime::Runtime> {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(HttpError::Runtime)
        };

        let first_runtime = build()?;
        // The first socket is bound with `SO_REUSEPORT` too, so the later sockets can join it on
        // the same address. With port 0 the kernel picks the port here and the others join that
        // one.
        let first = first_runtime.block_on(HttpListener::bind_with_resolver_reuse(
            address, dispatcher, handles, limits, settings, true,
        ))?;
        let configured = first.configured_address().to_string();
        let bound = first.local_addr().unwrap_or(bound);
        let shutdown = first.shutdown_handle();
        let stats = first.stats();
        let reload = first.reload_handle();

        let mut runtimes: Vec<(tokio::runtime::Runtime, HttpListener)> =
            Vec::with_capacity(threads);
        runtimes.push((first_runtime, first));
        for _ in 1..threads {
            let runtime = build()?;
            // Shares the first listener's `FrontEnd`; only the socket is new.
            let listener = runtime.block_on(runtimes[0].1.additional_reuse_socket(bound))?;
            runtimes.push((runtime, listener));
        }

        let mut spawned = Vec::with_capacity(threads);
        for (runtime, listener) in runtimes {
            spawned.push(std::thread::spawn(move || {
                // A current-thread runtime is entered by `block_on` for its whole life; every task
                // spawned by the listener runs on this thread.
                if let Err(err) = runtime.block_on(listener.run()) {
                    tracing::warn!(%err, "http listener stopped with an error");
                }
            }));
        }

        Ok(RunningHttp {
            shutdown,
            threads: spawned,
            address: Some(bound),
            configured,
            stats,
            reload,
        })
    }

    /// The address actually bound.
    ///
    /// `None` for a unix socket, which has no address. See [`RunningHttp::configured_address`].
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.address
    }

    /// The endpoint as configured, which is what a unix socket has in place of an address.
    pub fn configured_address(&self) -> &str {
        &self.configured
    }

    /// A handle that replaces what this listener is serving, without a restart.
    ///
    /// What a signal handler holds. Cloned rather than borrowed because the caller usually
    /// wants to move it into a closure that outlives this struct's use as a listener.
    pub fn reload_handle(&self) -> ReloadHandle {
        self.reload.clone()
    }

    /// Statistics, for logging at shutdown.
    pub fn stats(&self) -> Arc<HttpStats> {
        Arc::clone(&self.stats)
    }

    /// Stop the listener and wait for its thread to finish.
    ///
    /// Waiting matters: the dispatcher lives inside the listener, and the worker
    /// pool reaps its processes when it is dropped. Returning before that would
    /// leave PHP processes behind.
    pub fn stop(self) {
        drop(self);
    }

    fn stop_inner(&mut self) {
        self.shutdown.shutdown();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Drop for RunningHttp {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

impl HttpListener {
    /// Bind a listener.
    ///
    /// An async function because a `tokio` socket can only be created inside a
    /// runtime — which is the visible tip of the boundary this crate exists to
    /// draw. Binding happens before `run` so a port conflict is reported before
    /// any backend is reached.
    ///
    /// The site table is wrapped in its own [`SharedState`], so a caller with a single listener
    /// has nothing extra to build. A caller with more than one front-end must use
    /// [`HttpListener::bind_with_resolver`] with handles it shares, or a reload would move only
    /// the HTTP listener's copy.
    ///
    /// A listener on its own still gets a registry of its own, because that is what a reload
    /// applies through — a reload is a property of the process, not of having two listeners.
    pub async fn bind(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        sites: Arc<Sites>,
        limits: HttpLimits,
    ) -> Result<Self> {
        Self::bind_with_tls(
            address,
            dispatcher,
            sites,
            limits,
            ListenerSettings::default(),
        )
        .await
    }

    /// [`HttpListener::bind`], with the TLS settings and the directory certificate paths
    /// resolve against.
    ///
    /// The resolver is built here rather than per connection, and a certificate that cannot
    /// load fails this call — before the port is bound — so a misconfigured deployment is
    /// reported once rather than as a listener that accepts and then fails every handshake.
    pub async fn bind_with_tls(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        sites: Arc<Sites>,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
    ) -> Result<Self> {
        // A listener on its own still needs a registry, because that is what a reload applies
        // through — and a reload is a property of the process, not of having several front-ends.
        let registry = Arc::new(Registry::new(SharedState::new((*sites).clone())));
        let mut handles = ReloadHandles::new(registry);
        if let Some(tls) = settings.tls {
            handles = handles.with_tls(Arc::new(
                crate::tls::SniResolver::from_config(tls.config, tls.config_dir).map_err(
                    |source| HttpError::Tls {
                        reason: source.to_string(),
                    },
                )?,
            ));
        }
        Self::bind_with_resolver(address, dispatcher, handles, limits, settings).await
    }

    /// [`HttpListener::bind_with_tls`], around a site table and resolver another listener shares.
    ///
    /// The table arrives as a [`SharedState`] because it is **shared**, not owned: a deployment
    /// runs an HTTP listener and possibly a FastCGI one, and a reload that moved only one of them
    /// would take effect on one protocol and not the other. A listener that built its own table
    /// from the config would be exactly that one.
    ///
    /// The resolver comes from the handle rather than as a separate argument, because the resolver
    /// and the registry have to travel together: they are the two things a reload replaces, and a
    /// listener that took one from the caller and built the other itself would be half-reachable.
    ///
    /// The resolver's own documentation covers the certificate side: the table this starts with is
    /// the one passed in, and **no certificate file is read**. That is what lets a deployment whose
    /// certificate does not exist yet — ACME — bind its port, and the resolver is then the handle a
    /// renewal goes through.
    ///
    /// `settings.tls` is still read: `min_version` and `alpn` are properties of the
    /// [`rustls::ServerConfig`], not of a certificate, and they are restart-only (§ the
    /// [`crate::tls`] module doc). A resolver with a `settings.tls` of `None` is refused rather
    /// than ignored, because a resolver nothing consults is a certificate table the caller
    /// believes is serving.
    pub async fn bind_with_resolver(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        handles: ReloadHandles,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
    ) -> Result<Self> {
        Self::bind_with_resolver_reuse(address, dispatcher, handles, limits, settings, false).await
    }

    /// [`HttpListener::bind_with_resolver`], optionally binding its socket with `SO_REUSEPORT` so
    /// sibling listeners can share the address — one per single-threaded runtime.
    ///
    /// `reuse_port` is only meaningful on unix; on other platforms it is ignored, and the socket is
    /// bound exactly as `bind_with_resolver` binds it.
    pub(crate) async fn bind_with_resolver_reuse(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        handles: ReloadHandles,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
        reuse_port: bool,
    ) -> Result<Self> {
        // The redirect *target* comes from the listener's own settings, so a plaintext listener in
        // a split :80/:443 deployment can name the `https` port with no TLS of its own — which is
        // exactly why this is separate from `tls` rather than derived from it.
        let requested_https_port = settings.https_port;
        let resolver = handles.tls.clone();

        // The `Alt-Svc` value, rendered once here rather than per response. `None` when this
        // process serves no HTTP/3, or when this *is* the HTTP/3 listener.
        //
        // The `ma=` lifetime comes from `[server.http3].alt_svc_max_age`; the port from the
        // caller, because only a bound socket knows which port it got.
        let alt_svc = settings.alt_svc_port.and_then(|port| {
            let http3 = settings.tls?.config.server.http3.as_ref()?;
            HeaderValue::from_str(&http3.alt_svc_value(port)).ok()
        });

        if resolver.is_some() && settings.tls.is_none() {
            return Err(HttpError::Tls {
                reason: "a certificate resolver was given to a listener with no TLS settings, so \
                         nothing would consult it"
                    .to_string(),
            });
        }

        // The acceptor is built before the port is bound, and its failure is reported as a
        // configuration error: a certificate that cannot be read must not become a listener.
        //
        // The order is the point rather than a detail. Binding first and loading afterwards fails
        // safely but *late*, and it fails after `serve` has already printed the listener lines —
        // so an operator on a `:80`/`:443` deployment reads that both ports came up and then reads
        // an error, and a service manager that restarts on failure takes and releases the port in
        // a loop, with every client arriving in the window getting nothing. Nothing is bound here
        // until the certificate table that would serve it is in place.
        //
        // The resolver is kept as well as the acceptor, and that pair is not redundant: the
        // acceptor holds a `ServerConfig` that rustls will not let us rebuild, while the
        // resolver behind it is what a reload replaces. Keeping only the acceptor would make a
        // renewed certificate wait for a restart.
        let (acceptor, resolver, accept_plain) = match (settings.tls, resolver) {
            (Some(tls), Some(resolver)) => {
                let server =
                    crate::tls::server_config(tls.config, tls.config_dir, Arc::clone(&resolver))
                        .map_err(|source| HttpError::Tls {
                            reason: source.to_string(),
                        })?;
                tracing::info!(
                    named_certificates = resolver.named_certificates(),
                    alpn = ?server.alpn_protocols.iter()
                        .map(|p| String::from_utf8_lossy(p).into_owned())
                        .collect::<Vec<_>>(),
                    plaintext_accepted = tls.config.server.tls.as_ref()
                        .is_some_and(|t| t.plain),
                    "TLS enabled"
                );
                (
                    Some(Arc::new(tokio_rustls::TlsAcceptor::from(server))),
                    Some(resolver),
                    tls.config.server.tls.as_ref().is_some_and(|t| t.plain),
                )
            }
            // Refused above, so this cannot be reached; kept as an explicit arm rather than an
            // `unreachable!()` so that removing that check could never become a panic in a
            // listener.
            (None, Some(_)) => {
                return Err(HttpError::Tls {
                    reason: "a certificate resolver was given to a listener with no TLS settings"
                        .to_string(),
                })
            }
            (None, None) => (None, None, false),
            // TLS settings with no resolver: the caller wanted TLS and supplied no certificate
            // table. Building one here would mean reading a file, which is the call that refuses
            // a certificate that is not there *yet*.
            (Some(_), None) => {
                return Err(HttpError::Tls {
                    reason: "TLS is configured but no certificate table was supplied; use \
                             `bind_with_tls` to load one from the configuration"
                        .to_string(),
                })
            }
        };

        let listener = bind_listener_with(address, reuse_port).await?;
        // The bound port, which matters when port 0 was requested. The port is needed here rather
        // than by the caller because only the listener knows what it got, and it is `None` for a
        // unix socket — which has no port to report and must not be given one to report.
        let port = listener.port();

        // A redirect names the `https` port when there is a separate one, and this listener's own
        // port when TLS shares it. `requested_https_port.unwrap_or(port)` covers both, because
        // `bind` sets `https_port` only for the split case — and with TLS on this port, redirecting
        // cleartext to `https://host:this-port` is a real redirect to a real endpoint, not a loop,
        // since the client comes back speaking TLS.
        //
        // `None` for the whole value on a listener with no port: a unix socket cannot be redirected
        // to an `https://` endpoint, so the capability is absent rather than false. Every reader
        // below treats that as "no redirect", which is the truthful answer.
        let local = LocalAddress {
            port,
            https_port: port.map(|port| Some(requested_https_port.unwrap_or(port))),
        };

        // Which sites redirect is the *site table's* answer, so the report is derived from the
        // same table the request path reads rather than from a listener flag. A listener only
        // knows whether it can redirect at all: it must be able to receive cleartext.
        let table = handles.shared.sites();
        let redirecting: Vec<&str> = std::iter::once(table.default_site())
            .chain(table.named().values())
            .filter(|site| site.redirect_to_https)
            .map(|site| site.name.as_str())
            .collect();
        if accept_plain && !redirecting.is_empty() {
            tracing::info!(
                https_port = ?local.https_port,
                sites = %redirecting.join(", "),
                "cleartext requests will be answered with a 301 to https for these sites"
            );
        }

        // This listener's maps, built once here from a snapshot of the shared table. `port` is the
        // bound port, which a reload cannot change — the socket is already listening on it.
        //
        // The snapshot is built from the shared handle's table, and the holder is *registered*, so
        // a reload reaches this listener as well as every other one. Registering is the step that
        // makes a reload reach a listener at all: a snapshot-holder nobody registered is a
        // front-end the process's own reload path cannot see, which is how a reload comes to take
        // effect on one protocol and not another.
        // The grants a listener starts with, in order of what the caller actually said: the handles'
        // own value when it was set, and otherwise the dispatcher's — which is the configuration the
        // deployment was built from. The fallback matters because a listener built round a dispatcher
        // (every test, and the shorthand binders) must not silently serve nothing, which is
        // indistinguishable from a backend whose `grpc_services` is empty.
        let grpc_grants = if handles.grpc_grants.is_empty() {
            dispatcher.grpc_grants()
        } else {
            Arc::clone(&handles.grpc_grants)
        };
        let mut state = Reloaded::from_sites_with_sendfile(
            handles.shared.sites(),
            local.port,
            grpc_grants,
            handles.error_pages.clone(),
            handles.sendfile.clone(),
        );
        // **The cache, when this deployment configured one.** Both halves move together, so a listener either has a
        // policy and the stores it names or has neither — the same reason `with_cache` takes a pair.
        if let Some((cache, pools)) = &handles.cache {
            state = state.with_cache(
                cache.clone(),
                Arc::clone(pools),
                handles.registry.generation(),
            );
        }
        let state = Arc::new(Swappable::new(state));
        handles
            .registry
            .register(RegisteredFrontEnd::new(Arc::clone(&state), local.port));

        // The drain budget is a *socket* decision, like the ports above: it belongs to the
        // listener an operator stopped rather than to any site it serves, so it travels on the
        // settings rather than on the site table a reload replaces.
        let shutdown_timeout = settings.shutdown_timeout;

        Ok(HttpListener {
            address: address.to_string(),
            listener,
            front_end: Arc::new(FrontEnd::new(
                dispatcher,
                Arc::clone(&handles.registry),
                state,
                resolver,
                limits,
                local,
                Arc::clone(&handles.observe),
                Arc::clone(&handles.client_ip),
                Arc::clone(&handles.rate_limit),
                Arc::clone(&handles.access),
                alt_svc,
                shutdown_timeout,
            )),
            tls: acceptor,
            accept_plain,
        })
    }

    /// A second listener socket for the same front-end, for another single-threaded runtime.
    ///
    /// Binds `bound` with `SO_REUSEPORT` and shares everything else — the `FrontEnd` (stats,
    /// connection registry, stop token, reloadable state), the TLS acceptor — so the two accept
    /// loops are one server. The new listener is deliberately **not** registered with the reload
    /// registry: the front-end is the same `Arc`, so a reload reaches both through the one
    /// registration the first listener made.
    #[cfg(all(
        unix,
        not(any(
            target_os = "solaris",
            target_os = "illumos",
            target_os = "cygwin",
            target_os = "nuttx"
        ))
    ))]
    pub(crate) async fn additional_reuse_socket(&self, bound: SocketAddr) -> Result<Self> {
        let listener = bind_reuse_socket(&self.address, bound).await?;
        Ok(HttpListener {
            address: self.address.clone(),
            listener,
            front_end: Arc::clone(&self.front_end),
            tls: self.tls.clone(),
            accept_plain: self.accept_plain,
        })
    }

    /// A handle that replaces this listener's reloadable state.
    ///
    /// The listener's own state is the handle's `Arc`, so a replacement made through it is
    /// immediately visible to the accept loop and to every request after the one in flight.
    pub fn reload_handle(&self) -> ReloadHandle {
        ReloadHandle {
            state: Arc::clone(&self.front_end.state),
            registry: Arc::clone(&self.front_end.registry),
            tls: self.front_end.tls.clone(),
            rate_limit: Arc::clone(&self.front_end.rate_limit),
            sendfile: self.front_end.state.load().sendfile().cloned(),
        }
    }

    /// The certificate resolver this listener is deciding handshakes with.
    ///
    /// `None` on a listener with no TLS, which is the visible half of "TLS costs nothing when
    /// it is off": there is no resolver to refresh. A caller that wants to install a
    /// certificate has to go through this, so a plaintext deployment cannot be handed one by
    /// mistake.
    pub fn resolver(&self) -> Option<Arc<crate::tls::SniResolver>> {
        self.front_end.tls.clone()
    }

    /// The address actually bound, which matters when port 0 was requested.
    ///
    /// `None` for a unix socket, which has no address to report. The caller that prints a startup
    /// line names the configured path in that case — see [`HttpListener::configured_address`].
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.listener.local_addr()
    }

    /// The endpoint as configured, which is what a unix socket has in place of an address.
    pub fn configured_address(&self) -> &str {
        &self.address
    }

    /// A handle that stops the listener from another thread.
    pub fn shutdown_handle(&self) -> HttpShutdown {
        HttpShutdown {
            flag: Arc::clone(&self.front_end.shutdown),
        }
    }

    /// Statistics, for logging.
    pub fn stats(&self) -> Arc<HttpStats> {
        Arc::clone(&self.front_end.stats)
    }

    /// Accept and serve connections until the shutdown handle is used.
    ///
    /// A connection is a task rather than a thread, which is the whole reason
    /// this front-end is async: thousands of mostly-idle connections share a
    /// handful of threads, where the FastCGI listener's thread-per-connection
    /// model costs a kernel stack each. The number of connections that can be
    /// *doing work* is still the number of backend slots — async does not change
    /// that, and does not pretend to.
    pub async fn run(self) -> Result<()> {
        let HttpListener {
            listener,
            front_end,
            tls,
            accept_plain,
            ..
        } = self;

        while !front_end.shutdown.load(Ordering::Relaxed) {
            match tokio::time::timeout(ACCEPT_POLL, listener.accept()).await {
                Ok(Ok(stream)) => {
                    let active = front_end.stats.connections.fetch_add(1, Ordering::Relaxed) + 1;
                    // `0` means no ceiling, which is what `--max-connections 0` and
                    // `[server] max_connections = 0` both document. Without this test the
                    // comparison below refuses *every* connection, so "no ceiling" would be the
                    // one setting that admits nobody.
                    let over = front_end.limits.max_connections != 0
                        && active > front_end.limits.max_connections;
                    if over {
                        // **This must undo the increment above.** It used to only `continue`, so
                        // every rejected connection leaked a slot and the listener could never
                        // recover: once `active` passed the limit by the number of connections ever
                        // refused, every subsequent accept was refused too, including the ones the
                        // refusals had freed room for. A single burst retired the listener for the
                        // life of the process — measured at `active=1276805` against a limit of 512,
                        // serving zero requests, on a deployment that had been healthy a minute
                        // earlier. The decrement lives here rather than being deferred to the task
                        // below because this connection never becomes a task.
                        front_end.stats.connections.fetch_sub(1, Ordering::Relaxed);
                        front_end.stats.rejected.fetch_add(1, Ordering::Relaxed);
                        // **A refusal storm is a few lines, not one line per connection.**
                        // The exact count is `rejected`, which is a counter and an exported
                        // metric; this only decides how often that count is *narrated*. First
                        // refusal, then powers of two, so ~20 lines cover a million refusals,
                        // plus one line the moment the storm ends so a reader is never left
                        // believing the server is still saturated.
                        //
                        // Without this, 600 keep-alive clients against a default 512-connection
                        // ceiling wrote 1,722,771 lines / 143 MB in twelve seconds while serving
                        // the connections it had admitted — measured on this box.
                        if front_end.stats.should_report_rejection() {
                            let seen = front_end.stats.rejected.load(Ordering::Relaxed);
                            tracing::warn!(
                                active,
                                refused = seen,
                                "refusing an HTTP connection: at the limit"
                            );
                        }
                        drop(stream);
                        continue;
                    }
                    // Back under the ceiling: close the storm's accounting with one line, so
                    // the log says when the pressure ended rather than stopping mid-count.
                    front_end
                        .stats
                        .close_rejection_storm(active, front_end.limits.max_connections);

                    // **The local address, read from the accepted socket.** This is the address the
                    // client actually reached, which is what a site's `addresses` binding compares
                    // against. The configured address is not a substitute: a listener on
                    // `0.0.0.0:8080` reports the wildcard, and the whole point of the binding is to
                    // tell `135.181.172.123` from `192.168.9.123` on that same socket. Reading it
                    // here rather than in `prepare` keeps it off the request path — it is one
                    // `getsockname` per *connection*, and keep-alive means many requests each.
                    //
                    // `None` on a unix socket, which has no local IP: a site bound to an address
                    // cannot match it, which is correct — there is no address, so a binding by
                    // address has nothing to match.
                    let local = stream.local_addr_ip();

                    // Nagle's algorithm is disabled on the raw socket, which is the one place
                    // it can be: the stream is wrapped by TLS from here on, and a `TlsStream`
                    // has no `set_nodelay`.
                    stream.set_nodelay();
                    let front_end_run = Arc::clone(&front_end);
                    // Registered **before** the task is spawned, so a stop that arrives between
                    // these two lines still finds the connection in the registry. The reverse order
                    // would leave a connection that the drain neither waits for nor cancels — and
                    // it would be the one accepted at the instant of the signal, which is exactly
                    // the request a rolling deploy is most likely to lose.
                    let (connection_id, token) =
                        front_end.connections.register(&front_end.shutdown);
                    let tls = tls.clone();
                    tokio::spawn(async move {
                        serve_accepted(
                            stream,
                            tls,
                            accept_plain,
                            Arc::clone(&front_end_run),
                            local,
                            token,
                        )
                        .await;
                        front_end_run.connections.forget(connection_id);
                        front_end_run
                            .stats
                            .connections
                            .fetch_sub(1, Ordering::Relaxed);
                    });
                }
                Ok(Err(source)) => {
                    // A transient accept failure must not stop the listener,
                    // which is what the FastCGI listener does too.
                    tracing::warn!(%source, "http accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                // The poll elapsed with no connection: loop so the shutdown flag
                // is read again.
                Err(_elapsed) => {}
            }
        }

        // **Every runtime thread drains its own tasks, and one of them reports.** A per-thread
        // runtime must stay inside `block_on` until its own connections have finished, so each
        // thread waits here; the counters and the stop token are shared, so the cancels are
        // idempotent and the wait is on the same total. Only the `info!` line is elected, so N
        // threads print one shutdown summary.
        drain_connections(&front_end).await;
        listener.unlink();
        if front_end
            .stop_reported
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let (connections, requests, rejected, failed) = front_end.stats.snapshot();
            tracing::info!(
                connections,
                requests,
                rejected,
                failed,
                "http listener stopped"
            );
        }
        Ok(())
    }
}

/// Finish the requests that are already running, then give up on the rest.
///
/// Two phases, and the order is the correctness of it:
///
/// 1. **Cancel every connection's token.** Each connection task is selecting on it and responds by
///    calling `hyper`'s `graceful_shutdown`, which stops the connection accepting *new* requests and
///    lets the one in flight write its whole response. Nothing is closed abruptly in this phase.
/// 2. **Wait, up to the deadline.** The connection count reaching zero is the signal that the last
///    response has been written. An idle keep-alive connection also finishes here, because `hyper`
///    completes an idle connection as soon as it observes the shutdown rather than waiting for the
///    deadline — so the common case is a drain that takes microseconds, not thirty seconds.
///
/// When the deadline expires, whatever is left is *reported and then abandoned*: the caller drops
/// the runtime, which cancels the remaining tasks. Abandoning silently would make a truncated
/// response indistinguishable from a fast one; the `warn` is the whole difference.
///
/// `shutdown_timeout = 0` skips the wait entirely, which is a deliberate way to say "recycle
/// instantly and accept the truncation".
async fn drain_connections(front_end: &FrontEnd) {
    // **Both kinds of holder, in one pass.** Connection tokens stop an in-flight request; the
    // listener-wide token stops the splices that outlived their connection task. A drain that
    // cancelled only the first would wait out the whole deadline on every open WebSocket and then
    // report them as abandoned requests, which they are not.
    front_end.stop.cancel();
    drain_until(&front_end.connections, front_end.shutdown_timeout).await;
}

/// The drain, over the two things it actually reads.
///
/// Split from [`drain_connections`] so it can be driven by a test without a socket, a runtime thread
/// or an accept loop — the timing that made the first version of this test pass against a listener
/// with the drain commented out. What is under test is the *rule* (cancel, then wait, then report),
/// not the plumbing that reaches it.
pub(super) async fn drain_until(connections: &ConnectionRegistry, deadline: Duration) {
    connections.cancel_all();
    if deadline.is_zero() {
        let open = connections.open_count();
        if open > 0 {
            tracing::warn!(
                open,
                "shutdown_timeout is zero, so {open} in-flight request(s) were abandoned"
            );
        }
        return;
    }

    // Polled rather than notified: the count is a `Mutex<Vec<…>>` the connection task shrinks on
    // its way out, and a notification would need a second piece of state to avoid the lost-wakeup
    // window between "check the count" and "start waiting". Ten milliseconds is far below the
    // resolution of the deadline and costs one lock when the registry is already empty.
    const POLL: Duration = Duration::from_millis(10);
    let started = tokio::time::Instant::now();
    loop {
        let open = connections.open_count();
        if open == 0 {
            tracing::debug!(
                waited_ms = started.elapsed().as_millis() as u64,
                "in-flight requests drained"
            );
            return;
        }
        if started.elapsed() >= deadline {
            tracing::warn!(
                open,
                deadline_ms = deadline.as_millis() as u64,
                "shutdown deadline reached, abandoning {open} in-flight request(s)"
            );
            return;
        }
        tokio::time::sleep(POLL).await;
    }
}
