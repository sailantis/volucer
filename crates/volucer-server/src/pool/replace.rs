use crate::error::{Result, ServerError};

use super::address::{port_is_free, versioned_address, SlotAddress, UnixPath};
use super::slot::{RetiredGeneration, Slot};
use super::*;

impl CgiPool {
    /// Replace a locked slot's process **without a window in which its address has no listener**.
    ///
    /// Three phases, and the order is the whole feature:
    ///
    /// 1. **Boot the successor at a new address.** `php-cgi` binds its own listener and has no
    ///    inherited-socket path and no `SO_REUSEPORT`, so two masters cannot share one address — the
    ///    successor gets generation `n + 1` (`{prefix}.{index}.g{n}.sock`, or a fresh TCP port) and
    ///    binds it while the predecessor keeps serving. A successor that cannot boot leaves the
    ///    predecessor untouched and returns its error: nothing is lost, and the pool is exactly as it
    ///    was.
    /// 2. **Swap under the slot's lock.** `slot.endpoint` becomes the successor's, so every request
    ///    admitted from now on is dialled there; the predecessor moves to `retiring`, where no new
    ///    request may reach it.
    /// 3. **Retire the predecessor when its requests finish.** The kill is deferred to
    ///    [`Self::retire_drained`], which runs on the next admission, the next sweep and at shutdown —
    ///    so a draining master is never left behind, and is never killed while a request it forked is
    ///    still reading.
    ///
    /// **Why the predecessor must be killed at all**, rather than simply abandoned to its warm
    /// connections: `php-cgi`'s master forks a replacement child whenever one exits, so a group nobody
    /// signals lives for ever. `killpg` is what makes the OPcache segment go away, which is the point
    /// of a deploy.
    ///
    /// The stop-then-bind order this replaces was correct and is still the **fallback**: with no second
    /// address to give (a TCP pool with no free port, or an operator-fixed name), `graceful` is false
    /// and the old kill-then-boot sequence runs with the slot marked [`Slot::replacing`] so no request
    /// is admitted to it in the gap.
    pub(super) fn replace_locked(&self, slot: &mut Slot, graceful: bool) -> Result<()> {
        if graceful {
            if let Some(outcome) = self.graceful_swap(slot)? {
                return Ok(outcome);
            }
        }
        self.replace_in_place(slot)
    }

    /// Phase 1 and 2 of [`Self::replace_locked`]: boot beside, then swap.
    ///
    /// `Ok(None)` when there is no second address to give — the caller then falls back to
    /// [`Self::replace_in_place`]. `Ok(Some(()))` after a successful swap. `Err` when the successor
    /// could not be booted, in which case **the predecessor is still serving and still bound**.
    fn graceful_swap(&self, slot: &mut Slot) -> Result<Option<()>> {
        // **Refused while a predecessor is still draining**, because two successors would mean three
        // listeners for one slot's traffic and a second `retiring` entry whose deadline is not the one
        // the operator configured. The sweep reports it as skipped and the next pass, once the first
        // drain has finished, completes the roll — the same shape `attach`'s hand-over uses.
        if !slot.retiring.is_empty() {
            return Err(ServerError::Misconfigured {
                backend: self.name.clone(),
                reason: "this slot still has a previous generation draining; sweep again once it \
                         has finished"
                    .to_string(),
            });
        }

        let next = slot.generation + 1;
        let address = match &self.address_prefix {
            // A socket or pipe pool: the successor's name is a pure function of the generation, which is
            // why this works on Linux, macOS and Windows alike — a path is free to version, a port is
            // not (see `docs/14-DEPLOYING.md` on why `SO_REUSEADDR` is not a substitute).
            Some(prefix) => versioned_address(prefix, slot.index, next),
            // A TCP pool: a fresh port, taken from **above the pool's own range** so a successor never
            // steals a port a later slot of this pool was configured to use. The current port stays
            // bound by the predecessor, which is what makes this an overlap rather than a race.
            None => {
                let index = slot.index;
                let current = match slot.address() {
                    SlotAddress::Port(port) => port,
                    // A `Socket`/`Pipe` with no prefix is a slot built by hand; no second address can
                    // be invented for it, so the caller takes the in-place path.
                    _ => return Ok(None),
                };
                let above = self
                    .base_port
                    .saturating_add(self.permits.len() as u16)
                    .max(current.saturating_add(1));
                match self.free_port_from(above) {
                    Some(port) => SlotAddress::Port(port),
                    // No free port above the slot's own: fall back rather than fail, and the report
                    // says the roll was not graceful.
                    None => {
                        tracing::warn!(
                            backend = %self.name,
                            slot = index,
                            "no free port above {current} for a successor; this slot is replaced \
                             in place, which briefly leaves its address unserved"
                        );
                        return Ok(None);
                    }
                }
            }
        };

        let successor = match self.spawn_slot(&address) {
            Ok(successor) => successor,
            // **The predecessor is untouched.** This is the property that makes an overlap worth its
            // memory: a successor that cannot boot costs nothing but the attempt, where the in-place
            // path would have stopped a working process first.
            Err(err) => {
                tracing::warn!(
                    backend = %self.name,
                    slot = slot.index,
                    address = %address.bind_argument(&self.bind_host, self.driver),
                    %err,
                    "a successor could not boot; this slot keeps serving its current generation"
                );
                return Err(err);
            }
        };

        // Phase 2: the swap. Everything about the predecessor that must survive — its process, its
        // address and the deadline its drain is bounded by — moves into `retiring`; the successor
        // becomes the slot. The permit count is *not* reset: a request admitted to the predecessor a
        // moment ago is still counted, which is exactly what defers the kill until it finishes.
        slot.retiring.push(RetiredGeneration {
            child: std::mem::replace(&mut slot.child, successor.child),
            endpoint: std::mem::replace(&mut slot.endpoint, successor.endpoint),
            deadline: std::time::Instant::now() + self.drain_timeout,
        });
        slot.generation = next;
        slot.served = successor.served;
        // Any warm connection belongs to the predecessor now, so it must not be used for a request the
        // successor is about to serve.
        slot.clients.clear();
        tracing::info!(
            backend = %self.name,
            slot = slot.index,
            generation = next,
            address = %slot.endpoint,
            "a successor is listening; the previous generation is draining"
        );
        Ok(Some(()))
    }

