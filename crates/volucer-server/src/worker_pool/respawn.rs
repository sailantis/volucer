use super::slots::Slot;
use super::*;

/// Replace the worker in a slot, keeping the pool's shape.
///
/// `call_handler` is carried through so the replacement is the *same worker* in the only sense that
/// matters to an application: same configuration, same capability. A replacement booted without a
/// handler would answer every call with "no call handler is installed" and look healthy doing it.
pub(super) fn respawn(
    name: &str,
    spec: &Spec,
    index: u32,
    guard: &LifecycleGuard,
    call_handler: Option<&Arc<MethodRegistry>>,
    slot: &mut Slot,
) -> Result<()> {
    slot.terminate();
    let ready = boot(name, spec, index, guard, call_handler)?;
    *slot = Slot::from_boot(ready, index);
    Ok(())
}

/// Replace the worker in a slot, reporting rather than propagating failure.
///
/// The caller is already handling a request that failed; a second error on the
/// same path would only hide the first. The slot is left without pipes, so
/// `pick_slot` tries again on the next request instead of handing out a worker
/// that is known to be dead.
pub(super) fn replace(
    name: &str,
    spec: &Spec,
    guard: &LifecycleGuard,
    call_handler: Option<&Arc<MethodRegistry>>,
    slot: &mut Slot,
) {
    if let Err(err) = respawn(name, spec, slot.index, guard, call_handler, slot) {
        tracing::error!(
            backend = %name,
            pid = slot.link.id(),
            %err,
            "could not replace a worker"
        );
    }
}

impl WorkerPool {
    /// Replace the worker in a slot, for an operator or a test.
    ///
    /// The slot must be idle, which the lease is what establishes: taking it is the only way
    /// to know the slot is not mid-request, because the mutex that guards a slot is also held
    /// for the whole of a request. An operator asking to restart a worker that is currently
    /// working gets `AllBusy` rather than a hang or a replacement swapped out from under a
    /// live request.
    ///
    /// # This can be reached from a call, and it blocks for as long as a worker takes to boot
    ///
    /// `workers.reset` is a call, so this runs **on the exchange thread** of whichever worker asked —
    /// while that worker's request is in flight, and while its slot lock is held. `respawn` boots a PHP
    /// process and waits for its handshake, bounded by `HANDSHAKE_TIMEOUT` and in practice the
    /// application's boot time. So a worker that resets a sibling stalls its *own* request for that long,
    /// and if the stall outlasts the request's deadline the pool kills it — the concrete instance of the
    /// call-path hazard this module cannot fix.
    ///
    /// Not fixed here, and deliberately not papered over with a shorter timeout: what a call's deadline
    /// should be is still an open decision, and picking one here would decide the policy by accident. What
    /// *is* settled is that it cannot deadlock — `take_specific` only returns a slot that is in the free
    /// list, so the only lock taken below is one that no request holds.
    pub fn restart(&self, index: usize) -> std::result::Result<(), crate::calls::ResetRefusal> {
        let Some(slot) = self.slots.get(index) else {
            return Err(crate::calls::ResetRefusal::NoSuchWorker {
                index,
                workers: self.slots.len(),
            });
        };
        if self.take_specific(index).is_none() {
            return Err(crate::calls::ResetRefusal::Busy { index });
        }

        let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let outcome = respawn(
            &self.name,
            &self.spec,
            index as u32,
            &self.guard,
            self.call_handler.as_ref(),
            &mut slot,
        )
        .map_err(|err| crate::calls::ResetRefusal::Failed {
            index,
            reason: err.to_string(),
        });
        drop(slot);
        self.refresh_stream_capability(None);
        self.release(index);
        outcome
    }

