//! The metrics and status listener: a second HTTP endpoint that is not the request path.
//!
//! # Why this is in `volucer-http` rather than in a crate of its own
//!
//! It is a `hyper` server, and this crate is where the `tokio` runtime lives — the crate document
//! says so: *"This is the **only** place in volucer where async code runs, and it is separated on
//! purpose."* A second runtime elsewhere would be a second answer to "where does tokio live", and
//! the reason the boundary exists is that every backend is blocking by construction.
//!
//! # It shares no code with the request path, on purpose
//!
//! No sites, no dispatcher, no CGI, no TLS, no reload. What it serves is a registry and a readiness
//! table, both of which are `Arc`s handed in at construction. That is deliberate rather than a
//! simplification: the request path's HTTP listener may be TLS-only and faces the public, and an
//! endpoint that inherited any of its configuration would be one misconfiguration away from being
//! unreachable — or public.
//!
//! # Two endpoints, and the difference is the one an orchestrator acts on
//!
//! `/health` answers 200 while the process is running, even if nothing is ready yet: it is the
//! answer to "should this container be restarted", and restarting a server that is merely still
//! booting turns a slow start into a crash loop.
//!
//! `/ready` answers the configured unavailable status until every service reports ready. It is the
//! answer to "should traffic be sent here", and a probe that returned 200 while the pools were
//! still booting is how a rolling deploy sends traffic to a server that answers 502.
//!
//! Every other path is a 404, on both, so neither endpoint becomes a second way to ask whether the
//! server is up — and so a scrape endpoint does not become a surface for anything else.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use http_body_util::Full;
use hyper::body::Bytes;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;

use volucer_metrics::Registry;

use crate::error::{HttpError, Result};
use volucer_core::config::PairKind;
use volucer_watch::Swappable;
/// What the worker-control routes can do, without the listener knowing what a worker pool is.
///
/// The three things the routes need are the three things `workers.list` and `workers.reset` already
/// need, which is why there is no new machinery behind this: `crate::PoolLookup` is the same
/// implementation the call plane uses, so the HTTP route and a worker's own call are one answer with
/// two callers rather than two implementations of "which pool is worker 3 in".
///
/// A separate trait rather than `PoolLookup` itself, because of the last method. A status listener
/// whose `restart` may block for as long as a PHP process takes to boot has a choice to make about
/// *where*, and this is the one method that says out loud that the answer is not the listener's
/// thread — see [`RunningStatus`].
pub trait WorkerControl: Send + Sync {
    /// One entry per worker, across every pool, in a stable order.
    fn workers(&self) -> Vec<volucer_server::WorkerStatus>;

    /// Restart one worker by its index in [`WorkerControl::workers`].
    ///
    /// Blocking by nature, which is why the listener calls it through `spawn_blocking` rather than
    /// inline. The bound is the worker protocol's own handshake deadline, so "how long may this
    /// take" is already answered by the pool and is not this trait's question.
    fn restart(&self, index: usize) -> std::result::Result<(), volucer_server::ResetRefusal>;

    /// Replace every application process that is not serving a request.
    ///
    /// The rolling restart. Blocking for the same reason `restart` is — and for longer, since it
    /// may boot several workers — so it crosses the same `spawn_blocking` boundary.
    ///
    /// A default implementation returning an empty sweep rather than a required method: this trait
    /// has fixtures with no pools at all, and "no pools were swept" is the honest answer for them.
    fn respawn_idle(&self) -> Vec<volucer_server::RespawnReport> {
        Vec::new()
    }

    /// The same sweep, restricted to what a selector names.
    ///
    /// A separate method with a default that **sweeps everything when asked for everything and
    /// nothing when asked for a target**, which is the safe direction: a fixture that has not been
    /// taught about targeting still answers the ordinary `POST /workers/restart`, and a targeted
    /// request against it reports nothing rather than rolling the whole deployment.
    fn respawn_idle_selected(
        &self,
        selector: &volucer_server::RespawnSelector,
    ) -> Vec<volucer_server::RespawnReport> {
        if selector.is_all() {
            self.respawn_idle()
        } else {
            Vec::new()
        }
    }

    /// Every backend a sweep could name, so a `target` selector can be parsed against real names.
    ///
    /// **The listener cannot answer this from [`WorkerControl::workers`]**, and that is why it is a
    /// method here: the worker list is built from pools, and `external` and `upstream` have no pool to
    /// contribute an entry — so a selector naming either of them would be rejected as unknown by a parse
    /// that trusted the list. The default is empty, which the parser reads as "cannot check", and that
    /// is the right answer for a fixture with no deployment behind it.
    fn backend_names(&self) -> Vec<String> {
        Vec::new()
    }
}

/// What a pair-control route can do, without the listener knowing what an `upstream` or an `external`
/// backend is.
///
/// The same seam as [`WorkerControl`] and for the same reason: `volucer-http` declares the trait and
/// `volucer-server` never learns that a status listener exists.
///
/// **One trait for two routes**, because the two kinds answer the same questions about the same kind
/// of state: which backends this kind has, which side is answering, and move it. The `kind` argument
/// is what keeps them apart — `/upstream` asks for [`PairKind::Upstream`], `/external` for
/// [`PairKind::External`] — so a deployment with both cannot have one route answer for the other.
///
/// **`switch` is blocking by nature** — for an `upstream` it boots a successor process and waits for
/// it to answer, which may be as long as `ready_timeout` — so the listener calls it through
/// `spawn_blocking` rather than inline. A cut-over on the listener's own runtime thread would stall
/// the readiness probe an orchestrator is asking, turning a maintenance action into an outage it acts
/// on.
pub trait PairControl: Send + Sync {
    /// Every backend of this kind, its sides, and which side is answering.
    ///
    /// Empty for a deployment with no backend of that kind, which the route answers as an empty
    /// array — the same honest answer `GET /workers` gives for a deployment with no pool.
    fn pairs(&self, kind: PairKind) -> Vec<volucer_server::PairState>;

    /// Switch the backends of this kind that a selector names to their other side.
    ///
    /// **The implementation filters by `kind`**, and that is a contract rather than a suggestion: a
    /// control that switched a backend of the other kind would move traffic the caller did not ask
    /// about. The route cannot check it — `RespawnReport` names a backend, not a kind — so the
    /// dispatcher's own filter is what keeps `/external/switch?target=node` a refusal instead of a
    /// cut-over of somebody else's pair.
    ///
    /// Blocking, and the reports are the sweep's own shape so a caller prints one line for either
    /// verb. The default returns nothing, which the route reads as "this listener cannot switch",
    /// and that is the safe direction: a fixture that has not been taught about switching does not
    /// silently move traffic.
    fn switch_pair(
        &self,
        kind: PairKind,
        selector: &volucer_server::RespawnSelector,
    ) -> Vec<volucer_server::RespawnReport> {
        let _ = (kind, selector);
        Vec::new()
    }

    /// Every backend a switch could name, so a `target` can be parsed against real names.
    ///
    /// The same question [`WorkerControl::backend_names`] answers, and defaulted the same way: a
    /// caller with no deployment behind it reads "cannot check" rather than refusing a valid target.
    fn backend_names(&self) -> Vec<String> {
        Vec::new()
    }
}

/// The routes the worker-control surface adds, and what they answer.
///
/// Declared as constants rather than assembled at each use, so a test and the router cannot disagree
/// about a path — which is the defect a hand-written router is prone to and a `match` on a literal
/// is not.
struct WorkerRoutes;

impl WorkerRoutes {
    /// `GET` returns every worker; nothing else is allowed here.
    const PATH: &'static str = "/workers";

    /// `POST /workers/restart`, the rolling restart.
    ///
    /// A literal rather than the `{index}` shape below, and it is checked *first* so that
    /// `restart` is never read as an index. `reset_index` would refuse it — every byte has to be a
    /// digit — but relying on that would make the route's existence a consequence of a parser's
    /// strictness rather than of a declaration.
    const RESTART: &'static str = "/workers/restart";

    /// `POST /workers/{index}/reset`, whose prefix and suffix bracket the index.
    const RESET_PREFIX: &'static str = "/workers/";
    const RESET_SUFFIX: &'static str = "/reset";

    /// The index in `POST /workers/{index}/reset`, if the path is one.
    ///
    /// `None` for anything that is not exactly that shape, which includes `/workers/3/` and
    /// `/workers//reset`: a router that accepted a trailing slash here would answer two paths for one
    /// route, and the one thing this surface must not do is exist in more forms than documented.
    fn reset_index(path: &str) -> Option<usize> {
        let inner = path
            .strip_prefix(Self::RESET_PREFIX)?
            .strip_suffix(Self::RESET_SUFFIX)?;
        // **Every byte has to be an ASCII digit**, rather than "let `usize::parse` decide".
        //
        // `"+3".parse::<usize>()` succeeds, and so does `"+0"` — Rust's integer parser accepts an
        // explicit sign — so the one-line version of this function accepted `/workers/+3/reset` as
        // worker 3. Found by the test below rather than by reading, and it matters because the whole
        // point of pinning the shape is that a caller cannot name an index the pool's own list does
        // not print. An empty segment is refused too, which `parse` would refuse anyway but which is
        // clearer stated than depended upon.
        if inner.is_empty() || !inner.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        inner.parse::<usize>().ok()
    }
}

/// What the status endpoints report, and how they are configured.
///
/// A trait rather than a table of booleans, because the answer changes while the process runs: a
/// worker pool becomes ready when its first worker finishes the handshake, and an ACME engine is
/// ready whether or not a certificate has been issued yet. A snapshot taken at startup would be a
/// readiness probe that always says the same thing.
pub trait Readiness: Send + Sync {
    /// Whether the process can serve traffic now.
    fn is_ready(&self) -> bool;

    /// One line per thing that is not ready, for the body of a 503.
    ///
    /// Empty when ready. The point of the body is that a probe's *log* contains the reason: a 503
    /// with an empty body tells an on-call engineer that something is wrong and nothing else, and
    /// the server that knows is the only place that can say what.
    fn reasons(&self) -> Vec<String>;
}

/// Always ready, for a deployment with no services to wait for.
///
/// The default, and the honest one: a server with no worker pools and no ACME can serve the moment
/// it is listening, so a readiness probe that waited for something would be waiting for a condition
/// that never arrives.
pub struct AlwaysReady;

impl Readiness for AlwaysReady {
    fn is_ready(&self) -> bool {
        true
    }

