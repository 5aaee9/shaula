//! Fleet exact Resolved Auth Context persistence (spec 0011 §4.2/§5.2).

use sea_orm::ActiveValue::Set;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder,
};

use crate::entities::auth::fleet_auth_contexts;
use crate::store::{Store, StoreError, StoreResult};

#[cfg(test)]
fn target_key_from_context_json(json: &str) -> Option<String> {
    serde_json::from_str::<shaula_core::auth_context::ResolvedAuthContext>(json)
        .ok()
        .map(|c| c.target.target_key())
}

impl Store {
    pub(crate) async fn context_row_on<C: ConnectionTrait>(
        conn: &C,
        fleet_key: &str,
        target_key: &str,
    ) -> StoreResult<Option<fleet_auth_contexts::Model>> {
        if !target_key.is_empty() {
            if let Some(found) = fleet_auth_contexts::Entity::find_by_id((
                fleet_key.to_string(),
                target_key.to_string(),
            ))
            .one(conn)
            .await?
            {
                return Ok(Some(found));
            }
            return Ok(fleet_auth_contexts::Entity::find_by_id((
                fleet_key.to_string(),
                String::new(),
            ))
            .one(conn)
            .await?);
        }
        Ok(fleet_auth_contexts::Entity::find()
            .filter(fleet_auth_contexts::Column::FleetKey.eq(fleet_key))
            .order_by_desc(fleet_auth_contexts::Column::TargetKey)
            .one(conn)
            .await?)
    }

