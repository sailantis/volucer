//! The `workers` namespace: pool introspection and control.

use std::sync::Arc;

use volucer_worker::{Call, Return};

use super::Namespace;

/// The `workers` namespace: what the pools look like, and how to restart one worker.
///
/// # Why this needs no new machinery
///
/// Every method here reads something that already exists. `workers.list` reads the pools the dispatcher
/// holds; `workers.reset` calls [`crate::WorkerPool::restart`], which the pool already had for its own
/// tests and for an operator. This is the payoff of making the call path the foundation: a control plane
/// is available from the first commit rather than after KV is written.
///
/// # Why it is a *separate* registry entry and not part of `config`
///
/// Because capability is per backend. A worker serving the public gets a registry
/// with no `workers` namespace, so it cannot restart its siblings; an operator's worker gets one that can.
/// Splitting the namespaces is what makes that a configuration decision rather than a code change.
pub struct WorkersNamespace {
    /// The pools, by backend name. Held weakly rather than as a dispatcher reference, so a registry can
    /// be built before the dispatcher that owns it — which is the order `serve` needs, since the handler
    /// is installed on channels as pools are built.
    pools: Arc<dyn PoolLookup>,
}

/// What the `workers` namespace can ask about the pools, without knowing what a `Dispatcher` is.
///
/// A trait rather than a `&Dispatcher` so that the registry does not depend on the dispatcher's whole
/// surface, and so a test can supply two pools and no configuration. The dispatcher implements it; see
/// `dispatch.rs`.
pub trait PoolLookup: Send + Sync {
    /// One entry per worker, across every pool, in a stable order.
    fn workers(&self) -> Vec<WorkerStatus>;

    /// Restart one worker by its index in [`PoolLookup::workers`].
    ///
    /// Returns [`ResetRefusal`] rather than a `String`, because the caller is not always a `Return`:
    /// the `[status]` listener answers a refusal with a **status code**, and it can only do that if
    /// the reason survives as a type. `curl -f` has to fail on "no such worker" without the caller
    /// parsing a document to find out, and a `String` would force exactly that.
    fn restart(&self, index: usize) -> std::result::Result<(), ResetRefusal>;

    /// Replace every application process that is not serving a request.
    ///
    /// The rolling restart, reachable from the same three places `restart` is — but unlike
    /// `restart` it is **not** about one worker: it is how a deployment puts new code in front of
    /// the same addresses without a second process or a dropped request.
    ///
    /// A default implementation that reports nothing rather than a required method, because the
    /// trait has a second implementor: `volucer-http`'s status listener holds a
    /// `Box<dyn PoolLookup>`-shaped handle and a test there supplies a recorder with no pools at
    /// all. Making this required would force every such fixture to answer a question it has no
    /// pools for, and the honest answer for "no pools" is an empty list.
    fn respawn_idle(&self) -> Vec<crate::respawn::RespawnReport> {
        Vec::new()
    }

    /// The same sweep, restricted to what a selector names.
    ///
    /// A separate method with a default that **ignores the selector and sweeps everything**, and that
    /// direction is deliberate: an implementation that has not been taught about targeting must not
    /// silently roll nothing when asked for `all`, which is what delegating to `respawn_idle` gets
    /// right. The reverse default — returning an empty report — would turn a missed `impl` into a
    /// deploy that quietly did nothing and reported success.
    fn respawn_idle_selected(
        &self,
        selector: &crate::respawn::RespawnSelector,
    ) -> Vec<crate::respawn::RespawnReport> {
        if selector.is_all() {
            self.respawn_idle()
        } else {
            Vec::new()
        }
    }
}

/// Why a `workers.reset` did not happen.
///
/// Three variants and no catch-all, because the three have three different callers' answers: an index
/// that does not exist is the *caller's* mistake and retrying it changes nothing, a slot that is
/// serving a request is a temporary condition worth retrying, and a worker that could not be booted
/// is the deployment's problem. Collapsing them would make the status code the listener picks a
/// guess.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResetRefusal {
    /// No worker has this index, across every pool.
    #[error(
        "worker index {index} does not exist; there are {workers} workers, and the list gives the \
         index to use"
    )]
    NoSuchWorker { index: usize, workers: usize },

    /// The slot is serving a request, and replacing it would lose that request.
    #[error("worker {index} is serving a request; try again when it is idle")]
    Busy { index: usize },

    /// The replacement could not be booted. The slot is **empty** now, so this is not a transient
    /// failure the caller can retry against the same worker.
    #[error("worker {index} could not be replaced: {reason}")]
    Failed { index: usize, reason: String },
}