    fn reasons(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Something a scrape can read.
///
/// A trait rather than a bare [`Registry`], because a scrape has to *produce* the numbers it renders:
/// the pool gauges are a reading of live state, so something has to take that reading at the moment
/// of the request. Handing the listener a `Registry` alone would render whatever happened to be in it
/// — which, with no background timer, is nothing.
///
/// Implemented for [`Registry`] itself so a test can serve one directly, and by the CLI over the
/// dispatcher, which is the implementation that publishes before it renders.
pub trait MetricsSource: Send + Sync {
    /// Take a fresh reading, before the render below.
    ///
    /// Called on every scrape, on a blocking thread so an implementation may do blocking I/O (the
    /// prefork sidecar dials its workers): the CLI's single-process implementation walks the worker
    /// pools and does a handful of atomic stores each.
    fn refresh(&self) {}

    /// Render the exposition.
    fn render(&self) -> String;

    /// The path this is served at.
    fn path(&self) -> &str;

    /// A prefix prepended to every metric name, or `None`.
    fn prefix(&self) -> Option<&str>;
}

/// A plain registry, served as it stands.
///
/// What a test uses, and what `refresh` being a no-op means for anything that has no live state to
/// read: every series it has was written by whoever wrote it, and there is nothing more to collect.
impl MetricsSource for Registry {
    fn render(&self) -> String {
        Registry::render(self)
    }

    fn path(&self) -> &str {
        "/metrics"
    }

    fn prefix(&self) -> Option<&str> {
        None
    }
}

/// What the listener needs that is not configuration.
pub struct StatusServices {
    /// The exposition behind the metrics path, or `None` to serve no metrics endpoint.
    pub metrics: Option<Arc<dyn MetricsSource>>,
    /// The live dashboard page, when `[status.dashboard]` is configured.
    ///
    /// The page reads the metrics endpoint on the same listener, so validation requires
    /// `[status.metrics]` with it. Present-is-enablement, like the other `[status.*]` tables.
    pub dashboard: Option<volucer_core::config::StatusDashboard>,
    /// Readiness, behind `/health` and `/ready`, or `None` to serve neither.
    pub readiness: Option<Arc<dyn Readiness>>,
    /// What to answer when not ready.
    ///
    /// A `u16` rather than a `hyper::StatusCode`, so that a caller which only *configures* this
    /// listener does not have to depend on `hyper` to say a number. Validation has already refused
    /// anything outside `100..=599`, and the conversion below is where that promise is spent.
    pub unavailable_status: u16,
    /// The worker-control routes' implementation, or `None` to serve none of them.
    ///
    /// This is `None` exactly when the process has no worker pool: there is nothing to list, and
    /// `/workers` would be an empty array that looks like a pool with no workers.
    ///
    /// **`None` does not disable `POST /workers/restart`**, and that asymmetry is deliberate. The
    /// list and the reset act on a pool slot by index, so without a pool they are meaningless; a
    /// sweep is defined for every backend kind — a `spawn_cgi` pool is swept and a supervised
    /// `upstream` origin is restarted, and neither holds a `WorkerPool`. Gating the whole surface on
    /// this handle answered `405` to the sweep on exactly the deployments whose code it can roll.
    ///
    /// Whether a grant of `[status] allow` reaches any route is [`StatusServices::reset_gate`]'s
    /// answer, asked per request — this field answers "is there a pool to control", the gate answers
    /// "may a caller reach it now".
    pub workers: Option<Arc<dyn WorkerControl>>,
    /// Which worker-control routes answer.
    ///
    /// Separated from [`StatusServices::workers`] so `[status] allow` can be changed by a
    /// reload without dropping the pool handle — and turned on only for a deployment that has a
    /// pool, which `workers` already encodes. `None` means the gate is permanently shut, which is what
    /// a listener built by a caller that never mentioned it gets.
    pub reset_gate: Option<Arc<WorkerResetGate>>,
    /// The cache-control routes' implementation, or `None` to serve none of them.
    ///
    /// `None` exactly when the process has no HTTP cache configured — there is nothing to purge, and `GET /cache`
    /// would be an empty object that looks like a cache holding nothing. Distinct from the gate, which answers "may a
    /// caller reach it now"; this answers "is there anything to reach".
    pub cache_control: Option<Arc<dyn CacheControl>>,
    /// Which cache-control routes answer.
    ///
    /// Separated from [`StatusServices::cache_control`] for the reason `reset_gate` is separated from `workers`: a
    /// reload may change `[status] allow` without dropping the handler.
    pub cache_gate: Option<Arc<CacheControlGate>>,
    /// The pair-control routes, one entry per backend kind that has a pair.
    ///
    /// **A `Vec` keyed by `PairKind` rather than two fields**, so the router can walk them and a third
    /// kind would be a third entry rather than a fourth field every call site has to learn. A kind
    /// with no pair is absent, and a kind that is present but granted nothing answers 404 — the two
    /// questions `cache_control`/`cache_gate` split, folded into one entry because no kind here has a
    /// handler worth keeping without a gate.
    pub pairs: Vec<PairRoutes>,
    /// A password in front of the status routes. `None` leaves the listener open.
    ///
    /// Built from `[status.basic_auth]`; its `paths`/`except` scope decides which routes ask, so
    /// `/health` and `/ready` can stay open for an orchestrator while `/metrics` and the
    /// worker-control routes do not. Checked before every route, including the probes, when it covers
    /// their path.
    pub auth: Option<Arc<volucer_core::BasicAuth>>,
    /// TLS for this listener, with both paths already resolved. `None` serves cleartext.
    pub tls: Option<volucer_core::config::StatusTls>,
}

/// One kind's pair-control handle and the gate that opens its routes.
pub struct PairRoutes {
    /// Which kind these routes are for.
    pub kind: PairKind,
    /// The implementation, or `None` to serve the routes with nothing behind them.
    ///
    /// `None` still routes: `GET /upstream` on a deployment with no upstream answers an empty array,
    /// which is the honest answer to a route the file did open. That is why this is a field rather
    /// than the reason to omit the entry.
    pub control: Option<Arc<dyn PairControl>>,
    /// Which of the two routes answer, in a form a reload can replace.
    pub gate: Option<Arc<PairSwitchGate>>,
}

impl StatusServices {
    /// The pair entry for one kind, if this deployment has one.
    pub fn pair(&self, kind: PairKind) -> Option<&PairRoutes> {
        self.pairs.iter().find(|pairs| pairs.kind == kind)
    }
}

impl Default for StatusServices {
    /// Every endpoint absent. Not a useful listener — it answers 404 to everything — but the honest
    /// starting point for one built field by field, and what the tests that care about one endpoint
    /// use so that adding a fourth does not edit seven fixtures.
    fn default() -> Self {
        StatusServices {
            metrics: None,
            dashboard: None,
            readiness: None,
            unavailable_status: 503,
            workers: None,
            reset_gate: None,
            cache_control: None,
            cache_gate: None,
            pairs: Vec::new(),
            auth: None,
            tls: None,
        }
    }
}

impl std::fmt::Debug for StatusServices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Hand-written because `Arc<dyn Readiness>` is not `Debug`, and every other struct in this
        // crate is. A derived one would force the traits to carry a `Debug` bound they have no other
        // use for.
        f.debug_struct("StatusServices")
            .field("metrics", &self.metrics.is_some())
            .field("dashboard", &self.dashboard.is_some())
            .field("readiness", &self.readiness.is_some())
            .field("unavailable_status", &self.unavailable_status)
            .field("workers", &self.workers.is_some())
            .field(
                "reset_gate",
                &self.reset_gate.as_ref().map(|gate| gate.routes()),
            )
            .field("auth", &self.auth.is_some())
            .field("tls", &self.tls.is_some())
            .finish()
    }
}

/// Whether each worker-control route answers at all.
///
/// **A live gate rather than a construction-time `Option`**, so `[status] allow` can be
/// changed by a reload. The safety property is unchanged and still the point: while a method is not
/// granted its route *does not exist* — `/workers` is a 404 and a `POST /workers/{i}/reset` is a 405,
/// not a 403 — so an endpoint never appears just because somebody edited a file and signalled. What
/// the gate adds is the other direction: an operator who granted a reset and then wants it gone no
/// longer has to restart a serving process to close an unauthenticated mutation surface.
///
/// **Two methods rather than one boolean**, because the routes are not equally dangerous. A list
/// is a fact about this process; a reset is a lever on it. A deployment that wants to *see* a pool
/// should not have to arm the recycle to do it, and `[status] allow = ["workers.list"]` says
/// exactly that. The third, `restart`, is the rolling deploy — a sweep of every idle slot rather than
/// a kill switch for one worker — and is separable for the same reason: a pipeline wants the sweep,
/// not the ability to pick a worker off.
///
/// Deliberately **not** a field of [`StatusServices::workers`]: that is `None` when the deployment
/// configured no worker pool at all, which is a different answer and must stay a different answer — a
/// gate cannot conjure a pool. The two are asked in that order, pool first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WorkerGrant {
    /// `GET /workers`.
    pub list: bool,
    /// `POST /workers/{index}/reset`.
    pub reset: bool,
    /// `POST /workers/restart` — the rolling restart of application code.
    ///
    /// A third method rather than an alias for `reset` because it is a different operation with a
    /// different contract: a reset names one worker and either replaces it or is refused, while a
    /// restart sweeps every idle slot and is *expected* to be incomplete. Separating them is what
    /// lets a deployment grant the rolling form while withholding a per-worker kill switch, and it
    /// is the direction the two are usually wanted in — a deploy pipeline wants the sweep, not the
    /// ability to pick a worker off.
    pub restart: bool,
}

impl WorkerGrant {
    /// Every route, which is what a grant of the whole namespace means.
    pub const ALL: Self = WorkerGrant {
        list: true,
        reset: true,
        restart: true,
    };

    /// None, which is what a deployment that never wrote `[status] allow` gets.
    pub const NONE: Self = WorkerGrant {
        list: false,
        reset: false,
        restart: false,
    };

    /// Whether any route exists, which is the question the listener asks about the surface as a whole.
    pub fn any(self) -> bool {
        self.list || self.reset || self.restart
    }
}

/// The live [`WorkerGrant`], in a form a reload can replace.
#[derive(Debug)]
pub struct WorkerResetGate {
    open: Swappable<WorkerGrant>,
}

impl WorkerResetGate {
    /// A gate with these routes open — the deployment asked for them at startup.
    pub fn open(routes: WorkerGrant) -> Self {
        WorkerResetGate {
            open: Swappable::new(routes),
        }
    }

    /// A gate with no route, which is every deployment until one asks.
    pub fn closed() -> Self {
        WorkerResetGate {
            open: Swappable::new(WorkerGrant::NONE),
        }
    }

    /// Which routes answer right now.
    pub fn routes(&self) -> WorkerGrant {
        *self.open.load()
    }

    /// Replace the granted routes, returning what they were.
    ///
    /// Whole-or-nothing, and the caller has already validated the configuration it came from — which
    /// includes the refusal of a wildcard `[status] listen` beside `workers.reset`. That refusal is
    /// what makes the *open* direction safe to reach through a reload.
    #[must_use]
    pub fn set(&self, routes: WorkerGrant) -> WorkerGrant {
        *self.open.replace(routes)
    }
}

/// Whether each pair-control route answers at all, for **one backend kind**.
///
/// **Its own gate rather than a field of [`WorkerGrant`]**, for the reason `CacheGrant` is: a cut-over
/// is not a lever on a worker pool, it is a statement about which of two addresses this process will
/// reach next. The two methods are separable because `read` is not a mutation at all — a deployment
/// should be able to *see* its pair without arming the switch, exactly as it can list workers without
/// arming the reset.
///
/// **A route with no pair behind it does not exist**, the same way `/workers` does not exist without a
/// pool: only a two-sided backend can be switched, and the list route reports a single-address backend
/// as one side with `pair = false` so a reader can tell the two apart.
///
/// **One type, two gates.** An `upstream` pair and an `external` pair answer the same two questions, so
/// the grant is the same shape; what differs is which `[status] allow` names feed it, and that is
/// [`PairSwitchGate`]'s caller's business rather than this type's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PairGrant {
    /// `GET /<kind>` — every backend of this kind, both sides, and which is active.
    pub read: bool,
    /// `POST /<kind>/switch` — cut over to the other side.
    pub switch: bool,
}

impl PairGrant {
    /// Every route, which is what a grant of the whole namespace means.
    pub const ALL: Self = PairGrant {
        read: true,
        switch: true,
    };

    /// None, which is what a deployment that never wrote `[status] allow` gets.
    pub const NONE: Self = PairGrant {
        read: false,
        switch: false,
    };

    /// Whether any route exists.
    pub fn any(self) -> bool {
        self.read || self.switch
    }
}

/// The live [`PairGrant`], in a form a reload can replace.
///
/// The same shape as [`WorkerResetGate`] and for the same reason: `[status] allow` is reloadable in
/// both directions, so a cut-over route added or withdrawn takes effect on the next request rather
/// than at the next restart. Validation's wildcard refusal covers the switch names automatically,
/// because it keys off "the first mutating method".
#[derive(Debug)]
pub struct PairSwitchGate {
    /// Which kind this gate opens routes for, so a diagnostic names the right one.
    kind: PairKind,
    open: Swappable<PairGrant>,
}

impl PairSwitchGate {
    /// A gate with these routes open — the deployment asked for them at startup.
    pub fn open(kind: PairKind, routes: PairGrant) -> Self {
        PairSwitchGate {
            kind,
            open: Swappable::new(routes),
        }
    }

