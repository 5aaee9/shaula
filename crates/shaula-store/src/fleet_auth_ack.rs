//! Atomic handoff authority checks and observed context acknowledgement.
use crate::entities::auth::fleet_auth_contexts;
use crate::entities::fleet::fleet_auth_handoffs;
use crate::store::{Store, StoreError, StoreResult};
use sea_orm::ActiveValue::Set;
use sea_orm::{DatabaseTransaction, EntityTrait};

fn infer_target_key(
    explicit: &str,
    context_json: Option<&str>,
    desired_json: Option<&str>,
) -> String {
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    for candidate in [context_json, desired_json].into_iter().flatten() {
        if let Ok(ctx) =
            serde_json::from_str::<shaula_core::auth_context::ResolvedAuthContext>(candidate)
        {
            return ctx.target.target_key();
        }
    }
    String::new()
}

impl Store {
    pub(crate) async fn handoff_target_acknowledge(
        &self,
        fleet_key: &str,
        target_key: &str,
        profile_key: &str,
        revision: i64,
        context_json: Option<&str>,
        expectation: &shaula_core::registry::AuthHandoffExpectation,
    ) -> StoreResult<shaula_core::registry::FleetContextAck> {
        let tx = self.begin().await?;
        let resolved_target = infer_target_key(
            target_key,
            context_json,
            expectation.desired_context_json.as_deref(),
        );
        let result = self
            .handoff_acknowledge_tx(
                &tx,
                (fleet_key, &resolved_target),
                (profile_key, revision),
                context_json,
                expectation,
            )
            .await;
        Self::finish(tx, result).await
    }

    pub(crate) async fn handoff_acknowledge(
        &self,
        fleet_key: &str,
        profile_key: &str,
        revision: i64,
        context_json: Option<&str>,
        expectation: &shaula_core::registry::AuthHandoffExpectation,
    ) -> StoreResult<shaula_core::registry::FleetContextAck> {
        self.handoff_target_acknowledge(
            fleet_key,
            "",
            profile_key,
            revision,
            context_json,
            expectation,
        )
        .await
    }