impl ResetRefusal {
    /// The index this refusal is about, for a message that has to name it.
    #[must_use]
    pub fn index(&self) -> usize {
        match self {
            ResetRefusal::NoSuchWorker { index, .. }
            | ResetRefusal::Busy { index }
            | ResetRefusal::Failed { index, .. } => *index,
        }
    }

    /// Translate a pool-local index into the caller's global one.
    ///
    /// A pool is asked about `index - offset` and answers about that number, so every refusal has to
    /// travel back through the same subtraction. Applied here rather than at the call site because
    /// `dispatch.rs` is the only place that knows an offset exists, and a caller that had to remember
    /// would eventually be a second implementation of the one rule `workers.reset` exists to get right.
    #[must_use]
    pub fn rebased(self, offset: usize) -> Self {
        match self {
            ResetRefusal::NoSuchWorker { index, workers } => ResetRefusal::NoSuchWorker {
                index: index + offset,
                workers: workers + offset,
            },
            ResetRefusal::Busy { index } => ResetRefusal::Busy {
                index: index + offset,
            },
            ResetRefusal::Failed { index, reason } => ResetRefusal::Failed {
                index: index + offset,
                reason,
            },
        }
    }
}

/// One worker, as `workers.list` describes it.
///
/// `Deserialize` as well as `Serialize` because `GET /workers` and `volucer workers list` have to
/// agree about the document, and the way to make two readers agree is to make them one reader: the
/// command decodes this type rather than walking a `serde_json::Value` by field name, so a renamed
/// field is a compile error here instead of a blank column there.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkerStatus {
    /// The backend the pool belongs to, e.g. `app`.
    pub backend: String,
    /// The worker's index **across every pool**, which is what `workers.reset` takes.
    pub index: usize,
    /// The worker's index **within its own pool**, which is what its supervisor calls it.
    ///
    /// Reported as well as [`WorkerStatus::index`] because the two are different numbers whenever a
    /// deployment has two backends, and an operator reading a pool's own log needs the second.
    pub slot: usize,
    /// The process id, for correlating with `ps`.
    pub pid: u32,
    /// Whether the slot is free.
    pub idle: bool,
    /// Requests this worker has served since it booted.
    pub served: u64,
    /// The peak resident set the worker last reported, in bytes.
    pub memory_bytes: u64,
    /// The runtime: the PHP version and SAPI it reported at handshake, as one string.
    pub runtime: String,
    /// Which **master** boot this worker inherited, from [`HelloAck::boot_id`], or `0` for unknown.
    ///
    /// The one figure in this struct that does not change when a worker is recycled, because a
    /// replacement child is forked from the same master and runs the same code. An operator asking
    /// "did the deploy land" reads this: a pool whose slots all report the same non-zero value is a
    /// pool on one master, and a pool with two values is one mid-hand-over. `0` means the SDK
    /// predates the field, which is reported as unknown rather than as "the oldest boot".
    ///
    /// [`HelloAck::boot_id`]: volucer_worker::HelloAck::boot_id
    pub boot_id: u64,
}