    /// A gate with no route, which is every deployment until one asks.
    pub fn closed(kind: PairKind) -> Self {
        PairSwitchGate {
            kind,
            open: Swappable::new(PairGrant::NONE),
        }
    }

    /// Which kind this gate is for.
    pub fn kind(&self) -> PairKind {
        self.kind
    }

    /// Which routes answer right now.
    pub fn routes(&self) -> PairGrant {
        *self.open.load()
    }

    /// Replace the granted routes, returning what they were.
    #[must_use]
    pub fn set(&self, routes: PairGrant) -> PairGrant {
        *self.open.replace(routes)
    }
}

/// Whether each cache-control route answers at all.
///
/// **Its own gate rather than a field of [`WorkerGrant`]**, because it is a different surface with a different
/// authority: a purge is not a lever on the process, it is a statement about what the process will serve next. The
/// three methods are separable for the reason the worker three are — a deploy script that purges what it just
/// published should not also be able to empty the cache — and `read` is separately grantable because an answer about
/// pool occupancy is not a mutation at all.
///
/// **A cache route with no cache configured does not exist**, the same way `/workers` does not exist without a pool:
/// its handler is `None`, and that is a different answer from "not granted".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheGrant {
    /// `GET /cache` — pool names, bounds, occupancy and counters.
    pub read: bool,
    /// `POST /cache/purge` — invalidate one URL, every variant of it.
    pub purge: bool,
    /// `POST /cache/ban` and `POST /cache/clear` — invalidate by selector, and the whole namespace.
    pub ban: bool,
}

impl CacheGrant {
    /// Every route, which is what a grant of the whole namespace means.
    pub const ALL: Self = CacheGrant {
        read: true,
        purge: true,
        ban: true,
    };

    /// None, which is what a deployment that never wrote `[status] allow` gets.
    pub const NONE: Self = CacheGrant {
        read: false,
        purge: false,
        ban: false,
    };

    /// Whether any route exists.
    pub fn any(self) -> bool {
        self.read || self.purge || self.ban
    }
}

/// Everything the cache-control surface takes from the configuration, as one value a reload can replace.
///
/// **The grant and the default purge mode travel together** because they are two halves of one answer: the grant
/// says which routes exist, and `soft_purge` says what a purge does when the request states no mode. A reload that
/// moved one and not the other would leave an operator who added `cache.purge` to `[status] allow` and set
/// `soft_purge = true` with a route that answers in the mode the previous file asked for — the "looks configured and
/// behaves differently" failure this codebase names everywhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheSettings {
    /// Which routes answer.
    pub grant: CacheGrant,
    /// What a purge does when the request states no mode: mark, or remove.
    pub soft_purge: bool,
    /// What a **completed roll** does: nothing, mark everything stale, or empty every pool.
    ///
    /// Here rather than in the [`Roller`](crate::main) so a reload moves it with the rest of the cache policy:
    /// a deploy that flips `on_roll` must apply to the next roll rather than to the next restart, which is the
    /// same rule `soft_purge` already follows.
    pub on_roll: volucer_core::config::CacheOnRoll,
}

impl From<CacheGrant> for CacheSettings {
    /// A grant with a hard purge, which is what a caller that only cares about routes means.
    ///
    /// A conversion rather than a second constructor so a test or a bare listener says `CacheGrant::ALL` and gets
    /// the deployment default, and so there is one way to build the settings rather than two that can disagree.
    fn from(grant: CacheGrant) -> Self {
        CacheSettings {
            grant,
            soft_purge: false,
            on_roll: volucer_core::config::CacheOnRoll::None,
        }
    }
}

/// The live [`CacheSettings`], in a form a reload can replace.
///
/// A separate gate from [`WorkerResetGate`] for the reason `CacheGrant` is a separate type: a reload may change
/// either without the other, and one gate holding both would make every write to one a write to the other.
#[derive(Debug)]
pub struct CacheControlGate {
    open: Swappable<CacheSettings>,
}

impl CacheControlGate {
    /// A gate with these routes open, and this default purge mode.
    ///
    /// Takes anything that converts, so a caller that only has a grant — a test, or a listener built without the
    /// configuration — says `CacheGrant::ALL` and gets the deployment default rather than a second constructor.
    pub fn open(settings: impl Into<CacheSettings>) -> Self {
        CacheControlGate {
            open: Swappable::new(settings.into()),
        }
    }

    /// A gate with no route, which is every deployment until one asks.
    pub fn closed() -> Self {
        CacheControlGate {
            open: Swappable::new(CacheSettings::default()),
        }
    }

    /// What the surface answers with right now.
    pub fn settings(&self) -> CacheSettings {
        *self.open.load()
    }

    /// Which routes answer right now.
    pub fn routes(&self) -> CacheGrant {
        self.settings().grant
    }

    /// Replace the settings, returning what they were.
    #[must_use]
    pub fn set(&self, settings: CacheSettings) -> CacheSettings {
        *self.open.replace(settings)
    }
}

/// The HTTP cache's control surface, behind the cache routes.
///
/// **Every method is infallible in the sense that matters**: a purge of a URL that was never cached is `0`, not an
/// error, because "nothing to remove" is the answer rather than a failure. What each returns is the count it actually
/// removed or marked, so the operation's answer is a fact rather than a claim. `Err` is reserved for a deployment
/// whose invalidation could not reach a cache at all — under `embedded_prefork` the sidecar fans a worker-scope
/// pool's invalidation out to every worker, and a request that reached none of them is reported rather than counted
/// as zero.
///
/// The trait is here rather than in `volucer-server` because the cache is an HTTP front-end concern — unlike
/// [`WorkerControl`], whose pools are built by the server and whose handle the listener only borrows.
pub trait CacheControl: Send + Sync {
    /// One entry per pool: its name, byte bound, occupancy and the counters an operator reads after a purge.
    fn describe(&self) -> serde_json::Value;

    /// Remove every variant of one URL.
    ///
    /// `soft` leaves the entry in place and makes the next request revalidate it, which is what
    /// `[server.cache.purge] soft_purge = true` — or an explicit `"mode": "soft"` — asks for.
    fn purge(&self, url: &str, soft: bool) -> std::result::Result<CacheOutcome, String>;

    /// Remove every entry carrying one of `tags`.
    fn ban_tags(&self, tags: &[String]) -> std::result::Result<CacheOutcome, String>;

    /// Remove every entry whose path starts with one of `prefixes`.
    fn ban_prefixes(&self, prefixes: &[String]) -> std::result::Result<CacheOutcome, String>;

    /// Empty the HTTP cache namespace, across every pool.
    ///
    /// **Only this namespace**, never `volucer-kv`: the two are different stores with different lifetimes, and a
    /// `cache.ban` grant is not authority over an application's sessions.
    fn clear(&self) -> std::result::Result<CacheOutcome, String>;

    /// Mark every entry in every pool for revalidation, without dropping one.
    ///
    /// What a completed roll asks for when `[server.cache.purge] on_roll = "stale"`, or when `--purge-cache`
    /// reaches the sweep: the deplo changed the code behind every URL, so nothing stored is known to describe
    /// it — but the bytes are still valid answers to hand a client while one request refreshes them. A warm
    /// cache stays warm at one origin request per URL instead of a cold fill for each.
    ///
    /// The default is a no-op and returns zero, which is the honest answer for a double that has nothing to
    /// mark; a deployment that never enabled the cache has no `CacheControl` at all.
    fn soft_purge_all(&self) -> std::result::Result<CacheOutcome, String> {
        Ok(CacheOutcome {
            matched: 0,
            generation: 0,
        })
    }

    /// Publish the epoch an operation produced, so a fleet sees it before the answer is sent.
    ///
    /// **The reason this is on the trait rather than in the driver**, and asynchronous where every other method
    /// here is not: with a local epoch there is nothing to do and this returns immediately, while a shared one
    /// has to reach the server — and the answer `"synchronous"` is only honest if it has. A failure is reported
    /// rather than swallowed, because a purge one instance applied and no peer heard of is the failure a shared
    /// epoch exists to prevent.
    ///
    /// A boxed future rather than `impl Future`, because this trait is used as `dyn CacheControl` and `impl Trait`
    /// in a return position is not dyn-compatible. One allocation per invalidation, on a route that already reads a
    /// JSON body, is not the cost worth optimising.
    ///
    /// The default does nothing, which is what a test double and a local deployment both want.
    fn publish<'a>(
        &'a self,
        outcome: &'a CacheOutcome,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::result::Result<(), String>> + Send + 'a>,
    > {
        let _ = outcome;
        Box::pin(std::future::ready(Ok(())))
    }
}

/// What one invalidation did, as the routes and the CLI report it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheOutcome {
    /// How many entries the operation removed or marked.
    pub matched: usize,
    /// The invalidation generation the operation produced.
    ///
    /// Reported because it is the part a caller can act on: a fill already at the origin when this was raised will
    /// refuse to publish, and the number is what correlates a purge with a `refused_total{reason="invalidated"}`
    /// climb.
    pub generation: u64,
}

impl CacheOutcome {
    /// The JSON the status listener answers with.
    ///
    /// **No URL inventory and no object bodies**, which is the plan's rule: an operator needs to know that a purge
    /// happened and how much it touched, and a body of URLs on a listener that is unauthenticated by default would be
    /// a list of everything the deployment serves.
    pub fn describe(&self, operation: &str, completion: &str) -> serde_json::Value {
        serde_json::json!({
            "operation": operation,
            "matched": self.matched,
            "generation": self.generation,
            "completion": completion,
        })
    }
}

/// The `CacheControl` a status listener is built with, over the process's pools.
///
/// **`None` for an empty pool set**, which is the honest answer for a deployment that configured no cache: the
/// surface does not exist, rather than existing and reporting nothing.
///
/// **It holds no policy of its own.** The default purge mode is [`CacheControlGate`]'s, read per request, so a
/// reload that flips `[server.cache.purge] soft_purge` changes the next call rather than the next restart — and
/// this type cannot disagree with the gate about it, because it never holds an opinion.
pub struct PoolCacheControl {
    pools: Arc<volucer_cache::Pools>,
}

impl PoolCacheControl {
    /// Build the control surface, or `None` when this deployment has no pools.
    pub fn new(pools: &Arc<volucer_cache::Pools>) -> Option<Self> {
        pools.iter().next()?;
        Some(PoolCacheControl {
            pools: Arc::clone(pools),
        })
    }
}

impl CacheControl for PoolCacheControl {
    fn describe(&self) -> serde_json::Value {
        let pools: Vec<serde_json::Value> = self
            .pools
            .iter()
            .map(|(_, store)| {
                // **One reading, serialized field by field**, so the document cannot report an occupancy from one
                // moment and an eviction count from another. `store.report()` is where the set of numbers lives; this
                // is only the encoding, and a field added there is a field an operator sees here.
                let report = store.report();
                serde_json::json!({
                    "name": report.name,
                    "driver": report.driver,
                    "scope": report.scope,
                    "entries": report.entries,
                    "bytes": report.bytes,
                    "max_bytes": report.max_bytes,
                    "max_object_bytes": report.max_object_bytes,
                    "tracked_urls": report.tracked_urls,
                    "shards": report.shards,
                    "filling": report.filling,
                    "invalidation": report.invalidation,
                    "full": report.is_full(),
                    "evictions": {
                        "expired": report.evicted_expired,
                        "lru": report.evicted_lru,
                        "ttl": report.evicted_ttl_first,
                    },
                    "refused": {
                        "too_large": report.refused_too_large,
                        "eviction_budget": report.refused_eviction_budget,
                        "invalidated": report.refused_invalidated,
                    },
                    "disk": report.disk_path.as_ref().map(|path| serde_json::json!({
                        "path": path,
                        "loading": report.disk_loading.unwrap_or(false),
                        "loaded": report.disk_loaded.unwrap_or(0),
                        "corrupt": report.disk_corrupt.unwrap_or(0),
                        "write_failures": report.disk_write_failures.unwrap_or(0),
                    })),
                })
            })
            .collect();
        serde_json::json!({ "pools": pools })
    }

