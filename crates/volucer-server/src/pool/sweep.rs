use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::error::Result;
use crate::respawn::RespawnReport;

use super::*;

impl CgiPool {
    /// Replace the process in a slot, keeping its address.
    ///
    /// A single targeted reset, so it hands over gracefully when it can and reports rather than
    /// returning a reason: the caller of a *sweep* is told why, but `restart` has no report to put it
    /// in and its failure is already visible as a slot that did not change.
    pub fn restart(&self, index: usize) -> Result<()> {
        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let outcome = self.replace_locked(&mut slot, true);
        // A retiring generation that emptied while this ran is reaped here too, so a `workers.reset`
        // does not leave a predecessor behind until the next request happens to arrive.
        self.retire_drained_locked(&mut slot);
        outcome
    }

    /// [`Self::restart`], in the vocabulary `workers.reset` answers with.
    ///
    /// The same two questions the worker pool's `restart` answers — is there such a slot, and is it
    /// free — plus one of its own: a slot that is *already* being replaced is refused as busy rather
    /// than killed a second time, which would take out the successor that replacement has just
    /// booted.
    ///
    /// **The global index is not this method's business.** `PoolDirectory` rebases it before calling
    /// here, so a refusal is rebased on the way back out; this speaks only in the pool's own numbering.
    pub fn restart_refused(
        &self,
        index: usize,
    ) -> std::result::Result<(), crate::calls::ResetRefusal> {
        let Some(slot) = self.slots.get(index) else {
            return Err(crate::calls::ResetRefusal::NoSuchWorker {
                index,
                workers: self.slots.len(),
            });
        };
        // The permit count is the admission test a request goes through, so it is the honest answer
        // to "is this slot busy" — `children = n` means several requests per address, and the lock
        // alone cannot see them.
        if self.permits[index].in_flight().unwrap_or(1) != 0 {
            return Err(crate::calls::ResetRefusal::Busy { index });
        }
        let mut slot = match slot.try_lock() {
            Ok(slot) => slot,
            Err(_) => return Err(crate::calls::ResetRefusal::Busy { index }),
        };
        if slot.replacing {
            return Err(crate::calls::ResetRefusal::Busy { index });
        }
        match self.replace_locked(&mut slot, true) {
            Ok(()) => {
                self.retire_drained_locked(&mut slot);
                Ok(())
            }
            Err(err) => Err(crate::calls::ResetRefusal::Failed {
                index,
                reason: err.to_string(),
            }),
        }
    }

    /// Replace every slot's process that is not serving a request, and report what was left.
    ///
    /// The FastCGI half of a rolling restart of application code. It is the same shape as
    /// [`WorkerPool::respawn_idle`](crate::WorkerPool::respawn_idle) and deliberately the same
    /// conservative test: a slot is skipped unless it is *known* idle, because replacing one
    /// mid-request truncates the response and looks, from the client, like an application bug.
    ///
    /// # What "idle" means here, and why it is two conditions
    ///
    /// A slot's concurrency is `children` (or `concurrency`), so "the slot lock is free" is not
    /// enough: with a preforked master the lock is only held for bookkeeping and *several*
    /// requests may be in flight against one address. [`SlotPermits`] is where that is counted, so
    /// a slot is idle when its permit count is zero **and** its lock is uncontended. Both are read
    /// with `try_lock`, so a sweep never waits for a request to finish; either one failing is a
    /// skip.
    ///
    /// # The address is the reason this stops the old process first
    ///
    /// [`CgiPool::replace_locked`] already explains it: a slot keeps its address, and a port can
    /// only be bound once. Nothing about a sweep changes that, so a sweep is not "boot the new one
    /// beside the old one" — it is "stop, then boot", on the same address, one slot at a time.
    pub fn respawn_idle(&self) -> RespawnReport {
        self.respawn_idle_selected(&crate::RespawnSelector::all())
    }

