//! What a rolling restart of application code did, and why it left anything alone.
//!
//! A sweep replaces the *processes* that run an application, keeping every address, so a
//! deployment can put new code behind a socket that never closes. It deliberately does not
//! promise to finish in one pass: a slot serving a request is left where it is, because the
//! alternative — replacing it anyway — truncates that request, and a truncated request is
//! indistinguishable from a bug in the application.
//!
//! So a sweep reports four things rather than a boolean, and the operator can then tell a
//! complete roll from a partial one. That distinction is the whole reason this type exists: a
//! rolling restart that silently replaced two of eight workers and said nothing would be worse
//! than no rolling restart at all, because the deployment would look done.

/// The slots a pool cannot replace, and why volucer is not the tool for them.
///
/// A reason rather than a bare count, because "skipped" on its own reads like a failure. These
/// are not failures: an `external` pool's processes belong to `php-fpm`, and an `attach` pool whose
/// master volucer does not start belongs to whoever started it. Naming the tool that *does* own
/// them is what turns a no-op into an instruction.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Unmanaged {
    /// How many slots this covers, so a log line can say eight and not "some".
    pub slots: usize,
    /// What owns them, and therefore what to do instead.
    pub reason: String,
}

/// One backend's share of a rolling restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct RespawnReport {
    /// The backend this is about, which is the name the configuration gave it.
    pub backend: String,
    /// The slots that now run a fresh worker, by index **within the pool**.
    ///
    /// The pool's own numbering rather than the global one `workers.list` prints, because a
    /// sweep is per pool and the index is then matched against the same pool's log lines.
    pub replaced: Vec<usize>,
    /// The slots this sweep left alone, because a request either held one or was waiting for
    /// one when the sweep reached it.
    ///
    /// These are the gap the next sweep closes. Worth reporting separately from [`Self::failed`]
    /// and from [`Self::unmanaged`] because it is the only one of the three that is neither a
    /// problem nor a permanent state: it is a roll that is merely not finished.
    pub skipped_busy: Vec<usize>,
    /// The slots whose replacement could not be booted.
    ///
    /// A slot that fails here is left with no worker in it, which the next request through that
    /// slot repairs on its own — so this is a failure to *report*, not one to retry inside the
    /// sweep. Retrying would mean a sweep that can take as long as a broken application takes to
    /// fail, per slot, in series.
    pub failed: Vec<usize>,
    /// The slots that were re-dialled and answered from **the same master** they were on before.
    ///
    /// The fourth outcome, and it exists because an `attach` pool cannot be rolled the way a
    /// `worker` pool can. A slot is a connection to a *child*, and a child is a fork of a master
    /// that has already loaded the application: re-dialling replaces the child and changes nothing
    /// about the code, because the master's heap is the code version. So a sweep of an attached
    /// pool genuinely does something — it closes and re-dials every idle slot — and can still have
    /// deployed nothing at all, because the master was never restarted.
    ///
    /// Reporting that as `replaced` would be the lie [`Self::is_complete`] exists to refuse: a
    /// deployment would read "sixteen of sixteen replaced" and have shipped nothing. Reporting it
    /// separately names the operation the operator still has to perform.
    ///
    /// Determined from the `boot_id` each worker reports at handshake: a slot whose value changed
    /// is [`Self::replaced`], a slot whose value did not is here. A worker that reports `0` — an
    /// SDK that predates the field — cannot be judged, and is here with [`Self::reason`] set
    /// rather than being assumed either way.
    pub stale: Vec<usize>,
    /// Why this sweep did not do what was asked, when the four lists above do not say it.
    ///
    /// One string for the whole pool rather than one per slot, because the cause is a property of
    /// the deployment and not of a slot: an SDK too old to report `boot_id` produces sixteen
    /// identical explanations, and sixteen copies of a sentence is not sixteen facts.
    ///
    /// **Set for a sweep that could not begin at all**, and that is why [`Self::is_complete`] reads
    /// it. A hand-over that could not start its successor master touches no slot — so every list
    /// above is empty — and the honest answer to "did the deploy land" is no, not "nothing was left
    /// behind". Without this field in that decision the report reads `app: 0 of 0 replaced`, the
    /// route answers `200`, and the CLI exits `0`: a deploy that failed while reporting success,
    /// which is the exact failure [`Self::is_complete`] exists to prevent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Set when volucer cannot replace any of this backend's slots at all.
    ///
    /// Mutually exclusive with the lists above: a pool either owns its processes or it does not,
    /// so a report that had both would be describing two backends at once.
    pub unmanaged: Option<Unmanaged>,
}