    fn purge(&self, url: &str, soft: bool) -> std::result::Result<CacheOutcome, String> {
        let Some(selector) = volucer_cache::UrlSelector::parse(url) else {
            return Ok(CacheOutcome {
                matched: 0,
                generation: 0,
            });
        };
        let (matched, generation) = self.pools.purge_selector(&selector, soft);
        Ok(CacheOutcome {
            matched,
            generation,
        })
    }

    fn ban_tags(&self, tags: &[String]) -> std::result::Result<CacheOutcome, String> {
        let (matched, generation) = self.pools.ban_tags(tags);
        Ok(CacheOutcome {
            matched,
            generation,
        })
    }

    fn ban_prefixes(&self, prefixes: &[String]) -> std::result::Result<CacheOutcome, String> {
        let (matched, generation) = self.pools.ban_prefixes(prefixes);
        Ok(CacheOutcome {
            matched,
            generation,
        })
    }

    fn clear(&self) -> std::result::Result<CacheOutcome, String> {
        let (matched, generation) = self.pools.clear();
        Ok(CacheOutcome {
            matched,
            generation,
        })
    }

    fn soft_purge_all(&self) -> std::result::Result<CacheOutcome, String> {
        let (matched, generation) = self.pools.mark_all_stale();
        Ok(CacheOutcome {
            matched,
            generation,
        })
    }

    fn publish<'a>(
        &'a self,
        outcome: &'a CacheOutcome,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::result::Result<(), String>> + Send + 'a>,
    > {
        Box::pin(async move {
            // **Every pool is told, and the first failure is the answer.** A purge names a URL rather than a pool,
            // so the operation reached all of them; a fleet whose peers only hear about some is the failure this
            // exists to prevent. `Pools::publish_all_epochs` is the same loop, shared with the roll so the two
            // cannot disagree about which pools an invalidation reaches.
            self.pools.publish_all_epochs(outcome.generation).await
        })
    }
}

/// The cache-control routes, for the methods the deployment granted.
///
/// `None` means "this path is not mine" and the caller falls through, exactly as [`worker_route`] does. A path this
/// function owns but was not granted answers **404, not 403**: a route the file did not grant does not exist, and a
/// 403 would tell a caller it does. That is the same rule the worker surface follows.
///
/// **The body is read before the purge runs**, because a purge names a URL and the URL travels in the JSON. The
/// request is taken by value here; no route below reads a body, so nothing downstream depends on it.
async fn cache_route(
    method: &hyper::Method,
    path: &str,
    control: Option<&Arc<dyn CacheControl>>,
    settings: CacheSettings,
    request: Request<hyper::body::Incoming>,
) -> Option<Response<Full<Bytes>>> {
    let owned = matches!(
        path,
        CacheRoutes::PATH | CacheRoutes::PURGE | CacheRoutes::BAN | CacheRoutes::CLEAR
    );
    let Some(control) = control else {
        // No cache configured: the surface does not exist. Not a 405 and not an empty object — a `GET /cache` that
        // answered `{}` would look like a cache holding nothing rather than a deployment that caches nothing.
        return owned.then(not_found);
    };
    if !owned {
        return None;
    }
    let grant = settings.grant;

    if path == CacheRoutes::PATH {
        if !grant.read {
            return Some(not_found());
        }
        return Some(match *method {
            hyper::Method::GET => json(StatusCode::OK, &control.describe()),
            hyper::Method::HEAD => text(
                StatusCode::OK,
                String::new(),
                "application/json; charset=utf-8",
            ),
            _ => method_not_allowed(),
        });
    }

    // Every remaining route is a mutation, and a mutation is a `POST`. A `GET` on one is a 405 rather than a 404
    // because the path does exist — just not for that method.
    if *method != hyper::Method::POST {
        return Some(method_not_allowed());
    }
    // A route that exists but was not granted is a 404, the same as one with no handler: the file did not open it, so
    // it does not exist.
    match path {
        CacheRoutes::PURGE if !grant.purge => return Some(not_found()),
        CacheRoutes::BAN | CacheRoutes::CLEAR if !grant.ban => return Some(not_found()),
        _ => {}
    }

    let request_body = match read_json(request).await {
        Ok(value) => value,
        Err(reason) => return Some(bad_request(&reason)),
    };

    match path {
        CacheRoutes::PURGE => {
            let Some(url) = request_body.get("url").and_then(|value| value.as_str()) else {
                return Some(bad_request(
                    "a purge names the URL to invalidate, as {\"url\": \"https://example.test/page\"}",
                ));
            };
            // **The mode is per operation**, which is what lets an operator override `soft_purge` for one call rather
            // than editing the file and reloading. Absent means "whatever the deployment configured" — read from the
            // gate rather than captured at startup, so a reload that flipped `soft_purge` applies to the next call.
            let soft = match request_body.get("mode").and_then(|value| value.as_str()) {
                Some("soft") => true,
                Some("hard") => false,
                None => settings.soft_purge,
                Some(other) => {
                    return Some(bad_request(&format!(
                        "a purge mode is \"soft\" or \"hard\", not {other:?}"
                    )))
                }
            };
            let outcome = match control.purge(url, soft) {
                Ok(outcome) => outcome,
                Err(reason) => return Some(cache_unreachable(&reason)),
            };
            // **Published before the answer, like a ban.** `generation` is this process's new counter, and with a
            // shared epoch that number is what tells every other instance an entry it holds was named — so a purge
            // that returned here without publishing would be a purge that reached one node, which is the exact
            // failure `epoch = "shared"` exists to prevent.
            if let Err(reason) = control.publish(&outcome).await {
                return Some(fleet_unreachable(&reason));
            }
            Some(json(
                StatusCode::OK,
                &outcome.describe(
                    if soft { "purge (soft)" } else { "purge" },
                    // Synchronous because it has already happened: the answer is only built after the store has been
                    // walked, so a caller that receives it knows the entry is gone rather than that it soon will be.
                    "synchronous",
                ),
            ))
        }
        CacheRoutes::BAN => {
            let kind = request_body.get("kind").and_then(|value| value.as_str());
            let values: Vec<String> = match request_body.get("values").and_then(|v| v.as_array()) {
                Some(list) => list
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect(),
                None => Vec::new(),
            };
            // A ban may name several at once, which is what a deploy script invalidating a category and a product
            // together wants without two round trips.
            let selectors: Vec<String> = request_body
                .get("value")
                .and_then(|value| value.as_str())
                .map(str::to_string)
                .into_iter()
                .chain(values)
                .collect();
            if selectors.is_empty() {
                return Some(bad_request(
                    "a ban names what to invalidate: {\"kind\": \"tag\", \"value\": \"product:7\"} or \
                     {\"kind\": \"url-prefix\", \"value\": \"/products/\"}",
                ));
            }
            let outcome = match kind {
                Some("tag") => control.ban_tags(&selectors),
                // **Literal prefixes, not patterns**, which is the plan's decision and the right one: an operator
                // writes what they see in an access log, and no selector can be written that makes a ban cost more
                // than the string comparison it is.
                Some("url-prefix") => {
                    // **A prefix that matches every path is `clear` spelled differently**, and it must not be a way
                    // around the confirmation that route requires. `""` is a prefix of every string and `"/"` is a
                    // prefix of every path this server can serve, so either one empties every pool — the same effect
                    // reached through a route that used to ask nothing. The capability is kept rather than refused,
                    // because it is a real one; it just costs the operator the same word.
                    if selectors.iter().any(|prefix| prefix.is_empty() || prefix == "/")
                        && request_body.get("confirm").and_then(|value| value.as_bool()) != Some(true)
                    {
                        return Some(bad_request(
                            "a url-prefix ban of \"\" or \"/\" is a prefix of every path, so it empties every pool: \
                             state {\"confirm\": true}, or use /cache/clear",
                        ));
                    }
                    control.ban_prefixes(&selectors)
                }
                Some(other) => {
                    return Some(bad_request(&format!(
                        "a ban kind is \"tag\" or \"url-prefix\", not {other:?}"
                    )))
                }
                None => {
                    return Some(bad_request(
                        "a ban names its kind: \"tag\" for a cache tag, \"url-prefix\" for a path prefix",
                    ))
                }
            };
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(reason) => return Some(cache_unreachable(&reason)),
            };
            if let Err(reason) = control.publish(&outcome).await {
                return Some(fleet_unreachable(&reason));
            }
            Some(json(
                StatusCode::OK,
                &outcome.describe(
                    &format!("ban ({})", kind.unwrap_or_default()),
                    "synchronous",
                ),
            ))
        }
        CacheRoutes::CLEAR => {
            // A confirmation, because an accidental clear is the most expensive mistake on this surface: an
            // unauthenticated request that emptied every pool would turn one typo into a thundering herd.
            if request_body
                .get("confirm")
                .and_then(|value| value.as_bool())
                != Some(true)
            {
                return Some(bad_request(
                    "a clear empties every pool, so it must be confirmed: {\"confirm\": true}",
                ));
            }
            let outcome = match control.clear() {
                Ok(outcome) => outcome,
                Err(reason) => return Some(cache_unreachable(&reason)),
            };
            // **Published, for the same reason a purge is.** A clear that stopped at this process would leave every
            // peer serving the entries the operator just emptied — and it is the operation an operator is most likely
            // to run from one node and expect everywhere.
            if let Err(reason) = control.publish(&outcome).await {
                return Some(fleet_unreachable(&reason));
            }
            Some(json(
                StatusCode::OK,
                &outcome.describe("clear", "synchronous"),
            ))
        }
        _ => Some(not_found()),
    }
}

/// The paths the cache-control surface owns.
struct CacheRoutes;

impl CacheRoutes {
    /// `GET /cache` — aggregate state.
    const PATH: &'static str = "/cache";
    /// `POST /cache/purge` — one URL, every variant.
    const PURGE: &'static str = "/cache/purge";
    /// `POST /cache/ban` — by tag or path prefix.
    const BAN: &'static str = "/cache/ban";
    /// `POST /cache/clear` — the whole namespace.
    const CLEAR: &'static str = "/cache/clear";
}

/// Read a small JSON body, or say why it was refused.
///
/// **Bounded while it is read, not after.** A purge body is a URL and a mode: anything approaching a megabyte is a
/// mistake or an attack rather than an invalidation, and the whole point of the bound is that the bytes are never
/// buffered — so the cap has to be enforced by the reader rather than compared against a `Vec` that already exists.
/// It used to be checked after `collect().await`, which bounded nothing: a caller holding the grant could have the
/// listener buffer until the connection or the process failed.
///
/// `Limited` is what makes the refusal happen before the allocation, and it also covers the chunked case a
/// `Content-Length` check would miss: a body with no stated length is exactly the shape that can arrive forever.
async fn read_json(
    request: Request<hyper::body::Incoming>,
) -> std::result::Result<serde_json::Value, String> {
    use http_body_util::BodyExt;
    const LIMIT: usize = 64 * 1024;
    let body = http_body_util::Limited::new(request.into_body(), LIMIT);
    let collected = match body.collect().await {
        Ok(collected) => collected,
        // **A body over the bound is its own refusal**, because the message an operator reads has to say which
        // failure it was: a truncated or malformed request is a different mistake from one that is simply too big.
        Err(err) if err.is::<http_body_util::LengthLimitError>() => {
            return Err(format!(
                "the request body is over the {LIMIT}-byte bound for a cache operation"
            ))
        }
        Err(err) => return Err(format!("the request body could not be read: {err}")),
    };
    let bytes = collected.to_bytes();
    // **An empty body is an empty object**, not a parse error: a caller sending no body should read the same refusal
    // as one sending `{}`.
    if bytes.is_empty() {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }
    serde_json::from_slice(&bytes).map_err(|err| format!("the request body is not JSON: {err}"))
}

/// The status listener, running on its own thread.
pub struct RunningStatus {
    shutdown: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    address: SocketAddr,
}

