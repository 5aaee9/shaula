//! Fleet scale-set ownership: create-or-adopt with durable identity, runner
//! group, label and inventory proofs. Every blocked pass has a finite reason.

use shaula_core::error::{CoreResult, ReasonCode};
use shaula_core::ports::{AccessFailure, EffectOutcome, ScaleSetView};
use shaula_observability::MetricResult;

use super::{fingerprint, FleetSupervisor, LookupOutcome, OwnershipOutcome};
use crate::iac_metrics::record_runner;

impl FleetSupervisor {
    /// Re-verifies the exact persisted binding on every tick. Identity drift
    /// never silently rebinds a fleet with live resources (R9-05/R10-03).
    async fn verify_adopted(&self, bound_id: i64, now: i64) -> CoreResult<OwnershipOutcome> {
        let row = self
            .store
            .scale_set_target_get(&self.config.fleet_key, &self.target_key)
            .await?;
        let attempt = row.as_ref().and_then(|r| r.attempt_id.clone());
        if row
            .as_ref()
            .is_some_and(|r| r.fingerprint != fingerprint(&self.identity))
        {
            return self
                .reopen_ownership(ReasonCode::OwnershipProofFailed, attempt, now)
                .await;
        }
        let group_id = match self.github.resolve_runner_group(&self.identity).await {
            Ok(id) => id,
            Err(failure) => {
                return self
                    .access_blocked(Some(bound_id), attempt, &failure, now)
                    .await;
            }
        };
        match self.github.lookup_scale_set(&self.identity, group_id).await {
            Ok(LookupOutcome::ExactlyOne(view))
                if view.id == bound_id && self.view_compatible(&view, group_id) =>
            {
                self.verify_inventory(bound_id, now).await
            }
            Ok(LookupOutcome::ExactlyOne(view))
                if view.id == bound_id
                    && self.identity_compatible(&view, group_id)
                    && row.as_ref().and_then(|row| row.owned_scale_set_id) == Some(bound_id) =>
            {
                self.reconcile_labels(bound_id, group_id, now).await
            }
            Ok(LookupOutcome::ExactlyOne(view)) if view.id == bound_id => {
                // The bound identity still exists, but its routing changed.
                self.upsert_ownership(Some(bound_id), "AccessBlocked", attempt, now)
                    .await?;
                Ok(OwnershipOutcome::Blocked(ReasonCode::OwnershipConflict))
            }
            Ok(LookupOutcome::ExactlyOne(_)) | Ok(LookupOutcome::None) => {
                self.reopen_ownership(ReasonCode::ScaleSetMissing, attempt, now)
                    .await
            }
            Ok(LookupOutcome::Multiple) => {
                self.reopen_ownership(ReasonCode::OwnershipConflict, attempt, now)
                    .await
            }
            Err(failure) => {
                self.access_blocked(Some(bound_id), attempt, &failure, now)
                    .await
            }
        }
    }

    /// Reclassification is allowed only without retained resource occupancy.
    async fn reopen_ownership(
        &self,
        empty_reason: ReasonCode,
        attempt: Option<String>,
        now: i64,
    ) -> CoreResult<OwnershipOutcome> {
        let has_owned_occupancy = self
            .store
            .generations_for_fleet(&self.config.fleet_key)
            .await?
            .iter()
            .any(|g| g.state.counts_occupancy() && self.owns_generation(g));
        let (state, reason) = if has_owned_occupancy {
            (
                "ScaleSetMissingWithResources",
                ReasonCode::ScaleSetMissingWithResources,
            )
        } else {
            ("Unbound", empty_reason)
        };
        self.upsert_ownership(None, state, attempt, now).await?;
        Ok(OwnershipOutcome::Blocked(reason))
    }

    pub(super) async fn access_blocked(
        &self,
        scale_set_id: Option<i64>,
        attempt: Option<String>,
        failure: &AccessFailure,
        now: i64,
    ) -> CoreResult<OwnershipOutcome> {
        self.upsert_ownership(scale_set_id, "AccessBlocked", attempt, now)
            .await?;
        Ok(OwnershipOutcome::access_failure(failure))
    }

