//! Per-target and fleet-aggregate demand persistence.

use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::ActiveValue::Set;
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use shaula_core::capacity::AssignedDemand;
use shaula_core::registry::SessionEffectContext;

use crate::entities::fleet::fleet_auth_handoffs;
use crate::entities::lifecycle::{fleet_demand, fleet_target_demand};
use crate::store::{Store, StoreResult};

impl Store {
    pub(crate) async fn target_demand_upsert_tx<C: ConnectionTrait>(
        conn: &C,
        fleet_key: &str,
        target_key: &str,
        total_assigned_jobs: i64,
        now: i64,
    ) -> StoreResult<()> {
        if !target_key.is_empty() {
            fleet_target_demand::Entity::delete_by_id((fleet_key.to_string(), String::new()))
                .exec(conn)
                .await?;
        }
        fleet_target_demand::Entity::insert(fleet_target_demand::ActiveModel {
            fleet_key: Set(fleet_key.to_string()),
            target_key: Set(target_key.to_string()),
            total_assigned_jobs: Set(total_assigned_jobs),
            updated_at: Set(now),
        })
        .on_conflict(
            OnConflict::columns([
                fleet_target_demand::Column::FleetKey,
                fleet_target_demand::Column::TargetKey,
            ])
            .update_columns([
                fleet_target_demand::Column::TotalAssignedJobs,
                fleet_target_demand::Column::UpdatedAt,
            ])
            .to_owned(),
        )
        .exec_without_returning(conn)
        .await?;
        Self::recompute_fleet_demand_tx(conn, fleet_key, now).await
    }

    pub(crate) async fn recompute_fleet_demand_tx<C: ConnectionTrait>(
        conn: &C,
        fleet_key: &str,
        now: i64,
    ) -> StoreResult<()> {
        let cleanup_targets: std::collections::HashSet<String> =
            fleet_auth_handoffs::Entity::find()
                .filter(fleet_auth_handoffs::Column::FleetKey.eq(fleet_key))
                .filter(fleet_auth_handoffs::Column::CleanupOnly.eq(true))
                .all(conn)
                .await?
                .into_iter()
                .map(|h| h.target_key)
                .collect();
        let rows = fleet_target_demand::Entity::find()
            .filter(fleet_target_demand::Column::FleetKey.eq(fleet_key))
            .all(conn)
            .await?;
        let mut total = 0_i64;
        let mut updated_at = now;
        for row in rows {
            if cleanup_targets.contains(&row.target_key) {
                continue;
            }
            total = total.saturating_add(row.total_assigned_jobs.max(0));
            updated_at = updated_at.max(row.updated_at);
        }
        Self::demand_snapshot_tx(conn, fleet_key, total, updated_at).await
    }

    pub(crate) async fn target_demand_delete_tx<C: ConnectionTrait>(
        conn: &C,
        fleet_key: &str,
        target_key: &str,
        now: i64,
    ) -> StoreResult<()> {
        let deleted = fleet_target_demand::Entity::delete_by_id((
            fleet_key.to_string(),
            target_key.to_string(),
        ))
        .exec(conn)
        .await?
        .rows_affected;
        let has_aggregate = fleet_demand::Entity::find_by_id(fleet_key.to_string())
            .one(conn)
            .await?
            .is_some();
        if deleted > 0 || has_aggregate {
            Self::recompute_fleet_demand_tx(conn, fleet_key, now).await?;
        }
        Ok(())
    }

    pub(crate) async fn target_demand_clear(
        &self,
        fleet_key: &str,
        target_key: &str,
        now: i64,
    ) -> StoreResult<()> {
        let tx = self.begin().await?;
        Self::target_demand_delete_tx(&tx, fleet_key, target_key, now).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn target_demand_with_time(
        &self,
        fleet_key: &str,
        target_key: &str,
    ) -> StoreResult<Option<(i64, Option<i64>)>> {
        if let Some(row) =
            fleet_target_demand::Entity::find_by_id((fleet_key.to_string(), target_key.to_string()))
                .one(self.connection())
                .await?
        {
            return Ok(Some((row.total_assigned_jobs, Some(row.updated_at))));
        }
        let any_target_rows = fleet_target_demand::Entity::find()
            .filter(fleet_target_demand::Column::FleetKey.eq(fleet_key))
            .one(self.connection())
            .await?
            .is_some();
        if !any_target_rows {
            if let Some(legacy) = self.demand_get(fleet_key).await? {
                return Ok(Some((legacy.total_assigned_jobs, Some(legacy.updated_at))));
            }
        }
        Ok(None)
    }

    pub(crate) async fn target_demand_get(
        &self,
        fleet_key: &str,
        target_key: &str,
    ) -> StoreResult<AssignedDemand> {
        Ok(AssignedDemand {
            total_assigned_jobs: self
                .target_demand_with_time(fleet_key, target_key)
                .await?
                .map(|(demand, _)| demand)
                .unwrap_or(0),
        })
    }

    pub(crate) async fn listener_demand_confirmed(
        &self,
        fleet: &str,
        context: &SessionEffectContext,
        now: i64,
    ) -> StoreResult<bool> {
        let tx = self.begin().await?;
        if !self
            .listener_context_current_tx(&tx, fleet, context)
            .await?
        {
            return Ok(false);
        }
        let target_key = context.auth_context.target.target_key();
        let touched_target = fleet_target_demand::Entity::update_many()
            .col_expr(fleet_target_demand::Column::UpdatedAt, Expr::value(now))
            .filter(fleet_target_demand::Column::FleetKey.eq(fleet))
            .filter(fleet_target_demand::Column::TargetKey.is_in([target_key.as_str(), ""]))
            .filter(fleet_target_demand::Column::UpdatedAt.lt(now))
            .exec(&tx)
            .await?
            .rows_affected;
        let touched_fleet = fleet_demand::Entity::update_many()
            .col_expr(fleet_demand::Column::UpdatedAt, Expr::value(now))
            .filter(fleet_demand::Column::FleetKey.eq(fleet))
            .filter(fleet_demand::Column::UpdatedAt.lt(now))
            .exec(&tx)
            .await?
            .rows_affected;
        tx.commit().await?;
        Ok((touched_target + touched_fleet) > 0)
    }
}
