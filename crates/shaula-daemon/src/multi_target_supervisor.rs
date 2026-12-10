//! Multi-target GitHub Fleet coordination over per-target [`FleetSupervisor`] legs.
//!
//! Single-target fleets with no draining targets delegate straight to
//! [`FleetSupervisor::tick`]. Multi-target or online-mutating fleets run
//! independent scale-set / listener / handoff reconciliation per target,
//! drain removed targets without stalling active targets, and allocate
//! shared `max_runners` creates fairly across unmet target demands.

use std::sync::Arc;

use shaula_core::diagnostics::{Code, ObservationTicket, StageId};
use shaula_core::error::{CoreResult, ReasonCode};
use shaula_core::registry::{FleetObservation, FleetObservationPhase, FleetRuntimeGuard};

use crate::diagnostic_capture::{finish, note};
use crate::listener::FleetListener;
use crate::supervisor::reconcile_impl::{handoff_halts, runtime_guard_admits};
use crate::supervisor::{FleetSupervisor, ReconcileReport};

#[path = "multi_target_capacity.rs"]
mod capacity;

pub struct MultiTargetSupervisor {
    pub(super) active: Vec<Arc<FleetSupervisor>>,
    pub(super) draining: Vec<Arc<FleetSupervisor>>,
}

pub(super) struct ActiveLegPass {
    pub(super) leg: Arc<FleetSupervisor>,
    pub(super) diagnostic: Option<ObservationTicket>,
    pub(super) report: ReconcileReport,
    pub(super) ready_for_capacity: bool,
}

impl MultiTargetSupervisor {
    pub fn new(active: Vec<Arc<FleetSupervisor>>, draining: Vec<Arc<FleetSupervisor>>) -> Self {
        Self { active, draining }
    }

    pub fn single(supervisor: Arc<FleetSupervisor>) -> Self {
        Self {
            active: vec![supervisor],
            draining: Vec::new(),
        }
    }

    pub fn active_legs(&self) -> &[Arc<FleetSupervisor>] {
        &self.active
    }

    pub fn draining_legs(&self) -> &[Arc<FleetSupervisor>] {
        &self.draining
    }

    pub fn listener(&self) -> Option<Arc<FleetListener>> {
        self.active.first().and_then(|s| s.listener())
    }

    /// Active target listeners eligible for background message polling.
    /// Draining targets never poll new jobs.
    pub fn listeners(&self) -> Vec<(String, Arc<FleetListener>)> {
        self.active
            .iter()
            .filter_map(|leg| Some((leg.target_key(), leg.listener()?)))
            .collect()
    }

    pub fn runtime_guard(&self) -> Option<&FleetRuntimeGuard> {
        self.active
            .first()
            .or_else(|| self.draining.first())
            .and_then(|s| s.runtime_guard())
    }

    pub async fn tick(&self, now: i64) -> CoreResult<ReconcileReport> {
        if self.active.len() == 1 && self.draining.is_empty() {
            return self.active[0].tick(now).await;
        }
        let Some(primary) = self.active.first().or_else(|| self.draining.first()) else {
            return Ok(ReconcileReport::default());
        };
        let fleet_key = &primary.config.fleet_key;
        let head = primary.handoff.fleet_get(fleet_key).await?;
        if !runtime_guard_admits(primary.runtime_guard.as_ref(), head.as_ref()) {
            return Ok(ReconcileReport::default());
        }
        if head.as_ref().is_some_and(|h| h.deletion_marker) {
            return self.tick_decommission(primary, now).await;
        }
        let current_revision = head.as_ref().map(|h| h.desired_revision);
        let mut aggregate = ReconcileReport::default();
        self.drain_removed_targets(now, &mut aggregate).await?;
        let mut states = self.prepare_active_legs(now).await?;
        let result = self
            .converge_shared_capacity(primary, current_revision, now, &mut states)
            .await;
        let failed = result.is_err();
        for state in &mut states {
            finish(state.diagnostic.take(), failed);
        }
        if let Err(err) = result {
            self.publish_error_observation(primary, &states, err.code, now)
                .await?;
            return Err(err);
        }
        self.aggregate_and_observe(primary, &states, &mut aggregate, now)
            .await?;
        Ok(aggregate)
    }

