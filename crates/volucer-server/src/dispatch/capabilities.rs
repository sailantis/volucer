use super::Dispatcher;
use crate::backend::Backend;
/// Whether this backend kind can answer **without parking a thread**.
///
/// Two things decide it, and neither is the protocol. A worker's connection is driven by a runtime
/// (`attach` and `socket` alike). An `external` backend is a socket this server owns, and
/// `volucer_fcgi::AsyncClient` drives it from a runtime too — it was written for exactly this, after
/// a blocking-pool thread per in-flight request was measured at 185 threads and 78.9 µs of front-end
/// CPU per request against the awaited worker path's 46.3.
///
/// `spawn_cgi` belongs to the awaited set as well, and it is the one that had to change *how it waits*
/// rather than *what it speaks*. It is the same FastCGI conversation `external` conducts, but its
/// exchange is owned by a slot this crate supervises — and the slot used to admit a request with a
/// `Condvar`, which parks whichever thread asked. On the HTTP front-end that thread is a runtime
/// thread, so twelve concurrent requests parked all twelve and nothing was left running to release
/// one. That one count now has a second way to wait on it, and the connections the pool already owned
/// are driven by a runtime of its own. See
/// [`CgiPool::drives_connections`](crate::CgiPool::drives_connections) for the one case that keeps it
/// blocking: a Windows named pipe, which no runtime can register.
pub fn answers_asynchronously(backend: &Backend) -> bool {
    match backend {
        Backend::Worker { .. } | Backend::External { .. } => true,
        // Asked of the pool rather than of the kind, because the answer depends on the slot's
        // *address* as well: a unix socket or a loopback port can be awaited, a named pipe cannot.
        Backend::SpawnCgi { pool, .. } => pool.drives_connections(),
        Backend::Upstream { .. } => false,
        // Answered from the module rather than from the kind, and the answer is always true: the
        // exchange crosses to the blocking pool inside the embedded backend, which is exactly what
        // `answers_asynchronously` means for the two CGI kinds above.
        Backend::Embedded { .. } | Backend::EmbeddedPrefork { .. } => true,
    }
}

/// [`answers_asynchronously`], from a backend's configured *name* — which is the question the tests
/// and the front-end actually ask, and the one that stays answerable without building the pools a
/// [`Backend`] needs.
///
/// The names are the four `kind` values of `[backends.*]`, and the list is kept here rather than
/// derived from `BackendConfig` so that adding a kind is a compile error in one place instead of a
/// silent `false` in the gate.
///
/// `spawn_cgi` is here, and it is the one entry a kind cannot fully answer: whether *this* pool can be
/// awaited depends on its slot address — a unix socket or a loopback port can, a Windows named pipe
/// cannot. So this says what the kind is capable of, and [`Dispatcher::answers_asynchronously`] asks
/// the pool, which knows. That is why the two exist as separate functions rather than one.
pub fn answers_asynchronously_kind(kind: &str) -> bool {
    matches!(
        kind,
        "worker" | "attach" | "external" | "spawn_cgi" | "embedded_language" | "embedded_prefork"
    )
}

/// [`Dispatcher::is_upstream`], from a backend's configured *name*. See
/// [`answers_asynchronously_kind`] for why this exists as a free function.
pub fn is_upstream_kind(kind: &str) -> bool {
    matches!(kind, "upstream")
}

impl Dispatcher {
    /// Whether the named backend is a worker pool.
    ///
    /// A worker reads `script_filename` as metadata and routes on `REQUEST_URI`, so a
    /// path naming no script is not a file the router needs to resolve for it — which is
    /// what lets a route to a worker skip the `stat` entirely. An unknown name is not a
    /// worker: a name that selects nothing cannot vouch for the safety of anything.
    pub fn is_worker(&self, backend: &str) -> bool {
        self.backends.get(backend).is_some_and(Backend::is_worker)
    }

    /// Whether the named backend reads the path as a file to execute.
    ///
    /// The question a route's `skip_stat` turns on. Not the negation of [`Self::is_worker`]: an
    /// upstream does not interpret the path either, but for its own reason, and a route to one must
    /// skip the `stat` just as a worker's does. An unknown name answers `true` — a backend that is
    /// not there cannot vouch for skipping a check.
    pub fn interprets_path(&self, backend: &str) -> bool {
        self.backends
            .get(backend)
            .is_none_or(Backend::interprets_path)
    }

