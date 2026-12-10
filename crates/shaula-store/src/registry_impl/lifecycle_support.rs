//! Mapping and fence helpers shared by the lifecycle and fleet commit
//! paths, split from `lifecycle_impl.rs` to keep every file within the
//! 400-line limit (AGENTS.md).

use shaula_core::registry::{MutationError, MutationFacts};

impl super::SqliteControlPlane {
    pub(super) async fn record_apply_starting_impl(
        &self,
        provenance: &shaula_core::ports::PlanProvenance,
        saved_plan_path: &str,
        now: i64,
    ) -> shaula_core::error::CoreResult<()> {
        use super::core_err;
        use shaula_core::error::{CoreError, ReasonCode};
        // The fence and durable record share one transaction; a stale Create
        // cannot become spawn-eligible after a newer PUT or DELETE.
        let tx = self.store.begin().await.map_err(core_err)?;
        let kind = match provenance.intent {
            shaula_core::plan::PlanIntent::Create => "Create",
            shaula_core::plan::PlanIntent::Destroy => "Destroy",
        };
        let provenance_json = serde_json::to_string(provenance).map_err(|e| {
            CoreError::new(
                ReasonCode::Internal,
                format!("apply provenance serialize failed: {e}"),
            )
        })?;
        let insert = shaula_core::registry::OperationInsert {
            id: provenance.attempt_id.clone(),
            generation_id: provenance.generation_id.clone(),
            kind: kind.to_string(),
            state: "ApplyStarting".to_string(),
            provenance_json: Some(provenance_json),
            saved_plan_path: Some(saved_plan_path.to_string()),
            saved_plan_digest: Some(provenance.saved_plan_digest.clone()),
            now,
        };
        match self
            .store
            .operation_apply_starting_tx(&tx, insert)
            .await
            .map_err(core_err)?
        {
            Ok(()) => {
                crate::http_state::SqliteStateBackend::worker_effect_on(&tx, provenance)
                    .await
                    .map_err(super::worker_error)?;
                tx.commit().await.map_err(|e| {
                    CoreError::new(
                        ReasonCode::StorageUnavailable,
                        format!("apply-start transaction commit failed: {e}"),
                    )
                })?;
                Ok(())
            }
            Err(summary) => Err(CoreError::new(ReasonCode::OwnershipConflict, summary)),
        }
    }

    pub(super) async fn generations_occupancy_impl(
        &self,
        fleet_key: &str,
    ) -> shaula_core::error::CoreResult<i64> {
        Ok(self.capacity_counters_impl(fleet_key).await?.1)
    }

    pub(super) async fn capacity_counters_impl(
        &self,
        fleet_key: &str,
    ) -> shaula_core::error::CoreResult<(i64, i64)> {
        let counts = crate::generation_counts::fleet_counts(self.store.connection(), fleet_key)
            .await
            .map_err(super::core_err)?;
        Ok((counts.effective, counts.occupancy))
    }
}

pub(crate) fn map_generation(
    g: crate::entities::lifecycle::runner_generations::Model,
) -> shaula_core::registry::GenerationRecord {
    shaula_core::registry::GenerationRecord {
        id: g.id,
        fleet_key: g.fleet_key,
        target_key: g.target_key,
        runner_name: g.runner_name,
        generation_name: g.generation_name,
        fleet_revision: g.fleet_revision,
        template_profile_key: g.template_profile_key,
        template_revision: g.template_revision,
        template_artifact_digest: g.template_artifact_digest,
        attestation_id: g.attestation_id,
        inputs_digest: g.inputs_digest,
        state: shaula_core::lifecycle::GenerationState::from_str_repr(&g.state)
            .unwrap_or(shaula_core::lifecycle::GenerationState::Quarantined),
        github_runner_id: g.github_runner_id,
        pool_member_key: g.pool_member_key,
        workspace_path: g.workspace_path,
        created_at: g.created_at,
        updated_at: g.updated_at,
    }
}

/// Maps a lost mutation-fence race onto the HTTP status contract:
/// decommissioning fleets map to Gone, stale revisions to 412.
pub(crate) fn fence_conflict(
    facts: &MutationFacts,
    error: &crate::store::StoreError,
) -> MutationError {
    let summary = error.to_string();
    if summary.contains(":decommissioning") && facts.change.kind != "Decommission" {
        return MutationError::Gone {
            tombstone: facts.resource_key.clone(),
        };
    }
    MutationError::PreconditionFailed {
        current: (facts.incarnation.clone(), facts.revision.saturating_sub(1)),
    }
}

use crate::entities::shared::idempotency_records;
use crate::store::Store;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

impl Store {
    pub(crate) async fn idempotency_find_by_key(
        &self,
        principal: Option<&str>,
        operation: Option<&str>,
        resource_kind: &str,
        resource_key: &str,
        idempotency_key: &str,
    ) -> crate::store::StoreResult<Option<idempotency_records::Model>> {
        let mut query = idempotency_records::Entity::find();
        if let Some(operation) = operation {
            query = query.filter(idempotency_records::Column::Operation.eq(operation));
        }
        query
            .filter(match principal {
                Some(value) => idempotency_records::Column::Principal.eq(value),
                None => idempotency_records::Column::Principal.is_null(),
            })
            .filter(idempotency_records::Column::ResourceKind.eq(resource_kind))
            .filter(idempotency_records::Column::ResourceKey.eq(resource_key))
            .filter(idempotency_records::Column::IdempotencyKey.eq(idempotency_key))
            .one(self.connection())
            .await
            .map_err(crate::store::StoreError::from)
    }
}

