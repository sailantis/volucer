use crate::backend::Backend;

use super::Dispatcher;
impl Dispatcher {
    /// Replace the application processes behind every backend, where that can be done without
    /// dropping a request.
    ///
    /// The one rolling restart, for all three of its triggers — `SIGUSR2`, the `workers.restart`
    /// call and `volucer workers restart` — so that they cannot disagree about what a sweep is.
    /// Per backend the answers differ and are documented on [`Backend::respawn_idle`]; across
    /// backends the sweep is sequential and each backend's report is returned, so an operator
    /// reading the log can tell which part of the deployment rolled.
    ///
    /// **`&self`, and not a stop-then-start**: the whole point is that the dispatcher and the
    /// listeners keep running, so the front-ends never see the pools change shape.
    pub fn respawn_idle(&self) -> Vec<crate::respawn::RespawnReport> {
        self.respawn_idle_selected(&crate::RespawnSelector::all())
    }

    /// The sweep, restricted to what a selector names.
    ///
    /// The selector is applied by [`Backend::respawn_idle_selected`], per backend name, so the answer
    /// is one report per **asked-for** backend — not one per backend plus empty entries for the rest.
    /// That is what lets a caller print the answer without filtering it a second time, and it is why
    /// a targeted sweep's `complete` is a statement about the target rather than about the
    /// deployment.
    ///
    /// **An unknown name still reaches here.** Whether a selector names a backend that exists is the
    /// caller's question — the CLI answers it against its own configuration and the route against the
    /// dispatcher — and answering it twice would be two chances to disagree. A name that matches
    /// nothing therefore produces no reports at all, and `is_complete()` over an empty list is `true`
    /// for the same reason [`crate::RespawnReport::is_complete`] documents: nothing was asked of
    /// anything, so nothing was left behind.
    pub fn respawn_idle_selected(
        &self,
        selector: &crate::RespawnSelector,
    ) -> Vec<crate::respawn::RespawnReport> {
        let reports: Vec<_> = self
            .backends
            .values()
            .map(|backend| backend.respawn_idle_selected(selector))
            .filter(|report| selector.selects(&report.backend, None))
            .collect();
        for report in &reports {
            if report.is_noop() {
                continue;
            }
            tracing::info!(
                backend = %report.backend,
                replaced = report.replaced.len(),
                skipped_busy = report.skipped_busy.len(),
                failed = report.failed.len(),
                "rolling restart: {}",
                report.summary()
            );
        }
        reports
    }

    /// Cut the named upstream backends over to their other side.
    ///
    /// The one implementation behind `POST /upstream/switch`, `volucer upstream switch` and — through
    /// [`Backend::respawn_idle_selected`] — a roll, so a route and a signal cannot disagree about what
    /// a cut-over is. Answers one report per **asked-for** backend, in the same shape a sweep does, so
    /// a caller prints the same line for either.
    ///
    /// **An unknown name is a `failed` slot rather than an empty report**, and that is the direction
    /// that matters: a switch is an operator telling this process to move traffic, so a name that
    /// matches nothing has to be a refusal they can see rather than a success that changed nothing.
    pub fn switch_pair(
        &self,
        kind: volucer_core::config::PairKind,
        selector: &crate::RespawnSelector,
    ) -> Vec<crate::respawn::RespawnReport> {
        let mut reports = Vec::new();
        for (name, backend) in &self.backends {
            if !selector.selects(name, None) {
                continue;
            }
            if backend.pair_kind() != Some(kind) {
                // A backend of the other kind is not this route's to move. Filtered rather than
                // reported, so `/upstream/switch` naming an `external` backend is a 400 from the
                // empty-report check rather than a cut-over of somebody else's pair.
                continue;
            }
            let mut report = crate::respawn::RespawnReport::new(name.clone());
            match backend.switch_pair() {
                Ok(next) => {
                    tracing::info!(backend = %name, side = %next, %kind, "switched pair side");
                    report.replaced.push(0);
                }
                Err(err) => {
                    // **`reason` rather than `failed`**, because this is a property of the
                    // *deployment* — a backend that is not a pair, or a successor that would not
                    // answer — and not of one slot among several. A `failed` slot index would imply
                    // there are others.
                    tracing::warn!(backend = %name, %err, %kind, "the pair side was not switched");
                    report.reason = Some(err);
                }
            }
            reports.push(report);
        }
        reports
    }

    /// Every backend's blue/green state of one kind, for the list route and the CLI.
    ///
    /// Sorted by name because `backends` is a `BTreeMap`, so the answer is stable across calls and a
    /// test can assert on it without a sort of its own. Filtered by kind because one route answers for
    /// one kind: a deployment with both an `upstream` pair and an `external` pair must not have
    /// `/upstream` report the fpm one.
    pub fn pair_states(
        &self,
        kind: volucer_core::config::PairKind,
    ) -> Vec<crate::pair_state::PairState> {
        self.backends
            .values()
            .filter_map(Backend::pair_state)
            .filter(|state| state.is(kind))
            .collect()
    }
}
