//! Fenced runtime status and Change progression in one transaction.

use sea_orm::sea_query::Expr;
use sea_orm::ActiveValue::Set;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use shaula_core::registry::{FleetObservation, FleetObservationPhase};

use crate::entities::{
    fleet::{fleet_changes, fleet_revisions, fleets},
    lifecycle::fleet_sessions,
};
use crate::runtime_guards::session_active;
use crate::store::{Store, StoreError, StoreResult};

impl Store {
    pub(crate) async fn fleet_set_observed(
        &self,
        key: &str,
        observation: &FleetObservation,
        now: i64,
    ) -> StoreResult<bool> {
        let tx = self.begin().await?;
        let head = fleets::Entity::find_by_id(key)
            .one(&tx)
            .await?
            .ok_or_else(|| StoreError::Corrupt("fleet observation head missing".into()))?;
        let guard_ok = head.incarnation == observation.guard.incarnation
            && head.desired_revision == observation.guard.desired_revision
            && head.mutation_fence == observation.guard.mutation_fence
            && !head.tombstone;
        if !guard_ok {
            return Ok(false);
        }
        if head.deletion_marker {
            let decommission_change = fleet_changes::Entity::find()
                .filter(fleet_changes::Column::FleetKey.eq(key))
                .filter(fleet_changes::Column::Revision.eq(observation.guard.desired_revision))
                .filter(fleet_changes::Column::Kind.eq("Decommission"))
                .one(&tx)
                .await?;
            if decommission_change.is_none() {
                return Ok(false);
            }
            self.fleet_set_observed_decommissioning(&tx, key, head, observation, now)
                .await?;
            tx.commit().await?;
            return Ok(true);
        }
        let rev_row = fleet_revisions::Entity::find()
            .filter(fleet_revisions::Column::FleetKey.eq(key))
            .filter(fleet_revisions::Column::Revision.eq(observation.guard.desired_revision))
            .one(&tx)
            .await?;
        let forgejo = rev_row
            .as_ref()
            .is_some_and(|row| crate::spec_is_pool(&row.spec_json));
        if !self
            .verify_observation_sessions(&tx, key, observation, rev_row.as_ref(), forgejo)
            .await?
        {
            return Ok(false);
        }
        let mut updated: fleets::ActiveModel = head.into();
        updated.observed_revision = Set(observation.guard.desired_revision);
        updated.phase = Set(observation.phase.as_str().to_string());
        updated.last_condition_reason = Set(observation.reason.map(|r| r.as_str().to_string()));
        updated.updated_at = Set(now);
        fleets::Entity::update(updated).exec(&tx).await?;

        let changes = fleet_changes::Entity::find()
            .filter(fleet_changes::Column::FleetKey.eq(key))
            .filter(fleet_changes::Column::Revision.eq(observation.guard.desired_revision))
            .filter(fleet_changes::Column::State.is_in(["Pending", "Running", "Blocked"]))
            .all(&tx)
            .await?;
        for change in changes {
            let mut updated: fleet_changes::ActiveModel = change.into();
            updated.state = Set(match observation.phase {
                FleetObservationPhase::Reconciling => "Running",
                FleetObservationPhase::Ready => "Succeeded",
                FleetObservationPhase::Degraded => "Blocked",
            }
            .to_string());
            updated.reason = Set(observation.reason.map(|r| r.as_str().to_string()));
            updated.next_retry_at = Set(None);
            updated.updated_at = Set(now);
            fleet_changes::Entity::update(updated).exec(&tx).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    async fn verify_observation_sessions(
        &self,
        tx: &sea_orm::DatabaseTransaction,
        key: &str,
        observation: &FleetObservation,
        rev_row: Option<&fleet_revisions::Model>,
        forgejo: bool,
    ) -> StoreResult<bool> {
        let sessions = fleet_sessions::Entity::find()
            .filter(fleet_sessions::Column::FleetKey.eq(key))
            .all(tx)
            .await?;
        if !observation.target_epochs.is_empty() {
            if forgejo {
                let any_active = sessions.iter().any(session_active)
                    || observation.target_epochs.iter().any(|(_, ep)| ep.is_some());
                return Ok(!any_active);
            }
            for (tk, expected_epoch) in &observation.target_epochs {
                let row = Self::session_row_on(tx, key, tk).await?;
                let active = row.as_ref().filter(|s| session_active(s)).map(|s| s.epoch);
                if active != *expected_epoch {
                    return Ok(false);
                }
            }
            if observation.phase == FleetObservationPhase::Ready {
                let Some(rev) = rev_row else {
                    return Ok(false);
                };
                let desired_targets = crate::github_targets_from_spec_json(&rev.spec_json)?;
                for s in sessions.iter().filter(|s| session_active(s)) {
                    let matches_desired = if s.target_key.is_empty() && desired_targets.len() == 1 {
                        true
                    } else {
                        desired_targets
                            .iter()
                            .any(|t| t.target_key() == s.target_key)
                    };
                    if !matches_desired {
                        return Ok(false);
                    }
                }
                for target in &desired_targets {
                    let tk = target.target_key();
                    let Some(row) = Self::session_row_on(tx, key, &tk).await? else {
                        return Ok(false);
                    };
                    if !session_active(&row) {
                        return Ok(false);
                    }
                    let Some(context) = self.session_target_auth_context_tx(tx, key, &tk).await?
                    else {
                        return Ok(false);
                    };
                    if !context.target.same_target(target)
                        || !self
                            .session_guard_tx(tx, key, &observation.guard, &context, row.epoch)
                            .await?
                    {
                        return Ok(false);
                    }
                }
            }
            return Ok(true);
        }

        let active_rows: Vec<_> = sessions.iter().filter(|s| session_active(s)).collect();
        if active_rows.len() > 1 {
            return Ok(false);
        }
        let active_row = active_rows.first().copied();
        let active_epoch = active_row.map(|s| s.epoch);
        if active_epoch != observation.session_epoch {
            return Ok(false);
        }
        if forgejo && active_epoch.is_some() {
            return Ok(false);
        }
        if observation.phase == FleetObservationPhase::Ready && !forgejo {
            if let Some(rev) = rev_row {
                if crate::github_targets_from_spec_json(&rev.spec_json)?.len() > 1 {
                    return Ok(false);
                }
            }
            let Some(row) = active_row else {
                return Ok(false);
            };
            let Some(context) = self
                .session_target_auth_context_tx(tx, key, &row.target_key)
                .await?
            else {
                return Ok(false);
            };
            if !self
                .session_guard_tx(tx, key, &observation.guard, &context, row.epoch)
                .await?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn fleet_set_observed_decommissioning(
        &self,
        tx: &sea_orm::DatabaseTransaction,
        key: &str,
        head: fleets::Model,
        observation: &FleetObservation,
        now: i64,
    ) -> StoreResult<()> {
        let complete = observation.phase == FleetObservationPhase::Ready;
        let mut updated: fleets::ActiveModel = head.into();
        updated.observed_revision = Set(observation.guard.desired_revision);
        if complete {
            updated.phase = Set("Decommissioned".to_string());
            updated.tombstone = Set(true);
        }
        updated.last_condition_reason = Set(observation.reason.map(|r| r.as_str().to_string()));
        updated.updated_at = Set(now);
        fleets::Entity::update(updated).exec(tx).await?;

        let changes = fleet_changes::Entity::find()
            .filter(fleet_changes::Column::FleetKey.eq(key))
            .filter(
                Expr::col(fleet_changes::Column::Revision).lte(observation.guard.desired_revision),
            )
            .filter(fleet_changes::Column::State.is_in(["Pending", "Running", "Blocked"]))
            .all(tx)
            .await?;
        for change in changes {
            let state = match observation.phase {
                FleetObservationPhase::Ready => "Succeeded",
                FleetObservationPhase::Degraded => "Blocked",
                FleetObservationPhase::Reconciling => "Running",
            };
            let mut updated: fleet_changes::ActiveModel = change.into();
            updated.state = Set(state.to_string());
            updated.reason = Set(observation.reason.map(|r| r.as_str().to_string()));
            updated.next_retry_at = Set(None);
            updated.updated_at = Set(now);
            fleet_changes::Entity::update(updated).exec(tx).await?;
        }
        Ok(())
    }
}