    /// Replace every worker that is not serving a request, and report what was left behind.
    ///
    /// This is the mechanism behind a rolling restart of application code: new files on disk
    /// reach the application because the processes that loaded the old ones are replaced, and no
    /// request is lost because a slot that is serving is skipped rather than swapped.
    ///
    /// # Why a slot that might be busy is skipped
    ///
    /// The idleness test is deliberately conservative. A sweep that guessed wrong would replace a
    /// worker mid-request, and what the client sees is a truncated response, a 502, or both —
    /// indistinguishable from an application bug, and much harder to diagnose because it appears
    /// only during a deploy. Correctness over completeness: a busy slot is left for the next
    /// sweep, which is why [`RespawnReport`] reports `skipped_busy` rather than claiming success.
    ///
    /// A slot is *known* idle when it is on the free list, which is the same condition the request
    /// path uses — see [`WorkerPool::acquire`]. Taking it from the list is what makes the decision
    /// atomic: the list and the slot lock together are the pool's agreement about who may use a
    /// slot, so a sweep that holds both cannot be racing a request. A slot that is not on the list
    /// is skipped without locking it, so a sweep never waits for a request to finish.
    ///
    /// # The two probes, and which one does the work
    ///
    /// The free-list reservation is **the** idleness test, and the `try_lock` after it is a
    /// second, narrower check. That was verified rather than assumed: with the reservation in place
    /// the `try_lock` arm could not be reached at all — a request must hold the free-list lock to
    /// take a slot, so a slot that is off the list *and* locked is a state the reservation has
    /// already excluded. The arm is kept because it is the correct answer if the reservation is
    /// ever relaxed (a sweep that does not reserve, or a slot removed from the list by another
    /// path), and because removing it would make a future change to `acquire` silently unsafe.
    /// Removing the *reservation* makes [`RespawnReport::skipped_busy`] permanently empty, which
    /// the busy-slot test asserts.
    ///
    /// A slot that could **not** be replaced is reported in `failed` rather than retried here:
    /// retrying would make one sweep take as long as a broken application takes to fail, per slot,
    /// in series. The slot is left empty, and the next request through it repairs it.
    ///
    /// # Attached pools are swept by re-dialling, and report whether that changed anything
    ///
    /// An `attach` pool dials a relay somebody else opened, so there is no process of volucer's to
    /// replace. But a slot *is* a connection to a child, and closing and re-dialling it is exactly
    /// what `max_requests` recycling already does safely — the supervisor's child reads
    /// end-of-file, exits, and a replacement is forked for the next dial.
    ///
    /// Whether that deploys anything depends on the **master** the dial reaches, which is the whole
    /// difficulty: a child is a fork of a master that has already loaded the application, so
    /// re-dialling onto the *same* master replaces the child and changes nothing. That is why the
    /// two outcomes are distinguished by the `boot_id` the worker reports at handshake rather than
    /// assumed from the fact that a reconnect happened:
    ///
    /// | the slot's new `boot_id` | reported as |
    /// | --- | --- |
    /// | higher than the pool's, i.e. a new master | [`RespawnReport::replaced`] |
    /// | unchanged, i.e. the same master | [`RespawnReport::stale`] |
    /// | `0`, i.e. an SDK that cannot say | [`RespawnReport::stale`], with the reason |
    ///
    /// A pool whose master volucer does not start is still reported as unmanaged: a re-dial would
    /// reach the same master with certainty, so performing one and calling it a sweep would be
    /// work that cannot succeed dressed as work that might.
    pub fn respawn_idle(&self) -> RespawnReport {
        self.respawn_idle_selected(&crate::RespawnSelector::all())
    }

