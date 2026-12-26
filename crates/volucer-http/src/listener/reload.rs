use super::*;

/// What one front-end needs in hand to serve a request.
///
/// Built by `serve` and handed to whichever listener binds, rather than constructed by each: the
/// registry is the process's single reload path, and a listener that built its own would be a
/// front-end no `SIGHUP` reaches.
#[derive(Clone)]
pub struct ReloadHandles {
    /// The live site table, shared by every front-end.
    pub shared: SharedState,
    /// The process's one registry, which a reload applies through.
    pub registry: Arc<Registry>,
    /// TLS, when a listener speaks it, so a certificate can be replaced too.
    ///
    /// Separate from the registry because it *has* to be: the resolver is installed into a
    /// `rustls::ServerConfig` that rustls owns, so the resolver is the stable part and its table
    /// is what moves. It is `None` on a deployment with no `[server.tls]`, and a plaintext
    /// listener therefore carries no TLS state at all.
    pub tls: Option<Arc<crate::tls::SniResolver>>,
    /// The gRPC grants every backend starts with, as the configuration gave them.
    ///
    /// On the handles rather than derived from the site table, because grants come from
    /// `[backends.*]` and a [`Sites`] is built from `[server]` and `[sites.*]`. A listener builds its
    /// first [`Reloaded`] from this, and a reload replaces it — both through
    /// [`Reloaded::from_sites`], so there is one constructor and no way for the two paths to pair
    /// grants with a table from different generations.
    ///
    /// Defaults to empty, so a caller that never speaks gRPC keeps costing nothing.
    pub grpc_grants: Arc<volucer_watch::GrpcGrantsMap>,
    /// Request identity and the access log, shared by **every** front-end.
    ///
    /// Here rather than on the listener, and here rather than as another argument, because this
    /// struct already means "what a front-end must be handed that a reload may also move". A
    /// deployment behind nginx runs the HTTP listener *and* the FastCGI one, so a request id that
    /// only one assigned, or an access log only one wrote, would make the same application's
    /// requests appear differently depending on which front-end received them — the same
    /// one-front-end-only failure the shared site table exists to prevent.
    ///
    /// Defaults to disabled, so `ReloadHandles::new` keeps costing nothing.
    pub observe: Arc<volucer_observe::Observability>,
    /// Whose forwarded headers are believed, when a reverse proxy is in front.
    ///
    /// Here for the same reason `observe` is: it is a process-wide decision both front-ends have to
    /// agree on, and it is not reloadable. **Restart-only**, unlike the site table — the same
    /// treatment `[server.tls]`'s `alpn` gets and for the same kind of reason: it is a statement
    /// about the deployment's topology rather than about a request, and a reload that appeared to
    /// apply it while a running connection kept the old answer would be worse than one that
    /// refused. `serve`'s `restart_only` list names it on every reload.
    ///
    /// Defaults to off, so every existing caller keeps resolving to the peer address.
    pub client_ip: Arc<volucer_core::ClientIpPolicy>,
    /// The rate limit, when the deployment asked for one.
    ///
    /// Here for the same reason `client_ip` is: it is a process-wide decision both front-ends must
    /// share, so that one client's allowance does not depend on which protocol received its request.
    ///
    /// **Reloadable**, unlike `client_ip`, and the buckets are why it took work rather than a swap:
    /// replacing the policy naively would hand every caller a fresh allowance, which is a limit that
    /// can be escaped by asking the operator to reload. [`volucer_core::RateLimitPolicy::adopt_buckets`]
    /// is the answer — a reload that changes the rate keeps every bucket and its token count, and
    /// only a change of *identity* (the key mode or the header name) starts over, because there is
    /// no honest way to map one caller's bucket onto another's.
    ///
    /// A cell rather than a plain `Option` so the one instance `serve` builds is the one a reload
    /// writes into: the FastCGI listener holds a clone of this `Arc`, not a copy of the policy, so
    /// replacing it moves both front-ends. See [`RateLimitCell`].
    pub rate_limit: Arc<RateLimitCell>,
    /// Which client addresses may reach this server at all, when the deployment asked.
    ///
    /// Here for the same reason `rate_limit` is: it is a process-wide decision both front-ends must
    /// share, because a client refused on one protocol and admitted on the other has not been
    /// refused at all — an access list that reached one front-end would be a suggestion.
    ///
    /// **Reloadable**, and unlike the rate limit there is nothing to carry across a replacement: an
    /// address list is not a running total. See [`AccessCell`].
    pub access: Arc<AccessCell>,
    /// configuration file's directory.
    ///
    /// A plain map rather than the configuration type: this is what a listener needs, and the
    /// resolution is the reload's job because only it knows where the file was. On the handles
    /// rather than derived from the site table for the reason `grpc_grants` is — the paths come from
    /// `[server]` and a `Sites` is built from `[server]` and `[sites.*]`, so a listener builds its
    /// first snapshot from this and a reload replaces it.
    ///
    /// Empty by default, so a deployment that wrote no pages costs one `BTreeMap::get` per error
    /// response and nothing per request.
    pub error_pages: BTreeMap<String, BTreeMap<u16, std::path::PathBuf>>,
    /// The directories a backend may serve a file from, when the deployment allows it.
    ///
    /// On the handles for the reason `error_pages` is: it comes from `[server]`, so a listener builds
    /// its first generation from this and a reload replaces it. `None` means the feature is off, and
    /// an `X-Sendfile` is then stripped and logged rather than honoured.
    pub sendfile: Option<volucer_core::SendfilePolicy>,
    /// Every site's cache policy, and the process's pools.
    ///
    /// **Both, and neither alone.** A listener's first generation needs the policy it is to serve under and the stores
    /// its sites were assigned to; a policy without pools would consult a store no site names, and pools without a
    /// policy would hold memory nothing reads. Requiring the pair here is what makes the half-configured listener
    /// unrepresentable — the same reason [`Reloaded::with_cache`] takes both.
    ///
    /// The policy is replaced by every reload, through the registry. The **pools are not**, deliberately: they own bytes,
    /// and a reload that emptied the cache would be a stampede nobody asked for. `[server.cache.pools]` is
    /// restart-only, which is what this split expresses.
    pub cache: Option<(volucer_core::cache::SiteCache, Arc<volucer_cache::Pools>)>,
    /// The unix socket a TLS listener relays an `acme-tls/1` validation handshake to.
    ///
    /// Only set in a forked prefork worker, where the ACME state that holds the challenge key lives
    /// in the sidecar rather than in this process. A listener with `None` answers a challenge from
    /// its own resolver as it always has, so the single-process path is untouched.
    #[cfg(unix)]
    pub acme_relay: Option<Arc<std::path::PathBuf>>,
}