    /// The fallback: stop, wait, then bind the same address again.
    ///
    /// The sequence this pool used before generations existed, and still the correct one when no
    /// second address is available. **The old process is stopped before the replacement is spawned,
    /// and that order is not negotiable** — `php-cgi` that loses the bind exits with status 255, which
    /// surfaces as `StartupExited` on the request path. macOS refuses the second bind outright, and
    /// the platforms that *appear* to allow it allow it by sharing the port (Windows `SO_REUSEADDR`
    /// lets a second process take a listening port; measured, every connection still reached the
    /// first). So this path has a real gap, which [`Slot::replacing`] covers by keeping the request
    /// path away from it.
    fn replace_in_place(&self, slot: &mut Slot) -> Result<()> {
        let address = slot.address();
        slot.replacing = true;
        let _ = crate::lifecycle::kill(&mut slot.child);
        let _ = slot.child.wait();

        match self.spawn_slot(&address) {
            Ok(replacement) => {
                // The generation is unchanged on purpose: the successor took the same name, so it is
                // the same generation of the address as far as anything observing it is concerned.
                let generation = slot.generation;
                *slot = replacement;
                slot.generation = generation;
                Ok(())
            }
            Err(err) => {
                // The slot is left with no process. It is *not* marked: the next request through it
                // repairs it through this same function, and a slot that refused to be lent out while
                // dead would make a broken application a permanently shrunken pool.
                slot.replacing = false;
                Err(err)
            }
        }
    }

    /// Kill and unlink every retiring generation whose drain has finished.
    ///
    /// Called from every place that can observe a slot becoming free — the sweep, the next admission,
    /// the janitor below, and shutdown — because a drain ends when the last request finishes, which is
    /// something those paths already learn. A generation is done when its permit count is zero (no
    /// request it forked is still in flight) or when its deadline has passed; the deadline is what keeps
    /// a wedged request from holding a dead master's memory for ever.
    ///
    /// **Why a janitor is still needed on top of the paths above.** A hand-over that completes while the
    /// pool is idle has no next admission to notice it, and a deploy on a quiet host is exactly that
    /// case: the predecessor would keep its process — and its OPcache segment — until traffic arrived or
    /// the process exited. The janitor is the one caller that does not need a request to be happening.
    pub(super) fn retire_drained_locked(&self, slot: &mut Slot) -> usize {
        if slot.retiring.is_empty() {
            return 0;
        }
        // **The slot's count, not the generation's**, and that is the conservative direction: a request
        // admitted to the successor after the swap also counts, so the predecessor may be kept a little
        // longer than strictly necessary. Being late costs memory; being early truncates a response.
        let idle = self.permits[slot.index as usize].in_flight() == Some(0);
        let now = std::time::Instant::now();
        let mut retired = 0;
        slot.retiring.retain_mut(|generation| {
            if !idle && now < generation.deadline {
                return true;
            }
            // Killed by group, so the master's children go with it — the same rule `shutdown` and
            // `terminate` follow.
            let _ = crate::lifecycle::kill(&mut generation.child);
            let _ = generation.child.wait();
            if let Some(path) = generation.endpoint.unix_path() {
                if let Err(err) = std::fs::remove_file(path) {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        tracing::warn!(
                            backend = %self.name,
                            path = %path.display(),
                            %err,
                            "could not unlink a retired generation's socket"
                        );
                    }
                }
            }
            retired += 1;
            // Reported with the reason it went, because "drained" and "timed out" are different facts:
            // the first is a roll that finished, the second is a request that outlived its deadline.
            if idle {
                tracing::info!(
                    backend = %self.name,
                    slot = slot.index,
                    "a retired generation finished draining and was stopped"
                );
            } else {
                tracing::warn!(
                    backend = %self.name,
                    slot = slot.index,
                    "a retired generation passed its drain deadline with a request still in flight \
                     and was killed; that request will fail"
                );
            }
            false
        });
        retired
    }

    /// The first free port at or above `from`, or `None` when the range is exhausted.
    ///
    /// A linear probe, for the reason the start-up allocator is serial: `port_is_free` is a
    /// probe-then-bind, so two threads probing at once would be told the same port is free.
    fn free_port_from(&self, from: u16) -> Option<u16> {
        let mut port = from;
        loop {
            if port_is_free(&self.bind_host, port) {
                return Some(port);
            }
            port = port.checked_add(1)?;
        }
    }
}