    /// The sweep, restricted to the slots a selector names.
    ///
    /// The `respawn_idle` above is this with [`crate::RespawnSelector::all`], so the six triggers
    /// (a signal, a service control, the route, the CLI, a worker's own call, and a test) share one
    /// implementation of both "what is an idle slot" and "which slots were asked for".
    ///
    /// **Slots outside the selection are not skipped slots.** A sweep of `app.3` reports about slot
    /// 3 and says nothing about 0, 1 and 2 — the report's lists are indices this sweep *acted on*,
    /// and a slot nobody asked about is not a slot left behind. That is why the filter is applied
    /// here, per slot, rather than by the caller trimming the report afterwards: a report has to
    /// mean one thing, and `0 of 1 replaced` is only true if the one is the one asked for.
    pub fn respawn_idle_selected(&self, selector: &crate::RespawnSelector) -> RespawnReport {
        let mut report = RespawnReport::new(self.name.clone());
        if !selector.selects(&self.name, None) {
            return report;
        }

        if let Launch::Attach(attach) = &self.spec.launch {
            return match &attach.supervisor {
                Some(_) => self.redial_attached(report, selector),
                None => RespawnReport::unmanaged_by(
                    self.name.clone(),
                    self.slots.len(),
                    format!(
                        "volucer did not start the master behind {} (this backend uses `attach` \
                         with no `command`), so restarting it — and therefore deploying — is its \
                         own supervisor's job",
                        attach.relay
                    ),
                ),
            };
        }

        for index in 0..self.slots.len() {
            // **A slot nobody asked for is skipped before any work**, and before the reservation:
            // taking it off the free list to then put it back would be a window in which the pool
            // was smaller for no reason. `None` in the second argument means "the backend as a
            // whole", which is why a slot selector matches only its own index.
            if !selector.selects(&self.name, Some(index)) {
                continue;
            }
            // Reserved from the free list *first*, and this is what makes the sweep safe rather than
            // the `try_lock` below. A slot on the list is one the request path may hand out, so
            // taking it off is what keeps a request from arriving between the idleness check and the
            // replacement and being served by a worker that is being killed. The slot goes back on
            // the list only after its replacement has booted.
            if self.take_specific(index).is_none() {
                report.skipped_busy.push(index);
                continue;
            }

            // `try_lock` rather than `lock`, and it is not a shortcut: a call is answered on the
            // exchange thread of a worker whose request is in flight, holding that worker's slot
            // lock — so a sweep reached from `workers.restart` could otherwise wait on the very
            // lock its own caller holds. A slot that is *reserved* but cannot be locked is one a
            // request was already on its way into; it is left alone and its reservation is returned.
            let outcome = match self.slots[index].try_lock() {
                Ok(mut slot) => respawn(
                    &self.name,
                    &self.spec,
                    index as u32,
                    &self.guard,
                    self.call_handler.as_ref(),
                    &mut slot,
                ),
                Err(_) => {
                    self.release(index);
                    report.skipped_busy.push(index);
                    continue;
                }
            };
            self.release(index);
            self.refresh_stream_capability(None);
            match outcome {
                Ok(()) => report.replaced.push(index),
                Err(err) => {
                    tracing::error!(
                        backend = %self.name,
                        slot = index,
                        %err,
                        "a worker could not be replaced during a rolling restart; the next \
                         request through this slot will retry"
                    );
                    report.failed.push(index);
                }
            }
        }
        report
    }

