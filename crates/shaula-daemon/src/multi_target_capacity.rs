//! Active-leg preparation, shared capacity convergence, and fleet-level
//! observation aggregation for [`super::MultiTargetSupervisor`].

use std::sync::Arc;

use shaula_core::capacity::{allocate_target_creates, CapacityCounters, TargetCapacitySlice};
use shaula_core::diagnostics::{Code, DemandKind, StageId};
use shaula_core::error::{CoreResult, ReasonCode};
use shaula_core::registry::{FleetObservation, FleetObservationPhase};

use crate::diagnostic_capture::{note, passed};
use crate::supervisor::reconcile_impl::handoff_halts;
use crate::supervisor::{FleetSupervisor, ReconcileReport};

use super::{ActiveLegPass, MultiTargetSupervisor};

impl MultiTargetSupervisor {
    pub(super) async fn prepare_active_legs(&self, now: i64) -> CoreResult<Vec<ActiveLegPass>> {
        let mut out = Vec::with_capacity(self.active.len());
        for leg in &self.active {
            let epoch = leg
                .store
                .session_target_get(&leg.config.fleet_key, &leg.target_key)
                .await?
                .map(|s| s.epoch);
            let mut diag = leg.diagnostics.as_ref().and_then(|o| o.begin(now));
            if let Some(d) = &mut diag {
                d.observation.guard.session_epoch = Some(epoch);
            }
            let mut report = ReconcileReport {
                session_epoch: epoch,
                ..ReconcileReport::default()
            };
            let expired = leg.expire_runners(now).await?;
            report.destroyed += expired.destroyed;
            report.quarantined += expired.quarantined;
            let progress = leg.run_auth_handoff(now).await?;
            if handoff_halts(progress, &mut report) {
                note(
                    &mut diag,
                    Code::ControlAuthContextPending,
                    StageId::Authority,
                    true,
                );
                out.push(ActiveLegPass {
                    leg: leg.clone(),
                    diagnostic: diag,
                    report,
                    ready_for_capacity: false,
                });
                continue;
            }
            let Some(exec_ref) = leg.ready_execution_ref().await? else {
                report.blocked = true;
                note(
                    &mut diag,
                    Code::ControlAuthContextPending,
                    StageId::Authority,
                    true,
                );
                out.push(ActiveLegPass {
                    leg: leg.clone(),
                    diagnostic: diag,
                    report,
                    ready_for_capacity: false,
                });
                continue;
            };
            if let Some(d) = &mut diag {
                d.observation.guard.auth = Some(exec_ref);
            }
            if !leg.ownership_stage(now, &mut report, &mut diag).await? {
                out.push(ActiveLegPass {
                    leg: leg.clone(),
                    diagnostic: diag,
                    report,
                    ready_for_capacity: false,
                });
                continue;
            }
            passed(&mut diag, StageId::Authority);
            if !leg.listener_stage(&mut report, &mut diag).await? {
                out.push(ActiveLegPass {
                    leg: leg.clone(),
                    diagnostic: diag,
                    report,
                    ready_for_capacity: false,
                });
                continue;
            }
            leg.reconcile_generation_readiness(now, report.session_epoch)
                .await?;
            out.push(ActiveLegPass {
                leg: leg.clone(),
                diagnostic: diag,
                report,
                ready_for_capacity: true,
            });
        }
        Ok(out)
    }

