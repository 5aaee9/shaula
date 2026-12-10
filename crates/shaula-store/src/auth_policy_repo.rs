//! v2 policy/dependency reads and the desired Resolved Auth Context
//! derivation (spec 0011 §4.2/§5.1), split from `auth_v2_repo` to keep
//! files within the 400-line budget (AGENTS.md).

use sea_orm::ActiveValue::Set;
use sea_orm::{ColumnTrait, DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder};

use crate::entities::auth::{fleet_auth_contexts, github_auth_revision_bindings};
use crate::entities::fleet::{fleet_auth_handoffs, fleet_revisions};
use crate::store::{Store, StoreError, StoreResult};
use shaula_core::github::GitHubTarget;

impl Store {
    pub(crate) async fn auth_desired_context_for_target_tx(
        &self,
        tx: &DatabaseTransaction,
        profile_key: &str,
        revision: i64,
        target: &GitHubTarget,
    ) -> StoreResult<String> {
        let Some(revision_row) = self.auth_revision_get_tx(tx, profile_key, revision).await? else {
            return Err(StoreError::Corrupt(format!(
                "auth revision {profile_key}/{revision} missing"
            )));
        };
        if revision_row.schema_version != 2 || revision_row.kind != "github_app" {
            return Err(StoreError::PolicyDenied {
                reason: "UnsupportedAuthFormat",
            });
        }
        let policy: shaula_core::auth_policy::TargetPolicy =
            serde_json::from_str(revision_row.policy_json.as_deref().unwrap_or_default())
                .map_err(|e| StoreError::Corrupt(format!("stored v2 policy invalid: {e}")))?;
        let bindings = github_auth_revision_bindings::Entity::find()
            .filter(github_auth_revision_bindings::Column::ProfileKey.eq(profile_key.to_string()))
            .filter(github_auth_revision_bindings::Column::Revision.eq(revision))
            .all(tx)
            .await?
            .iter()
            .map(binding_from_row)
            .collect::<StoreResult<Vec<_>>>()?;
        use shaula_core::auth_context::{resolve_desired_context, DesiredContextResolution};
        let app_id = revision_row.app_id.clone().unwrap_or_default();
        match resolve_desired_context(profile_key, revision, &app_id, &policy, &bindings, target) {
            DesiredContextResolution::Resolved(mut context) => {
                let json = revision_row
                    .validation_snapshot_json
                    .as_deref()
                    .ok_or_else(|| {
                        StoreError::Corrupt("active v2 validation snapshot missing".into())
                    })?;
                let snapshot: shaula_core::registry::AuthValidationSnapshot =
                    serde_json::from_str(json).map_err(|e| {
                        StoreError::Corrupt(format!("active v2 validation snapshot corrupt: {e}"))
                    })?;
                if snapshot.candidate != (profile_key.to_string(), revision) {
                    return Err(StoreError::Corrupt(
                        "active v2 validation snapshot reference mismatched".into(),
                    ));
                }
                for proof in &snapshot.identities {
                    for repo in &proof.repositories {
                        if repo.owner.eq_ignore_ascii_case(context.target.owner())
                            && context
                                .target
                                .repository_name()
                                .is_some_and(|r| r.eq_ignore_ascii_case(&repo.repository))
                        {
                            if proof.account_id != context.account_id
                                || proof.installation_id != context.installation_id
                                || repo.owner_id != context.account_id
                                || repo.repository_id <= 0
                            {
                                return Err(StoreError::Corrupt(
                                    "exact repository proof contradicts binding".into(),
                                ));
                            }
                            context.repository_id = Some(repo.repository_id);
                            context.repository_owner_id = Some(repo.owner_id);
                        }
                    }
                }
                let exact = policy.selectors().iter().any(|selector| matches!(selector,
                    shaula_core::auth_policy::TargetSelector::Repository { owner, repository }
                    if owner.eq_ignore_ascii_case(context.target.owner()) && context.target.repository_name()
                        .is_some_and(|name| name.eq_ignore_ascii_case(repository))));
                if exact && context.repository_id.is_none() {
                    return Err(StoreError::Corrupt(
                        "exact repository selector has no verified identity".into(),
                    ));
                }
                serde_json::to_string(&context)
                    .map_err(|e| StoreError::Corrupt(format!("context serialization failed: {e}")))
            }
            DesiredContextResolution::NoMatchingSelector => Err(StoreError::PolicyDenied {
                reason: "TargetNotAllowed",
            }),
            DesiredContextResolution::AmbiguousInstallation => Err(StoreError::PolicyDenied {
                reason: "AmbiguousInstallation",
            }),
        }
    }