    /// Re-dial every idle attached slot and classify each by the master it reached.
    ///
    /// The comparison is against the **highest** `boot_id` in the pool after the sweep, not against
    /// the value a slot had before it: a supervisor that is restarted underneath a running pool
    /// leaves the slots migrated so far on the new master and the rest on the old one, and a
    /// per-slot comparison would report the *newly* deployed ones as stale on the next sweep.
    /// The pool's own maximum is what "current" means while the operation is in progress.
    fn redial_attached(
        &self,
        mut report: RespawnReport,
        selector: &crate::RespawnSelector,
    ) -> RespawnReport {
        let Launch::Attach(attach) = &self.spec.launch else {
            return report;
        };
        let Some(supervisor) = &attach.supervisor else {
            return report;
        };

        // **A targeted re-dial waits for its slot instead of giving up**, for the reason
        // [`Self::take_for_sweep`] gives: an operator who asked for `app.3` will not sweep again in a
        // loop, so "busy, try later" is not advice they are going to take. A whole-backend sweep
        // keeps the give-up-at-once rule so one saturated pass still reports quickly.
        let targeted = !selector.is_all();

        // **The successor is started before anything is re-dialled.** That ordering is what the whole
        // mechanism rests on: the successor boots and renames onto the relay while the predecessor is
        // still accepting, so the path is never unbound and no dial can fail with "no such file".
        // Starting it afterwards would leave the re-dials pointing at the old master, which is the
        // state this operation exists to leave.
        //
        // The gate's threshold is the predecessor's `boot_id`, because while the successor boots the
        // relay *still answers* — from the predecessor. A gate that accepted any handshake would
        // return immediately, the sweep would re-dial onto the old master, and every slot would
        // report `stale` for a hand-over that had not begun.
        //
        // **A sweep that follows a sweep continues the hand-over it started.**
        //
        // Starting a fresh successor on every pass looks harmless and is not: `handle.previous` is a
        // *single* slot, so a second sweep overwrites it with the master started by the first — and
        // overwriting a `Supervisor` drops it, which stops it. Under load the first pass cannot
        // migrate every slot (they are busy), so those slots still hold connections forked by the
        // master the second pass just killed.
        //
        // So the rule is: only start a successor when there is none waiting. A pool with a successor
        // and slots left on the predecessor needs the *re-dials* repeated, not another boot.
        //
        // `migrating_from` is the threshold, and it is taken from the handle rather than from the
        // pool for the same reason it is stored there: on a continuing pass the pool's own maximum is
        // already the successor's boot, so measuring against it would report the slots that had
        // already migrated as `stale` — a deploy that shipped, reported as one that did not.
        let (started, highest_before) = {
            let mut handle = supervisor.lock().unwrap_or_else(|p| p.into_inner());
            if handle.previous.is_some() {
                let threshold = handle.migrating_from.unwrap_or(0);
                tracing::debug!(
                    backend = %self.name,
                    boot_id = threshold,
                    "a successor master is already waiting; this pass re-dials onto it rather than \
                     starting another"
                );
                (true, threshold)
            } else {
                // The pool's current boot, taken before anything is started: a successor that
                // published the relay before this read would otherwise be measured against its own
                // value and judged "not newer".
                // `try_lock`, never `lock`: this runs inside a worker CALL, while a synchronous
                // request may hold its own slot's mutex while waiting for that call to answer.
                // Blocking on that slot would deadlock against the call that is asking.
                let before = self
                    .slots
                    .iter()
                    .filter_map(|slot| slot.try_lock().ok().map(|slot| slot.hello.boot_id))
                    .max()
                    .unwrap_or(0);
                match handle.current.start_successor(before) {
                    Ok(successor) => {
                        // The predecessor is kept, not dropped: it is still serving the connections
                        // it already holds, and stopping it before the slots have migrated would
                        // truncate in-flight responses. It is retired once every slot has answered
                        // from the successor.
                        handle.previous = Some(std::mem::replace(&mut handle.current, successor));
                        handle.migrating_from = Some(before);
                        (true, before)
                    }
                    Err(err) => {
                        tracing::error!(
                            backend = %self.name,
                            %err,
                            "a rolling restart could not start a successor master; the pool is \
                             unchanged and still serves the previous one"
                        );
                        report.reason = Some(format!(
                            "could not start a successor master ({err}), so nothing was rolled; the \
                             deployment is exactly as it was"
                        ));
                        (false, before)
                    }
                }
            }
        };

        if !started {
            // Nothing was touched: reporting every slot as busy would send an operator looking for
            // load, which is not what went wrong.
            return report;
        }

        let mut unjudged = false;
        let mut dialled = Vec::new();

        for index in 0..self.slots.len() {
            if !selector.selects(&self.name, Some(index)) {
                continue;
            }
            let taken = if targeted {
                self.take_for_sweep(index)
            } else {
                self.take_specific(index).is_some()
            };
            if !taken {
                report.skipped_busy.push(index);
                continue;
            }

            let outcome = match self.slots[index].try_lock() {
                Ok(mut slot) => {
                    // The same `CONTROL drain` + close that `respawn` performs, and the same one a
                    // `max_requests` recycle performs: the far side's child sees end-of-file, exits,
                    // and its supervisor forks a replacement for this dial. Nothing here assumes
                    // the replacement is new code — that is what the `boot_id` below decides.
                    let outcome = respawn(
                        &self.name,
                        &self.spec,
                        index as u32,
                        &self.guard,
                        self.call_handler.as_ref(),
                        &mut slot,
                    );
                    // Recorded only on success: a failed re-dial has no slot to read a `boot_id`
                    // from, and it is reported in `failed` where its own error is logged.
                    if outcome.is_ok() {
                        if slot.hello.boot_id == 0 {
                            unjudged = true;
                        }
                        dialled.push((index, slot.hello.boot_id));
                    }
                    outcome
                }
                Err(_) => {
                    self.release(index);
                    report.skipped_busy.push(index);
                    continue;
                }
            };

            self.release(index);
            self.refresh_stream_capability(None);
            if let Err(err) = outcome {
                tracing::error!(
                    backend = %self.name,
                    slot = index,
                    %err,
                    "an attached slot could not be re-dialled during a rolling restart; the next \
                     request through this slot will retry"
                );
                report.failed.push(index);
            }
        }

        // One pass to decide, once every re-dial has an answer. The threshold is the master this
        // hand-over is migrating *away from* — `migrating_from`, which is the predecessor's boot and
        // is the same number for every pass of one hand-over, however many passes it takes.
        //
        // Deliberately not `max(dialled)`: that would be the successor's own boot once the first slot
        // reached it, so a slot that was slower would compare equal to a threshold derived from
        // itself and be called `stale`. The only question being asked is "is this a different, newer
        // master than the one I am replacing", and it has one answer per slot.
        for (index, boot_id) in dialled {
            if boot_id > highest_before {
                report.replaced.push(index);
            } else {
                report.stale.push(index);
            }
        }

        if unjudged {
            report.reason = Some(
                "the workers do not report a `boot_id`, so a re-dial cannot prove the master \
                 changed; upgrade sailantis/volucer-php-sdk to make a roll visible"
                    .to_string(),
            );
        } else if !report.stale.is_empty() {
            report.reason = Some(
                "the relay answered from the same master as before, so the children were replaced \
                 but the code was not; restart the supervisor to start a new master, then sweep \
                 again"
                    .to_string(),
            );
        }

        // **Retire the predecessor only once every slot has reached the successor.** Two things can
        // leave a slot behind, and both are the same fact: that slot's connection is still served by
        // a child the predecessor forked.
        //
        //  - `stale` or `failed`: the re-dial did not reach a new master;
        //  - `skipped_busy`: the slot was never re-dialled, so it is *still on the predecessor*.
        //
        // The second is the one that is easy to omit, because a sweep under load is *mostly* busy
        // slots. The rule lives in [`RespawnReport::hand_over_is_settled`] rather than here so that it
        // can be asserted directly: whether a given slot happens to be busy at the instant the sweep
        // looks is not something a test can control, but whether a *report* settles is.
        let mut retired = false;
        let settled = report.hand_over_is_settled();
        {
            let mut handle = supervisor.lock().unwrap_or_else(|p| p.into_inner());
            if settled {
                if let Some(mut previous) = handle.previous.take() {
                    previous.stop();
                    retired = true;
                }
            }
            // **Cleared whenever the hand-over is over, not only when it finished well.** This is the
            // counter that outlived its hand-over: a pass that migrated *everything it looked at* but
            // left slots busy reports no `stale`, which is not settled only because of the busy slots —
            // so a `settled`-only reset left the old threshold in place. The next deployment then
            // compared the new master's `boot_id` against the *previous* hand-over's predecessor, found
            // every slot `stale`, and retired nothing: a deploy that worked, reported as one that did
            // not, with the second master left running.
            //
            // The threshold means "the master this hand-over is migrating away from". It stops meaning
            // that the moment there is no predecessor, which is exactly when `previous` is empty —
            // whether it was retired, or never started because nothing migrated.
            if handle.previous.is_none() {
                handle.migrating_from = None;
            }
        }

        if retired {
            tracing::info!(
                backend = %self.name,
                "the hand-over is complete: every slot answered from the successor master, so the \
                 previous one has been drained and stopped"
            );
        } else if report.replaced.is_empty() {
            // Nothing migrated at all, so the successor that was started has nobody to serve. It is
            // kept rather than dropped: the next sweep re-dials onto it without paying a second
            // boot, and a `stale` sweep is the state this feature exists to make visible rather
            // than to paper over.
            tracing::debug!(
                backend = %self.name,
                "no slot migrated, so both masters are left running for the next sweep"
            );
        }

        report
    }