impl RunningStatus {
    /// Bind and serve, on a thread of its own.
    pub fn start(address: &str, services: StatusServices) -> Result<Self> {
        // **TLS is built before anything binds.** A certificate that cannot be read is a startup
        // error naming the file, not a listener that accepts and fails every handshake.
        let acceptor = match &services.tls {
            Some(tls) => Some(status_tls_acceptor(tls)?),
            None => None,
        };

        let runtime = tokio::runtime::Builder::new_multi_thread()
            // Two threads rather than the default, which would be one per core. The listener serves
            // two things — a scrape and a probe — and a bigger pool is not free: it is idle threads
            // parked per process, and it is what made a *test* of the `spawn_blocking` boundary pass
            // while the boundary was absent. With two threads, one blocked inline reset leaves one
            // thread for everything else, which is the smallest pool that can still serve a probe
            // during a recycle — so a regression to inline work shows up as a timeout rather than as
            // a slow answer nobody measures.
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(HttpError::Runtime)?;

        // Bound *before* the thread starts, so a bad address is an error from `start` rather than a
        // listener that reports a port and then fails to appear. The same reason `RunningHttp`
        // binds inside `block_on` before spawning.
        let listener = std::net::TcpListener::bind(address).map_err(|source| HttpError::Bind {
            address: address.to_string(),
            source,
        })?;
        let bound = listener.local_addr().map_err(|source| HttpError::Bind {
            address: address.to_string(),
            source,
        })?;
        listener.set_nonblocking(true).map_err(HttpError::Io)?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let services = Arc::new(services);

        let thread = std::thread::Builder::new()
            .name("volucer-status".to_string())
            .spawn(move || {
                if let Err(err) = runtime.block_on(serve(listener, services, flag, acceptor)) {
                    tracing::warn!(%err, "the metrics listener stopped with an error");
                }
            })
            .map_err(|source| HttpError::Runtime(std::io::Error::other(source)))?;

        Ok(RunningStatus {
            shutdown,
            thread: Some(thread),
            address: bound,
        })
    }

    /// The address actually bound, which matters when port 0 was requested.
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }

    /// A handle that stops the listener from another thread.
    pub fn shutdown_handle(&self) -> StatusShutdown {
        StatusShutdown {
            flag: Arc::clone(&self.shutdown),
        }
    }

    /// Stop the listener and wait for its thread to finish.
    ///
    /// Joining rather than dropping: the runtime is owned by the thread, and `tokio` requires the
    /// runtime to be dropped *after* everything that borrowed it. Returning early would also make
    /// "the port is free" a race the next bind in a test could lose.
    pub fn stop(mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A handle that stops a [`RunningStatus`] from another thread.
#[derive(Clone)]
pub struct StatusShutdown {
    flag: Arc<AtomicBool>,
}

impl StatusShutdown {
    pub fn shutdown(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }
}

impl std::fmt::Debug for StatusShutdown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatusShutdown").finish()
    }
}

/// Build the TLS acceptor for the `[status]` listener from its certificate and key.
///
/// HTTP/1.1 only, because that is all this listener speaks: `hyper`'s HTTP/1 server is what
/// `serve_status_connection` drives, and offering `h2` in ALPN would negotiate a protocol nothing
/// here serves.
fn status_tls_acceptor(tls: &volucer_core::config::StatusTls) -> Result<tokio_rustls::TlsAcceptor> {
    use crate::tls::{load_certified, Certs, SniResolver};
    use std::path::Path;

    // The paths were resolved against the configuration's directory by the caller; the empty
    // config directory here leaves an absolute one as written.
    let certified = load_certified(&tls.certificate, &tls.key, Path::new(""), "status.tls")
        .map_err(|err| HttpError::Tls {
            reason: err.to_string(),
        })?;
    // One certificate answers every name: the status listener serves one deployment, not virtual
    // hosts, and a handshake for any name it receives gets the configured certificate.
    let resolver =
        SniResolver::from_certs(Certs::new(certified, std::iter::empty()), Path::new(""));
    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(resolver));
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

/// Serve one accepted connection: HTTP/1 only, on whatever plain or TLS stream it arrived.
async fn serve_status_connection<S>(
    stream: S,
    services: Arc<StatusServices>,
    peer: Option<std::net::IpAddr>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let service = service_fn(move |request: Request<hyper::body::Incoming>| {
        let services = Arc::clone(&services);
        async move { Ok::<_, Infallible>(answer(request, &services, peer).await) }
    });
    // HTTP/1 only, and `hyper`'s auto builder is *not* used here. A scraper and an orchestrator
    // both speak HTTP/1.1, so h2 would be a negotiation to maintain for no caller — and the
    // request path's listener is where protocol support belongs.
    //
    // `without_shutdown` so the socket can be lingered on before it is closed: an early answer (a
    // body over `read_json`'s bound) leaves request bytes unread, and closing with those still
    // queued makes Windows send an RST that discards the answer the client has not read yet.
    let connection = hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .serve_connection(io, service);
    match connection.without_shutdown().await {
        Ok(parts) => lingering_close(parts.io.into_inner()).await,
        // A scraper that disconnects mid-response is not an operational event.
        Err(err) => tracing::debug!(%err, "metrics connection ended"),
    }
}

/// Accept connections until the flag is set.
async fn serve(
    listener: std::net::TcpListener,
    services: Arc<StatusServices>,
    shutdown: Arc<AtomicBool>,
    acceptor: Option<tokio_rustls::TlsAcceptor>,
) -> Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener).map_err(HttpError::Io)?;
    let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    while !shutdown.load(Ordering::Relaxed) {
        // A timeout rather than a bare `accept`, because the shutdown flag has to be noticed and a
        // blocking accept has nothing to interrupt it. The same shape the FastCGI listener uses,
        // and for the same reason: there is no portable way to wake an `accept` on a flag.
        match tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept()).await {
            Ok(Ok((stream, peer))) => {
                let services = Arc::clone(&services);
                let acceptor = acceptor.clone();
                tasks.retain(|task| !task.is_finished());
                tasks.push(tokio::spawn(async move {
                    let peer = Some(peer.ip());
                    match acceptor {
                        Some(acceptor) => match acceptor.accept(stream).await {
                            Ok(tls) => serve_status_connection(tls, services, peer).await,
                            Err(err) => {
                                tracing::debug!(%err, "status tls handshake failed");
                            }
                        },
                        None => serve_status_connection(stream, services, peer).await,
                    }
                }));
            }
            Ok(Err(err)) => {
                tracing::warn!(%err, "the metrics listener could not accept");
            }
            // The timeout: loop and re-check the flag.
            Err(_) => {}
        }
    }
    Ok(())
}

/// Close a connection after its answer has been written, without discarding that answer.
///
/// A connection that ends with request bytes still unread — an oversized cache body refused by
/// `read_json`'s bound is the case here — is closed on Windows with an RST if the socket is
/// dropped as-is, and the RST can arrive before the client has read the response. Half-closing
/// sends the FIN after the response; reading whatever the client is still sending (bounded in
/// both bytes and time, so a client that never stops cannot hold the task) lets it finish and
/// close normally instead.
async fn lingering_close<S>(mut stream: S)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const MAX_DRAIN_BYTES: usize = 1024 * 1024;
    const DRAIN_DEADLINE: std::time::Duration = std::time::Duration::from_millis(500);

    let _ = stream.shutdown().await;
    let deadline = tokio::time::Instant::now() + DRAIN_DEADLINE;
    let mut buf = [0u8; 4096];
    let mut drained = 0usize;
    while drained < MAX_DRAIN_BYTES {
        match tokio::time::timeout_at(deadline, stream.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(read)) => drained += read,
            Ok(Err(_)) | Err(_) => break,
        }
    }
}

/// Judge a status request's `Authorization` header, returning the refusal when it must be answered.
///
/// The password hash runs on `spawn_blocking`, as it does on the site listener — this listener's two
/// runtime threads are also what answer the readiness probe, and hashing on one would make a probe
/// wait for somebody's password. `None` admits the request.
async fn authorize(
    auth: &Arc<volucer_core::BasicAuth>,
    request: &Request<hyper::body::Incoming>,
    peer: Option<std::net::IpAddr>,
) -> Option<Response<Full<Bytes>>> {
    let header = request
        .headers()
        .get(hyper::header::AUTHORIZATION)
        .map(hyper::header::HeaderValue::as_bytes);
    let admitted = match auth.begin(header, peer, Instant::now()) {
        volucer_core::AuthStep::Allowed(_) => true,
        volucer_core::AuthStep::Challenge => false,
        volucer_core::AuthStep::Limited(retry_after) => {
            return Some(rate_limited(retry_after));
        }
        volucer_core::AuthStep::Verify(attempt) => {
            tokio::task::spawn_blocking(move || attempt.verify())
                .await
                .ok()
                .flatten()
                .is_some()
        }
    };
    if admitted {
        None
    } else {
        Some(unauthorized(auth))
    }
}

/// A `401` carrying the `WWW-Authenticate` challenge, never cached.
fn unauthorized(auth: &volucer_core::BasicAuth) -> Response<Full<Bytes>> {
    let mut response = text(
        StatusCode::UNAUTHORIZED,
        "unauthorized\n".to_string(),
        "text/plain; charset=utf-8",
    );
    if let Ok(value) = hyper::header::HeaderValue::from_str(&auth.challenge()) {
        response
            .headers_mut()
            .insert(hyper::header::WWW_AUTHENTICATE, value);
    }
    response.headers_mut().insert(
        hyper::header::CACHE_CONTROL,
        hyper::header::HeaderValue::from_static("no-store"),
    );
    response
}

/// A `429` for a client that has spent its password attempts, with `Retry-After`.
fn rate_limited(retry_after: std::time::Duration) -> Response<Full<Bytes>> {
    let mut response = text(
        StatusCode::TOO_MANY_REQUESTS,
        "too many password attempts\n".to_string(),
        "text/plain; charset=utf-8",
    );
    let seconds = retry_after.as_secs().max(1).to_string();
    if let Ok(value) = hyper::header::HeaderValue::from_str(&seconds) {
        response
            .headers_mut()
            .insert(hyper::header::RETRY_AFTER, value);
    }
    response.headers_mut().insert(
        hyper::header::CACHE_CONTROL,
        hyper::header::HeaderValue::from_static("no-store"),
    );
    response
}

