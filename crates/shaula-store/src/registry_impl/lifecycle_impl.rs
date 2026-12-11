//! `LifecycleStore` port implementation.

use async_trait::async_trait;
use shaula_core::auth_context::ResolvedAuthContext;
use shaula_core::capacity::AssignedDemand;
use shaula_core::error::CoreResult;
use shaula_core::lifecycle::GenerationState;
use shaula_core::ports::PlanProvenance;
use shaula_core::registry::{
    FleetHeadGuard, FleetObservation, FleetRuntimeGuard, GenerationRecord, LifecycleStore,
    OperationInsert, OperationRow, PersistedSession, ScaleSetRow, SessionInstall,
};
use shaula_core::state_backend::AnchorOutcome;
use shaula_core::template_pool::PoolGenerationAdmission;

use super::core_err;
use super::lifecycle_support::{map_generation, map_operation_row};
use super::SqliteControlPlane;
use crate::scaleset_ownership_repo::map_scale_set_row;

#[async_trait]
impl LifecycleStore for SqliteControlPlane {
    async fn generation_admit_pool(
        &self,
        record: GenerationRecord,
        guard: &FleetRuntimeGuard,
    ) -> CoreResult<Option<PoolGenerationAdmission>> {
        self.generation_admit_pool_impl(record, guard).await
    }
    async fn generation_insert_guarded(
        &self,
        record: GenerationRecord,
        guard: &FleetRuntimeGuard,
    ) -> CoreResult<bool> {
        self.generation_insert_guarded_impl(record, guard).await
    }
    async fn operation_record_bootstrap_starting(
        &self,
        provenance: &PlanProvenance,
        now: i64,
    ) -> CoreResult<()> {
        self.record_bootstrap_starting_impl(provenance, now).await
    }
    async fn session_close_authorize(
        &self,
        fleet_key: &str,
        guard: &FleetRuntimeGuard,
    ) -> CoreResult<bool> {
        self.store
            .session_close_authorize(fleet_key, guard)
            .await
            .map_err(core_err)
    }
    async fn session_target_close_authorize(
        &self,
        fleet_key: &str,
        _target_key: &str,
        guard: &FleetRuntimeGuard,
    ) -> CoreResult<bool> {
        self.store
            .session_close_authorize(fleet_key, guard)
            .await
            .map_err(core_err)
    }
    async fn session_authorize(
        &self,
        fleet_key: &str,
        guard: &FleetRuntimeGuard,
        auth_context: &ResolvedAuthContext,
    ) -> CoreResult<bool> {
        self.session_authorize_impl(fleet_key, guard, auth_context)
            .await
    }
    async fn session_epoch(&self, fleet_key: &str) -> CoreResult<Option<i64>> {
        Ok(self
            .store
            .session_get(fleet_key)
            .await
            .map_err(core_err)?
            .map(|s| s.epoch))
    }
    async fn session_target_epoch(
        &self,
        fleet_key: &str,
        target_key: &str,
    ) -> CoreResult<Option<i64>> {
        Ok(self
            .store
            .session_target_get(fleet_key, target_key)
            .await
            .map_err(core_err)?
            .map(|s| s.epoch))
    }
    async fn session_install(
        &self,
        fleet_key: &str,
        install: &SessionInstall,
        now: i64,
    ) -> CoreResult<Option<i64>> {
        self.store
            .session_install(fleet_key, install, now)
            .await
            .map_err(core_err)
    }
    async fn session_get(&self, fleet_key: &str) -> CoreResult<Option<PersistedSession>> {
        self.store.session_handle(fleet_key).await.map_err(core_err)
    }
    async fn session_target_get(
        &self,
        fleet_key: &str,
        target_key: &str,
    ) -> CoreResult<Option<PersistedSession>> {
        self.store
            .session_target_handle(fleet_key, target_key)
            .await
            .map_err(core_err)
    }
    async fn session_list(&self, fleet_key: &str) -> CoreResult<Vec<(String, PersistedSession)>> {
        self.store.session_list(fleet_key).await.map_err(core_err)
    }
    async fn session_clear(
        &self,
        fleet_key: &str,
        expected_epoch: i64,
        now: i64,
    ) -> CoreResult<bool> {
        self.store
            .session_clear(fleet_key, expected_epoch, now)
            .await
            .map_err(core_err)
    }
    async fn session_target_clear(
        &self,
        fleet_key: &str,
        target_key: &str,
        expected_epoch: i64,
        now: i64,
    ) -> CoreResult<bool> {
        self.store
            .session_target_clear(fleet_key, target_key, expected_epoch, now)
            .await
            .map_err(core_err)
    }
    async fn demand_snapshot(
        &self,
        fleet_key: &str,
        total_assigned_jobs: i64,
        now: i64,
    ) -> CoreResult<()> {
        self.store
            .demand_snapshot(fleet_key, total_assigned_jobs, now)
            .await
            .map_err(core_err)
    }
    async fn target_demand_get(&self, fk: &str, tk: &str) -> CoreResult<AssignedDemand> {
        self.store.target_demand_get(fk, tk).await.map_err(core_err)
    }
    async fn target_demand_with_time(
        &self,
        fk: &str,
        tk: &str,
    ) -> CoreResult<Option<(i64, Option<i64>)>> {
        self.store
            .target_demand_with_time(fk, tk)
            .await
            .map_err(core_err)
    }
    async fn target_demand_clear(&self, fk: &str, tk: &str, now: i64) -> CoreResult<()> {
        self.store
            .target_demand_clear(fk, tk, now)
            .await
            .map_err(core_err)
    }
    async fn scale_set_get(&self, fleet_key: &str) -> CoreResult<Option<ScaleSetRow>> {
        Ok(self
            .store
            .scale_set_get(fleet_key)
            .await
            .map_err(core_err)?
            .map(map_scale_set_row))
    }
    async fn scale_set_target_get(
        &self,
        fleet_key: &str,
        target_key: &str,
    ) -> CoreResult<Option<ScaleSetRow>> {
        Ok(self
            .store
            .scale_set_target_get(fleet_key, target_key)
            .await
            .map_err(core_err)?
            .map(map_scale_set_row))
    }
    async fn scale_set_list(&self, fleet_key: &str) -> CoreResult<Vec<ScaleSetRow>> {
        Ok(self
            .store
            .scale_set_list(fleet_key)
            .await
            .map_err(core_err)?
            .into_iter()
            .map(map_scale_set_row)
            .collect())
    }
    async fn scale_set_upsert(&self, row: ScaleSetRow) -> CoreResult<()> {
        self.store.scale_set_upsert(row).await.map_err(core_err)
    }
    async fn generation_insert(&self, record: GenerationRecord) -> CoreResult<()> {
        self.store.generation_insert(record).await.map_err(core_err)
    }
    async fn generation_get(&self, id: &str) -> CoreResult<Option<GenerationRecord>> {
        Ok(self
            .store
            .generation_get(id)
            .await
            .map_err(core_err)?
            .map(map_generation))
    }
    async fn generations_for_fleet(&self, fleet_key: &str) -> CoreResult<Vec<GenerationRecord>> {
        Ok(self
            .store
            .generations_for_fleet(fleet_key)
            .await
            .map_err(core_err)?
            .into_iter()
            .map(map_generation)
            .collect())
    }
    async fn generation_advance(
        &self,
        id: &str,
        next: GenerationState,
        now: i64,
    ) -> CoreResult<()> {
        self.generation_advance_impl(id, next, now).await
    }
    async fn generation_set_github_runner(
        &self,
        id: &str,
        runner_id: i64,
        now: i64,
    ) -> CoreResult<()> {
        self.store
            .generation_set_jit(id, "JITReady", Some(runner_id), now)
            .await
            .map_err(core_err)
    }
    async fn generation_set_forgejo_runner(
        &self,
        id: &str,
        runner_id: i64,
        runner_uuid: &str,
        now: i64,
    ) -> CoreResult<()> {
        self.store
            .generation_set_forgejo_runner(id, runner_id, runner_uuid, now)
            .await
            .map_err(core_err)
    }
    async fn generation_forgejo_runner(&self, id: &str) -> CoreResult<Option<(i64, String)>> {
        self.store
            .generation_forgejo_runner(id)
            .await
            .map_err(core_err)
    }
    async fn generation_set_jit_phase(&self, id: &str, phase: &str, now: i64) -> CoreResult<()> {
        self.store
            .generation_set_jit(id, phase, None, now)
            .await
            .map_err(core_err)
    }
    async fn operation_insert(&self, insert: OperationInsert) -> CoreResult<()> {
        self.store.operation_insert(insert).await.map_err(core_err)
    }
    async fn generation_set_result(
        &self,
        id: &str,
        result_json: &str,
        digest: &str,
        now: i64,
    ) -> CoreResult<()> {
        self.store
            .generation_set_result(id, result_json, digest, now)
            .await
            .map_err(core_err)
    }
    async fn operation_record_apply_starting(
        &self,
        provenance: &PlanProvenance,
        saved_plan_path: &str,
        now: i64,
    ) -> CoreResult<()> {
        self.record_apply_starting_impl(provenance, saved_plan_path, now)
            .await
    }
    async fn generation_state_identity(&self, id: &str) -> CoreResult<Option<(String, u64)>> {
        self.state_identity_impl(id).await
    }
    async fn generation_anchor_failed_create(&self, id: &str) -> CoreResult<AnchorOutcome> {
        self.anchor_failed_create_impl(id).await
    }
    async fn generation_anchor_reconciled_create(
        &self,
        id: &str,
        lineage: &str,
        serial: u64,
        empty: bool,
    ) -> CoreResult<bool> {
        self.anchor_reconciled_create_impl(id, lineage, serial, empty)
            .await
    }
    async fn generation_destroy_attempted(&self, id: &str) -> CoreResult<bool> {
        self.store
            .generation_destroy_attempted(id)
            .await
            .map_err(core_err)
    }
    async fn operation_original_provenance(
        &self,
        generation_id: &str,
    ) -> CoreResult<Option<PlanProvenance>> {
        self.operation_original_provenance_impl(generation_id).await
    }
    async fn operation_update_state(&self, id: &str, state: &str, now: i64) -> CoreResult<()> {
        self.store
            .operation_update_state(id, state, now)
            .await
            .map_err(core_err)
    }
    async fn operations_open_for_generation(
        &self,
        generation_id: &str,
    ) -> CoreResult<Vec<OperationRow>> {
        Ok(self
            .store
            .operations_open_for_generation(generation_id)
            .await
            .map_err(core_err)?
            .into_iter()
            .map(map_operation_row)
            .collect())
    }
    async fn fleet_set_observed(
        &self,
        key: &str,
        observation: &FleetObservation,
        now: i64,
    ) -> CoreResult<bool> {
        self.store
            .fleet_set_observed(key, observation, now)
            .await
            .map_err(core_err)
    }
    async fn fleet_set_tombstone(&self, key: &str, now: i64) -> CoreResult<()> {
        self.store
            .fleet_set_tombstone(key, now)
            .await
            .map_err(core_err)
    }
    async fn change_update(
        &self,
        id: &str,
        state: &str,
        reason: Option<&str>,
        next_retry_at: Option<i64>,
        now: i64,
    ) -> CoreResult<()> {
        self.store
            .change_update(id, state, reason, next_retry_at, now)
            .await
            .map_err(core_err)
    }
    async fn profile_change_update(
        &self,
        id: &str,
        state: &str,
        reason: Option<&str>,
        next_retry_at: Option<i64>,
        now: i64,
    ) -> CoreResult<()> {
        self.store
            .profile_change_update(id, state, reason, next_retry_at, now)
            .await
            .map_err(core_err)
    }
    async fn fleet_head_guard(&self, fleet_key: &str) -> CoreResult<Option<FleetHeadGuard>> {
        self.store
            .fleet_head_guard(fleet_key)
            .await
            .map_err(core_err)
    }
}
