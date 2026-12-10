//! Acquisition intent and scale set ownership persistence, split to
//! keep files under 400 lines (AGENTS.md).

use sea_orm::ActiveValue::Set;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};

use crate::entities::lifecycle::scale_set_state;
use crate::store::{Store, StoreResult};

pub(crate) fn map_scale_set_row(s: scale_set_state::Model) -> shaula_core::registry::ScaleSetRow {
    shaula_core::registry::ScaleSetRow {
        fleet_key: s.fleet_key,
        target_key: s.target_key,
        scale_set_id: s.scale_set_id,
        owned_scale_set_id: s.owned_scale_set_id,
        name: s.name,
        runner_group: s.runner_group,
        fingerprint: s.fingerprint,
        state: s.state,
        attempt_id: s.attempt_id,
        now: s.updated_at,
    }
}

impl Store {
    // ---- Scale set ownership ----

    pub(crate) async fn scale_set_upsert(
        &self,
        row: shaula_core::registry::ScaleSetRow,
    ) -> StoreResult<()> {
        let tx = self.begin().await?;
        let mut target_key = row.target_key.clone();
        let mut existing =
            scale_set_state::Entity::find_by_id((row.fleet_key.clone(), target_key.clone()))
                .one(&tx)
                .await?;
        let mut migrate_legacy_blank = false;
        if existing.is_none() {
            if !target_key.is_empty() {
                if let Some(legacy) =
                    scale_set_state::Entity::find_by_id((row.fleet_key.clone(), String::new()))
                        .one(&tx)
                        .await?
                {
                    existing = Some(legacy);
                    migrate_legacy_blank = true;
                }
            } else {
                let all = scale_set_state::Entity::find()
                    .filter(scale_set_state::Column::FleetKey.eq(&row.fleet_key))
                    .all(&tx)
                    .await?;
                if all.len() == 1 {
                    target_key = all[0].target_key.clone();
                    existing = all.into_iter().next();
                }
            }
        }
        // Ownership is a store-managed historical fact, not a caller assertion.
        // A lookup candidate can have an ID without ever having been adopted.
        let owned_scale_set_id = owned_id(&row, existing.as_ref());
        match existing {
            Some(current) if !migrate_legacy_blank => {
                let mut updated: scale_set_state::ActiveModel = current.into();
                if row.scale_set_id.is_some() {
                    updated.scale_set_id = Set(row.scale_set_id);
                }
                updated.owned_scale_set_id = Set(owned_scale_set_id);
                updated.name = Set(row.name);
                updated.runner_group = Set(row.runner_group);
                updated.fingerprint = Set(row.fingerprint);
                updated.state = Set(row.state);
                if row.attempt_id.is_some() {
                    updated.attempt_id = Set(row.attempt_id);
                }
                updated.updated_at = Set(row.now);
                scale_set_state::Entity::update(updated).exec(&tx).await?;
            }
            Some(legacy) => {
                scale_set_state::Entity::delete_by_id((row.fleet_key.clone(), String::new()))
                    .exec(&tx)
                    .await?;
                let model = scale_set_state::ActiveModel {
                    fleet_key: Set(row.fleet_key),
                    target_key: Set(target_key),
                    scale_set_id: Set(row.scale_set_id.or(legacy.scale_set_id)),
                    owned_scale_set_id: Set(owned_scale_set_id),
                    name: Set(row.name),
                    runner_group: Set(row.runner_group),
                    fingerprint: Set(row.fingerprint),
                    state: Set(row.state),
                    attempt_id: Set(row.attempt_id.or(legacy.attempt_id)),
                    created_at: Set(legacy.created_at),
                    updated_at: Set(row.now),
                };
                scale_set_state::Entity::insert(model).exec(&tx).await?;
            }
            None => {
                let model = scale_set_state::ActiveModel {
                    fleet_key: Set(row.fleet_key),
                    target_key: Set(target_key),
                    scale_set_id: Set(row.scale_set_id),
                    owned_scale_set_id: Set(owned_scale_set_id),
                    name: Set(row.name),
                    runner_group: Set(row.runner_group),
                    fingerprint: Set(row.fingerprint),
                    state: Set(row.state),
                    attempt_id: Set(row.attempt_id),
                    created_at: Set(row.now),
                    updated_at: Set(row.now),
                };
                scale_set_state::Entity::insert(model).exec(&tx).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn scale_set_target_get_on<C: sea_orm::ConnectionTrait>(
        conn: &C,
        fleet_key: &str,
        target_key: &str,
    ) -> StoreResult<Option<scale_set_state::Model>> {
        if let Some(found) =
            scale_set_state::Entity::find_by_id((fleet_key.to_string(), target_key.to_string()))
                .one(conn)
                .await?
        {
            return Ok(Some(found));
        }
        if !target_key.is_empty() {
            return Ok(
                scale_set_state::Entity::find_by_id((fleet_key.to_string(), String::new()))
                    .one(conn)
                    .await?,
            );
        }
        Ok(None)
    }

    pub(crate) async fn scale_set_target_get(
        &self,
        fleet_key: &str,
        target_key: &str,
    ) -> StoreResult<Option<scale_set_state::Model>> {
        Self::scale_set_target_get_on(self.connection(), fleet_key, target_key).await
    }

    pub(crate) async fn scale_set_list(
        &self,
        fleet_key: &str,
    ) -> StoreResult<Vec<scale_set_state::Model>> {
        Ok(scale_set_state::Entity::find()
            .filter(scale_set_state::Column::FleetKey.eq(fleet_key))
            .order_by_asc(scale_set_state::Column::TargetKey)
            .all(self.connection())
            .await?)
    }

    pub(crate) async fn scale_set_get(
        &self,
        fleet_key: &str,
    ) -> StoreResult<Option<scale_set_state::Model>> {
        Ok(scale_set_state::Entity::find()
            .filter(scale_set_state::Column::FleetKey.eq(fleet_key))
            .order_by_desc(scale_set_state::Column::TargetKey)
            .one(self.connection())
            .await?)
    }
}

fn owned_id(
    next: &shaula_core::registry::ScaleSetRow,
    previous: Option<&scale_set_state::Model>,
) -> Option<i64> {
    if next.state == "Adopted" {
        return next.scale_set_id.filter(|id| *id > 0);
    }
    if !matches!(
        next.state.as_str(),
        "AccessBlocked" | "UnknownRemoteRunner" | "LabelsUpdating" | "LabelsUpdateUncertain"
    ) {
        return None;
    }
    let previous = previous?;
    let effective_id = next.scale_set_id.or(previous.scale_set_id);
    (previous.scale_set_id == effective_id
        && previous.owned_scale_set_id == effective_id
        && previous.fingerprint == next.fingerprint
        && previous.name == next.name
        && previous.runner_group == next.runner_group)
        .then_some(previous.owned_scale_set_id)
        .flatten()
}