    #[cfg(test)]
    pub(crate) async fn auth_desired_context_tx(
        &self,
        tx: &DatabaseTransaction,
        profile_key: &str,
        revision: i64,
        spec_json: &str,
    ) -> StoreResult<String> {
        let targets = crate::github_targets_from_spec_json(spec_json)?;
        self.auth_desired_context_for_target_tx(tx, profile_key, revision, &targets[0])
            .await
    }

    pub(crate) async fn auth_bindings_get(
        &self,
        key: &str,
        revision: i64,
    ) -> StoreResult<Vec<shaula_core::auth_context::AccountBinding>> {
        let rows = github_auth_revision_bindings::Entity::find()
            .filter(github_auth_revision_bindings::Column::ProfileKey.eq(key.to_string()))
            .filter(github_auth_revision_bindings::Column::Revision.eq(revision))
            .all(self.connection())
            .await?;
        rows.iter().map(binding_from_row).collect()
    }

    /// Commits desired handoff + desired Resolved Auth Context for EVERY
    /// target in `spec_json`, and marks any previously committed target
    /// removed by an online PUT as `cleanup_only = true`.
    pub(crate) async fn fleet_targets_auth_commit_tx(
        &self,
        tx: &DatabaseTransaction,
        fleet_key: &str,
        profile_key: &str,
        revision: i64,
        spec_json: &str,
        now: i64,
    ) -> StoreResult<Result<(), &'static str>> {
        let targets = crate::github_targets_from_spec_json(spec_json)?;
        let mut desired_keys = std::collections::HashSet::with_capacity(targets.len());
        for target in &targets {
            let context_json = match self
                .auth_desired_context_for_target_tx(tx, profile_key, revision, target)
                .await
            {
                Ok(json) => json,
                Err(StoreError::PolicyDenied { reason }) => return Ok(Err(reason)),
                Err(e) => return Err(e),
            };
            let target_key = target.target_key();
            desired_keys.insert(target_key.clone());
            self.handoff_target_set_desired(tx, fleet_key, &target_key, profile_key, revision)
                .await?;
            self.fleet_auth_target_context_set_desired_tx(
                tx,
                (fleet_key, &target_key),
                (profile_key, revision),
                &context_json,
                now,
            )
            .await?;
        }
        let existing_handoffs = fleet_auth_handoffs::Entity::find()
            .filter(fleet_auth_handoffs::Column::FleetKey.eq(fleet_key))
            .all(tx)
            .await?;
        for row in existing_handoffs {
            if !desired_keys.contains(&row.target_key) {
                let removed_target = row.target_key.clone();
                let mut updated: fleet_auth_handoffs::ActiveModel = row.into();
                updated.cleanup_only = Set(true);
                fleet_auth_handoffs::Entity::update(updated)
                    .exec(tx)
                    .await?;
                self.fleet_auth_target_context_refresh_fence_tx(
                    tx,
                    fleet_key,
                    &removed_target,
                    now,
                )
                .await?;
                Self::target_demand_delete_tx(tx, fleet_key, &removed_target, now).await?;
            }
        }
        Ok(Ok(()))
    }

    #[cfg(test)]
    pub(crate) async fn fleet_auth_context_commit_tx(
        &self,
        tx: &DatabaseTransaction,
        fleet_key: &str,
        profile_key: &str,
        revision: i64,
        spec_json: &str,
        now: i64,
    ) -> StoreResult<Result<(), &'static str>> {
        let targets = crate::github_targets_from_spec_json(spec_json)?;
        for target in &targets {
            let context_json = match self
                .auth_desired_context_for_target_tx(tx, profile_key, revision, target)
                .await
            {
                Ok(json) => json,
                Err(StoreError::PolicyDenied { reason }) => return Ok(Err(reason)),
                Err(e) => return Err(e),
            };
            let target_key = target.target_key();
            self.fleet_auth_target_context_set_desired_tx(
                tx,
                (fleet_key, &target_key),
                (profile_key, revision),
                &context_json,
                now,
            )
            .await?;
        }
        Ok(Ok(()))
    }

    /// Retargets one `(fleet_key, target_key)` handoff row and its desired
    /// Resolved Auth Context during an AuthProfile active-head rotation.
    pub(crate) async fn retarget_handoff_row_on_rotation_tx(
        &self,
        tx: &DatabaseTransaction,
        handoff: &fleet_auth_handoffs::Model,
        profile_key: &str,
        active_revision: i64,
        now: i64,
    ) -> StoreResult<()> {
        self.handoff_target_retarget_desired(
            tx,
            &handoff.fleet_key,
            &handoff.target_key,
            profile_key,
            active_revision,
        )
        .await?;
        let Some(latest) = fleet_revisions::Entity::find()
            .filter(fleet_revisions::Column::FleetKey.eq(&handoff.fleet_key))
            .order_by_desc(fleet_revisions::Column::Revision)
            .one(tx)
            .await?
        else {
            return Ok(());
        };
        if crate::spec_is_pool(&latest.spec_json) {
            return Ok(());
        }
        let spec_targets = crate::github_targets_from_spec_json(&latest.spec_json)?;
        let matched_target = if handoff.target_key.is_empty() && spec_targets.len() == 1 {
            Some(spec_targets[0].clone())
        } else {
            spec_targets
                .into_iter()
                .find(|t| t.target_key() == handoff.target_key)
        };
        let target = match matched_target {
            Some(t) => t,
            None => {
                let Some(ctx_row) =
                    Self::context_row_on(tx, &handoff.fleet_key, &handoff.target_key).await?
                else {
                    return Ok(());
                };
                let json = ctx_row
                    .desired_context_json
                    .or(ctx_row.observed_context_json);
                let Some(json) = json else {
                    return Ok(());
                };
                serde_json::from_str::<shaula_core::auth_context::ResolvedAuthContext>(&json)
                    .map_err(|e| StoreError::Corrupt(format!("context target corrupt: {e}")))?
                    .target
            }
        };
        let context_json = self
            .auth_desired_context_for_target_tx(tx, profile_key, active_revision, &target)
            .await?;
        let effective_key = if handoff.target_key.is_empty() {
            target.target_key()
        } else {
            handoff.target_key.clone()
        };
        self.fleet_auth_target_context_set_desired_tx(
            tx,
            (&handoff.fleet_key, &effective_key),
            (profile_key, active_revision),
            &context_json,
            now,
        )
        .await
    }
}