    /// Decide what a completed response means for the worker that produced it.
    ///
    /// A method rather than a free function because it needs six things that all live on the pool — the
    /// name, the spec, the guard, the call handler and both recycle thresholds — and passing them one by
    /// one is a signature a reader has to check against the call site rather than trust.
    pub(super) fn after_response(&self, slot: &mut Slot, response: &WorkerResponse) {
        let name = self.name.as_str();
        slot.served += 1;
        slot.peak_memory_bytes = response.end.peak_memory_bytes;

        let mut recycle = if response.end.keep_alive {
            None
        } else {
            Some("the worker asked to be recycled")
        };

        if recycle.is_none() {
            if let Some(max) = self.max_requests {
                // `0` means "never", not "immediately" — php-fpm's `pm.max_requests = 0`
                // and RoadRunner's `max_jobs: 0` both mean a pool that never recycles, and
                // a bare `served >= max` comparison would instead destroy the worker after
                // every request. The tests cover the distinction directly.
                if max > 0 && slot.served >= max {
                    recycle = Some("max_requests");
                }
            }
        }

        if recycle.is_none() {
            if let Some(limit) = self.memory_limit_bytes {
                if slot.peak_memory_bytes > limit {
                    recycle = Some("memory_limit_mb");
                }
            }
        }
        if let Some(reason) = recycle {
            tracing::debug!(backend = %name, pid = slot.link.id(), reason, "recycling a worker");
            replace(
                name,
                &self.spec,
                &self.guard,
                self.call_handler.as_ref(),
                slot,
            );
            // The caller's guard is passed rather than re-locked: `after_response` and `after_job`
            // both run with the slot's `MutexGuard` held, and `refresh_stream_capability` would
            // otherwise deadlock on its own slot.
            self.refresh_stream_capability(Some((slot.index as usize, slot)));
        }
    }
}
