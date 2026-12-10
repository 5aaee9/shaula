//! Session installation, invalidation and demand snapshots.

use sea_orm::ActiveValue::Set;
use sea_orm::{sea_query::OnConflict, ConnectionTrait, EntityTrait};
use shaula_core::registry::SessionInstall;

use crate::entities::auth::fleet_session_auth;
use crate::entities::lifecycle::{fleet_demand, fleet_sessions};
use crate::store::{Store, StoreError, StoreResult};

#[path = "lifecycle_target_sessions.rs"]
mod target_sessions;

impl Store {
    /// Atomically publishes the full listener handle, its initial demand,
    /// and retained exact authentication under the captured head and epoch.
    pub(crate) async fn session_install(
        &self,
        fleet_key: &str,
        install: &SessionInstall,
        now: i64,
    ) -> StoreResult<Option<i64>> {
        if install.handle.session_id.is_empty()
            || install.handle.message_queue_url.is_empty()
            || install.handle.message_queue_access_token.is_empty()
            || install.handle.initial_statistics.total_assigned_jobs < 0
        {
            return Err(StoreError::Corrupt("incomplete session handle".into()));
        }
        let target_key = install.auth_context.target.target_key();
        let tx = self.begin().await?;
        if !self
            .runtime_auth_guard_tx(&tx, fleet_key, &install.guard, &install.auth_context)
            .await?
        {
            return Ok(None);
        }
        let ownership = Self::scale_set_target_get_on(&tx, fleet_key, &target_key).await?;
        if !ownership
            .is_some_and(|o| o.scale_set_id == Some(install.scale_set_id) && o.state == "Adopted")
        {
            return Ok(None);
        }
        let previous = Self::session_row_on(&tx, fleet_key, &target_key).await?;
        if previous.as_ref().map(|s| s.epoch) != install.expected_epoch {
            return Ok(None);
        }
        let epoch = previous
            .as_ref()
            .map_or(0, |s| s.epoch)
            .checked_add(1)
            .ok_or_else(|| StoreError::Corrupt("session epoch exhausted".into()))?;
        if let Some(previous) = &previous {
            self.listener_session_end_tx(&tx, fleet_key, &previous.target_key, previous.epoch)
                .await?;
            if previous.target_key.is_empty() && !target_key.is_empty() {
                fleet_sessions::Entity::delete_by_id((fleet_key.to_string(), String::new()))
                    .exec(&tx)
                    .await?;
                fleet_session_auth::Entity::delete_by_id((fleet_key.to_string(), String::new()))
                    .exec(&tx)
                    .await?;
            }
        }
        let row = fleet_sessions::ActiveModel {
            fleet_key: Set(fleet_key.to_string()),
            target_key: Set(target_key.clone()),
            session_id: Set(install.handle.session_id.clone()),
            epoch: Set(epoch),
            scale_set_id: Set(install.scale_set_id),
            message_queue_url: Set(Some(install.handle.message_queue_url.clone())),
            queue_token: Set(Some(install.handle.message_queue_access_token.clone())),
            last_message_id: Set(0),
            created_at: Set(now),
        };
        fleet_sessions::Entity::insert(row)
            .on_conflict(
                OnConflict::columns([
                    fleet_sessions::Column::FleetKey,
                    fleet_sessions::Column::TargetKey,
                ])
                .update_columns([
                    fleet_sessions::Column::SessionId,
                    fleet_sessions::Column::Epoch,
                    fleet_sessions::Column::ScaleSetId,
                    fleet_sessions::Column::MessageQueueUrl,
                    fleet_sessions::Column::QueueToken,
                    fleet_sessions::Column::LastMessageId,
                    fleet_sessions::Column::CreatedAt,
                ])
                .to_owned(),
            )
            .exec(&tx)
            .await?;
        fleet_session_auth::Entity::insert(fleet_session_auth::ActiveModel {
            fleet_key: Set(fleet_key.to_owned()),
            target_key: Set(target_key.clone()),
            profile_key: Set(install.auth_context.profile_key.clone()),
            revision: Set(install.auth_context.revision),
        })
        .on_conflict(
            OnConflict::columns([
                fleet_session_auth::Column::FleetKey,
                fleet_session_auth::Column::TargetKey,
            ])
            .update_columns([
                fleet_session_auth::Column::ProfileKey,
                fleet_session_auth::Column::Revision,
            ])
            .to_owned(),
        )
        .exec_without_returning(&tx)
        .await?;
        Self::target_demand_upsert_tx(
            &tx,
            fleet_key,
            &target_key,
            install.handle.initial_statistics.total_assigned_jobs,
            now,
        )
        .await?;
        self.listener_reconcile_old_tx(&tx, fleet_key, &target_key, epoch, now)
            .await?;
        tx.commit().await?;
        Ok(Some(epoch))
    }

    /// The fleet head guard tuple: `(desired_revision, deleting)`.
    pub(crate) async fn fleet_head_guard(
        &self,
        key: &str,
    ) -> StoreResult<Option<shaula_core::registry::FleetHeadGuard>> {
        use crate::entities::fleet::fleets;
        Ok(fleets::Entity::find_by_id(key.to_string())
            .one(self.connection())
            .await?
            .map(|f| (f.desired_revision, f.deletion_marker || f.tombstone)))
    }

    // ---- Demand ----

    pub(crate) async fn demand_snapshot(
        &self,
        fleet_key: &str,
        total_assigned_jobs: i64,
        now: i64,
    ) -> StoreResult<()> {
        Self::demand_snapshot_tx(self.connection(), fleet_key, total_assigned_jobs, now).await
    }

    pub(crate) async fn demand_snapshot_tx<C: ConnectionTrait>(
        connection: &C,
        fleet_key: &str,
        total_assigned_jobs: i64,
        now: i64,
    ) -> StoreResult<()> {
        let row = fleet_demand::ActiveModel {
            fleet_key: Set(fleet_key.to_string()),
            total_assigned_jobs: Set(total_assigned_jobs),
            updated_at: Set(now),
        };
        fleet_demand::Entity::insert(row)
            .on_conflict(
                OnConflict::column(fleet_demand::Column::FleetKey)
                    .update_columns([
                        fleet_demand::Column::TotalAssignedJobs,
                        fleet_demand::Column::UpdatedAt,
                    ])
                    .to_owned(),
            )
            .exec(connection)
            .await?;
        Ok(())
    }

    pub(crate) async fn demand_get(
        &self,
        fleet_key: &str,
    ) -> StoreResult<Option<fleet_demand::Model>> {
        Ok(fleet_demand::Entity::find_by_id(fleet_key.to_string())
            .one(self.connection())
            .await?)
    }
}