/// Build the answer for one request.
///
/// `async` for **one** reason: `POST /workers/{i}/reset` boots a worker process under the protocol's
/// own handshake deadline, and doing that on the listener's runtime thread would block every other
/// connection the listener is serving — including the orchestrator's readiness probe, which would
/// then time out and take the container out of rotation because somebody recycled a worker. Every
/// other route here is synchronous work that happens to be polled once; the cost of that is nothing.
async fn answer(
    request: Request<hyper::body::Incoming>,
    services: &StatusServices,
    peer: Option<std::net::IpAddr>,
) -> Response<Full<Bytes>> {
    // The path only, so `/metrics?x=1` is the same endpoint. A query string is how a scraper adds a
    // cache-buster, and treating it as a different path would answer 404 to a legitimate scrape.
    //
    // **Owned**, because the cache routes need it after their body was taken — see the comment there.
    let owned_path = request.uri().path().to_string();

    // **The password gate is before every route, including the probes.** `[status.basic_auth]`
    // covers every path unless it names `paths`, so an operator who wants `/health` and `/ready`
    // open for an orchestrator writes `except = ["/health", "/ready"]`; one who does not protects
    // the probes too. A refusal is answered here, before any route can reveal whether it exists.
    if let Some(auth) = &services.auth {
        if auth.covers_any(&owned_path, &[], &volucer_core::ScriptExtensions::default()) {
            if let Some(response) = authorize(auth, &request, peer).await {
                return response;
            }
        }
    }
    let method = request.method().clone();
    // The query only, for the worker routes that take a target. Split here rather than in the route so
    // that a future route cannot accidentally see a scraper's cache-buster as a selector.
    let owned_query = request.uri().query().map(str::to_string);
    let path = owned_path.as_str();
    let query = owned_query.as_deref();

    // The worker routes are checked **before** the metrics path and before readiness, and only when
    // they were configured. Order rather than precedence: the three sets of paths do not overlap, but
    // a `POST` has to reach the router at all, and the read-only routes below would answer a `POST` to
    // `/metrics` with the exposition — a body nobody asked for and a status code that says it worked.
    //
    // The gate is consulted per request rather than baked into `workers`, so `[status] allow`
    // can be changed by a reload. A method the file does not grant does not exist, which is the same
    // answer a deployment that never asked for it gives.
    //
    // **A deployment with no worker pool is still consulted for the sweep**, and that is not a
    // widening of the surface: `GET /workers` and a reset act on a pool slot by index, so they are
    // meaningless without one, while a sweep is defined for every backend kind — a `spawn_cgi` pool
    // is swept, and a supervised `upstream` origin is restarted. Gating the whole surface on
    // `services.workers` made `POST /workers/restart` a `405` on exactly those deployments, which
    // was found by running it against one.
    let grant = services
        .reset_gate
        .as_ref()
        .map_or(WorkerGrant::NONE, |gate| gate.routes());
    if grant.any() {
        // **The cache settings are read here rather than in the sweep**, because a roll's invalidation is
        // configured on the cache table and the sweep is the worker table's route — one place has to know
        // about both, and this is the router.
        let rollout_cache = services
            .cache_gate
            .as_ref()
            .map_or(CacheSettings::default(), |gate| gate.settings());
        if let Some(response) = worker_route(
            &method,
            path,
            query,
            services.workers.as_ref(),
            grant,
            services.cache_control.as_ref(),
            rollout_cache,
        )
        .await
        {
            return response;
        }
    }

    // **The cache surface is checked here**, before the read-only routes and before the method guard below.
    //
    // Its position relative to the worker routes is arbitrary — the two path sets do not overlap — but it must be
    // *before* that guard, because `POST /cache/purge` is a `POST` and the guard answers every non-`GET` with a 405.
    // A mutation route placed after it is a route that can never be reached, which is the mistake the guard's own
    // comment records from a `POST /metrics`.
    //
    // **The request moves in**, because a purge names a URL and the URL is in the body. No route below reads a body,
    // so nothing downstream depends on it; the branch is entered only for a deployment with a cache, which is why the
    // move is safe to write here than to thread an `Option<body>` through five call sites.
    let cache_settings = services
        .cache_gate
        .as_ref()
        .map_or(CacheSettings::default(), |gate| gate.settings());
    if cache_settings.grant.any() || services.cache_control.is_some() {
        // **The path is rebuilt rather than borrowed**, because the request moves in. `cache_route` needs it and the
        // body, and the body cannot be taken without consuming the request.
        let cache_path = owned_path.clone();
        if let Some(response) = cache_route(
            &method,
            &cache_path,
            services.cache_control.as_ref(),
            cache_settings,
            request,
        )
        .await
        {
            return response;
        }
    }

    // **The pair surfaces are checked here**, beside the cache and for the same reason: they must be
    // *before* the method guard below, because `POST /<kind>/switch` is a `POST` and the guard answers
    // every non-`GET` with a 405. A mutation route placed after it is a route that can never be
    // reached — the mistake the guard's own comment records from a `POST /metrics`.
    //
    // **Entered whenever the deployment asked for either route, including an ungranted one**, so a
    // `POST /upstream/switch` with no `upstream.switch` in the file is a **404** rather than falling
    // through to that guard's 405. The distinction is the whole safety of this listener: a path the
    // file never opened does not exist, while a 405 would tell a caller the path is there.
    //
    // One call per configured kind, because the paths are derived from the kind and the two must not
    // answer for each other.
    for pairs in &services.pairs {
        let grant = pairs
            .gate
            .as_ref()
            .map_or(PairGrant::NONE, |gate| gate.routes());
        if let Some(response) = pair_route(
            pairs.kind,
            &method,
            path,
            query,
            pairs.control.as_ref(),
            grant,
        )
        .await
        {
            return response;
        }
    }

    // **The method guard is here, before any read-only route, rather than beside the 404 below.**
    // It was written in the latter place first, and a `POST /metrics` answered `200` with the whole
    // exposition — a request that appears to have worked, from a test that caught it. A guard that
    // runs after the first `return` in the function does not guard the paths that return.

    if !matches!(method, hyper::Method::GET | hyper::Method::HEAD) {
        return method_not_allowed();
    }

    if let Some(metrics) = &services.metrics {
        if path == metrics.path() {
            // Taken *before* the render, and that ordering is the whole reason this is a trait:
            // the pool gauges are a reading of live state, so a scrape that rendered first would
            // report whatever the previous scrape left behind — or nothing at all, on the first one.
            //
            // On the blocking pool: the prefork sidecar's implementation dials every worker over
            // its control socket, and blocking one of the status listener's two runtime threads on
            // that would stall `/health` and `/ready` with it.
            let metrics = Arc::clone(metrics);
            let scraped = tokio::task::spawn_blocking(move || {
                metrics.refresh();
                let rendered = metrics.render();
                match metrics.prefix() {
                    Some(prefix) => prefix_metrics(&rendered, prefix),
                    None => rendered,
                }
            })
            .await;
            let body = match scraped {
                Ok(body) => body,
                Err(_) => {
                    return text(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "metrics scrape failed\n".to_string(),
                        "text/plain; charset=utf-8",
                    )
                }
            };
            return text(
                StatusCode::OK,
                body,
                "text/plain; version=0.0.4; charset=utf-8",
            );
        }
    }

    // The live dashboard, when `[status.dashboard]` is configured. It reads the exposition above,
    // so validation refuses the table without `[status.metrics]`; a listener built by hand without
    // one answers 404 rather than a page that can never load.
    if let (Some(dashboard), Some(metrics)) = (&services.dashboard, &services.metrics) {
        if path == dashboard.path {
            let body = if method == hyper::Method::HEAD {
                String::new()
            } else {
                dashboard_html(metrics.path(), metrics.prefix())
            };
            let mut response = text(StatusCode::OK, body, "text/html; charset=utf-8");
            response.headers_mut().insert(
                hyper::header::CACHE_CONTROL,
                hyper::header::HeaderValue::from_static("no-store"),
            );
            return response;
        }
    }

    // A method other than `GET`/`HEAD` on a read-only path was answered above, before the paths that
    // return; the 404 is the last word for a path this listener does not serve.

    match (path, &services.readiness) {
        ("/health", Some(_)) => text(
            StatusCode::OK,
            "ok\n".to_string(),
            "text/plain; charset=utf-8",
        ),
        ("/ready", Some(readiness)) => {
            if readiness.is_ready() {
                text(
                    StatusCode::OK,
                    "ready\n".to_string(),
                    "text/plain; charset=utf-8",
                )
            } else {
                let mut body = String::from("not ready\n");
                for reason in readiness.reasons() {
                    body.push_str(&reason);
                    body.push('\n');
                }
                text(
                    // The configured code, and `SERVICE_UNAVAILABLE` if the number is somehow not one
                    // — validation refuses anything outside `100..=599`, so the fallback is unreachable
                    // from configuration and exists because a `StatusCode` cannot be built from an
                    // arbitrary `u16` without a decision being made somewhere.
                    StatusCode::from_u16(services.unavailable_status)
                        .unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
                    body,
                    "text/plain; charset=utf-8",
                )
            }
        }
        _ => not_found(),
    }
}

/// The worker-control routes, for the methods the deployment granted.
///
/// `None` means "this path is not mine", and the caller falls through to the read-only routes. That
/// is deliberately *not* a 404 from here: `/health` and `/metrics` are still served by the same
/// listener, so an unmatched path has to be the last word rather than this function's.
///
/// **A path this function owns but was not granted a method for is still answered**, and that is the
/// point of taking [`WorkerGrant`] rather than assuming all three. `/workers` with only
/// `workers.reset` granted is a 404 on `GET` — the route does not exist — but the path is this
/// listener's own, so it does not silently fall through to a readiness lookup that would answer the
/// same 404 for a different reason. `/workers/{i}/reset` with only `workers.list` granted answers
/// 405, matching what an ungranted `POST` has always answered.
///
/// **`workers` is `None` for a deployment with no worker pool, and that is not the same as "no
/// route".** The list and the reset act on a pool slot by index, so without one they are meaningless
/// and answer 404 — the answer the surface has always given for a deployment that cannot honour it.
/// The sweep is different in kind: a `spawn_cgi` pool and a supervised `upstream` origin are both
/// swept, and neither holds a [`WorkerPool`](volucer_server::WorkerPool). Gating the sweep on the
/// pool handle made it a 405 on exactly those deployments, which is how this was found.
async fn worker_route(
    method: &hyper::Method,
    path: &str,
    query: Option<&str>,
    workers: Option<&Arc<dyn WorkerControl>>,
    grant: WorkerGrant,
    cache: Option<&Arc<dyn CacheControl>>,
    cache_settings: CacheSettings,
) -> Option<Response<Full<Bytes>>> {
    let Some(workers) = workers else {
        // No pool: the sweep is still answered — it is a question about the *deployment* rather than
        // about a pool slot — and everything else is the 404 the surface always gave here.
        if path == WorkerRoutes::RESTART {
            if !grant.restart {
                return Some(not_found());
            }
            // No handle at all, so no names to resolve against: a `target` here is unparseable rather
            // than unknown, and the sweep answers an empty report.
            return Some(match selector_from(query, &[]) {
                Ok(selector) => {
                    sweep_response(
                        method,
                        None,
                        &selector,
                        cache,
                        cache_settings.on_roll,
                        purge_cache_requested(query),
                    )
                    .await
                }
                Err(reason) => bad_request(&reason),
            });
        }
        if path == WorkerRoutes::PATH || WorkerRoutes::reset_index(path).is_some() {
            return Some(not_found());
        }
        return None;
    };

    if path == WorkerRoutes::PATH {
        if !grant.list {
            return Some(not_found());
        }
        return Some(match *method {
            hyper::Method::GET => match serde_json::to_value(workers.workers()) {
                Ok(list) => json(StatusCode::OK, &list),
                // Unreachable from a `WorkerStatus`, which is seven scalars and two strings. Reported
                // rather than unwrapped because the encode is the *only* thing between the pool and
                // a caller, and a panic here would take down a listener whose whole job is to say
                // whether the process is healthy.
                Err(err) => json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &serde_json::json!({ "error": format!("the worker list could not be encoded: {err}") }),
                ),
            },
            // `HEAD` is what a monitoring check does, and answering it as `GET` is the same bytes
            // `hyper` drops — but the body would still be rendered, so it is answered as the method
            // it is.
            hyper::Method::HEAD => text(
                StatusCode::OK,
                String::new(),
                "application/json; charset=utf-8",
            ),
            _ => method_not_allowed(),
        });
    }

    // **Before the index route**, so `restart` is a declared path rather than a parse that happens to
    // fail. An ungranted restart is a 404 for the same reason an ungranted reset is: a route the file
    // did not grant does not exist, and a 405 would tell a caller it does.
    if path == WorkerRoutes::RESTART {
        if !grant.restart {
            return Some(not_found());
        }
        let known = workers.backend_names();
        return Some(match selector_from(query, &known) {
            Ok(selector) => {
                sweep_response(
                    method,
                    Some(workers),
                    &selector,
                    cache,
                    cache_settings.on_roll,
                    purge_cache_requested(query),
                )
                .await
            }
            Err(reason) => bad_request(&reason),
        });
    }

    let index = WorkerRoutes::reset_index(path)?;

    // A path this listener owns but was not granted a reset for answers 404, and the same answer the
    // whole route gave before it existed. Decided before the method, so a `GET` to an ungranted reset
    // path is a 404 rather than the 405 that would tell a caller the route is there.
    if !grant.reset {
        return Some(not_found());
    }

    // A `GET` on the reset path is a 405 rather than a 404: the path *is* routed, and the difference
    // is what tells a caller who typed `curl` instead of `curl -XPOST` what they did wrong.
    if *method != hyper::Method::POST {
        return Some(method_not_allowed());
    }

    // **`spawn_blocking`, and the reason is the whole point of this route's shape.** `restart` boots
    // a process and waits for its handshake under a 30-second deadline. Run inline it would own a
    // runtime worker for that long; enough concurrent resets would own all of them, and the readiness
    // probe this listener exists to answer would time out — turning an operator's maintenance action
    // into an outage the orchestrator acts on. The same boundary the request path already crosses.
    let workers = Arc::clone(workers);
    let outcome = tokio::task::spawn_blocking(move || workers.restart(index)).await;
    let refusal = match outcome {
        Ok(Ok(())) => {
            return Some(json(
                StatusCode::OK,
                &serde_json::json!({ "restarted": index }),
            ))
        }
        Ok(Err(refusal)) => refusal,
        // A panic inside `restart` — which would be a bug in the pool, not a refusal it can name —
        // arrives here as a `JoinError`. Reported as a 500 with the reason rather than as a dropped
        // connection, because a caller scripting this has to be able to tell "the server crashed"
        // from "the reset was refused".
        Err(err) => {
            return Some(json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &serde_json::json!({ "error": format!("the reset task failed: {err}") }),
            ))
        }
    };

    // **The refusal is a status code, and the body only explains it.** `curl -f` has to fail on the
    // first two without the caller parsing a document: an index that does not exist is the caller's
    // mistake and retrying it changes nothing (404), while a busy slot is a temporary condition worth
    // retrying (409). A worker that could not be booted is the deployment's problem (500) and the
    // slot is empty afterwards, so it is not a `409` — a client told to retry would retry against a
    // pool that has a hole in it.
    let status = match refusal {
        volucer_server::ResetRefusal::NoSuchWorker { .. } => StatusCode::NOT_FOUND,
        volucer_server::ResetRefusal::Busy { .. } => StatusCode::CONFLICT,
        volucer_server::ResetRefusal::Failed { .. } => StatusCode::INTERNAL_SERVER_ERROR,
    };
    // The readiness number is deliberately not reused here even when the deployment configured one:
    // that number is a statement about what "not serving traffic" means to *its* load balancer, and a
    // busy worker is not that. Mixing them would make a retryable `409` arrive as a `503` that takes
    // the whole node out of rotation because one slot was mid-request.
    Some(json(
        status,
        &serde_json::json!({ "error": refusal.to_string(), "index": refusal.index() }),
    ))
}