    /// The sweep, restricted to the slots a selector names.
    ///
    /// `respawn_idle` above is this with [`crate::RespawnSelector::all`], for the reason the worker pool's
    /// twin gives: one implementation of "which slots were asked for" and of "what is idle", reached
    /// by every trigger.
    ///
    /// A slot outside the selection is **skipped before either probe**, so a targeted sweep does not
    /// even read the permit count of a slot it will not touch — the probes are cheap but they are not
    /// free, and a slot nobody asked about must not appear in the report at all.
    pub fn respawn_idle_selected(&self, selector: &crate::RespawnSelector) -> RespawnReport {
        let mut report = RespawnReport::new(self.name.clone());
        if !selector.selects(&self.name, None) {
            return report;
        }
        for index in 0..self.slots.len() {
            if !selector.selects(&self.name, Some(index)) {
                continue;
            }
            // Both probes first, and neither waits: a request that is starting right now has
            // already taken a permit, so the window between this check and the replacement below
            // is a window in which the slot has been counted as idle and nothing else can have
            // claimed it — `replace_locked` holds the slot lock across the whole stop-and-spawn,
            // and a request needs that lock to take a connection.
            if self.permits[index].in_flight().unwrap_or(1) != 0 {
                report.skipped_busy.push(index);
                continue;
            }
            // **The memory bound is applied before the slot lock is taken**, and that ordering is the
            // whole reason it moved here: a budget computed while this sweep already holds a slot would
            // see its own lock held and count it as draining, which is a sweep that always thinks the
            // pool is busy. `overlap_slots = 1` therefore means "at most one slot is mid-hand-over",
            // this one included.
            if !self.overlap_has_room() {
                report.skipped_busy.push(index);
                continue;
            }
            let mut slot = match self.slots[index].try_lock() {
                Ok(slot) => slot,
                Err(_) => {
                    report.skipped_busy.push(index);
                    continue;
                }
            };
            // **Someone else is already replacing this slot**, so this pass must not touch it: the
            // kill below would take out a successor another caller has just booted. Reported
            // rather than retried, because the honest advice is "sweep again", and the flag is what
            // says so.
            // **Counted against `overlap_slots` before anything is booted**, so the peak is the bound
            // rather than the width of the pool. A slot already draining a predecessor is finished by
            // a later pass; the next one waits here until at least one drain has completed below.
            if slot.replacing {
                report.skipped_replacing.push(index);
                continue;
            }
            match self.replace_locked(&mut slot, true) {
                Ok(()) => report.replaced.push(index),
                Err(err) => {
                    tracing::error!(
                        backend = %self.name,
                        slot = index,
                        %err,
                        "could not replace a FastCGI slot during a rolling restart; the next \
                         request through this slot will retry"
                    );
                    report.failed.push(index);
                }
            }
            // Retired after the replacement, so a slot that has just handed over and is already idle
            // is stopped in this pass rather than on some later request — which is what keeps
            // `overlap_slots = 1` from meaning "wait for traffic to arrive before the next slot".
            self.retire_drained_locked(&mut slot);
        }
        report
    }

    /// How many slots are still draining a predecessor, which is what `overlap_slots` bounds.
    ///
    /// `try_lock`, and a contended slot counts as draining: a slot lock is held across a swap and boot,
    /// so "mid-hand-over" is exactly what a contended slot is. **Called only from outside a slot's
    /// lock** — a sweep that asked this while holding one would count itself and see the pool as busy.
    fn draining_slots(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| match slot.try_lock() {
                Ok(slot) => !slot.retiring.is_empty(),
                Err(_) => true,
            })
            .count()
    }

    /// Whether another slot may begin a hand-over without exceeding `overlap_slots`.
    ///
    /// One less than the bound, because the slot about to be handed over is not yet draining and will
    /// occupy one: with `overlap_slots = 1` this is `draining == 0`, which is the one-at-a-time rule
    /// stated positively.
    fn overlap_has_room(&self) -> bool {
        self.draining_slots() < self.overlap_slots
    }

    /// Retire drained generations on a timer, so a hand-over on an idle pool finishes on its own.
    ///
    /// **A thread per pool, not a task per generation**, and not a wake-up per slot: the question is a
    /// property of the pool ("is anything waiting to be reaped"), the check is a `try_lock` per slot, and
    /// a roll is rare enough that a 20 ms poll costs nothing measurable. The alternative — a timer per
    /// hand-over — would have to be cancelled when a slot is swept again, which is one more piece of
    /// state that can go wrong.
    ///
    /// Separate from [`Self::start`] because a janitor needs a `'static` handle and `&self` cannot give
    /// one; production builds the pool behind an `Arc` and calls this straight after, so the two are one
    /// line at the one site that matters. A pool nobody watches still reaps — on its next admission, its
    /// next sweep and at shutdown — so a missed call costs promptness, not correctness.
    pub fn watch(self: &Arc<Self>) {
        let pool = Arc::clone(self);
        let stopped = Arc::clone(&self.janitor_stopped);
        let name = self.name.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("cgi-drain-{name}"))
            .spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(20));
                    for slot in pool.slots.iter() {
                        // `try_lock` only: a slot serving a request is busy by definition, and its
                        // generation is not ready to be reaped anyway.
                        if let Ok(mut slot) = slot.try_lock() {
                            if !slot.retiring.is_empty() {
                                pool.retire_drained_locked(&mut slot);
                            }
                        }
                    }
                }
            });
        if let Err(err) = spawned {
            // Not fatal: the admission path and the sweep still reap, so a deployment that could not
            // start this thread leaks a draining master until its next request rather than for ever.
            tracing::warn!(
                backend = %name,
                %err,
                "could not start the retiring-generation janitor; drained generations will be reaped \
                 on the next request instead"
            );
        }
    }
}
