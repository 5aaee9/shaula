//! Target-scoped listener session reads and epoch clearing.

use sea_orm::ActiveValue::Set;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder,
};
use shaula_core::registry::PersistedSession;

use crate::entities::auth::fleet_session_auth;
use crate::entities::lifecycle::{fleet_demand, fleet_sessions, fleet_target_demand};
use crate::runtime_guards::session_active;
use crate::store::{Store, StoreError, StoreResult};

impl Store {
    pub(crate) async fn session_row_on<C: ConnectionTrait>(
        conn: &C,
        fleet_key: &str,
        target_key: &str,
    ) -> StoreResult<Option<fleet_sessions::Model>> {
        if !target_key.is_empty() {
            if let Some(found) =
                fleet_sessions::Entity::find_by_id((fleet_key.to_string(), target_key.to_string()))
                    .one(conn)
                    .await?
            {
                return Ok(Some(found));
            }
            return Ok(
                fleet_sessions::Entity::find_by_id((fleet_key.to_string(), String::new()))
                    .one(conn)
                    .await?,
            );
        }
        let rows = fleet_sessions::Entity::find()
            .filter(fleet_sessions::Column::FleetKey.eq(fleet_key))
            .order_by_desc(fleet_sessions::Column::TargetKey)
            .all(conn)
            .await?;
        if let Some(active) = rows.iter().find(|r| session_active(r)).cloned() {
            return Ok(Some(active));
        }
        Ok(rows.into_iter().next())
    }

    pub(crate) async fn session_target_get(
        &self,
        fleet_key: &str,
        target_key: &str,
    ) -> StoreResult<Option<fleet_sessions::Model>> {
        Self::session_row_on(self.connection(), fleet_key, target_key).await
    }

    pub(crate) async fn session_get(
        &self,
        fleet_key: &str,
    ) -> StoreResult<Option<fleet_sessions::Model>> {
        self.session_target_get(fleet_key, "").await
    }

    async fn hydrate_persisted_session(
        &self,
        tx: &DatabaseTransaction,
        fleet_key: &str,
        row: fleet_sessions::Model,
    ) -> StoreResult<PersistedSession> {
        let auth_context = self
            .session_target_auth_context_tx(tx, fleet_key, &row.target_key)
            .await?
            .ok_or_else(|| {
                StoreError::Corrupt("active session exact auth context missing".into())
            })?;
        let target_demand = fleet_target_demand::Entity::find_by_id((
            fleet_key.to_string(),
            row.target_key.clone(),
        ))
        .one(tx)
        .await?
        .map(|d| d.total_assigned_jobs);
        let demand = match target_demand {
            Some(v) => v,
            None => fleet_demand::Entity::find_by_id(fleet_key.to_string())
                .one(tx)
                .await?
                .map_or(0, |d| d.total_assigned_jobs),
        };
        Ok(PersistedSession {
            epoch: row.epoch,
            last_message_id: row.last_message_id,
            scale_set_id: row.scale_set_id,
            auth_context,
            handle: shaula_core::ports::SessionHandle {
                session_id: row.session_id,
                message_queue_url: row.message_queue_url.unwrap_or_default(),
                message_queue_access_token: row.queue_token.unwrap_or_default(),
                initial_statistics: shaula_core::ports::StatisticsSnapshot {
                    total_assigned_jobs: demand,
                    ..Default::default()
                },
            },
        })
    }

    pub(crate) async fn session_target_handle(
        &self,
        fleet_key: &str,
        target_key: &str,
    ) -> StoreResult<Option<PersistedSession>> {
        let tx = self.begin().await?;
        let Some(row) = Self::session_row_on(&tx, fleet_key, target_key).await? else {
            return Ok(None);
        };
        if !session_active(&row) {
            return Ok(None);
        }
        let session = self.hydrate_persisted_session(&tx, fleet_key, row).await?;
        tx.commit().await?;
        Ok(Some(session))
    }

    pub(crate) async fn session_handle(
        &self,
        fleet_key: &str,
    ) -> StoreResult<Option<PersistedSession>> {
        self.session_target_handle(fleet_key, "").await
    }

    pub(crate) async fn session_list(
        &self,
        fleet_key: &str,
    ) -> StoreResult<Vec<(String, PersistedSession)>> {
        let tx = self.begin().await?;
        let rows = fleet_sessions::Entity::find()
            .filter(fleet_sessions::Column::FleetKey.eq(fleet_key))
            .order_by_asc(fleet_sessions::Column::TargetKey)
            .all(&tx)
            .await?;
        let mut out = Vec::new();
        for row in rows {
            if !session_active(&row) {
                continue;
            }
            let key = row.target_key.clone();
            let session = self.hydrate_persisted_session(&tx, fleet_key, row).await?;
            let effective_key = if key.is_empty() {
                session.auth_context.target.target_key()
            } else {
                key
            };
            out.push((effective_key, session));
        }
        tx.commit().await?;
        Ok(out)
    }

    /// Keep the epoch row after clearing to prevent an ABA session identity.
    pub(crate) async fn session_target_clear(
        &self,
        fleet_key: &str,
        target_key: &str,
        expected_epoch: i64,
        now: i64,
    ) -> StoreResult<bool> {
        let tx = self.begin().await?;
        let row = if target_key.is_empty() {
            let all = fleet_sessions::Entity::find()
                .filter(fleet_sessions::Column::FleetKey.eq(fleet_key))
                .order_by_desc(fleet_sessions::Column::TargetKey)
                .all(&tx)
                .await?;
            all.iter()
                .find(|r| r.epoch == expected_epoch)
                .cloned()
                .or_else(|| all.into_iter().next())
        } else {
            Self::session_row_on(&tx, fleet_key, target_key).await?
        };
        let Some(row) = row else {
            return Ok(false);
        };
        if row.epoch != expected_epoch {
            return Ok(false);
        }
        let row_target = row.target_key.clone();
        self.listener_session_end_tx(&tx, fleet_key, &row_target, expected_epoch)
            .await?;
        let epoch = row
            .epoch
            .checked_add(1)
            .ok_or_else(|| StoreError::Corrupt("session epoch exhausted".into()))?;
        let mut updated: fleet_sessions::ActiveModel = row.into();
        updated.epoch = Set(epoch);
        updated.session_id = Set(String::new());
        updated.message_queue_url = Set(None);
        updated.queue_token = Set(None);
        updated.last_message_id = Set(0);
        updated.created_at = Set(now);
        fleet_sessions::Entity::update(updated).exec(&tx).await?;
        fleet_session_auth::Entity::delete_by_id((fleet_key.to_string(), row_target.clone()))
            .exec(&tx)
            .await?;
        if !target_key.is_empty() && !row_target.is_empty() {
            fleet_session_auth::Entity::delete_by_id((fleet_key.to_string(), String::new()))
                .exec(&tx)
                .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(crate) async fn session_clear(
        &self,
        fleet_key: &str,
        expected_epoch: i64,
        now: i64,
    ) -> StoreResult<bool> {
        self.session_target_clear(fleet_key, "", expected_epoch, now)
            .await
    }
}
