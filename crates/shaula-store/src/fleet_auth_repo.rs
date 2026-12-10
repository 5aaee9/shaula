//! Fleet auth-handoff persistence, split to keep the host file within
//! the 400-line limit (AGENTS.md).

use sea_orm::ActiveValue::Set;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder,
};

use crate::entities::fleet::fleet_auth_handoffs;
use crate::store::{Store, StoreResult};

impl Store {
    // ---- Auth handoff state ----

    pub(crate) async fn handoff_row_on<C: ConnectionTrait>(
        conn: &C,
        key: &str,
        target_key: &str,
    ) -> StoreResult<Option<fleet_auth_handoffs::Model>> {
        if !target_key.is_empty() {
            if let Some(found) =
                fleet_auth_handoffs::Entity::find_by_id((key.to_string(), target_key.to_string()))
                    .one(conn)
                    .await?
            {
                return Ok(Some(found));
            }
            return Ok(
                fleet_auth_handoffs::Entity::find_by_id((key.to_string(), String::new()))
                    .one(conn)
                    .await?,
            );
        }
        Ok(fleet_auth_handoffs::Entity::find()
            .filter(fleet_auth_handoffs::Column::FleetKey.eq(key))
            .order_by_asc(fleet_auth_handoffs::Column::CleanupOnly)
            .order_by_desc(fleet_auth_handoffs::Column::TargetKey)
            .one(conn)
            .await?)
    }

    pub(crate) async fn handoff_target_get(
        &self,
        key: &str,
        target_key: &str,
    ) -> StoreResult<Option<fleet_auth_handoffs::Model>> {
        Self::handoff_row_on(self.connection(), key, target_key).await
    }

    pub(crate) async fn handoff_get(
        &self,
        key: &str,
    ) -> StoreResult<Option<fleet_auth_handoffs::Model>> {
        self.handoff_target_get(key, "").await
    }

    pub(crate) async fn handoff_list(
        &self,
        key: &str,
    ) -> StoreResult<Vec<fleet_auth_handoffs::Model>> {
        Ok(fleet_auth_handoffs::Entity::find()
            .filter(fleet_auth_handoffs::Column::FleetKey.eq(key))
            .order_by_asc(fleet_auth_handoffs::Column::TargetKey)
            .all(self.connection())
            .await?)
    }