/// The sweep, answered for the grant the deployment made.
///
/// A function of its own rather than two arms in [`worker_route`], because the sweep is the one route
/// that must answer when there is no worker pool — so it is reached from two places and has to mean
/// the same thing in both.
///
/// **`reports` is what the caller resolved**, rather than the control being called here: a deployment
/// with no worker backend has an empty report, and an empty report is deliberately *complete*. The
/// distinction `is_complete` draws is "was anything left behind", not "did a backend exist" — a sweep
/// over nothing left nothing behind, and calling that `202` would make a static-only deployment's
/// route report a roll in progress for ever.
///
/// **`spawn_blocking` for the reason `reset` uses it, and more so**: one sweep may boot every worker
/// in every pool, and a supervised `upstream` origin is waited out for its own readiness gate, which
/// is the longest thing this listener can be asked to do.
async fn sweep_response(
    method: &hyper::Method,
    workers: Option<&Arc<dyn WorkerControl>>,
    selector: &volucer_server::RespawnSelector,
    cache: Option<&Arc<dyn CacheControl>>,
    policy: volucer_core::config::CacheOnRoll,
    requested: Option<volucer_core::config::CacheOnRoll>,
) -> Response<Full<Bytes>> {
    if *method != hyper::Method::POST {
        return method_not_allowed();
    }
    let reports = match workers {
        Some(workers) => {
            // Cloned because `spawn_blocking` needs a `'static` handle; `Arc::clone` of the trait
            // object, so this is the same implementation rather than a second one.
            let workers = Arc::clone(workers);
            let selector = selector.clone();
            match tokio::task::spawn_blocking(move || workers.respawn_idle_selected(&selector))
                .await
            {
                Ok(reports) => reports,
                // A panic in the pool, reported rather than dropped, for the reason `reset` reports
                // one.
                Err(err) => {
                    return json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &serde_json::json!({ "error": format!("the restart task failed: {err}") }),
                    )
                }
            }
        }
        // No pool: nothing to roll, and nothing left behind either.
        None => Vec::new(),
    };

    let complete = reports
        .iter()
        .all(volucer_server::RespawnReport::is_complete);
    // **`200` for a complete sweep and `202` for one that is not**, which is the honest pair rather
    // than one code for both. A sweep that skipped a busy slot has not deployed everything yet;
    // answering `200` would tell a pipeline the rollout is done and it would stop sweeping, leaving
    // the old code in front of traffic until the next unrelated deploy. `curl -f` still succeeds on
    // both, because it was accepted and it did work.
    let status = if complete {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    // **After the sweep, and only when every backend completed.** A sweep that left a slot behind has not
    // deployed everything, so invalidating then would throw away entries for a deploy that is still in
    // progress — and the sweep that finishes it would invalidate a second time, paying twice for nothing.
    //
    // **The request wins over the file, and only when it asks for more.** `--purge-cache` exists for the
    // deployment whose `on_roll` is `none`, so it has to be able to turn invalidation on; but a file that says
    // `"clear"` must not be talked down to `"stale"` by a flag that meant "please do something". `Clear` is the
    // stronger of the two, so the merge is a maximum rather than a last-write.
    let effective = match (policy, requested) {
        (volucer_core::config::CacheOnRoll::Clear, _)
        | (_, Some(volucer_core::config::CacheOnRoll::Clear)) => {
            volucer_core::config::CacheOnRoll::Clear
        }
        (volucer_core::config::CacheOnRoll::Stale, _)
        | (_, Some(volucer_core::config::CacheOnRoll::Stale)) => {
            volucer_core::config::CacheOnRoll::Stale
        }
        _ => volucer_core::config::CacheOnRoll::None,
    };
    let invalidated = match (complete, cache) {
        (true, Some(cache)) if effective.invalidates() => {
            let outcome = match effective {
                volucer_core::config::CacheOnRoll::Clear => cache.clear(),
                volucer_core::config::CacheOnRoll::Stale
                | volucer_core::config::CacheOnRoll::None => cache.soft_purge_all(),
            };
            match outcome {
                Ok(outcome) => {
                    // **A failed publish is reported in the body rather than made a `502`.** The roll has already
                    // happened and there is nobody to retry it; the caller needs to know that the news did not reach
                    // the fleet, and that is a fact about the answer rather than a reason to deny that the deploy ran.
                    let published = cache.publish(&outcome).await;
                    Some(serde_json::json!({
                        "policy": effective.as_str(),
                        "matched": outcome.matched,
                        "generation": outcome.generation,
                        "fleet_notified": published.is_ok(),
                        "fleet_error": published.err(),
                    }))
                }
                // The sweep completed but the cache invalidation reached no worker. Reported the same way a
                // failed publish is — the deploy happened, the invalidation did not.
                Err(reason) => Some(serde_json::json!({
                    "policy": effective.as_str(),
                    "error": reason,
                })),
            }
        }
        // Reported explicitly, because "the cache was left alone" and "the cache was forgotten" look the same
        // from a client that only sees the sweep's answer.
        _ => Some(serde_json::json!({ "policy": "none" })),
    };
    json(
        status,
        &serde_json::json!({
            "complete": complete,
            "backends": reports,
            "cache": invalidated,
        }),
    )
}

/// The cache invalidation the caller asked the sweep for, if any.
///
/// One query parameter, `purge`, because the route takes its other input as `target=` repeated and a `POST`
/// with no body is what a `curl -XPOST` in a CI step already sends — so a JSON body here would be a second
/// thing a deploy script had to get right.
///
/// **The value is the mode**, so `?purge=clear` empties and `?purge=stale` marks; a bare `?purge`, `1`, `yes`
/// or anything unrecognised asks for `stale`, which is the cheap one and the useful default for a flag an
/// operator typed on purpose. `0`/`false`/`no`/`off` mean "not asked", so a script that computes the parameter
/// as a boolean can pass it unconditionally.
fn purge_cache_requested(query: Option<&str>) -> Option<volucer_core::config::CacheOnRoll> {
    let query = query?;
    query.split('&').find_map(|pair| {
        let (name, value) = match pair.split_once('=') {
            Some((name, value)) => (name, value),
            None => (pair, ""),
        };
        if name != "purge" {
            return None;
        }
        match value {
            "0" | "false" | "no" | "off" => None,
            "clear" => Some(volucer_core::config::CacheOnRoll::Clear),
            _ => Some(volucer_core::config::CacheOnRoll::Stale),
        }
    })
}

/// The pair-control routes for one backend kind, for the methods the deployment granted.
///
/// `None` means "this path is not mine", and the caller falls through — the same contract
/// [`worker_route`] has, and for the same reason: `/health`, `/ready` and `/metrics` are served by the
/// same listener, so an unmatched path has to be the last word rather than this function's.
///
/// **An ungranted route is a 404, not a 403.** A path the file never opened does not exist, which is
/// the rule `[status] allow` states for every mutation on this listener — an endpoint that exists and
/// refuses is an endpoint an attacker can enumerate.
async fn pair_route(
    kind: PairKind,
    method: &hyper::Method,
    path: &str,
    query: Option<&str>,
    control: Option<&Arc<dyn PairControl>>,
    grant: PairGrant,
) -> Option<Response<Full<Bytes>>> {
    // The two paths are derived from the kind rather than written twice, so `/upstream` and
    // `/external` cannot drift in spelling. They are built here rather than as constants because a
    // `const` cannot be formatted, and a `static` would be a `String` per process for a string that
    // lives as long as one request.
    //
    // **`/…/{name}` is deliberately not a route**: a pair is addressed by `?target=`, which is the
    // grammar `POST /workers/restart` already uses, so one selector parser serves both and a path
    // segment cannot disagree with a query parameter about how a name is spelled.
    let base = format!("/{}", kind.namespace());
    let switch_path = format!("{base}/switch");
    if path != base && path != switch_path {
        return None;
    }

    if path == base {
        if !grant.read {
            return Some(not_found());
        }
        if *method != hyper::Method::GET && *method != hyper::Method::HEAD {
            return Some(method_not_allowed());
        }
        // The key is derived from the kind, so `upstreams` keeps answering `GET /upstream` exactly as
        // it did before a second kind existed.
        //
        // **An empty array rather than `null` when there is no control**: a granted route on a
        // deployment with no backend of that kind was asked for, and "there are none" is the true
        // answer. `null` would make a client distinguish two spellings of the same fact.
        let states = control.map_or_else(Vec::new, |control| control.pairs(kind));
        return Some(json(
            StatusCode::OK,
            &serde_json::json!({ kind.collection(): states }),
        ));
    }

    // The switch.
    if !grant.switch {
        return Some(not_found());
    }
    if *method != hyper::Method::POST {
        // 405 rather than 404: the path *is* routed, and the difference is what tells a caller who
        // typed `curl` instead of `curl -XPOST` what they did wrong.
        return Some(method_not_allowed());
    }
    let Some(control) = control else {
        return Some(json(
            StatusCode::NOT_FOUND,
            &serde_json::json!({
                "error": format!(
                    "this deployment configures no `{kind}` backend, so there is no side to switch"
                ),
            }),
        ));
    };

    // The selector, parsed against the backend names the deployment has — so a typo is a 400 that
    // names it rather than a switch that silently matched nothing and reported success. The same
    // grammar, the same refusal and the same helper `POST /workers/restart` answers with, so the two
    // cannot drift about how a target is spelled.
    let selector = match selector_from(query, &control.backend_names()) {
        Ok(selector) => selector,
        Err(reason) => {
            return Some(json(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({ "error": reason }),
            ))
        }
    };

    // **`spawn_blocking`, because a switch may boot a successor and wait for it.** For an `upstream`
    // the bound is the backend's own `ready_timeout`, which can be thirty seconds; run inline it would
    // own a runtime worker for that long, and the readiness probe this listener exists to answer would
    // be behind it. The same boundary `reset` and the sweep cross.
    let control = Arc::clone(control);
    let reports =
        match tokio::task::spawn_blocking(move || control.switch_pair(kind, &selector)).await {
            Ok(reports) => reports,
            Err(err) => {
                return Some(json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &serde_json::json!({ "error": format!("the switch task failed: {err}") }),
                ))
            }
        };

    // **Nothing to switch is a 400, not a 200.** An empty report means the selector matched no
    // backend — and the parser above already refused an unknown *name*, so this is a deployment whose
    // names exist but none of which is of this kind. Reporting success for a cut-over that touched
    // nothing would be the one answer a deploy pipeline must never be given.
    if reports.is_empty() {
        return Some(json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({
                "error": format!(
                    "no `{kind}` backend matched the target, so nothing was switched"
                ),
            }),
        ));
    }

    // A report per backend, the same shape a sweep answers with, so a client parses one document for
    // either verb. `is_complete` is false when a `reason` is set, which is how a backend that is not a
    // pair — or one whose successor would not answer — comes back as a failed switch rather than a
    // silent success.
    let complete = reports
        .iter()
        .all(volucer_server::RespawnReport::is_complete);
    let status = if complete {
        StatusCode::OK
    } else {
        // **`409`, not `202`.** A sweep's `202` means "run it again and it will finish"; a cut-over
        // that failed does not finish by being retried, and a client told to retry would boot a second
        // successor against a side that is already wrong. This is the sweep's `failed` in a different
        // verb, and it wants a human.
        StatusCode::CONFLICT
    };
    Some(json(
        status,
        &serde_json::json!({
            "complete": complete,
            "backends": reports,
        }),
    ))
}
/// The listener's own 404, so an ungranted route and an unknown path read the same.
fn not_found() -> Response<Full<Bytes>> {
    text(
        StatusCode::NOT_FOUND,
        "not found\n".to_string(),
        "text/plain; charset=utf-8",
    )
}