impl ReloadHandles {
    /// Handles built around a site table, with no TLS and no observability.
    pub fn new(registry: Arc<Registry>) -> Self {
        ReloadHandles {
            shared: registry.shared().clone(),
            registry,
            tls: None,
            observe: Arc::new(volucer_observe::Observability::disabled()),
            client_ip: Arc::new(volucer_core::ClientIpPolicy::off()),
            rate_limit: Arc::new(RateLimitCell::new(None)),
            access: Arc::new(AccessCell::new(None)),
            grpc_grants: Arc::new(volucer_watch::GrpcGrantsMap::new()),
            error_pages: std::collections::BTreeMap::new(),
            sendfile: None,
            cache: None,
            #[cfg(unix)]
            acme_relay: None,
        }
    }

    /// The same, with a generation's cache policy and the process's pools.
    ///
    /// A builder beside the others, so every existing caller keeps working with no cache — which is also
    /// the correct default: a deployment that wrote no `[server.cache]` must not cache anything.
    #[must_use]
    pub fn with_cache(
        mut self,
        cache: volucer_core::cache::SiteCache,
        pools: Arc<volucer_cache::Pools>,
    ) -> Self {
        self.cache = Some((cache, pools));
        self
    }

    /// The same, with the directories a backend may serve a file from.
    ///
    /// A builder beside the others, so every existing caller keeps the feature off — which is also
    /// the correct default: a table that allowed a root by omission would be the disclosure primitive
    /// `volucer_core::sendfile` exists to prevent.
    #[must_use]
    pub fn with_sendfile(mut self, sendfile: Option<volucer_core::SendfilePolicy>) -> Self {
        self.sendfile = sendfile;
        self
    }

    /// The same, with the error pages the configuration gave.
    #[must_use]
    pub fn with_error_pages(
        mut self,
        pages: BTreeMap<String, BTreeMap<u16, std::path::PathBuf>>,
    ) -> Self {
        self.error_pages = pages;
        self
    }

    /// The same, applying `[server.sendfile]` through this listener's reload path.
    ///
    /// The error-page setter above goes through `apply`; this one does too, so a root added to the
    /// file reaches the generation a request is served under. `None` keeps the feature off.
    #[must_use]
    pub fn with_resolved_sendfile(
        mut self,
        sendfile: Option<volucer_core::SendfilePolicy>,
    ) -> Self {
        self.sendfile = sendfile;
        self
    }

