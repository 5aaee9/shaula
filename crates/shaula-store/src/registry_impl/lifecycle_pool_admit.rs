//! Shared-pool generation admission helpers (spec 0037 §4–§6): member
//! loading and replayed member inputs. Pool-wide cap counting lives in
//! `generation_counts::member_occupancy`.

use sea_orm::{ColumnTrait, DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder};

use crate::entities::fleet::{fleet_revision_pool_members, fleet_revisions};
use crate::entities::template_pool::{template_pool_members, template_pool_revisions};

use super::core_err;
use super::mapping::{pool_failure_policy, pool_member_weight, template_inputs_from_json};
use shaula_core::error::CoreResult;
use shaula_core::template_pool::{FleetPoolRef, PoolFailurePolicy};

/// The normalized member shape both routing sources map into.
pub(crate) struct AdmitMember {
    pub member_key: String,
    pub template_profile_key: String,
    pub template_revision: i64,
    pub template_artifact_digest: String,
    pub template_attestation_id: String,
    pub template_inputs: serde_json::Map<String, serde_json::Value>,
    pub inputs_digest: String,
    pub weight: u32,
    pub max_runners: Option<i64>,
}

pub(crate) struct PoolRouting {
    pub members: Vec<AdmitMember>,
    pub failure_policy: PoolFailurePolicy,
    /// The shared-pool scope when this fleet revision routes through a
    /// pool revision; `None` for inline pools.
    pub pool_scope: Option<FleetPoolRef>,
}

/// Loads shared-pool routing rows for a frozen `(pool_key, pool_revision)`.
pub(crate) async fn load_shared_routing(
    tx: &DatabaseTransaction,
    pool_key: String,
    pool_revision: i64,
) -> CoreResult<PoolRouting> {
    let members = template_pool_members::Entity::find()
        .filter(template_pool_members::Column::PoolKey.eq(&pool_key))
        .filter(template_pool_members::Column::PoolRevision.eq(pool_revision))
        .all(tx)
        .await
        .map_err(|e| core_err(e.into()))?
        .into_iter()
        .map(|m| {
            Ok(AdmitMember {
                member_key: m.member_key,
                template_profile_key: m.template_profile_key,
                template_revision: m.template_revision,
                template_artifact_digest: m.template_artifact_digest,
                template_attestation_id: m.template_attestation_id,
                template_inputs: template_inputs_from_json(&m.template_inputs_json)
                    .map_err(core_err)?,
                inputs_digest: m.inputs_digest,
                weight: pool_member_weight(m.weight).map_err(core_err)?,
                max_runners: m.max_runners,
            })
        })
        .collect::<CoreResult<Vec<_>>>()?;
    let failure_policy = template_pool_revisions::Entity::find()
        .filter(template_pool_revisions::Column::PoolKey.eq(&pool_key))
        .filter(template_pool_revisions::Column::Revision.eq(pool_revision))
        .one(tx)
        .await
        .map_err(|e| core_err(e.into()))?
        .ok_or_else(|| {
            core_err(crate::store::StoreError::Corrupt(format!(
                "shared template pool revision {pool_key}:{pool_revision} is missing"
            )))
        })
        .and_then(|row| pool_failure_policy(&row.failure_policy).map_err(core_err))?;
    Ok(PoolRouting {
        members,
        failure_policy,
        pool_scope: Some((pool_key, pool_revision)),
    })
}

/// Loads inline-pool routing rows for a fleet revision (spec 0029).
pub(crate) async fn load_inline_routing(
    tx: &DatabaseTransaction,
    fleet_key: &str,
    fleet_revision: i64,
    failure_policy: PoolFailurePolicy,
) -> CoreResult<PoolRouting> {
    let inline_members = fleet_revision_pool_members::Entity::find()
        .filter(fleet_revision_pool_members::Column::FleetKey.eq(fleet_key))
        .filter(fleet_revision_pool_members::Column::FleetRevision.eq(fleet_revision))
        .all(tx)
        .await
        .map_err(|e| core_err(e.into()))?;
    let members = inline_members
        .into_iter()
        .map(|m| {
            Ok(AdmitMember {
                member_key: m.member_key,
                template_profile_key: m.template_profile_key,
                template_revision: m.template_revision,
                template_artifact_digest: m.template_artifact_digest,
                template_attestation_id: m.template_attestation_id,
                template_inputs: template_inputs_from_json(&m.template_inputs_json)
                    .map_err(core_err)?,
                inputs_digest: m.inputs_digest,
                weight: pool_member_weight(m.weight).map_err(core_err)?,
                max_runners: m.max_runners,
            })
        })
        .collect::<CoreResult<Vec<_>>>()?;
    Ok(PoolRouting {
        members,
        failure_policy,
        pool_scope: None,
    })
}