    pub(crate) async fn handoff_target_set_desired(
        &self,
        tx: &DatabaseTransaction,
        key: &str,
        target_key: &str,
        profile_key: &str,
        revision: i64,
    ) -> StoreResult<()> {
        let mut existing =
            fleet_auth_handoffs::Entity::find_by_id((key.to_string(), target_key.to_string()))
                .one(tx)
                .await?;
        let mut migrate_blank = false;
        if existing.is_none() && !target_key.is_empty() {
            if let Some(blank) =
                fleet_auth_handoffs::Entity::find_by_id((key.to_string(), String::new()))
                    .one(tx)
                    .await?
            {
                existing = Some(blank);
                migrate_blank = true;
            }
        }
        match existing {
            Some(row) if !migrate_blank => {
                let mut updated: fleet_auth_handoffs::ActiveModel = row.into();
                updated.desired_profile_key = Set(profile_key.to_string());
                updated.desired_revision = Set(revision);
                updated.state = Set("Pending".to_string());
                updated.cleanup_only = Set(false);
                updated.reason = Set(None);
                fleet_auth_handoffs::Entity::update(updated)
                    .exec(tx)
                    .await?;
            }
            Some(blank) => {
                fleet_auth_handoffs::Entity::delete_by_id((key.to_string(), String::new()))
                    .exec(tx)
                    .await?;
                let row = fleet_auth_handoffs::ActiveModel {
                    fleet_key: Set(key.to_string()),
                    target_key: Set(target_key.to_string()),
                    desired_profile_key: Set(profile_key.to_string()),
                    desired_revision: Set(revision),
                    observed_profile_key: Set(blank.observed_profile_key),
                    observed_revision: Set(blank.observed_revision),
                    state: Set("Pending".to_string()),
                    cleanup_only: Set(false),
                    attempts: Set(blank.attempts),
                    next_retry_at: Set(blank.next_retry_at),
                    lease_owner: Set(blank.lease_owner),
                    lease_expires_at: Set(blank.lease_expires_at),
                    reason: Set(None),
                };
                fleet_auth_handoffs::Entity::insert(row).exec(tx).await?;
            }
            None => {
                let row = fleet_auth_handoffs::ActiveModel {
                    fleet_key: Set(key.to_string()),
                    target_key: Set(target_key.to_string()),
                    desired_profile_key: Set(profile_key.to_string()),
                    desired_revision: Set(revision),
                    observed_profile_key: Set(None),
                    observed_revision: Set(None),
                    state: Set("Pending".to_string()),
                    cleanup_only: Set(false),
                    attempts: Set(0),
                    next_retry_at: Set(None),
                    lease_owner: Set(None),
                    lease_expires_at: Set(None),
                    reason: Set(None),
                };
                fleet_auth_handoffs::Entity::insert(row).exec(tx).await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn handoff_set_desired(
        &self,
        tx: &DatabaseTransaction,
        key: &str,
        profile_key: &str,
        revision: i64,
    ) -> StoreResult<()> {
        let rows = fleet_auth_handoffs::Entity::find()
            .filter(fleet_auth_handoffs::Column::FleetKey.eq(key))
            .all(tx)
            .await?;
        if rows.is_empty() {
            return self
                .handoff_target_set_desired(tx, key, "", profile_key, revision)
                .await;
        }
        for row in rows {
            let cleanup = row.cleanup_only;
            let mut updated: fleet_auth_handoffs::ActiveModel = row.into();
            updated.desired_profile_key = Set(profile_key.to_string());
            updated.desired_revision = Set(revision);
            updated.state = Set("Pending".to_string());
            updated.cleanup_only = Set(cleanup);
            updated.reason = Set(None);
            fleet_auth_handoffs::Entity::update(updated)
                .exec(tx)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn handoff_target_retarget_desired(
        &self,
        tx: &DatabaseTransaction,
        key: &str,
        target_key: &str,
        profile_key: &str,
        revision: i64,
    ) -> StoreResult<()> {
        let Some(row) =
            fleet_auth_handoffs::Entity::find_by_id((key.to_string(), target_key.to_string()))
                .one(tx)
                .await?
        else {
            return Ok(());
        };
        if row.desired_profile_key == profile_key && row.desired_revision == revision {
            return Ok(());
        }
        let mut updated: fleet_auth_handoffs::ActiveModel = row.into();
        updated.desired_profile_key = Set(profile_key.to_string());
        updated.desired_revision = Set(revision);
        updated.state = Set("Pending".to_string());
        updated.reason = Set(None);
        updated.next_retry_at = Set(None);
        fleet_auth_handoffs::Entity::update(updated)
            .exec(tx)
            .await?;
        Ok(())
    }

    pub(crate) async fn handoff_set_cleanup_only(
        &self,
        tx: &DatabaseTransaction,
        key: &str,
    ) -> StoreResult<()> {
        let rows = fleet_auth_handoffs::Entity::find()
            .filter(fleet_auth_handoffs::Column::FleetKey.eq(key))
            .all(tx)
            .await?;
        for row in rows {
            let mut updated: fleet_auth_handoffs::ActiveModel = row.into();
            updated.cleanup_only = Set(true);
            fleet_auth_handoffs::Entity::update(updated)
                .exec(tx)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn handoff_target_mark_blocked(
        &self,
        key: &str,
        target_key: &str,
        authority: &(String, i64),
        expectation: &shaula_core::registry::AuthHandoffExpectation,
        reason: &str,
        next_retry_at: i64,
    ) -> StoreResult<bool> {
        use crate::entities::fleet::fleets;
        let inferred = if !target_key.is_empty() {
            target_key.to_string()
        } else {
            expectation
                .desired_context_json
                .as_deref()
                .and_then(|j| {
                    serde_json::from_str::<shaula_core::auth_context::ResolvedAuthContext>(j).ok()
                })
                .map(|c| c.target.target_key())
                .unwrap_or_default()
        };
        let tx = self.begin().await?;
        let Some(fleet) = fleets::Entity::find_by_id(key.to_string()).one(&tx).await? else {
            return Ok(false);
        };
        if fleet.mutation_fence != expectation.mutation_fence {
            return Ok(false);
        }
        let Some(handoff) = Self::handoff_row_on(&tx, key, &inferred).await? else {
            return Ok(false);
        };
        if handoff.desired_profile_key != authority.0 || handoff.desired_revision != authority.1 {
            return Ok(false);
        }
        let lookup_tk = if !inferred.is_empty() {
            inferred.as_str()
        } else {
            handoff.target_key.as_str()
        };
        let actual_desired = Self::context_row_on(&tx, key, lookup_tk)
            .await?
            .and_then(|c| c.desired_context_json);
        if actual_desired != expectation.desired_context_json {
            return Ok(false);
        }
        let attempts = handoff.attempts + 1;
        let mut updated: fleet_auth_handoffs::ActiveModel = handoff.into();
        updated.state = Set("Blocked".to_string());
        updated.reason = Set(Some(reason.to_string()));
        updated.next_retry_at = Set(Some(next_retry_at));
        updated.attempts = Set(attempts);
        fleet_auth_handoffs::Entity::update(updated)
            .exec(&tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub(crate) async fn handoff_mark_blocked(
        &self,
        key: &str,
        authority: &(String, i64),
        expectation: &shaula_core::registry::AuthHandoffExpectation,
        reason: &str,
        next_retry_at: i64,
    ) -> StoreResult<bool> {
        self.handoff_target_mark_blocked(key, "", authority, expectation, reason, next_retry_at)
            .await
    }

    /// Prunes a `cleanup_only` removed-target handoff/context once that
    /// target has no active session, no open acquisitions and no live
    /// generations/operations.
    pub(crate) async fn handoff_target_delete_cleanup(
        &self,
        fleet_key: &str,
        target_key: &str,
    ) -> StoreResult<bool> {
        use crate::entities::{
            auth::{fleet_auth_contexts, fleet_session_auth},
            lifecycle::{
                fleet_sessions, fleet_target_demand, runner_generations, runner_operations,
            },
            listener::listener_acquisitions,
        };
        use crate::query_ext::{col, probe, same};
        use crate::runtime_guards::session_active;
        use sea_orm::sea_query::Expr;
        if target_key.is_empty() {
            return Ok(false);
        }
        let tx = self.begin().await?;
        let Some(handoff) = fleet_auth_handoffs::Entity::find_by_id((
            fleet_key.to_string(),
            target_key.to_string(),
        ))
        .one(&tx)
        .await?
        else {
            return Ok(false);
        };
        if !handoff.cleanup_only || handoff.lease_owner.is_some() {
            return Ok(false);
        }
        if fleet_sessions::Entity::find_by_id((fleet_key.to_string(), target_key.to_string()))
            .one(&tx)
            .await?
            .is_some_and(|s| session_active(&s))
        {
            return Ok(false);
        }
        if fleet_session_auth::Entity::find_by_id((fleet_key.to_string(), target_key.to_string()))
            .one(&tx)
            .await?
            .is_some()
        {
            return Ok(false);
        }
        if listener_acquisitions::Entity::find()
            .filter(listener_acquisitions::Column::FleetKey.eq(fleet_key))
            .filter(listener_acquisitions::Column::TargetKey.eq(target_key))
            .filter(listener_acquisitions::Column::State.is_in([
                "Pending",
                "AcquireStarting",
                "Uncertain",
            ]))
            .one(&tx)
            .await?
            .is_some()
        {
            return Ok(false);
        }
        let open_op = probe(runner_operations::Entity)
            .and_where(same(
                runner_operations::Column::GenerationId,
                runner_generations::Column::Id,
            ))
            .and_where(
                col(runner_operations::Column::State)
                    .is_in(crate::lifecycle_repo::OPEN_OPERATION_STATES),
            )
            .to_owned();
        let live_gen = runner_generations::Entity::find()
            .filter(runner_generations::Column::FleetKey.eq(fleet_key))
            .filter(runner_generations::Column::TargetKey.eq(target_key))
            .filter(
                col(runner_generations::Column::State)
                    .ne("Destroyed")
                    .or(Expr::exists(open_op)),
            )
            .one(&tx)
            .await?;
        if live_gen.is_some() {
            return Ok(false);
        }
        fleet_auth_handoffs::Entity::delete_by_id((fleet_key.to_string(), target_key.to_string()))
            .exec(&tx)
            .await?;
        fleet_auth_contexts::Entity::delete_by_id((fleet_key.to_string(), target_key.to_string()))
            .exec(&tx)
            .await?;
        fleet_target_demand::Entity::delete_by_id((fleet_key.to_string(), target_key.to_string()))
            .exec(&tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }
}