    /// Compare complete sets so removing a label also requires reconciliation.
    fn labels_compatible(&self, observed: &[shaula_core::github::Label]) -> bool {
        let desired = self.fallback_labels();
        let keys = |labels: &[shaula_core::github::Label]| {
            labels
                .iter()
                .map(|label| (label.name.clone(), label.label_type.clone()))
                .collect::<std::collections::BTreeSet<_>>()
        };
        keys(&desired) == keys(observed)
    }

    pub(super) fn identity_compatible(&self, view: &ScaleSetView, group_id: i64) -> bool {
        view.id > 0 && view.name == self.identity.scale_set_name && view.runner_group_id == group_id
    }

    pub(super) fn view_compatible(&self, view: &ScaleSetView, group_id: i64) -> bool {
        self.identity_compatible(view, group_id) && self.labels_compatible(&view.labels)
    }

    /// Persist-before-POST create-or-adopt (spec 0001 section 7). Adoption proves
    /// identity and routing; a same-name match alone never grants ownership.
    pub(crate) async fn ensure_ownership(&self, now: i64) -> CoreResult<OwnershipOutcome> {
        // Readback may restore Adopted too: serialize every ownership proof
        // with replacement and acquisition, not only the labels PUT itself.
        let _gate = match &self.listener {
            Some(listener) => {
                let gate = listener.handoff_gate().await;
                if !listener.authorize_runtime().await? {
                    return Ok(OwnershipOutcome::Blocked(ReasonCode::OwnershipProofFailed));
                }
                Some(gate)
            }
            None => None,
        };
        let proof = self.github.ensure_route_proof().await;
        self.record_route_health(&proof, now).await?;
        if let Err(failure) = proof {
            return Ok(OwnershipOutcome::access_failure(&failure));
        }
        let existing = self
            .store
            .scale_set_target_get(&self.config.fleet_key, &self.target_key)
            .await?;
        if let Some(row) = &existing {
            if matches!(
                row.state.as_str(),
                "Adopted"
                    | "AccessBlocked"
                    | "UnknownRemoteRunner"
                    | "LabelsUpdating"
                    | "LabelsUpdateUncertain"
            ) {
                if let Some(bound_id) = row.scale_set_id {
                    return self.verify_adopted(bound_id, now).await;
                }
            }
            if row.state == "ScaleSetMissingWithResources" {
                return Ok(OwnershipOutcome::Blocked(
                    ReasonCode::ScaleSetMissingWithResources,
                ));
            }
            // An access failure blocks re-POST until its exact credential
            // handoff recovers; never fall back to another auth revision.
            if row.state == "AccessBlocked" {
                let handoff_ok = self
                    .handoff
                    .handoff_target_get(&self.config.fleet_key, &self.target_key)
                    .await?
                    .is_some_and(|h| h.observed == Some(h.desired));
                if !handoff_ok {
                    return Ok(OwnershipOutcome::Blocked(
                        ReasonCode::AccessVerificationFailed,
                    ));
                }
                self.upsert_ownership(row.scale_set_id, "Unbound", row.attempt_id.clone(), now)
                    .await?;
            }
        }

        let attempt = existing.as_ref().and_then(|row| row.attempt_id.clone());
        let group_id = match self.github.resolve_runner_group(&self.identity).await {
            Ok(id) => id,
            Err(failure) => return self.access_blocked(None, attempt, &failure, now).await,
        };
        match self.github.lookup_scale_set(&self.identity, group_id).await {
            Ok(LookupOutcome::ExactlyOne(view)) => {
                if !self.view_compatible(&view, group_id) {
                    self.upsert_ownership(
                        (view.id > 0).then_some(view.id),
                        "AccessBlocked",
                        attempt,
                        now,
                    )
                    .await?;
                    return Ok(OwnershipOutcome::Blocked(ReasonCode::OwnershipConflict));
                }
                self.verify_inventory(view.id, now).await
            }
            Ok(LookupOutcome::Multiple) => {
                Ok(OwnershipOutcome::Blocked(ReasonCode::OwnershipConflict))
            }
            Ok(LookupOutcome::None) => self.create_owned_scale_set(group_id, attempt, now).await,
            Err(failure) => self.access_blocked(None, attempt, &failure, now).await,
        }
    }

