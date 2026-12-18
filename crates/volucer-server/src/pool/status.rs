use std::path::PathBuf;
use std::sync::atomic::Ordering;

use volucer_fcgi::Endpoint;

use super::slot::Slot;
use super::*;

impl CgiPool {
    /// One entry per slot, as `workers.list` describes it.
    ///
    /// The same shape a `WorkerPool` reports, so one route and one command serve both, and the
    /// figures are the ones this pool actually has:
    ///
    /// - `pid` is the **master's**, which is the process an operator kills by hand and the one whose
    ///   replacement is what "did the deploy land" means. The children are that master's business, and
    ///   `php-cgi` offers no way to enumerate them from outside.
    /// - `served` is slot-wide for the same reason the recycle counter is: each child counts its own
    ///   requests and nothing reads those from outside.
    /// - `idle` is the permit count, which is the same number admission uses — `children = n` means
    ///   several requests per address, so "the lock is free" would be a lie.
    /// - `runtime` names the driver rather than a version: a FastCGI process speaks no handshake, so
    ///   there is nothing to ask, and printing `php-cgi` is the honest answer.
    /// - `boot_id` is `0`. It means "which master did this child fork from", and a `spawn_cgi` slot has
    ///   no such notion — the placeholder is the same value an SDK that cannot report one gives,
    ///   which is already documented as unknown.
    pub fn worker_status(&self) -> Vec<crate::calls::WorkerStatus> {
        self.slots
            .iter()
            .enumerate()
            .map(|(slot, locked)| match locked.try_lock() {
                Ok(locked) => crate::calls::WorkerStatus {
                    backend: self.name.clone(),
                    index: slot,
                    slot,
                    pid: locked.child.id(),
                    idle: self.permits[slot].in_flight() == Some(0) && !locked.replacing,
                    served: locked.served.load(Ordering::Relaxed),
                    memory_bytes: 0,
                    runtime: self.driver.as_str().to_string(),
                    boot_id: 0,
                },
                // The lock is held for bookkeeping only, so this is a slot whose answer is not
                // observable at this instant — reported as busy with no counters, which is the same
                // conservative answer `SlotPermits::in_flight` gives a sweep. A blocking lock here
                // would wait for a boot (`replace_locked` holds it across stop-and-spawn), which a
                // status read must never do.
                Err(_) => crate::calls::WorkerStatus {
                    backend: self.name.clone(),
                    index: slot,
                    slot,
                    pid: 0,
                    idle: false,
                    served: 0,
                    memory_bytes: 0,
                    runtime: self.driver.as_str().to_string(),
                    boot_id: 0,
                },
            })
            .collect()
    }

    /// How many requests each slot is serving right now, in slot order.
    ///
    /// The count is the one admission uses — both paths, one number — so a test can assert that a
    /// request was *admitted* rather than infer it from how long something took. `None` for a slot
    /// whose bookkeeping lock is held at this instant, which is the same answer
    /// [`SlotPermits::in_flight`] gives to a rolling restart.
    ///
    /// **The permit count, not the number of sockets.** A request that is waiting to be admitted is
    /// absent from it, which is the whole distinction a "the two paths share one limit" test needs.
    pub fn in_flight(&self) -> Vec<Option<usize>> {
        self.permits
            .iter()
            .map(|permits| permits.in_flight())
            .collect()
    }

    /// The ports in use, for diagnostics. Unix-socket and pipe slots are not
    /// represented: they hold no port.
    pub fn ports(&self) -> Vec<u16> {
        self.locked_slots()
            .iter()
            .filter_map(|slot| match &slot.endpoint {
                Endpoint::Tcp(spec) => spec
                    .rsplit_once(':')
                    .and_then(|(_, port)| port.parse::<u16>().ok()),
                #[cfg(windows)]
                Endpoint::Pipe(_) => None,
                #[cfg(unix)]
                Endpoint::Unix(_) => None,
            })
            .collect()
    }

    /// Every slot's address, in slot order, for diagnostics and tests.
    pub fn endpoints(&self) -> Vec<String> {
        self.locked_slots()
            .iter()
            .map(|slot| slot.endpoint.to_string())
            .collect()
    }

    /// The unix socket paths this pool bound.
    pub fn socket_paths(&self) -> &[PathBuf] {
        &self.socket_paths
    }

    /// The process ids of the slots, for diagnostics and tests.
    pub fn pids(&self) -> Vec<u32> {
        self.locked_slots()
            .iter()
            .map(|slot| slot.child.id())
            .collect()
    }

    /// Every slot, locked in turn, for a read that does not span a request.
    fn locked_slots(&self) -> Vec<std::sync::MutexGuard<'_, Slot>> {
        self.slots
            .iter()
            .map(|slot| slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
            .collect()
    }
}