    /// Retiring a Fleet advances its fence without changing auth intent.
    /// Keep any pending cleanup proof acknowledgeable under that new fence.
    pub(crate) async fn fleet_auth_context_refresh_fence_tx(
        &self,
        tx: &DatabaseTransaction,
        fleet_key: &str,
        now: i64,
    ) -> StoreResult<()> {
        use crate::entities::fleet::fleets;
        let contexts = fleet_auth_contexts::Entity::find()
            .filter(fleet_auth_contexts::Column::FleetKey.eq(fleet_key))
            .all(tx)
            .await?;
        if contexts.is_empty() {
            return Ok(());
        }
        let fleet = fleets::Entity::find_by_id(fleet_key.to_string())
            .one(tx)
            .await?
            .ok_or_else(|| StoreError::Corrupt("auth context has no Fleet".into()))?;
        for context in contexts {
            let mut updated: fleet_auth_contexts::ActiveModel = context.into();
            updated.desired_fence = Set(Some(fleet.mutation_fence));
            updated.updated_at = Set(now);
            fleet_auth_contexts::Entity::update(updated)
                .exec(tx)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn fleet_auth_target_context_refresh_fence_tx(
        &self,
        tx: &DatabaseTransaction,
        fleet_key: &str,
        target_key: &str,
        now: i64,
    ) -> StoreResult<()> {
        use crate::entities::fleet::fleets;
        let Some(context) = fleet_auth_contexts::Entity::find_by_id((
            fleet_key.to_string(),
            target_key.to_string(),
        ))
        .one(tx)
        .await?
        else {
            return Ok(());
        };
        let fleet = fleets::Entity::find_by_id(fleet_key.to_string())
            .one(tx)
            .await?
            .ok_or_else(|| StoreError::Corrupt("auth context has no Fleet".into()))?;
        let mut updated: fleet_auth_contexts::ActiveModel = context.into();
        updated.desired_fence = Set(Some(fleet.mutation_fence));
        updated.updated_at = Set(now);
        fleet_auth_contexts::Entity::update(updated)
            .exec(tx)
            .await?;
        Ok(())
    }

    /// Writes a required exact context and captures the current mutation fence.
    pub(crate) async fn fleet_auth_target_context_set_desired_tx(
        &self,
        tx: &DatabaseTransaction,
        (fleet_key, target_key): (&str, &str),
        (profile_key, revision): (&str, i64),
        context_json: &str,
        now: i64,
    ) -> StoreResult<()> {
        use crate::entities::fleet::fleets;
        let fence = fleets::Entity::find_by_id(fleet_key.to_string())
            .one(tx)
            .await?
            .map(|f| f.mutation_fence);
        let mut existing = fleet_auth_contexts::Entity::find_by_id((
            fleet_key.to_string(),
            target_key.to_string(),
        ))
        .one(tx)
        .await?;
        let mut migrate_blank = false;
        if existing.is_none() && !target_key.is_empty() {
            if let Some(blank) =
                fleet_auth_contexts::Entity::find_by_id((fleet_key.to_string(), String::new()))
                    .one(tx)
                    .await?
            {
                existing = Some(blank);
                migrate_blank = true;
            }
        }
        match existing {
            Some(row) if !migrate_blank => {
                let desired_same = row.desired_profile_key.as_deref() == Some(profile_key)
                    && row.desired_revision == Some(revision)
                    && row.desired_context_json.as_deref() == Some(context_json);
                if desired_same {
                    let mut fence_only: fleet_auth_contexts::ActiveModel = row.into();
                    fence_only.desired_fence = Set(fence);
                    fence_only.updated_at = Set(now);
                    fleet_auth_contexts::Entity::update(fence_only)
                        .exec(tx)
                        .await?;
                    return Ok(());
                }
                let mut updated: fleet_auth_contexts::ActiveModel = row.into();
                updated.desired_profile_key = Set(Some(profile_key.to_string()));
                updated.desired_revision = Set(Some(revision));
                updated.desired_fence = Set(fence);
                updated.desired_context_json = Set(Some(context_json.to_string()));
                updated.state = Set("Pending".to_string());
                updated.reason = Set(None);
                updated.next_retry_at = Set(None);
                updated.updated_at = Set(now);
                fleet_auth_contexts::Entity::update(updated)
                    .exec(tx)
                    .await?;
            }
            Some(blank) => {
                let desired_same = blank.desired_profile_key.as_deref() == Some(profile_key)
                    && blank.desired_revision == Some(revision)
                    && blank.desired_context_json.as_deref() == Some(context_json);
                fleet_auth_contexts::Entity::delete_by_id((fleet_key.to_string(), String::new()))
                    .exec(tx)
                    .await?;
                let row = fleet_auth_contexts::ActiveModel {
                    fleet_key: Set(fleet_key.to_string()),
                    target_key: Set(target_key.to_string()),
                    desired_profile_key: Set(Some(profile_key.to_string())),
                    desired_revision: Set(Some(revision)),
                    desired_fence: Set(fence),
                    desired_context_json: Set(Some(context_json.to_string())),
                    observed_profile_key: Set(blank.observed_profile_key),
                    observed_revision: Set(blank.observed_revision),
                    observed_context_json: Set(blank.observed_context_json),
                    state: Set(if desired_same {
                        blank.state
                    } else {
                        "Pending".to_string()
                    }),
                    reason: Set(if desired_same { blank.reason } else { None }),
                    attempts: Set(blank.attempts),
                    next_retry_at: Set(if desired_same {
                        blank.next_retry_at
                    } else {
                        None
                    }),
                    updated_at: Set(now),
                };
                fleet_auth_contexts::Entity::insert(row).exec(tx).await?;
            }
            None => {
                let row = fleet_auth_contexts::ActiveModel {
                    fleet_key: Set(fleet_key.to_string()),
                    target_key: Set(target_key.to_string()),
                    desired_profile_key: Set(Some(profile_key.to_string())),
                    desired_revision: Set(Some(revision)),
                    desired_fence: Set(fence),
                    desired_context_json: Set(Some(context_json.to_string())),
                    observed_profile_key: Set(None),
                    observed_revision: Set(None),
                    observed_context_json: Set(None),
                    state: Set("Pending".to_string()),
                    reason: Set(None),
                    attempts: Set(0),
                    next_retry_at: Set(None),
                    updated_at: Set(now),
                };
                fleet_auth_contexts::Entity::insert(row).exec(tx).await?;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn fleet_auth_context_set_desired_tx(
        &self,
        tx: &DatabaseTransaction,
        fleet_key: &str,
        profile_key: &str,
        revision: i64,
        context_json: &str,
        now: i64,
    ) -> StoreResult<()> {
        let target_key = target_key_from_context_json(context_json).unwrap_or_default();
        self.fleet_auth_target_context_set_desired_tx(
            tx,
            (fleet_key, &target_key),
            (profile_key, revision),
            context_json,
            now,
        )
        .await
    }

    pub(crate) async fn fleet_auth_context_target_get(
        &self,
        fleet_key: &str,
        target_key: &str,
    ) -> StoreResult<Option<fleet_auth_contexts::Model>> {
        Self::context_row_on(self.connection(), fleet_key, target_key).await
    }

    pub(crate) async fn fleet_auth_context_list(
        &self,
        fleet_key: &str,
    ) -> StoreResult<Vec<fleet_auth_contexts::Model>> {
        Ok(fleet_auth_contexts::Entity::find()
            .filter(fleet_auth_contexts::Column::FleetKey.eq(fleet_key))
            .order_by_asc(fleet_auth_contexts::Column::TargetKey)
            .all(self.connection())
            .await?)
    }

    pub(crate) async fn fleet_auth_context_get(
        &self,
        fleet_key: &str,
    ) -> StoreResult<Option<fleet_auth_contexts::Model>> {
        self.fleet_auth_context_target_get(fleet_key, "").await
    }

    pub(crate) async fn fleet_auth_context_target_block(
        &self,
        fleet_key: &str,
        target_key: &str,
        reason: &str,
        retry_at: i64,
        now: i64,
    ) -> StoreResult<()> {
        let Some(row) = self
            .fleet_auth_context_target_get(fleet_key, target_key)
            .await?
        else {
            return Err(StoreError::Corrupt(format!("context {fleet_key} missing")));
        };
        let attempts = row.attempts + 1;
        let mut updated: fleet_auth_contexts::ActiveModel = row.into();
        updated.state = Set("Blocked".to_string());
        updated.reason = Set(Some(reason.to_string()));
        updated.next_retry_at = Set(Some(retry_at));
        updated.attempts = Set(attempts);
        updated.updated_at = Set(now);
        fleet_auth_contexts::Entity::update(updated)
            .exec(self.connection())
            .await?;
        Ok(())
    }

    pub(crate) async fn fleet_auth_context_block(
        &self,
        fleet_key: &str,
        reason: &str,
        retry_at: i64,
        now: i64,
    ) -> StoreResult<()> {
        self.fleet_auth_context_target_block(fleet_key, "", reason, retry_at, now)
            .await
    }
}