    pub(super) async fn converge_shared_capacity(
        &self,
        primary: &Arc<FleetSupervisor>,
        current_revision: Option<i64>,
        now: i64,
        states: &mut [ActiveLegPass],
    ) -> CoreResult<()> {
        let fleet_key = &primary.config.fleet_key;
        let pre_gens = primary.store.generations_for_fleet(fleet_key).await?;
        let target_floor = if states.len() == 1 {
            primary.config.capacity.min_runners
        } else {
            0
        };
        let mut demands = Vec::with_capacity(states.len());
        for state in states.iter_mut() {
            let demand_evidence = state
                .leg
                .store
                .target_demand_with_time(fleet_key, &state.leg.target_key)
                .await?;
            let demand = demand_evidence.map(|(value, _)| value).unwrap_or(0);
            if state.ready_for_capacity {
                let eff = pre_gens
                    .iter()
                    .filter(|g| state.leg.owns_generation(g) && g.state.counts_effective())
                    .count() as i64;
                let desired = demand
                    .max(target_floor)
                    .min(primary.config.capacity.max_runners);
                let excess = (eff - desired).max(0);
                let retired = state
                    .leg
                    .retire_excess(excess, current_revision, now)
                    .await?;
                state.report.destroyed += retired.destroyed;
                state.report.quarantined += retired.quarantined;
            }
            demands.push((demand, demand_evidence));
        }
        let gens = primary.store.generations_for_fleet(fleet_key).await?;
        let total_occupancy = gens.iter().filter(|g| g.state.counts_occupancy()).count() as i64;
        let total_effective = gens.iter().filter(|g| g.state.counts_effective()).count() as i64;
        let fleet_counters = CapacityCounters {
            effective_capacity: total_effective,
            resource_occupancy: total_occupancy,
        };
        let mut slices = Vec::with_capacity(states.len());
        for (state, &(demand, demand_evidence)) in states.iter_mut().zip(demands.iter()) {
            if !state.ready_for_capacity {
                slices.push(TargetCapacitySlice {
                    assigned_jobs: 0,
                    effective_capacity: 0,
                });
                continue;
            }
            let eff = gens
                .iter()
                .filter(|g| state.leg.owns_generation(g) && g.state.counts_effective())
                .count() as i64;
            if state.leg.listener.is_none() {
                note(
                    &mut state.diagnostic,
                    Code::ControlListenerNotReady,
                    StageId::Demand,
                    false,
                );
            } else {
                passed(&mut state.diagnostic, StageId::Demand);
            }
            let counters = CapacityCounters {
                effective_capacity: eff,
                resource_occupancy: total_occupancy,
            };
            crate::diagnostic_capture::capacity_decision(
                &mut state.diagnostic,
                primary.config.capacity,
                demand_evidence.map(|v| v.0),
                counters,
                DemandKind::GithubTotalAssignedJobs,
                demand_evidence.and_then(|v| v.1),
            );
            slices.push(TargetCapacitySlice {
                assigned_jobs: demand,
                effective_capacity: eff,
            });
        }
        let creates = allocate_target_creates(&primary.config.capacity, &fleet_counters, &slices);
        let total_demand: i64 = demands.iter().map(|(demand, _)| *demand).sum();
        let total_creates: i64 = creates.iter().copied().sum();
        tracing::info!(
            fleet = %fleet_key,
            targets = states.len(),
            demand = total_demand,
            effective = total_effective,
            occupancy = total_occupancy,
            creates = total_creates,
            "capacity decision"
        );
        for ((state, &(demand, _)), &count) in states.iter().zip(demands.iter()).zip(creates.iter())
        {
            if demand > 0 || count > 0 {
                tracing::info!(
                    fleet = %fleet_key,
                    target = %state.leg.target_key,
                    demand,
                    creates = count,
                    ready = state.ready_for_capacity,
                    "target capacity decision"
                );
            }
        }
        for (state, count) in states.iter_mut().zip(creates) {
            if state.ready_for_capacity && count > 0 {
                state.leg.run_creates(count, now, &mut state.report).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn aggregate_and_observe(
        &self,
        primary: &Arc<FleetSupervisor>,
        states: &[ActiveLegPass],
        aggregate: &mut ReconcileReport,
        now: i64,
    ) -> CoreResult<()> {
        aggregate.created = states.iter().map(|s| s.report.created).sum();
        aggregate.destroyed += states.iter().map(|s| s.report.destroyed).sum::<u32>();
        aggregate.quarantined += states.iter().map(|s| s.report.quarantined).sum::<u32>();
        aggregate.handoff_acknowledged =
            !states.is_empty() && states.iter().all(|s| s.report.handoff_acknowledged);
        aggregate.scale_set_bound =
            !states.is_empty() && states.iter().all(|s| s.report.scale_set_bound);
        aggregate.listener_ready =
            !states.is_empty() && states.iter().all(|s| s.report.listener_ready);
        aggregate.settled_this_tick |= states.iter().any(|s| s.report.settled_this_tick);
        aggregate.blocked = states.iter().any(|s| s.report.blocked);
        aggregate.reason = states.iter().find_map(|s| s.report.reason);
        aggregate.session_epoch = states.first().and_then(|s| s.report.session_epoch);
        let Some(guard) = &primary.runtime_guard else {
            return Ok(());
        };
        let (phase, reason) = if aggregate.blocked {
            (
                FleetObservationPhase::Degraded,
                Some(aggregate.reason.unwrap_or(ReasonCode::OwnershipProofFailed)),
            )
        } else if aggregate.listener_ready {
            (FleetObservationPhase::Ready, None)
        } else {
            (FleetObservationPhase::Reconciling, None)
        };
        let observation = FleetObservation {
            guard: guard.clone(),
            session_epoch: aggregate.session_epoch,
            target_epochs: states
                .iter()
                .map(|s| (s.leg.target_key(), s.report.session_epoch))
                .collect(),
            phase,
            reason,
        };
        self.publish_under_gates(primary, observation, now).await
    }

    pub(super) async fn publish_error_observation(
        &self,
        primary: &Arc<FleetSupervisor>,
        states: &[ActiveLegPass],
        code: ReasonCode,
        now: i64,
    ) -> CoreResult<()> {
        let Some(guard) = &primary.runtime_guard else {
            return Ok(());
        };
        let observation = FleetObservation {
            guard: guard.clone(),
            session_epoch: states.first().and_then(|s| s.report.session_epoch),
            target_epochs: states
                .iter()
                .map(|s| (s.leg.target_key(), s.report.session_epoch))
                .collect(),
            phase: FleetObservationPhase::Degraded,
            reason: Some(code),
        };
        self.publish_under_gates(primary, observation, now).await
    }

    async fn publish_under_gates(
        &self,
        primary: &Arc<FleetSupervisor>,
        observation: FleetObservation,
        now: i64,
    ) -> CoreResult<()> {
        let _gate = match self
            .active
            .iter()
            .chain(self.draining.iter())
            .find_map(|leg| leg.listener.as_ref())
        {
            Some(listener) => Some(listener.handoff_gate().await),
            None => None,
        };
        primary
            .store
            .fleet_set_observed(&primary.config.fleet_key, &observation, now)
            .await?;
        Ok(())
    }
}
