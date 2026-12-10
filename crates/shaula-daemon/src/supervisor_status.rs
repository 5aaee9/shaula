use super::{FleetSupervisor, ReconcileReport};
use shaula_core::error::{CoreResult, ReasonCode};
use shaula_core::registry::{FleetObservation, FleetObservationPhase, FleetRuntimeGuard};
use std::sync::Arc;

impl FleetSupervisor {
    #[must_use]
    pub fn with_runtime_guard(mut self, guard: FleetRuntimeGuard) -> Self {
        let mut diag_guard = shaula_core::diagnostics::Guard::fleet(&self.config.fleet_key, &guard);
        diag_guard.target_key = Some(self.target_key());
        self.diagnostics = shaula_core::diagnostics::Observer::register(
            self.handoff.diagnostic_sink(),
            diag_guard,
            shaula_core::diagnostics::Lane::Supervisor,
            shaula_core::diagnostics::QuestionId::ScaleUp,
        );
        self.runtime_guard = Some(guard);
        self
    }

    pub fn runtime_guard(&self) -> Option<&FleetRuntimeGuard> {
        self.runtime_guard.as_ref()
    }

    #[must_use]
    pub fn with_listener(mut self, listener: Option<Arc<crate::listener::FleetListener>>) -> Self {
        self.listener = listener;
        self
    }

    pub fn listener(&self) -> Option<Arc<crate::listener::FleetListener>> {
        self.listener.clone()
    }

    pub(super) async fn observe_reconcile(
        &self,
        result: &CoreResult<ReconcileReport>,
        captured_epoch: Option<i64>,
        now: i64,
    ) -> CoreResult<()> {
        let Some(guard) = &self.runtime_guard else {
            return Ok(());
        };
        let decommissioned = matches!(result, Ok(r) if r.decommission_complete && !r.blocked);
        let (phase, reason) = match result {
            Ok(report) if report.blocked => (
                FleetObservationPhase::Degraded,
                Some(report.reason.unwrap_or(ReasonCode::OwnershipProofFailed)),
            ),
            // A deletion-marked fleet never reports listener_ready; its
            // completion predicate is every owned Generation terminal.
            Ok(report) if report.decommission_complete || report.listener_ready => {
                (FleetObservationPhase::Ready, None)
            }
            Ok(_) => (FleetObservationPhase::Reconciling, None),
            Err(error) => (FleetObservationPhase::Degraded, Some(error.code)),
        };
        let session_epoch = result
            .as_ref()
            .map_or(captured_epoch, |report| report.session_epoch);
        let observation = FleetObservation {
            guard: guard.clone(),
            session_epoch,
            target_epochs: vec![(self.target_key(), session_epoch)],
            phase,
            reason,
        };
        // The session guard does not apply to a deletion-marked fleet (spec
        // 0002 §8): closing the session is best effort, so a listener failure
        // (e.g. a transferred repository rejecting the session DELETE) must
        // not degrade a complete decommission and withhold the tombstone.
        match &self.listener {
            Some(listener) if !decommissioned => {
                listener.publish_observation(observation, now).await?;
            }
            _ => {
                self.store
                    .fleet_set_observed(&self.config.fleet_key, &observation, now)
                    .await?;
            }
        }
        Ok(())
    }
}