pub(crate) fn binding_from_row(
    row: &github_auth_revision_bindings::Model,
) -> StoreResult<shaula_core::auth_context::AccountBinding> {
    let account_kind = match row.account_kind.as_str() {
        "user" => shaula_core::auth_policy::AccountKind::User,
        "organization" => shaula_core::auth_policy::AccountKind::Organization,
        other => {
            return Err(StoreError::Corrupt(format!(
                "unknown auth binding account_kind {other:?}"
            )))
        }
    };
    let repository_selection = match row.repository_selection.as_str() {
        "all" => shaula_core::auth_context::RepositorySelection::All,
        "selected" => shaula_core::auth_context::RepositorySelection::Selected,
        other => {
            return Err(StoreError::Corrupt(format!(
                "unknown auth binding repository_selection {other:?}"
            )))
        }
    };
    Ok(shaula_core::auth_context::AccountBinding {
        account_id: row.account_id,
        account_kind,
        login: row.login.clone(),
        installation_id: row.installation_id,
        repository_selection,
        validated_at_ms: row.validated_at_ms,
    })
}

/// The persisted fleet-context row mapping (entity -> port model).
pub(crate) fn fleet_auth_context_row(
    row: fleet_auth_contexts::Model,
) -> shaula_core::registry::FleetAuthContextRow {
    shaula_core::registry::FleetAuthContextRow {
        fleet_key: row.fleet_key,
        target_key: row.target_key,
        desired: row.desired_profile_key.zip(row.desired_revision),
        desired_context_json: row.desired_context_json,
        observed: row.observed_profile_key.zip(row.observed_revision),
        observed_context_json: row.observed_context_json,
        state: row.state,
        reason: row.reason,
    }
}
