//! What answers a worker's call.
//!
//! # Why a registry, and why here
//!
//! [`volucer_worker`]'s read loop sees a `CALL` and hands it to a callback, because whether `kv.get`
//! means anything is a question about the process's configuration and the frame layer has no business
//! knowing the answer. This module *is* the answer: a map from `"<namespace>.<verb>"` to something that
//! can serve it.
//!
//! It lives in `volucer-server` because that is what owns the things a call reaches — the worker pool
//! for `workers.list` and `workers.reset`, the configuration for `config.describe` — and because the
//! front-ends already depend on it. A registry in the CLI would be unreachable from the pool that has to
//! install the handler on each worker's channel.
//!
//! # The three control methods need no service at all
//!
//! `workers.list`, `workers.reset` and `config.describe` read machinery that already exists, so a control
//! plane is available from the first commit that installs a handler rather than after KV is written.
//! That was the argument for making the call path the foundation of the control plane, and this is
//! where it pays.
//!
//! # Capability is per backend
//!
//! A registry is built **for one backend's workers**, and the caller decides which namespaces go in it.
//! A worker serving the public gets a registry with no `workers` namespace, so it cannot restart its
//! siblings; an operator's worker gets one that can. A single process-wide registry would give every
//! worker every capability, which is the shape this module refuses.

//! # How this module is laid out
//!
//! This file is the facade: it defines [`Namespace`] and re-exports every namespace so that
//! `crate::calls::*` keeps naming them. The machinery is split into child modules:
//!
//! - `registry` routes calls and narrows namespaces to the backend's grants.
//! - `config`, `kv`, `lock`, `jobs`, `workers` and `websocket` are the six
//!   namespaces, one file each, with their unit tests beside them.
//! - `test_support` holds the call builders those tests share.

use volucer_worker::{Call, Return};

mod config;
mod jobs;
mod kv;
mod lock;
mod registry;
#[cfg(test)]
mod test_support;
mod websocket;
mod workers;

pub use config::ConfigNamespace;
pub use jobs::JobsNamespace;
pub use kv::KvNamespace;
pub use lock::LockNamespace;
pub use registry::MethodRegistry;
pub use websocket::{LiveConnections, WebSocketNamespace};
pub use workers::{PoolLookup, ResetRefusal, WorkerStatus, WorkersNamespace};

/// Serves one namespace's calls.
///
/// `&self` and `Send + Sync`, because one registry is installed on every worker's channel in a pool and
/// those channels live on different threads. Whatever a handler accumulates belongs behind its own lock.
pub trait Namespace: Send + Sync {
    /// The prefix a call's name must start with, without the dot: `"kv"` for `"kv.get"`.
    ///
    /// Returned rather than stored so that a handler and the name it answers to are one thing. An
    /// implementation that computed this would be odd; one that returned a constant different from what
    /// its `serve` matches on is the bug this signature makes awkward.
    fn name(&self) -> &'static str;

    /// Answer one call. Never fails: an error is a [`Return`] that says so.
    ///
    /// The signature is deliberately not a `Result`. A call that cannot be served is an ordinary answer
    /// to an ordinary question — a missing key, a lock somebody else holds — and `Return` already
    /// carries the three outcomes that matter, including the one that says the effect is unknown.
    fn serve(&self, call: &Call) -> Return;
}