    #[tracing::instrument(name = "shaula.github.scale_set_create", skip_all, fields(fleet_key = %self.config.fleet_key))]
    async fn create_owned_scale_set(
        &self,
        group_id: i64,
        previous_attempt: Option<String>,
        now: i64,
    ) -> CoreResult<OwnershipOutcome> {
        let attempt_id = previous_attempt.unwrap_or_else(shaula_core::auth::new_attempt_id);
        self.upsert_ownership(
            None,
            "ScaleSetCreateStarting",
            Some(attempt_id.clone()),
            now,
        )
        .await?;
        match self
            .github
            .create_scale_set(&self.identity, group_id, &self.fallback_labels())
            .await
        {
            Ok(EffectOutcome::Definite(view)) => {
                record_runner(MetricResult::Ok);
                if !self.view_compatible(&view, group_id) {
                    self.upsert_ownership(
                        (view.id > 0).then_some(view.id),
                        "AccessBlocked",
                        Some(attempt_id),
                        now,
                    )
                    .await?;
                    return Ok(OwnershipOutcome::Blocked(ReasonCode::OwnershipConflict));
                }
                self.upsert_ownership(Some(view.id), "Adopted", Some(attempt_id), now)
                    .await?;
                Ok(OwnershipOutcome::Ready)
            }
            // Uncertain requests may have reached GitHub. The next tick's
            // authoritative lookup classifies the persisted attempt.
            Ok(EffectOutcome::Uncertain { .. }) | Err(AccessFailure::RequestUncertain { .. }) => {
                record_runner(MetricResult::Degraded);
                Ok(OwnershipOutcome::Blocked(
                    ReasonCode::ScaleSetCreateUncertain,
                ))
            }
            Err(failure) => {
                record_runner(MetricResult::Failed);
                self.access_blocked(None, Some(attempt_id), &failure, now)
                    .await
            }
        }
    }

    pub(super) async fn verify_inventory(
        &self,
        scale_set_id: i64,
        now: i64,
    ) -> CoreResult<OwnershipOutcome> {
        let outcome = self.check_inventory(scale_set_id, now).await?;
        if matches!(outcome, OwnershipOutcome::Ready) {
            self.upsert_ownership(Some(scale_set_id), "Adopted", None, now)
                .await?;
        }
        Ok(outcome)
    }

    pub(super) async fn check_inventory(
        &self,
        scale_set_id: i64,
        now: i64,
    ) -> CoreResult<OwnershipOutcome> {
        let runners = match self.github.list_runners(scale_set_id).await {
            Ok(runners) => runners,
            Err(failure) => {
                return self
                    .access_blocked(Some(scale_set_id), None, &failure, now)
                    .await
            }
        };
        let generations = self
            .store
            .generations_for_fleet(&self.config.fleet_key)
            .await?;
        if runners.iter().any(|runner| {
            runner.scale_set_id != scale_set_id
                || !generations.iter().any(|generation| {
                    !generation.state.is_terminal()
                        && self.owns_generation(generation)
                        && generation.github_runner_id == Some(runner.id)
                        && generation.runner_name == runner.name
                })
        }) {
            self.upsert_ownership(Some(scale_set_id), "UnknownRemoteRunner", None, now)
                .await?;
            return Ok(OwnershipOutcome::Blocked(ReasonCode::UnknownRemoteRunner));
        }
        Ok(OwnershipOutcome::Ready)
    }
}