    /// `[server.sendfile]`, applied through this listener's reload path.
    ///
    /// **`Ok(None)` when the table is absent**, which turns the feature off. `Err` carries the reason
    /// with the offending root named, so `serve` can refuse to start rather than run with a root that
    /// silently does not resolve.
    pub fn with_sendfile_from(
        mut self,
        config: &volucer_core::config::ServerConfig,
        config_dir: &std::path::Path,
    ) -> std::result::Result<Self, String> {
        self.sendfile = volucer_core::SendfilePolicy::new(config.sendfile.as_ref(), config_dir)?;
        Ok(self)
    }

    /// The same, with the gRPC grants the configuration gave.
    ///
    /// A builder beside the others, so every existing caller keeps working with no grants — which
    /// is also the correct default: a backend that named no service is granted none.
    #[must_use]
    pub fn with_grpc_grants(mut self, grants: Arc<volucer_watch::GrpcGrantsMap>) -> Self {
        self.grpc_grants = grants;
        self
    }

    /// The same, with request identity and an access log.
    #[must_use]
    pub fn with_observability(mut self, observe: Arc<volucer_observe::Observability>) -> Self {
        self.observe = observe;
        self
    }

    /// The same, with a trust list for the peers whose forwarded headers are believed.
    ///
    /// A builder beside [`ReloadHandles::with_observability`] rather than an argument on `new`, for
    /// the reason that one is: every existing caller and every test constructs these handles without
    /// a policy, and those must keep compiling and keep resolving to the peer address.
    #[must_use]
    pub fn with_client_ip(mut self, client_ip: Arc<volucer_core::ClientIpPolicy>) -> Self {
        self.client_ip = client_ip;
        self
    }

    /// The same, around a rate-limit cell `serve` already built.
    ///
    /// The two-front-end case: the cell is created once and handed to both, so replacing it moves
    /// both. There is deliberately no builder that takes a bare policy: a caller that built its own
    /// cell would give the FastCGI listener a *second* one, and two cells are two allowances for one
    /// client.
    #[must_use]
    pub fn with_rate_limit(mut self, rate_limit: Arc<RateLimitCell>) -> Self {
        self.rate_limit = rate_limit;
        self
    }

    /// The same, around an access cell `serve` already built.
    ///
    /// Builder-shaped for the reason [`ReloadHandles::with_rate_limit`] is, and it takes the `Arc`
    /// both front-ends are given rather than building one: two cells would be two lists, and a
    /// client refused over HTTP would be admitted over FastCGI.
    #[must_use]
    pub fn with_access(mut self, access: Arc<AccessCell>) -> Self {
        self.access = access;
        self
    }

    /// The same, for a listener that speaks TLS.
    #[must_use]
    pub fn with_tls(mut self, resolver: Arc<crate::tls::SniResolver>) -> Self {
        self.tls = Some(resolver);
        self
    }

    /// Relay `acme-tls/1` validation handshakes to a challenge listener on this unix socket.
    ///
    /// Only meaningful with TLS, and only used by a forked prefork worker whose ACME state lives in
    /// the sidecar. Every other handshake is served exactly as before.
    #[cfg(unix)]
    #[must_use]
    pub fn with_acme_relay(mut self, path: std::path::PathBuf) -> Self {
        self.acme_relay = Some(Arc::new(path));
        self
    }
}

impl std::fmt::Debug for ReloadHandles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReloadHandles")
            .field("tls", &self.tls.is_some())
            .field("grpc_grants", &self.grpc_grants.len())
            .finish_non_exhaustive()
    }
}

/// A handle that replaces a running listener's reloadable state.
///
/// Cloned into whatever watches for a reload — a signal handler, a filesystem watcher, or a
/// test — so the listener itself does not have to know where the trigger comes from. That
/// separation is deliberate: the mechanism for *noticing* a change is a platform question
/// (there is no `SIGHUP` on Windows), while the mechanism for *applying* one is not.
///
/// Applying is whole-or-nothing by construction. There is no setter for a single field,
/// because a reload that changed half of what the file says would be worse than one that
/// refused the file: the operator would have no way to tell which half took effect.
#[derive(Clone)]
pub struct ReloadHandle {
    pub(super) state: Arc<Swappable<Reloaded>>,
    /// The process-wide registry: the shared table and every other front-end.
    ///
    /// Held so [`ReloadHandle::apply`] moves *all* the front-ends rather than only this one, which
    /// is the difference between one server and one protocol.
    pub(super) registry: Arc<Registry>,
    /// TLS, when this listener speaks it, so a certificate can be replaced too.
    ///
    /// Independent of the registry, so a reload that changes sites and certificates applies both
    /// and a reload that changes neither installs nothing.
    pub(super) tls: Option<Arc<crate::tls::SniResolver>>,
    /// The rate-limit cell both front-ends consult, so a reload can replace the policy too.
    ///
    /// Independent of the registry for the reason `tls` is: the FastCGI front-end is not a registry
    /// client, and the limit is not derived from the site table. Both holders share one [`Arc`], so
    /// replacing through this moves the HTTP and the FastCGI listener together — which is the whole
    /// reason there is one policy rather than one per front-end.
    /// Held so a reload can swap it. See [`RateLimitCell`].
    pub(super) rate_limit: Arc<RateLimitCell>,
    /// The sendfile allow-list this listener is serving with, so `apply` can preserve it.
    ///
    /// Held on the handle rather than re-read from the registry because a call that only changes the
    /// site table must leave a working allow-list alone: `None` there would turn the feature off as a
    /// side effect of reloading routes, which is the kind of coupling a reload is not allowed to have.
    pub(super) sendfile: Option<volucer_core::SendfilePolicy>,
}