    async fn tick_decommission(
        &self,
        primary: &Arc<FleetSupervisor>,
        now: i64,
    ) -> CoreResult<ReconcileReport> {
        let mut aggregate = ReconcileReport::default();
        let mut any_blocked = false;
        let mut any_halted = false;
        let mut first_reason = None;
        for leg in self.active.iter().chain(self.draining.iter()) {
            let mut diag = leg.diagnostics.as_ref().and_then(|o| o.begin(now));
            let expired = leg.expire_runners(now).await?;
            aggregate.destroyed += expired.destroyed;
            aggregate.quarantined += expired.quarantined;
            let mut leg_rep = ReconcileReport::default();
            let progress = leg.run_auth_handoff(now).await?;
            if handoff_halts(progress, &mut leg_rep) || leg.ready_execution_ref().await?.is_none() {
                note(
                    &mut diag,
                    Code::ControlAuthContextPending,
                    StageId::Authority,
                    true,
                );
                finish(diag, false);
                any_halted = true;
                aggregate.settled_this_tick |= leg_rep.settled_this_tick;
                if leg_rep.blocked || !leg_rep.settled_this_tick {
                    any_blocked |= leg_rep.blocked;
                    first_reason = first_reason.or(leg_rep.reason);
                }
                continue;
            }
            leg.decommission(now, &mut leg_rep, &mut diag).await?;
            aggregate.destroyed += leg_rep.destroyed;
            aggregate.quarantined += leg_rep.quarantined;
            finish(diag, false);
        }
        let generations = primary
            .store
            .generations_for_fleet(&primary.config.fleet_key)
            .await?;
        if any_blocked {
            aggregate.blocked = true;
            aggregate.reason = first_reason;
        } else if !any_halted && generations.iter().all(|g| g.state.is_terminal()) {
            aggregate.decommission_complete = true;
        }
        if let Some(guard) = &primary.runtime_guard {
            let (phase, reason) = if aggregate.blocked {
                (
                    FleetObservationPhase::Degraded,
                    Some(aggregate.reason.unwrap_or(ReasonCode::OwnershipProofFailed)),
                )
            } else if aggregate.decommission_complete {
                (FleetObservationPhase::Ready, None)
            } else {
                (FleetObservationPhase::Reconciling, None)
            };
            let observation = FleetObservation {
                guard: guard.clone(),
                session_epoch: None,
                target_epochs: self.active.iter().map(|l| (l.target_key(), None)).collect(),
                phase,
                reason,
            };
            primary
                .store
                .fleet_set_observed(&primary.config.fleet_key, &observation, now)
                .await?;
        }
        Ok(aggregate)
    }

    async fn drain_removed_targets(
        &self,
        now: i64,
        aggregate: &mut ReconcileReport,
    ) -> CoreResult<()> {
        for leg in &self.draining {
            let tk = leg.target_key();
            if let Some(listener) = &leg.listener {
                let _ = listener.stop().await?;
            }
            leg.store
                .target_demand_clear(&leg.config.fleet_key, &tk, now)
                .await?;
            let expired = leg.expire_runners(now).await?;
            aggregate.destroyed += expired.destroyed;
            aggregate.quarantined += expired.quarantined;
            let mut leg_rep = ReconcileReport::default();
            let progress = leg.run_auth_handoff(now).await?;
            if !handoff_halts(progress, &mut leg_rep) && leg.ready_execution_ref().await?.is_some()
            {
                leg.reconcile_generation_readiness(now, None).await?;
                let retired = leg.retire_excess(i64::MAX, None, now).await?;
                aggregate.destroyed += retired.destroyed;
                aggregate.quarantined += retired.quarantined;
            }
            let gens = leg
                .store
                .generations_for_fleet(&leg.config.fleet_key)
                .await?;
            let has_live = gens
                .iter()
                .any(|g| !g.state.is_terminal() && leg.owns_generation(g));
            let has_session = leg
                .store
                .session_target_get(&leg.config.fleet_key, &tk)
                .await?
                .is_some();
            if !has_live && !has_session {
                leg.handoff
                    .handoff_target_delete_cleanup(&leg.config.fleet_key, &tk)
                    .await?;
            }
        }
        Ok(())
    }
}
