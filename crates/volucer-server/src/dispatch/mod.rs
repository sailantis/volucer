//! Request dispatch: choosing a backend and translating errors.
//!
//! Route-level selection is deliberately simple for now — a default backend plus
//! per-host or per-path overrides, which is what the design calls for. Anything
//! more elaborate belongs with the front-ends, where the request is understood.
//!
//! # How this module is laid out
//!
//! This file is the facade: it defines [`Dispatcher`], the type every front-end calls, and re-exports
//! the items the crate and the tests name. The machinery is split into child modules along the seams
//! between concerns:
//!
//! - `capabilities` answers what a backend's kind can do: whether it is an upstream, whether it can
//!   answer without parking a thread, whether it accepts gRPC or streamed bodies.
//! - `build` builds a dispatcher from a configuration; `storage`, `jobs` and `registry` are what
//!   it builds — KV and lock backends, queue pipelines and their [`JobsPlane`], and the per-backend
//!   method registry.
//! - `pools` is the [`PoolDirectory`] the `workers` call plane and the status routes reach, and the
//!   [`ManagedPool`] trait both pool kinds implement; `rolling` is the rolling restart and pair switch.
//! - `routing` chooses a backend for a request; `requests` sends it buffered, relayed, streamed or
//!   awaited; `upstream` sends it to an HTTP origin; `websocket` carries one event to a worker pool
//!   and hands back its live connections.
//! - `call_plane` is the `[rpc]` address and token an application is told about; `status` answers
//!   readiness, contention and metrics questions.
//! - `tests` holds the unit tests, grouped the way the modules are.

mod build;
mod call_plane;
mod capabilities;
mod jobs;
mod pools;
mod registry;
mod requests;
mod rolling;
mod routing;
mod status;
mod storage;
mod upstream;
mod websocket;

#[cfg(test)]
mod tests;

pub use build::PreforkRole;
pub use call_plane::RpcParams;
pub use capabilities::{answers_asynchronously, answers_asynchronously_kind, is_upstream_kind};
pub use jobs::JobsPlane;
pub use pools::{ManagedPool, PoolDirectory};
pub use status::describe_collected;

use std::collections::BTreeMap;
use std::sync::Arc;

// Every pipeline deadline is a `TimeSpan` since the unit migration and is passed as
// `as_duration()`, so no bare `Duration` is built here and this module no longer imports it.
use volucer_core::config::RouteConfig;
use volucer_fcgi::cgi;

use crate::backend::Backend;
use crate::calls::MethodRegistry;
use crate::rpc::RpcGrants;