impl WorkersNamespace {
    pub fn new(pools: Arc<dyn PoolLookup>) -> Self {
        WorkersNamespace { pools }
    }
}
impl Namespace for WorkersNamespace {
    fn name(&self) -> &'static str {
        "workers"
    }

    fn serve(&self, call: &Call) -> Return {
        match call.name.as_str() {
            "workers.list" => {
                // Serialized through the same codec boundary as everything else, so a field added to
                // `WorkerStatus` appears in the answer without a second place to remember.
                match serde_json::to_value(self.pools.workers()) {
                    Ok(value) => Return::ok(value),
                    Err(err) => {
                        Return::refused(format!("the worker list could not be encoded: {err}"))
                    }
                }
            }
            // Plural, because `MethodRegistry::serve` routes on the text before the **first** dot and
            // this namespace is registered as `"workers"`. The singular name this arm used to match
            // resolved to a `"worker"` namespace that no registry contains, so the lookup refused the
            // call before this arm was ever reached — the method was unreachable from a call from the
            // day it was written, on the worker channel as well as over `[rpc]`. Nothing caught it
            // because the `[status]` route of the same name calls `WorkerControl::restart` directly and
            // never comes through a registry.
            "workers.reset" => {
                // The index is taken from the params rather than from a name, because a name would have to
                // be unique across every pool and a slot's pid changes when it is replaced. The index is
                // what `workers.list` gives out, so the round trip is "list, then reset what you saw".
                let Some(index) = call.params.get("index").and_then(serde_json::Value::as_u64)
                else {
                    return Return::refused(
                        "workers.reset needs an integer \"index\"; take it from workers.list",
                    );
                };
                let Ok(index) = usize::try_from(index) else {
                    return Return::refused(format!(
                        "worker index {index} does not fit this platform"
                    ));
                };
                match self.pools.restart(index) {
                    Ok(()) => Return::ok(serde_json::json!({ "restarted": index })),
                    // A refusal, not an unknown state: `restart` either replaced the worker or it did
                    // not, and the pool knows which. Reporting `unknown` here would teach a caller to
                    // ignore the flag on exactly the call where it matters most.
                    Err(reason) => Return::refused(reason.to_string()),
                }
            }
            // The rolling restart, as a call so that a worker can deploy its siblings and a
            // `[rpc]` client can deploy a deployment. The report is returned whole rather than as a
            // count, because "two of eight replaced" is what tells an operator to sweep again.
            "workers.restart" => {
                let reports = self.pools.respawn_idle();
                match serde_json::to_value(&reports) {
                    Ok(value) => Return::ok(serde_json::json!({
                        "complete": reports.iter().all(crate::respawn::RespawnReport::is_complete),
                        "backends": value,
                    })),
                    Err(err) => Return::refused(format!(
                        "the rolling restart happened, but its report could not be encoded: {err}"
                    )),
                }
            }
            other => Return::refused(format!("the workers namespace does not serve {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::MethodRegistry;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A `PoolLookup` that records what it was asked, so a test can assert that a call *arrived*
    /// rather than only that it was answered.
    struct Recording {
        restarts: AtomicUsize,
        last_index: AtomicUsize,
        sweeps: AtomicUsize,
    }

    impl Recording {
        fn new() -> Self {
            Recording {
                restarts: AtomicUsize::new(0),
                last_index: AtomicUsize::new(usize::MAX),
                sweeps: AtomicUsize::new(0),
            }
        }
    }

    impl PoolLookup for Recording {
        fn workers(&self) -> Vec<WorkerStatus> {
            Vec::new()
        }

        fn restart(&self, index: usize) -> std::result::Result<(), ResetRefusal> {
            self.restarts.fetch_add(1, Ordering::Relaxed);
            self.last_index.store(index, Ordering::Relaxed);
            Ok(())
        }

        fn respawn_idle(&self) -> Vec<crate::respawn::RespawnReport> {
            self.sweeps.fetch_add(1, Ordering::Relaxed);
            vec![crate::respawn::RespawnReport {
                backend: "app".to_string(),
                replaced: vec![0, 1],
                ..crate::respawn::RespawnReport::default()
            }]
        }
    }

    fn reset_call(name: &str, index: u64) -> Call {
        Call {
            name: name.to_string(),
            params: serde_json::json!({ "index": index }),
            traceparent: None,
            token: None,
        }
    }

    /// **The bug this test exists for**: the namespace is registered as `"workers"` and
    /// `MethodRegistry::serve` routes on the text before the first dot, so a method named
    /// `"worker.reset"` resolved to a `"worker"` namespace that no registry contains and was refused
    /// by the *lookup*, never reaching the arm that serves it. The method was unreachable from a call
    /// for its whole life, and no test noticed because nothing asserted that a reset *arrived*.
    ///
    /// Asserted through a registry rather than on the namespace directly, because that is the layer
    /// the name has to agree with. A test that called `WorkersNamespace::serve` with the plural name
    /// would pass against the broken registration too.
    #[test]
    fn a_reset_reaches_the_pool_through_the_registry() {
        let pools = Arc::new(Recording::new());
        let registry = MethodRegistry::new().with(WorkersNamespace::new(
            Arc::clone(&pools) as Arc<dyn PoolLookup>
        ));

        let answer = registry.serve(&reset_call("workers.reset", 7));
        assert!(answer.ok, "the reset was served: {answer:?}");
        assert_eq!(
            pools.restarts.load(Ordering::Relaxed),
            1,
            "the call reached the pool rather than being refused by the registry"
        );
        assert_eq!(
            pools.last_index.load(Ordering::Relaxed),
            7,
            "and with the index the caller named"
        );
    }

    /// The refusal the old name produced, pinned so it cannot come back silently. The message is the
    /// registry's — "no worker namespace is configured" — which is exactly what made the defect look
    /// like a deployment mistake rather than a typo.
    #[test]
    fn the_singular_name_is_refused_by_the_registry_and_not_by_the_namespace() {
        let pools = Arc::new(Recording::new());
        let registry = MethodRegistry::new().with(WorkersNamespace::new(
            Arc::clone(&pools) as Arc<dyn PoolLookup>
        ));

        let answer = registry.serve(&reset_call("worker.reset", 0));
        assert!(!answer.ok, "the old name is not a method: {answer:?}");
        assert_eq!(
            pools.restarts.load(Ordering::Relaxed),
            0,
            "and it never reaches the pool"
        );
        assert!(
            answer
                .error
                .as_deref()
                .is_some_and(|e| e.contains("no worker namespace")),
            "refused by the lookup, naming the namespace: {answer:?}"
        );
    }

    /// `workers.list` and `workers.reset` are two methods of one namespace, so both have to route —
    /// the list was the only one that ever did.
    #[test]
    fn both_methods_of_the_namespace_route() {
        let pools = Arc::new(Recording::new());
        let registry = MethodRegistry::new().with(WorkersNamespace::new(
            Arc::clone(&pools) as Arc<dyn PoolLookup>
        ));

        assert!(registry.serve(&reset_call("workers.list", 0)).ok);
        assert!(registry.serve(&reset_call("workers.reset", 0)).ok);
        assert_eq!(pools.restarts.load(Ordering::Relaxed), 1);
    }

    /// **`workers.restart` reaches the pool as a sweep, not as a reset.**
    ///
    /// The three methods of the namespace are one grant surface, so a call plane that learned the
    /// rolling form has to route it to the sweep — otherwise a worker asking to deploy its siblings
    /// would kill one worker and report success. Asserted through a registry, for the same reason the
    /// reset test is: the routing is on the text before the first dot, and only the registry sees it.
    #[test]
    fn a_sweep_reaches_the_pool_through_the_registry_and_is_not_a_reset() {
        let pools = Arc::new(Recording::new());
        let registry = MethodRegistry::new().with(WorkersNamespace::new(
            Arc::clone(&pools) as Arc<dyn PoolLookup>
        ));

        let answer = registry.serve(&reset_call("workers.restart", 0));
        assert!(answer.ok, "the sweep was served: {answer:?}");
        assert_eq!(
            pools.sweeps.load(Ordering::Relaxed),
            1,
            "the call reached the sweep rather than a refusal"
        );
        assert_eq!(
            pools.restarts.load(Ordering::Relaxed),
            0,
            "and it did not recycle a single worker instead: a sweep is not a reset"
        );
        // The answer is the report, because "two of eight replaced" is what tells an operator to
        // sweep again — a bare `ok` would be the answer that hides a partial roll.
        let result = answer
            .result
            .clone()
            .expect("a sweep answers with its report");
        assert_eq!(result["complete"], true, "{answer:?}");
        assert_eq!(result["backends"][0]["backend"], "app", "{answer:?}");
    }
}