impl ReloadHandle {
    /// The state being served right now.
    ///
    /// For diagnostics and for tests: what a request made at this instant would see.
    pub fn current(&self) -> Arc<Reloaded> {
        self.state.load()
    }

    /// The site table being served right now, shared across front-ends.
    pub fn shared(&self) -> SharedState {
        self.registry.shared().clone()
    }

    /// The process-wide registry, so a caller can see how many reloads have been applied.
    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    /// The certificate resolver, when this listener speaks TLS.
    ///
    /// The handle a certificate reload goes through — see
    /// [`SniResolver::refresh`](crate::tls::SniResolver::refresh) for a pair on disk and
    /// [`SniResolver::replace`](crate::tls::SniResolver::replace) for one already in memory.
    /// `None` on a plaintext listener.
    pub fn tls(&self) -> Option<&Arc<crate::tls::SniResolver>> {
        self.tls.as_ref()
    }

    /// Replace the shared site table and the gRPC grants, rebuilding every front-end's derived maps.
    ///
    /// Both are replaced through the [`Registry`], so **every** front-end moves at once. This
    /// listener's own state is the one the registry rebuilt for it, rather than a second rebuild
    /// here — two rebuilds of one table is how the two front-ends would come to disagree.
    ///
    /// The grants travel with the table rather than as a second call, because a route names a
    /// backend and a grant says whether that backend may serve a service: a reload that installed
    /// one without the other would admit a call through a route that no longer selects it.
    ///
    /// Returns the state that was replaced, so a caller can report what changed rather than
    /// only that something did — the difference between "site `api` document_root changed"
    /// and "configuration reloaded", after which an operator has to go and diff the file.
    ///
    /// In-flight requests are unaffected: each holds a snapshot of the state it started
    /// under, which is what makes this safe to call while the listener is serving.
    #[must_use]
    pub fn apply(
        &self,
        sites: Sites,
        grpc_grants: Arc<volucer_watch::GrpcGrantsMap>,
        error_pages: BTreeMap<String, BTreeMap<u16, std::path::PathBuf>>,
    ) -> Arc<Reloaded> {
        self.apply_with_sendfile(sites, grpc_grants, error_pages, self.sendfile.clone())
    }

    /// [`HttpListener::apply`] with this generation's sendfile allow-list made explicit.
    ///
    /// Separate rather than a fourth argument on `apply`, because `apply` has a dozen call sites that
    /// serve no files from an allow-list — and a caller that *forgot* the argument would have turned
    /// the feature off silently. The reload path passes what the configuration resolved; `apply`
    /// passes whatever this listener last held, which is what makes a call that only changes the site
    /// table leave a working allow-list alone.
    #[must_use]
    pub fn apply_with_sendfile(
        &self,
        sites: Sites,
        grpc_grants: Arc<volucer_watch::GrpcGrantsMap>,
        error_pages: BTreeMap<String, BTreeMap<u16, std::path::PathBuf>>,
        sendfile: Option<volucer_core::SendfilePolicy>,
    ) -> Arc<Reloaded> {
        self.registry
            .apply_with_sendfile(sites, grpc_grants, error_pages, sendfile)
            .unwrap_or_else(|| {
                // Unreachable while `bind` registers this listener before handing out a handle, and
                // expressed as a fresh snapshot rather than a panic so removing that could never
                // become a crash in a signal handler.
                self.state.load()
            })
    }

    /// Replace the rate limit both front-ends consult.
    ///
    /// Delegates to [`RateLimitCell::replace`], which owns the rule about carrying buckets across;
    /// this exists so a reload does not have to reach into the listener's fields to find the cell.
    ///
    /// Returns `true` when every caller's bucket survived.
    #[must_use]
    pub fn replace_rate_limit(&self, next: Option<volucer_core::RateLimitPolicy>) -> bool {
        self.rate_limit.replace(next)
    }
}