    async fn handoff_acknowledge_tx(
        &self,
        tx: &DatabaseTransaction,
        (fleet_key, target_key): (&str, &str),
        (profile_key, revision): (&str, i64),
        context_json: Option<&str>,
        expectation: &shaula_core::registry::AuthHandoffExpectation,
    ) -> StoreResult<shaula_core::registry::FleetContextAck> {
        use shaula_core::registry::FleetContextAck;
        let handoff = Self::handoff_row_on(tx, fleet_key, target_key)
            .await?
            .ok_or_else(|| StoreError::Corrupt(format!("handoff {fleet_key} missing")))?;
        if handoff.desired_profile_key != profile_key || handoff.desired_revision != revision {
            return Ok(FleetContextAck::Stale);
        }

        let current_fence =
            crate::entities::fleet::fleets::Entity::find_by_id(fleet_key.to_string())
                .one(tx)
                .await?
                .map(|f| f.mutation_fence);
        if Some(expectation.mutation_fence) != current_fence {
            return Ok(FleetContextAck::Stale);
        }

        let Some(revision_row) = self.auth_revision_get_tx(tx, profile_key, revision).await? else {
            return Ok(FleetContextAck::Stale);
        };
        if revision_row.schema_version != 2 || revision_row.kind != "github_app" {
            return Err(StoreError::PolicyDenied {
                reason: "UnsupportedAuthFormat",
            });
        }
        let Some(context_json) = context_json else {
            return Ok(FleetContextAck::Stale);
        };

        let Some(context_row) = Self::context_row_on(tx, fleet_key, target_key).await? else {
            return Ok(FleetContextAck::Stale);
        };
        if context_row.desired_profile_key.as_deref() != Some(profile_key)
            || context_row.desired_revision != Some(revision)
            || context_row.desired_context_json != expectation.desired_context_json
        {
            return Ok(FleetContextAck::Stale);
        }
        if context_row.desired_fence != Some(expectation.mutation_fence) {
            return Ok(FleetContextAck::Stale);
        }
        let new_context: shaula_core::auth_context::ResolvedAuthContext =
            serde_json::from_str(context_json)
                .map_err(|e| StoreError::Corrupt(format!("resolved context invalid: {e}")))?;
        match &context_row.desired_context_json {
            Some(desired_json) => {
                let Ok(desired) = serde_json::from_str::<
                    shaula_core::auth_context::ResolvedAuthContext,
                >(desired_json) else {
                    return Err(StoreError::Corrupt(
                        "desired context intent unreadable".into(),
                    ));
                };
                if !new_context.completes(&desired) {
                    return Ok(FleetContextAck::IdentityDrift);
                }
            }
            None => return Ok(FleetContextAck::Stale),
        }
        let prior_observed = if let Some(observed_json) =
            context_row.observed_context_json.as_deref()
        {
            let observed: shaula_core::auth_context::ResolvedAuthContext =
                serde_json::from_str(observed_json)
                    .map_err(|e| StoreError::Corrupt(format!("observed context corrupt: {e}")))?;
            if context_row.observed_profile_key.as_deref() != Some(observed.profile_key.as_str())
                || context_row.observed_revision != Some(observed.revision)
                || !observed.has_complete_identity()
            {
                return Err(StoreError::Corrupt(
                    "observed context reference or identity mismatched".into(),
                ));
            }
            if let Some((key, revision)) = handoff
                .observed_profile_key
                .as_deref()
                .zip(handoff.observed_revision)
            {
                let auth = self
                    .auth_revision_get_tx(tx, key, revision)
                    .await?
                    .ok_or_else(|| StoreError::Corrupt("observed auth revision missing".into()))?;
                if auth.schema_version != 2 || auth.kind != "github_app" {
                    return Err(StoreError::PolicyDenied {
                        reason: "UnsupportedAuthFormat",
                    });
                }
                if key != observed.profile_key || revision != observed.revision {
                    return Err(StoreError::Corrupt(
                        "handoff observed reference disagrees with context".into(),
                    ));
                }
            } else {
                return Err(StoreError::Corrupt(
                    "context exists without observed handoff reference".into(),
                ));
            }
            if observed.target == new_context.target
                && !shaula_core::registry::auth_context_pins_agree(&observed, &new_context)
            {
                return Ok(FleetContextAck::IdentityDrift);
            }
            Some(observed)
        } else {
            None
        };

        self.auth_archive_context_tx(tx, fleet_key, &new_context)
            .await?;
        if let Some(observed) = &prior_observed {
            self.auth_archive_context_tx(tx, fleet_key, observed)
                .await?;
        }
        let canonical_target = new_context.target.target_key();
        if handoff.target_key.is_empty() && !canonical_target.is_empty() {
            fleet_auth_handoffs::Entity::delete_by_id((fleet_key.to_string(), String::new()))
                .exec(tx)
                .await?;
            fleet_auth_handoffs::Entity::insert(fleet_auth_handoffs::ActiveModel {
                fleet_key: Set(fleet_key.to_string()),
                target_key: Set(canonical_target.clone()),
                desired_profile_key: Set(handoff.desired_profile_key),
                desired_revision: Set(handoff.desired_revision),
                observed_profile_key: Set(Some(profile_key.to_string())),
                observed_revision: Set(Some(revision)),
                state: Set("Observed".to_string()),
                cleanup_only: Set(handoff.cleanup_only),
                attempts: Set(handoff.attempts),
                next_retry_at: Set(None),
                lease_owner: Set(handoff.lease_owner),
                lease_expires_at: Set(handoff.lease_expires_at),
                reason: Set(None),
            })
            .exec(tx)
            .await?;
        } else {
            let mut handoff_updated: fleet_auth_handoffs::ActiveModel = handoff.into();
            handoff_updated.observed_profile_key = Set(Some(profile_key.to_string()));
            handoff_updated.observed_revision = Set(Some(revision));
            handoff_updated.state = Set("Observed".to_string());
            handoff_updated.reason = Set(None);
            handoff_updated.next_retry_at = Set(None);
            fleet_auth_handoffs::Entity::update(handoff_updated)
                .exec(tx)
                .await?;
        }
        if context_row.target_key.is_empty() && !canonical_target.is_empty() {
            fleet_auth_contexts::Entity::delete_by_id((fleet_key.to_string(), String::new()))
                .exec(tx)
                .await?;
            fleet_auth_contexts::Entity::insert(fleet_auth_contexts::ActiveModel {
                fleet_key: Set(fleet_key.to_string()),
                target_key: Set(canonical_target),
                desired_profile_key: Set(context_row.desired_profile_key),
                desired_revision: Set(context_row.desired_revision),
                desired_fence: Set(context_row.desired_fence),
                desired_context_json: Set(context_row.desired_context_json),
                observed_profile_key: Set(Some(profile_key.to_string())),
                observed_revision: Set(Some(revision)),
                observed_context_json: Set(Some(context_json.to_string())),
                state: Set("Observed".to_string()),
                reason: Set(None),
                attempts: Set(context_row.attempts),
                next_retry_at: Set(None),
                updated_at: Set(context_row.updated_at),
            })
            .exec(tx)
            .await?;
        } else {
            let mut context_updated: fleet_auth_contexts::ActiveModel = context_row.into();
            context_updated.observed_profile_key = Set(Some(profile_key.to_string()));
            context_updated.observed_revision = Set(Some(revision));
            context_updated.observed_context_json = Set(Some(context_json.to_string()));
            context_updated.state = Set("Observed".to_string());
            context_updated.reason = Set(None);
            context_updated.next_retry_at = Set(None);
            fleet_auth_contexts::Entity::update(context_updated)
                .exec(tx)
                .await?;
        }
        Ok(FleetContextAck::Acknowledged)
    }
}