/// `400` for a selector the listener could not parse.
///
/// A distinct answer from the `404` an ungranted route gives: this is a request that was malformed,
/// which is the caller's bug rather than a fact about the deployment.
fn bad_request(reason: &str) -> Response<Full<Bytes>> {
    json(
        StatusCode::BAD_REQUEST,
        &serde_json::json!({ "error": reason }),
    )
}

/// `502` for a mutation this process applied but could not tell the fleet about.
///
/// **Not a `500`, and not a `200` with a warning.** The operation did happen here, so it is not this server's
/// failure to perform; it also did not reach the other instances, so a caller that treats it as done will see
/// the purged page again from a peer. `502` is the honest shape of "a dependency this needed was unreachable",
/// and it is the only status a deploy script will actually check for.
fn fleet_unreachable(reason: &str) -> Response<Full<Bytes>> {
    json(
        StatusCode::BAD_GATEWAY,
        &serde_json::json!({
            "error": reason,
            "applied": "in this process only",
            "retry": "the operation is idempotent: send it again once the epoch's server answers",
        }),
    )
}

/// `502` for a mutation that reached no cache at all.
///
/// Under `embedded_prefork` a worker-scope pool's invalidation is fanned out to the workers; a
/// request that reached none of them did not happen, and answering `200` with `"matched": 0` would
/// tell a deploy script the purge succeeded. `502` is the same status [`fleet_unreachable`] uses:
/// a dependency the operation needed was unreachable.
fn cache_unreachable(reason: &str) -> Response<Full<Bytes>> {
    json(
        StatusCode::BAD_GATEWAY,
        &serde_json::json!({
            "error": reason,
            "retry": "the operation is idempotent: send it again once a worker is reachable",
        }),
    )
}

/// Read the `target` parameters of a sweep request into a selector.
///
/// One parameter, repeated — `?target=app&target=fpm` — as well as the comma-separated form a CLI
/// argument uses. Two spellings rather than one because both callers already exist: the command sends
/// repeated parameters, and a `curl` from a deploy script reads naturally with a comma.
///
/// **Parsed without the list of backends**, so a dotted name reads as `backend.slot`. The CLI resolves
/// against the file before it sends anything, precisely so that a backend called `my-app.v2` reaches
/// this unchanged; a caller using `curl` directly spells `?target=my-app` and rolls the whole backend.
fn selector_from(
    query: Option<&str>,
    known: &[String],
) -> std::result::Result<volucer_server::RespawnSelector, String> {
    let Some(query) = query else {
        return Ok(volucer_server::RespawnSelector::all());
    };
    let mut raw = Vec::new();
    for pair in query.split('&') {
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        match key {
            "target" => raw.push(percent_decode(value)),
            // **Accepted here and resolved by `purge_cache_requested`**, which is the one reader of it. Refused
            // would be wrong: the sweep genuinely takes it, and this function is only the selector's parser.
            "purge" => {}
            // Refused rather than ignored, and this is the point rather than pedantry: a caller who
            // misspells the parameter would otherwise get a full roll of the deployment, which is the
            // opposite of what a targeted request asks for.
            other if !other.is_empty() => {
                return Err(format!(
                    "{other:?} is not a parameter of this route; the sweep takes `target` \
                     (repeatable), as in ?target=app&target=fpm, and `purge` to invalidate the cache"
                ))
            }
            _ => {}
        }
    }
    // **Resolved against the deployment's own names**, so `my-app.v2` reads as a backend rather than as
    // slot 2 of `my-app`, and so an unknown name is a `400` naming the alternatives instead of a `202`
    // that rolled nothing. `known` is empty for a control surface that cannot enumerate — a fixture, or
    // a deployment with no backends — which the parser treats as "no dotted resolution".
    let names: Vec<&str> = known.iter().map(String::as_str).collect();
    volucer_server::RespawnSelector::parse(raw.iter().map(String::as_str), &names)
}

/// Decode `%XX` and `+`, which is what a query value may contain.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'%' if at + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[at + 1..at + 3]).ok();
                match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    Some(byte) => {
                        decoded.push(byte);
                        at += 3;
                    }
                    None => {
                        decoded.push(bytes[at]);
                        at += 1;
                    }
                }
            }
            byte => {
                decoded.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// The self-contained dashboard page, embedded so the binary serves it without a filesystem read.
const DASHBOARD_TEMPLATE: &str = include_str!("status_dashboard.html");

/// Render the dashboard with the metrics path and prefix injected as JSON string literals.
///
/// JSON-encoded rather than interpolated raw: validation only requires the path to start with `/`,
/// so a configured path could contain a quote or backslash that would otherwise break the script.
/// `<` is escaped too, because JSON leaves it alone and a `</script>` in the value would end the
/// script block early.
fn dashboard_html(metrics_path: &str, prefix: Option<&str>) -> String {
    let literal = |value: &str| {
        serde_json::to_string(value)
            .unwrap_or_else(|_| "\"\"".to_string())
            .replace('<', "\\u003c")
    };
    let path = literal(metrics_path);
    let prefix = literal(prefix.unwrap_or(""));
    DASHBOARD_TEMPLATE
        .replace("__VOLUCER_METRICS_PATH__", &path)
        .replace("__VOLUCER_METRICS_PREFIX__", &prefix)
}

/// A JSON answer, with the length that comes from the body.
fn json(status: StatusCode, value: &serde_json::Value) -> Response<Full<Bytes>> {
    // Rendered rather than unwrapped: a `serde_json::Value` cannot fail to encode, so the `expect`
    // would be sound — but a listener that panics instead of answering is the failure mode this route
    // exists to make survivable, and an `expect` here would be the one place the rule was skipped.
    let body = serde_json::to_string(value)
        .unwrap_or_else(|err| format!("{{\"error\":\"the answer could not be encoded: {err}\"}}"));
    text(status, body, "application/json; charset=utf-8")
}

/// `405`, with the `Allow` header RFC 9110 requires on one.
fn method_not_allowed() -> Response<Full<Bytes>> {
    let mut response = text(
        StatusCode::METHOD_NOT_ALLOWED,
        "method not allowed\n".to_string(),
        "text/plain; charset=utf-8",
    );
    response.headers_mut().insert(
        hyper::header::ALLOW,
        hyper::header::HeaderValue::from_static("GET, HEAD"),
    );
    response
}

/// A `text/plain` answer with a length that is always right, because it is the body's own.
fn text(status: StatusCode, body: String, content_type: &str) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = status;
    // Set through `HeaderValue::from_static`-style construction rather than parsed, because these
    // are two constants in this file and a parse that could fail would be a branch nothing can take.
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_str(content_type).expect("a constant content type"),
    );
    response
}

/// Prepend a prefix to every metric name, leaving `# HELP`/`# TYPE` comments and their names alone
/// in step with the lines they describe.
///
/// Done on the rendered text rather than inside the registry, so the registry's names stay the ones
/// RoadRunner documents and a prefix is a presentation choice. `prefix = "myapp_"` therefore yields
/// `myapp_rr_http_request_total`, which is what RoadRunner's own `prefix` does.
///
/// The awkward part is the *derived* suffixes: a histogram's series are `name_bucket`, `name_sum`
/// and `name_count`, so prefixing the family name in a `# TYPE` line and the series lines
/// separately has to agree. Prefixing every line that is not a comment, at the position the name
/// starts, does agree — because `# HELP x` and `# TYPE x` and `x{...}` and `x_bucket{...}` all begin
/// with the name.
fn prefix_metrics(rendered: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(rendered.len() + rendered.len() / 8);
    for line in rendered.lines() {
        if let Some(rest) = line.strip_prefix("# HELP ") {
            out.push_str("# HELP ");
            out.push_str(prefix);
            out.push_str(rest);
        } else if let Some(rest) = line.strip_prefix("# TYPE ") {
            out.push_str("# TYPE ");
            out.push_str(prefix);
            out.push_str(rest);
        } else {
            out.push_str(prefix);
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// The instant the process started, for uptime.
///
/// A function rather than a constant, because a `static` initialiser that called `Instant::now()`
/// would be lazily evaluated on first use — which for a metric read on the first scrape is
/// indistinguishable from the process's start, and would silently become wrong the moment something
/// else touched it earlier.
#[must_use]
pub fn process_start() -> Instant {
    Instant::now()
}

#[cfg(test)]
mod tests {
    use super::WorkerRoutes;

    /// The path router accepts exactly one shape, and the shapes it might have accepted are the ones
    /// worth pinning.
    ///
    /// A route parser that also accepted `/workers/3/` would give one route two spellings, and one
    /// that accepted `+3` or a `%203` would give a caller a way to name an index the pool's own list
    /// does not print. The interesting half is the refusals: each of them is a shape a hand-written
    /// router gets wrong by using `split('/')` and taking the second-to-last segment.
    #[test]
    fn only_the_exact_reset_path_names_an_index() {
        assert_eq!(WorkerRoutes::reset_index("/workers/0/reset"), Some(0));
        assert_eq!(WorkerRoutes::reset_index("/workers/12/reset"), Some(12));

        for refused in [
            // Not that route at all.
            "/workers",
            "/workers/",
            "/",
            // The right route without its index.
            "/workers//reset",
            "/workers/reset",
            "/workers/3",
            "/workers/3/reset/",
            "/workers/3/reset/extra",
            // An index with something in it a caller could have got from a browser's escaping.
            "/workers/+3/reset",
            "/workers/%203/reset",
            "/workers/ 3/reset",
            "/workers/-1/reset",
            "/workers/3.0/reset",
            // A second segment, which `split` would happily read as one index.
            "/workers/3/extra/reset",
        ] {
            assert_eq!(
                WorkerRoutes::reset_index(refused),
                None,
                "{refused:?} must not name a worker"
            );
        }
    }

    /// A number too large for the platform is not an index, and `usize::parse` is what says so rather
    /// than a truncating cast that would reset worker 0 for a caller who asked about 2^64.
    #[test]
    fn an_index_that_does_not_fit_is_not_a_worker() {
        // `usize::MAX` is 20 digits on a 64-bit host and 20 nines does not fit either way; the test
        // asserts the refusal rather than the platform's width.
        assert_eq!(
            WorkerRoutes::reset_index(&format!("/workers/{}/reset", "9".repeat(40))),
            None
        );
    }
}