/// Routes requests to backends.
#[derive(Debug)]
pub struct Dispatcher {
    backends: BTreeMap<String, Backend>,
    default: String,
    routing: cgi::Routing,
    /// The route table from the configuration, in declaration order.
    ///
    /// Kept here rather than in each front-end so there is exactly one place a
    /// backend is chosen, which is what lets the FastCGI and HTTP front-ends
    /// behave identically for the same request.
    routes: Vec<RouteConfig>,
    /// The gRPC grants the configuration gave, as this dispatcher's **first generation**.
    ///
    /// Here rather than only in the front-end, because a listener built round a dispatcher has to
    /// start with the deployment's answer — otherwise a caller that did not separately hand over
    /// grants would silently serve none, which is indistinguishable from a backend that listed
    /// nothing. A reload replaces the front-end's copy; this one is never changed, so a
    /// diagnostic can always say what the process started with.
    grpc_grants: Arc<volucer_watch::GrpcGrantsMap>,
    /// What a `workers.reset` call needs in order to find a pool.
    ///
    /// **Weak handles to the pools, and the weakness is the point.** The handler for `workers.reset`
    /// lives inside each worker's channel, which is owned by that worker's pool — so a strong handle
    /// here would be the cycle pool → registry → directory → pool. The cycle would be invisible in every
    /// test, and what it costs is that the pools never drop, so [`WorkerPool::shutdown`] never runs and
    /// every worker process is leaked at exit, because `Drop` is what reaps them.
    ///
    /// Filled in at the end of [`Dispatcher::from_config`], from the pools that function has just
    /// started — no self-reference, no deferred initialisation a caller could forget.
    directory: Arc<PoolDirectory>,
    /// The queues, for the tests and for a future consumer side to reach from outside a worker.
    ///
    /// A strong handle, unlike the directory above, and the difference is a real one rather than an
    /// oversight: a driver is not the owner of anything that owns the dispatcher — no pool holds a
    /// driver, so there is no cycle to avoid. The consumer side polls these, which is why
    /// they are kept rather than rebuilt.
    queues: Option<Arc<JobsPlane>>,
    /// The method registry built for each backend, by name.
    ///
    /// **Kept for the same reason `grpc_grants` is**, and discarded by the previous version of this
    /// struct — which is why `[rpc]` could not exist: a worker's registry lives inside its pool's
    /// channels, where nothing outside can reach it, and a CGI backend's lives nowhere at all
    /// because nothing installed it. Retaining it here is what lets one listening socket serve the
    /// *same* namespaces the channels do, over the same stores.
    ///
    /// Only the backends that granted something appear, so an empty map means "this deployment has
    /// no call plane", which is the same question as `[rpc]` being useful.
    registries: BTreeMap<String, Arc<MethodRegistry>>,
    /// The call plane, when the deployment configured one and minted a secret for it.
    ///
    /// Here rather than only in the listener because the *request path* needs it too: what an
    /// application is told — the address and its token — is decided per request, by this dispatcher,
    /// on the way into a backend. Putting it anywhere else would mean a second place that has to
    /// agree with the listener about which backends exist and what they were granted.
    ///
    /// Minted **here**, in the one function that builds both the registries and this handle, so the
    /// secret is one value per process rather than one per caller. A second `new_secret()` call
    /// would produce a token the listener had never heard of, and the failure would be every call
    /// refused with "no backend was issued this token".
    rpc: Option<Arc<RpcGrants>>,
    /// The address an application is told to dial, which is `[rpc].listen` verbatim.
    /// A separate field rather than a lookup back into the configuration, because the dispatcher does
    /// not keep a `Config`: what it needs from one it has already turned into backends, routes and
    /// grants. Empty when [`Self::rpc`] is `None`, so the two cannot disagree about whether there is
    /// a call plane.
    rpc_address: String,
    /// Whether the address headers are appended to or replaced on the way to an origin.
    ///
    /// Kept here as well as in the configuration because the path that writes them is the
    /// **upstream** one, which is reached from both front-ends through this dispatcher — and a
    /// front-end that had to remember to pass it would be a second place for the mode to live.
    /// `[server.proxy]` is restart-only, so this never moves under a reload.
    forwarded_for: volucer_upstream::ForwardedFor,
    /// Per backend, the header names a client may not assert — already resolved with
    /// `[server.proxy].forwarded_for` so a caller has one list rather than two rules to combine.
    ///
    /// A `BTreeMap` keyed by backend name, because the list is a property of the *backend*: two
    /// kinds over one deployment can need different names, and the FastCGI front-end asks by name
    /// just as the upstream path does.
    stripped_headers: BTreeMap<String, Vec<String>>,
    /// The live WebSocket connections, when a front-end was given one.
    ///
    /// **`None` is a deployment with no WebSocket route, and it is the shape that makes the feature
    /// opt-in.** The registry is created by whichever front-end configured a route ? it is that
    /// listener that accepts the sockets ? and handed here so the `websocket` namespace can publish
    /// into it. A dispatcher built without one refuses the namespace rather than installing one over
    /// a registry nobody fills, which would answer every publish with "no connections" for ever.
    connections: Option<Arc<volucer_websocket::ConnectionRegistry>>,
    /// Per-backend request counting for the metrics scrape.
    ///
    /// A separate field from the backends themselves because the recording side is the *front-ends*,
    /// which reach this dispatcher by name after the answer is final — and because the counters are
    /// only allocated when the deployment actually has a metrics consumer.
    request_metrics: crate::request_stats::RequestMetrics,
    /// KV and lock call counters shared by every backend's namespace, published on a scrape.
    call_stats: Arc<crate::call_stats::CallStats>,
}