impl RespawnReport {
    /// An empty report for a named backend, ready to be filled in.
    #[must_use]
    pub fn new(backend: impl Into<String>) -> Self {
        RespawnReport {
            backend: backend.into(),
            ..RespawnReport::default()
        }
    }

    /// A report for a backend whose processes volucer does not run.
    #[must_use]
    pub fn unmanaged_by(
        backend: impl Into<String>,
        slots: usize,
        reason: impl Into<String>,
    ) -> Self {
        RespawnReport {
            backend: backend.into(),
            unmanaged: Some(Unmanaged {
                slots,
                reason: reason.into(),
            }),
            ..RespawnReport::default()
        }
    }

    /// Whether this sweep left nothing behind — every slot it owns now runs fresh code.
    ///
    /// `false` for an unmanaged pool on purpose. An operator asking "did the deploy land" must
    /// not be told yes by a sweep that replaced nothing because nothing was volucer's to replace.
    ///
    /// `false` for a `stale` slot for the same reason, one step subtler: something *was* replaced
    /// there, so the sweep is not a no-op, and the code did not change, so the deploy did not land.
    /// A pool whose slots were re-dialled onto the same master is a pool that has been asked and
    /// has answered no.
    ///
    /// `false` when [`Self::reason`] is set, and that arm is not redundant with the lists: a
    /// hand-over whose successor master could not be started reports **no slot at all**, because it
    /// never reached one. Every list is empty, so without this the report would be the shape of a
    /// clean sweep — and the route would answer `200` and the CLI exit `0` for a deploy that failed
    /// before it began. A reason is by definition something the operator has to act on, so a
    /// report carrying one has not finished anything.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.unmanaged.is_none()
            && self.skipped_busy.is_empty()
            && self.failed.is_empty()
            && self.stale.is_empty()
            && self.reason.is_none()
    }

    /// Whether a hand-over may now retire the master it is migrating away from.
    ///
    /// **The rule that a partially migrated pool must not be answered yes to**, extracted so it can
    /// be asserted directly: it is the one decision in the sweep whose wrong answer is silent. A
    /// predecessor stopped while slots still hold connections it forked truncates their responses,
    /// and every correctness assertion about the sweep — the slots were re-dialled, the code changed,
    /// the report is complete — still holds. The damage shows up as a client error under load and
    /// nowhere else.
    ///
    /// `busy` is the half that is easy to omit. A slot that was serving a request is *not* re-dialled,
    /// so it is still on the predecessor: "busy, sweep again" is advice, not a clean bill of health.
    #[must_use]
    pub fn hand_over_is_settled(&self) -> bool {
        self.unmanaged.is_none()
            && self.failed.is_empty()
            && self.stale.is_empty()
            && self.skipped_busy.is_empty()
            && !self.replaced.is_empty()
    }

    /// Whether this sweep changed anything at all, which is the question "should this be logged".
    ///
    /// A re-dial counts: a `stale` slot was closed and reconnected, which is real work and is the
    /// thing an operator watching a hand-over wants to see. Only a sweep that touched nothing is a
    /// no-op.
    ///
    /// So does a [`Self::reason`]: it is the whole report of a sweep that could not begin, and
    /// answering "nothing happened" to a failure is what would keep it out of the log.
    #[must_use]
    pub fn is_noop(&self) -> bool {
        self.replaced.is_empty() && self.stale.is_empty() && self.reason.is_none()
    }

    /// One line describing the sweep, for the log and for a status answer's message.
    #[must_use]
    pub fn summary(&self) -> String {
        if let Some(unmanaged) = &self.unmanaged {
            return format!(
                "{}: no slot was replaced; {}",
                self.backend, unmanaged.reason
            );
        }
        let total =
            self.replaced.len() + self.skipped_busy.len() + self.failed.len() + self.stale.len();
        let mut line = format!(
            "{}: {} of {total} replaced",
            self.backend,
            self.replaced.len()
        );
        if !self.stale.is_empty() {
            line.push_str(&format!(
                ", {} still on the previous master",
                self.stale.len()
            ));
        }
        if !self.skipped_busy.is_empty() {
            line.push_str(&format!(", {} busy", self.skipped_busy.len()));
        }
        if !self.failed.is_empty() {
            line.push_str(&format!(", {} failed", self.failed.len()));
        }
        if let Some(reason) = &self.reason {
            line.push_str(&format!(" — {reason}"));
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_sweep_is_complete_and_a_partial_one_is_not() {
        let mut report = RespawnReport::new("app");
        assert!(
            report.is_complete(),
            "a pool with no slots is trivially done"
        );
        assert!(report.is_noop());

        report.replaced.push(0);
        report.replaced.push(1);
        assert!(report.is_complete());
        assert!(!report.is_noop());

        report.skipped_busy.push(2);
        assert!(
            !report.is_complete(),
            "a slot left for the next sweep is a roll that is not finished"
        );
        assert_eq!("app: 2 of 3 replaced, 1 busy", report.summary());
    }

    #[test]
    fn a_failure_makes_a_sweep_incomplete_and_is_named() {
        let report = RespawnReport {
            backend: "app".to_string(),
            replaced: vec![0],
            failed: vec![1],
            ..RespawnReport::default()
        };
        assert!(!report.is_complete());
        assert_eq!("app: 1 of 2 replaced, 1 failed", report.summary());
    }

    #[test]
    fn an_unmanaged_pool_is_never_complete_and_says_who_owns_it() {
        let report = RespawnReport::unmanaged_by("jobs", 4, "php-fpm owns this pool");
        assert!(
            !report.is_complete(),
            "a sweep that replaced nothing must not read as a finished deploy"
        );
        assert!(report.is_noop());
        assert_eq!(
            "jobs: no slot was replaced; php-fpm owns this pool",
            report.summary()
        );
    }

    /// **A sweep that could not start its successor reports failure, not "nothing to do".**
    ///
    /// The one shape where every list is empty and the deploy nevertheless did not happen: a
    /// hand-over whose successor never became ready never reaches a slot, so `replaced`, `stale`,
    /// `skipped_busy` and `failed` are all empty and only `reason` carries the news.
    ///
    /// Found by running a supervised `attach` pool on Windows, where the successor could not bind
    /// the relay: the CLI printed
    /// `app: 0 slot(s) replaced — could not start a successor master …` and **exited 0**, and the
    /// route answered `200`. A pipeline reading the exit status — which is the documented way to
    /// loop a sweep — would have concluded the deploy had landed. It had not.
    #[test]
    fn a_sweep_that_could_not_start_its_successor_is_incomplete() {
        let report = RespawnReport {
            backend: "app".to_string(),
            reason: Some("could not start a successor master".to_string()),
            ..RespawnReport::default()
        };

        assert!(
            !report.is_complete(),
            "a sweep that failed before reaching a slot must not read as a finished deploy"
        );
        // Not a no-op either: an operator owes this one an action, and `is_noop` is what decides
        // whether the sweep is worth a log line.
        assert!(
            !report.is_noop(),
            "a failure with no slots touched still has to be reported"
        );
        assert_eq!(
            "app: 0 of 0 replaced — could not start a successor master",
            report.summary()
        );
    }

    /// **A re-dialled slot on the same master is not a no-op and not a deploy.**
    ///
    /// The distinction only exists for `attach`, and it is the whole reason the field exists: the
    /// sweep did real work — every slot was closed and reconnected — and the code did not change,
    /// because the master that answered is the one that answered before. Both of the easy answers
    /// are wrong here. Calling it `replaced` tells an operator the deploy landed when nothing
    /// shipped; calling it a no-op hides that a sweep ran at all, and would make the second sweep of
    /// a hand-over look like the first did nothing either.
    #[test]
    fn a_stale_slot_is_work_that_did_not_deploy() {
        let mut report = RespawnReport::new("app");
        report.stale = vec![0, 1, 2, 3];

        assert!(
            !report.is_complete(),
            "a pool still on the old master must never read as a finished deploy"
        );
        assert!(
            !report.is_noop(),
            "the slots were re-dialled, so something happened and a log line is owed"
        );
        assert_eq!(
            "app: 0 of 4 replaced, 4 still on the previous master",
            report.summary()
        );
    }

    /// **A sweep that left a slot busy has not settled, so the predecessor must stay.**
    ///
    /// This is the rule that a partial hand-over under load gets wrong, and the one whose wrong
    /// answer is silent. A slot serving a request is not re-dialled, so it is *still holding a
    /// connection the predecessor forked*; stopping the predecessor then truncates that response.
    /// The sweep still looks successful — the report says `N replaced, M busy`, which is exactly what
    /// an operator expects of a roll that is not finished — so nothing else catches it.
    ///
    /// `busy` is the half a reviewer forgets: `stale` and `failed` are obviously "did not migrate",
    /// while "busy" reads as a scheduling detail rather than as an unmigrated slot.
    #[test]
    fn a_sweep_that_left_a_slot_busy_has_not_settled() {
        // Partial: some migrated, some were busy. This is the shape a saturated pool produces, and
        // it is *not* settled — the busy slots are still on the predecessor.
        let partial = RespawnReport {
            backend: "app".to_string(),
            replaced: vec![0, 1],
            skipped_busy: vec![2, 3],
            ..RespawnReport::default()
        };
        assert!(
            !partial.hand_over_is_settled(),
            "a slot that was never re-dialled is still serving from the master being retired"
        );
        assert!(
            !partial.is_complete(),
            "and it is not a finished roll either, which the two predicates agree on"
        );

        // Everything migrated: settled, and only then.
        let finished = RespawnReport {
            backend: "app".to_string(),
            replaced: vec![0, 1, 2, 3],
            ..RespawnReport::default()
        };
        assert!(finished.hand_over_is_settled());

        // Nothing migrated at all, which is the case a second pass has to be able to repeat: there is
        // no successor to retire the predecessor onto, so nothing is settled either.
        let untouched = RespawnReport::new("app");
        assert!(
            !untouched.hand_over_is_settled(),
            "a sweep that replaced nothing must not retire anything"
        );

        // And the two states that describe a *failure* to reach a new master.
        for report in [
            RespawnReport {
                stale: vec![0],
                ..finished.clone()
            },
            RespawnReport {
                failed: vec![0],
                ..finished.clone()
            },
        ] {
            assert!(
                !report.hand_over_is_settled(),
                "a slot that did not reach the successor keeps the predecessor alive: {report:?}"
            );
        }
    }

    /// A hand-over that finished reads as a complete roll, with no `stale` left over.
    ///
    /// The positive case, and it is asserted against the state the previous test produces rather
    /// than on its own: the two together are the claim that the report can tell a finished
    /// hand-over from an unfinished one, which is what a deploy script loops on.
    #[test]
    fn a_successor_reached_by_every_slot_is_a_complete_roll() {
        let report = RespawnReport {
            backend: "app".to_string(),
            replaced: vec![0, 1, 2, 3],
            ..RespawnReport::default()
        };
        assert!(report.is_complete());
        assert!(!report.is_noop());
        assert_eq!("app: 4 of 4 replaced", report.summary());

        // And the reason survives into the line, because "why is this incomplete" is the question the
        // line is read to answer. A summary that dropped it would leave the operator with a count and
        // no instruction.
        let with_reason = RespawnReport {
            reason: Some("restart the supervisor".to_string()),
            stale: vec![0],
            ..report
        };
        assert_eq!(
            "app: 4 of 5 replaced, 1 still on the previous master — restart the supervisor",
            with_reason.summary()
        );
    }
}
