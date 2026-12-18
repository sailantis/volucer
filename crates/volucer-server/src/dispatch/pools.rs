use std::sync::{Arc, OnceLock, Weak};

use super::Dispatcher;
use crate::backend::Backend;
use crate::calls::{PoolLookup, ResetRefusal, WorkerStatus};
/// What `workers.reset` reaches the pools through, without holding one alive.
///
/// # Why weak, and why the list is filled in last
///
/// The handler for `workers.reset` lives inside each worker's channel, which is owned by that worker's
/// pool — so a strong handle from here back to a pool would be the cycle
/// pool → registry → directory → pool. The cycle would be invisible in every test, and what it costs is
/// that the pools never drop, so [`WorkerPool::shutdown`] never runs and every worker process is leaked
/// at exit, because `Drop` is what reaps them.
///
/// So the pools are held weakly, and the list is filled in by [`Dispatcher::from_config`] once the pools
/// exist. The consequence is worth stating: a call that arrives *during startup* sees a list that is not
/// populated yet, and `workers.list` answers with the pools that are already up rather than with all of
/// them. That is the honest answer — a pool that has not finished booting its workers is not a pool an
/// operator can act on — and the window closes the moment the last backend is up.
pub struct PoolDirectory {
    /// Pools by backend name, in the configuration's order.
    ///
    /// **A trait object, because two kinds have a pool.** `WorkerPool` (`worker` and `attach`) and
    /// `CgiPool` (`spawn_cgi`) both hold slots an operator can list and reset, and both can be swept;
    /// keeping this `Weak<WorkerPool>` was why `GET /workers` silently omitted every `spawn_cgi` slot
    /// and why `workers.reset` could not address one.
    pools: OnceLock<Vec<(String, Weak<dyn ManagedPool>)>>,
}

/// What a pool has to answer to be driven by `workers.list`, `workers.reset` and a sweep.
///
/// Three methods rather than a wider surface, because these are the three questions the call plane
/// and the status routes actually ask. `WorkerPool` and `CgiPool` answer them differently — a worker
/// slot is a channel to a forked child, a CGI slot is an address with a process tree behind it — and
/// that difference is entirely inside the implementations.
pub trait ManagedPool: Send + Sync {
    /// One entry per slot, in the pool's own numbering.
    fn worker_status(&self) -> Vec<crate::calls::WorkerStatus>;

    /// Replace one slot, by its index **within this pool**.
    fn restart(&self, index: usize) -> std::result::Result<(), crate::calls::ResetRefusal>;

    /// The sweep, restricted to what a selector names.
    fn respawn_idle_selected(&self, selector: &crate::RespawnSelector) -> crate::RespawnReport;

    /// How many slots this pool has, so a rebased refusal can name the pool's width.
    fn len(&self) -> usize;

    /// Whether the pool has no slots. Provided rather than required, because it has exactly one
    /// meaning and every implementation would write the same line.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl std::fmt::Debug for PoolDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolDirectory")
            .field(
                "pools",
                &self
                    .pools
                    .get()
                    .map(|pools| pools.iter().map(|(name, _)| name).collect::<Vec<_>>()),
            )
            .finish()
    }
}

impl Default for PoolDirectory {
    fn default() -> Self {
        PoolDirectory {
            pools: OnceLock::new(),
        }
    }
}

/// The one place that knows how `workers.list` enumerates pools.
///
/// **The order is the backend map's, and it must not change.** `workers.reset` takes an index into this
/// list, so an enumeration that reordered itself between two calls would make "restart worker 2" mean
/// two different workers depending on when it was sent. The `BTreeMap` the backends live in gives that
/// for free, which is the same reason [`MethodRegistry`]'s namespaces are one.
impl PoolDirectory {
    /// Record the pools, once.
    ///
    /// Called by [`Dispatcher::from_config`] after the backends are built. The second call is ignored
    /// rather than panicking, because the only caller is that one function and a panic there would be a
    /// startup crash for a condition that cannot occur.
    pub(super) fn install(&self, pools: Vec<(String, Weak<dyn ManagedPool>)>) {
        let _ = self.pools.set(pools);
    }

    /// Every live pool, by backend name, in configuration order.
    ///
    /// A pool whose strong handle has gone is skipped rather than resurrected: the `Weak` upgrade is a
    /// *borrow* that fails once the last strong reference goes, which is exactly the moment the pools
    /// are being torn down.
    fn visit<T>(&self, mut f: impl FnMut(&str, &dyn ManagedPool) -> T) -> Vec<T> {
        match self.pools.get() {
            Some(pools) => pools
                .iter()
                .filter_map(|(backend, pool)| {
                    pool.upgrade().map(|pool| f(backend.as_str(), &*pool))
                })
                .collect(),
            None => Vec::new(),
        }
    }
}

impl PoolLookup for PoolDirectory {
    fn workers(&self) -> Vec<WorkerStatus> {
        // **One running index across every pool, and it is the same one `restart` counts.** A slot's
        // own `index` is local to its pool, so returning it unmodified made `workers.list` and
        // `workers.reset` disagree the moment a deployment configured two backends: the list said
        // worker 1 twice and reset indexed 0..n globally, so "list, then reset what you saw" — the
        // round trip both methods document — reset somebody else. Two pools is not an exotic
        // deployment; it is a web backend and a jobs backend.
        //
        // Found by writing the HTTP route, because a `POST` echoes the index in its answer and a
        // wrong number is then visible instead of merely wrong.
        let mut seen = 0usize;
        self.visit(|backend, pool| {
            let statuses = pool
                .worker_status()
                .into_iter()
                .enumerate()
                .map(|(slot, mut status)| {
                    status.backend = backend.to_string();
                    status.index = seen + slot;
                    // Kept as well as the global one, because a log line that says "worker 4" for a
                    // pool whose own supervisor calls it worker 1 is a search that starts in the
                    // wrong place.
                    status.slot = slot;
                    status
                })
                .collect::<Vec<_>>();
            seen += statuses.len();
            statuses
        })
        .into_iter()
        .flatten()
        .collect()
    }