    /// Whether the named backend is an HTTP upstream.
    ///
    /// The front-end's branch, and it has to be at the front-end: every other backend is a blocking
    /// process on a pipe, so making the dispatcher's *type* async to accommodate the one that is
    /// not would drag `spawn_blocking` into the type system of all four. An unknown name answers
    /// `false`, so a name that selects nothing keeps the CGI path's behaviour.
    pub fn is_upstream(&self, backend: &str) -> bool {
        matches!(self.backends.get(backend), Some(Backend::Upstream { .. }))
    }

    /// Whether this backend can answer **without parking a thread**, so the front-end may await it
    /// on a runtime thread. See [`answers_asynchronously`] for which kinds can and why.
    ///
    /// An unknown name answers `false` for the same reason [`Self::is_upstream`] does: a name that
    /// selects nothing keeps the blocking behaviour rather than guessing.
    pub fn answers_asynchronously(&self, backend: &str) -> bool {
        self.backends
            .get(backend)
            .map(answers_asynchronously)
            .unwrap_or(false)
    }

    /// Whether the named backend is one a gRPC call can be delivered to at all.
    ///
    /// An unknown name is `false`, which is the same answer as a kind that cannot serve gRPC — from
    /// the caller's side both mean "this deployment is not going to serve that call", and
    /// `Config::validate` has already refused a route naming a backend that does not exist.
    ///
    /// The *service* half of the question is deliberately not here: the grants are reloadable state
    /// carried by the configuration generation a request is served under
    /// (`volucer_watch::Reloaded::grpc_grants`), so asking the backend would answer with whatever
    /// the process started with.
    pub fn accepts_grpc(&self, backend: &str) -> bool {
        self.backends
            .get(backend)
            .is_some_and(Backend::accepts_grpc)
    }

    /// Whether this backend's workers say they can serve a WebSocket connection's events.
    ///
    /// Asked at handshake time as well as at startup, and the duplication is deliberate: a worker
    /// that never advertised `websocket` cannot serve one, and the pool can be mid-roll ? a slot that
    /// said `false` is still a slot until its replacement handshakes. A `true` from the *kind* alone
    /// would accept a connection and then find nothing to ask.
    pub fn serves_websockets(&self, backend: &str) -> bool {
        match self.backends.get(backend) {
            Some(Backend::Worker { pool, .. }) => pool.serves_websockets(),
            // An embedded backend's resident worker loop (`mode = "worker"`) keeps the application
            // alive between events; a `per_request` pool has no such loop.
            Some(Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. }) => {
                pool.is_application_scoped()
            }
            _ => false,
        }
    }

    /// Whether the named backend can accept a request body it is told no length for.
    ///
    /// **The gate the front-end asks before it opens a stream at all**, and it is a method here
    /// rather than a field read because the answer is a property of the backend's *kind* — a CGI
    /// process can never take one, a worker pool can if every slot advertised it, and an `upstream`
    /// streams without being asked.
    pub fn streams_request_bodies(&self, name: &str) -> bool {
        self.backends
            .get(name)
            .is_some_and(Backend::streams_request_bodies)
    }

    /// Whether this deployment has any backend of this kind, whether or not it is a pair.
    ///
    /// The capability check the CLI makes before refusing a whole configuration, and the question a
    /// route's *existence* turns on: an ordinary single-origin upstream still answers `GET /upstream`,
    /// with one side and `pair = false`, so the route must exist for it. Whether the backend can be
    /// *switched* is [`Self::has_pair`], which is a different and stricter question.
    pub fn has_kind(&self, kind: volucer_core::config::PairKind) -> bool {
        self.backends
            .values()
            .any(|backend| backend.pair_kind() == Some(kind))
    }

    /// Whether this deployment declares any blue/green pair, so a switch verb has something to do.
    ///
    /// A separate question from [`Self::has_kind`]: an ordinary single-origin upstream is a valid
    /// deployment a switch cannot touch, and `[status] allow = ["upstream.switch"]` on one is a route
    /// that only ever answers "this backend declares a single origin".
    pub fn has_pair(&self, kind: volucer_core::config::PairKind) -> bool {
        use volucer_core::config::PairKind;

        self.backends.values().any(|backend| match kind {
            PairKind::Upstream => matches!(
                backend,
                Backend::Upstream { slots, .. } if slots.is_pair()
            ),
            PairKind::External => {
                matches!(backend, Backend::External { slots, .. } if slots.is_pair())
            }
        })
    }
}