impl super::SqliteControlPlane {
    /// A cleanup-only Worker's recovered state identity first, then the
    /// retained Create identity (spec 0004 §5, §5.7).
    pub(super) async fn state_identity_impl(
        &self,
        id: &str,
    ) -> shaula_core::error::CoreResult<Option<(String, u64)>> {
        if let Some(identity) = crate::http_state::SqliteStateBackend::new(self.store.clone())
            .recovered_state_identity(id)
            .await
            .map_err(super::worker_error)?
        {
            return Ok(Some(identity));
        }
        self.store
            .generation_state_identity(id)
            .await
            .map_err(super::core_err)
    }

    pub(super) async fn anchor_failed_create_impl(
        &self,
        id: &str,
    ) -> shaula_core::error::CoreResult<shaula_core::state_backend::AnchorOutcome> {
        crate::http_state::SqliteStateBackend::new(self.store.clone())
            .anchor_failed_create(id)
            .await
            .map_err(super::worker_error)
    }

    pub(super) async fn anchor_reconciled_create_impl(
        &self,
        id: &str,
        lineage: &str,
        serial: u64,
        empty: bool,
    ) -> shaula_core::error::CoreResult<bool> {
        crate::http_state::SqliteStateBackend::new(self.store.clone())
            .anchor_reconciled(id, lineage, serial, empty)
            .await
            .map_err(super::worker_error)
    }

    pub(super) async fn operation_original_provenance_impl(
        &self,
        generation_id: &str,
    ) -> shaula_core::error::CoreResult<Option<shaula_core::ports::PlanProvenance>> {
        self.store
            .operation_provenance_get(generation_id, "Create")
            .await
            .map_err(super::core_err)?
            .map(|json| {
                serde_json::from_str(&json).map_err(|e| {
                    shaula_core::error::CoreError::new(
                        shaula_core::error::ReasonCode::StorageUnavailable,
                        format!("stored provenance unreadable: {e}"),
                    )
                })
            })
            .transpose()
    }
}

pub(super) fn map_operation_row(
    op: crate::entities::lifecycle::runner_operations::Model,
) -> shaula_core::registry::OperationRow {
    shaula_core::registry::OperationRow {
        id: op.id,
        generation_id: op.generation_id,
        kind: op.kind,
        state: op.state,
        attempts: op.attempts,
        saved_plan_digest: op.saved_plan_digest,
    }
}

impl super::SqliteControlPlane {
    pub(super) async fn record_bootstrap_starting_impl(
        &self,
        provenance: &shaula_core::ports::PlanProvenance,
        now: i64,
    ) -> shaula_core::error::CoreResult<()> {
        if self
            .store
            .operation_bootstrap_starting(provenance, now)
            .await
            .map_err(super::core_err)?
        {
            Ok(())
        } else {
            Err(shaula_core::error::CoreError::new(
                shaula_core::error::ReasonCode::OwnershipConflict,
                "container bootstrap already consumed or Create authority changed",
            ))
        }
    }

    pub(super) async fn session_authorize_impl(
        &self,
        fleet_key: &str,
        guard: &shaula_core::registry::FleetRuntimeGuard,
        auth_context: &shaula_core::auth_context::ResolvedAuthContext,
    ) -> shaula_core::error::CoreResult<bool> {
        let tx = self.store.begin().await.map_err(super::core_err)?;
        let result = self
            .store
            .runtime_auth_guard_tx(&tx, fleet_key, guard, auth_context)
            .await
            .map_err(super::core_err)?;
        tx.commit().await.map_err(|e| super::core_err(e.into()))?;
        Ok(result)
    }

    pub(super) async fn generation_advance_impl(
        &self,
        id: &str,
        next: shaula_core::lifecycle::GenerationState,
        now: i64,
    ) -> shaula_core::error::CoreResult<()> {
        if next == shaula_core::lifecycle::GenerationState::Destroyed
            && self.complete_worker_generation(id, now).await?
        {
            return Ok(());
        }
        self.store
            .generation_advance(id, next, None, now)
            .await
            .map_err(super::core_err)?;
        Ok(())
    }

    pub(super) async fn prune_drained_target_cleanups(&self) -> shaula_core::error::CoreResult<()> {
        use crate::entities::fleet::{fleet_auth_handoffs, fleets};
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let cleanups = fleet_auth_handoffs::Entity::find()
            .filter(fleet_auth_handoffs::Column::CleanupOnly.eq(true))
            .all(self.store.connection())
            .await
            .map_err(|e| super::core_err(e.into()))?;
        for row in cleanups {
            let active_fleet = fleets::Entity::find_by_id(row.fleet_key.clone())
                .one(self.store.connection())
                .await
                .map_err(|e| super::core_err(e.into()))?
                .is_some_and(|f| !f.deletion_marker && !f.tombstone);
            if active_fleet {
                self.store
                    .handoff_target_delete_cleanup(&row.fleet_key, &row.target_key)
                    .await
                    .map_err(super::core_err)?;
            }
        }
        Ok(())
    }
}