    fn restart(&self, index: usize) -> std::result::Result<(), ResetRefusal> {
        // One walk, counting slots as it goes, because the index is global across pools and the pools
        // are the only thing that knows how many workers each holds. The count is finished even when
        // the index is not found, so the refusal can say how many there are.
        let mut seen = 0usize;
        let mut found = None;
        self.visit(|_, pool| {
            let len = pool.len();
            if found.is_none() && index >= seen && index < seen + len {
                found = Some((seen, ManagedPool::restart(pool, index - seen)));
            }
            seen += len;
        });
        match found {
            Some((_, Ok(()))) => Ok(()),
            // **The pool is asked in its own numbering and answers in it too**, which is the whole
            // reason this rebase exists: a refusal from pool 2 about its worker 1 must not reach a
            // caller that asked about worker 5 as "worker 1". A refusal is what an operator acts on —
            // an index is what they type next — so an off-by-a-pool number is a wrong instruction
            // rather than a cosmetic slip. Found by writing the HTTP route, where the index is echoed
            // in a status code's body and every wrong number is visible.
            Some((offset, Err(refusal))) => Err(refusal.rebased(offset)),
            None => Err(ResetRefusal::NoSuchWorker {
                index,
                workers: seen,
            }),
        }
    }

    /// Every live pool, swept in configuration order.
    ///
    /// Deliberately *not* a `Dispatcher` walk: the directory is what both the call plane and the
    /// status listener reach, and a sweep that went through the dispatcher would be a second path
    /// to the same pools that could enumerate them differently. A pool whose strong handle has gone
    /// is skipped for the same reason [`PoolDirectory::visit`] skips it — the upgrade failing is the
    /// moment the pools are being torn down, and resurrecting one to sweep it would be a restart of
    /// a process that is already exiting.
    fn respawn_idle(&self) -> Vec<crate::respawn::RespawnReport> {
        self.visit(|_, pool| pool.respawn_idle_selected(&crate::RespawnSelector::all()))
    }

    /// The sweep, restricted to what a selector names.
    ///
    /// The selector is applied twice on purpose — once to skip pools that were not asked for, and
    /// once inside the pool for the slots. Skipping the pool is what keeps a targeted `app.3` from
    /// re-dialling every slot of a second `attach` pool on the way to the one it was asked about.
    fn respawn_idle_selected(
        &self,
        selector: &crate::respawn::RespawnSelector,
    ) -> Vec<crate::respawn::RespawnReport> {
        self.visit(|name, pool| {
            if selector.selects(name, None) {
                pool.respawn_idle_selected(selector)
            } else {
                crate::respawn::RespawnReport::new(name.to_string())
            }
        })
        .into_iter()
        .filter(|report| selector.selects(&report.backend, None))
        .collect()
    }
}

/// What every pool in the directory has to answer, and the two implementations.
///
/// Inherent methods rather than trait impls, and that is a deliberate split: the pools' own APIs say
/// "restart slot N" and "sweep", while the directory's say "reset the worker at global index N". The
/// glue between the two vocabularies lives here so neither pool has to know that a global index
/// exists.
impl ManagedPool for crate::WorkerPool {
    fn worker_status(&self) -> Vec<crate::calls::WorkerStatus> {
        crate::WorkerPool::worker_status(self)
    }

    fn restart(&self, index: usize) -> std::result::Result<(), crate::calls::ResetRefusal> {
        crate::WorkerPool::restart(self, index)
    }

    fn respawn_idle_selected(&self, selector: &crate::RespawnSelector) -> crate::RespawnReport {
        crate::WorkerPool::respawn_idle_selected(self, selector)
    }

    fn len(&self) -> usize {
        crate::WorkerPool::len(self)
    }
}

impl ManagedPool for crate::CgiPool {
    fn worker_status(&self) -> Vec<crate::calls::WorkerStatus> {
        crate::CgiPool::worker_status(self)
    }

    fn restart(&self, index: usize) -> std::result::Result<(), crate::calls::ResetRefusal> {
        crate::CgiPool::restart_refused(self, index)
    }

    fn respawn_idle_selected(&self, selector: &crate::RespawnSelector) -> crate::RespawnReport {
        crate::CgiPool::respawn_idle_selected(self, selector)
    }

    fn len(&self) -> usize {
        crate::CgiPool::len(self)
    }
}

impl Dispatcher {
    /// The pools this backend's workers may address through a call, or `None` if they may not.
    ///
    /// The one accessor that answers a question about the *deployment* rather than about a request, and it
    /// exists because the dispatcher itself has to answer a call: `volucer workers` and `volucer reset`
    /// on the command line are clients of this same machinery, and a CLI
    /// that re-derived "which pool is worker 3 in" would be a second implementation of the one rule
    /// `workers.reset` exists to get right.
    pub fn pools(&self) -> Option<Arc<PoolDirectory>> {
        self.backends.values().find_map(|backend| match backend {
            // **A `spawn_cgi` pool counts**, and this arm is the one that made `GET /workers` answer
            // `[]` on a FastCGI deployment: the directory held the slots, but the *handle* that reaches
            // it was only built when a `worker` or `attach` backend existed, so the status routes and
            // the `workers` namespace were gated out for the one kind whose slots are easiest to
            // forget. `external` and `upstream` still contribute nothing — they have no slots.
            Backend::Worker { .. } | Backend::SpawnCgi { .. } => Some(Arc::clone(&self.directory)),
            _ => None,
        })
    }
}