/// The inputs a replayed generation freezes: pool member rows when its
/// fleet revision routed through a shared pool.
pub(crate) async fn replay_member_inputs(
    tx: &DatabaseTransaction,
    fleet_key: &str,
    fleet_revision: i64,
    member_key: &str,
    inline_inputs: Option<serde_json::Map<String, serde_json::Value>>,
) -> CoreResult<serde_json::Map<String, serde_json::Value>> {
    let row = fleet_revisions::Entity::find()
        .filter(fleet_revisions::Column::FleetKey.eq(fleet_key))
        .filter(fleet_revisions::Column::Revision.eq(fleet_revision))
        .order_by_desc(fleet_revisions::Column::Revision)
        .one(tx)
        .await
        .map_err(|e| core_err(e.into()))?;
    if let Some((pool_key, pool_revision)) =
        row.and_then(|r| r.template_pool_ref.clone().zip(r.template_pool_revision))
    {
        if let Some(member) = template_pool_members::Entity::find()
            .filter(template_pool_members::Column::PoolKey.eq(&pool_key))
            .filter(template_pool_members::Column::PoolRevision.eq(pool_revision))
            .filter(template_pool_members::Column::MemberKey.eq(member_key))
            .one(tx)
            .await
            .map_err(|e| core_err(e.into()))?
        {
            return template_inputs_from_json(&member.template_inputs_json).map_err(core_err);
        }
        return Err(core_err(crate::store::StoreError::Corrupt(format!(
            "shared template pool member {pool_key}:{pool_revision}:{member_key} is missing"
        ))));
    }
    inline_inputs.ok_or_else(|| {
        core_err(crate::store::StoreError::Corrupt(format!(
            "inline template pool member {member_key} is missing from fleet revision"
        )))
    })
}

/// Outcome of weighted selection after applying health/availability policy
/// (spec 0037 §6).
pub(crate) enum PoolSelection {
    Selected(AdmitMember),
    Backpressure,
    NoEligibleMember,
}

/// Selects one member from the cap-eligible set according to `failure_policy`:
/// `Redistribute` filters out members currently in unhealthy cooldown and
/// renormalizes weights over healthy survivors; `Backpressure` draws from the
/// full cap-eligible set and pauses if the drawn member is unhealthy.
pub(crate) fn select_pool_member(
    cap_eligible: Vec<AdmitMember>,
    failure_policy: PoolFailurePolicy,
    health: &crate::pool_health::PoolMemberHealth,
    now: i64,
) -> CoreResult<PoolSelection> {
    let candidates: Vec<AdmitMember> = match failure_policy {
        PoolFailurePolicy::Redistribute => cap_eligible
            .into_iter()
            .filter(|m| !health.is_unhealthy(&m.template_profile_key, m.template_revision, now))
            .collect(),
        PoolFailurePolicy::Backpressure => cap_eligible,
    };
    if candidates.is_empty() {
        return Ok(PoolSelection::NoEligibleMember);
    }
    let weights: Vec<u32> = candidates.iter().map(|member| member.weight).collect();
    let index = loop {
        if let Some(index) = shaula_core::template_pool::weighted_member_index(
            &weights,
            uuid::Uuid::new_v4().as_u128(),
        ) {
            break index;
        }
    };
    let selected = candidates.into_iter().nth(index).ok_or_else(|| {
        core_err(crate::store::StoreError::Corrupt(
            "weighted pool selection index missing".into(),
        ))
    })?;
    if failure_policy == PoolFailurePolicy::Backpressure
        && health.is_unhealthy(
            &selected.template_profile_key,
            selected.template_revision,
            now,
        )
    {
        return Ok(PoolSelection::Backpressure);
    }
    Ok(PoolSelection::Selected(selected))
}
