//! The sole SeaORM boundary: connection management, SQLite pragmas and
//! typed repositories. No `DatabaseConnection`, entity or ORM error escapes
//! this crate.

mod artifact_library;
mod artifact_metadata;
mod auth_dependents_repo;
mod auth_execution_repo;
mod auth_policy_repo;
mod auth_repo;
mod auth_v2_repo;
mod entities;
mod fleet_auth_ack;
mod fleet_auth_context_repo;
mod fleet_auth_repo;
mod fleet_observations;
mod fleet_repo;
mod generation_counts;
mod gitlab_pool_repo;
pub mod http_state;
mod jobs;
mod key_pages;
mod lifecycle_bootstrap;
mod lifecycle_repo;
mod listener_acquisitions;
mod listener_activity;
mod listener_demand;
mod listener_messages;
mod metrics;
pub mod operation_logs;
mod pool_health;
mod pool_repo;
mod query_ext;
pub mod registry_impl;
mod runtime_guards;
mod scaleset_ownership_repo;
pub mod setup_info;
mod shared_repo;
mod store;
mod template_activation;
mod template_repo;

pub use pool_health::{
    POOL_HEALTH_BASE_COOLDOWN_MS, POOL_HEALTH_CAP_COOLDOWN_MS, POOL_UNHEALTHY_THRESHOLD,
};
pub use store::{Store, StoreError, StoreResult};

/// True only when `json` parses as a `FleetSpec` whose provider is Forgejo;
/// unparseable specs are treated as non-Forgejo.
pub(crate) fn spec_is_forgejo(json: &str) -> bool {
    serde_json::from_str::<shaula_core::fleet::FleetSpec>(json)
        .is_ok_and(|spec| spec.kind == shaula_core::fleet::FleetProviderKind::Forgejo)
}

/// True when `json` parses as a Pool Fleet spec (Forgejo or GitLab): no Auth
/// Handoff or installation context. Unparseable specs are treated as GitHub.
/// Extracts 1..=N GitHub targets from either `github.targets` or legacy
/// `github.target`, supporting partial fixture JSON in store unit tests.
pub(crate) fn github_targets_from_spec_json(
    spec_json: &str,
) -> StoreResult<Vec<shaula_core::github::GitHubTarget>> {
    let value: serde_json::Value = serde_json::from_str(spec_json)
        .map_err(|e| StoreError::Corrupt(format!("fleet spec json corrupt: {e}")))?;
    let github = value
        .get("github")
        .ok_or_else(|| StoreError::Corrupt("fleet spec has no github section".into()))?;
    if let Some(targets_val) = github.get("targets") {
        let targets: Vec<shaula_core::github::GitHubTarget> =
            serde_json::from_value(targets_val.clone()).map_err(|e| {
                StoreError::Corrupt(format!("fleet spec has invalid github targets: {e}"))
            })?;
        if targets.is_empty() {
            return Err(StoreError::Corrupt(
                "fleet spec github targets cannot be empty".into(),
            ));
        }
        return Ok(targets);
    }
    let target_val = github
        .get("target")
        .ok_or_else(|| StoreError::Corrupt("fleet spec has no valid github target".into()))?;
    let target: shaula_core::github::GitHubTarget = serde_json::from_value(target_val.clone())
        .map_err(|e| StoreError::Corrupt(format!("fleet spec has no valid github target: {e}")))?;
    Ok(vec![target])
}

pub(crate) fn spec_is_pool(json: &str) -> bool {
    serde_json::from_str::<shaula_core::fleet::FleetSpec>(json)
        .is_ok_and(|spec| spec.kind.is_pool())
}

#[cfg(test)]
mod tests {
    mod apply_fence;
    mod auth_concurrency;
    mod auth_execution;
    mod auth_execution_guards;
    mod auth_fixture;
    mod auth_handoff_failures;
    mod auth_rotation;
    mod auth_v2;
    mod auth_v2_context;
    mod auth_validation_results;
    mod diagnostics;
    mod fleet_convergence;
    mod fleet_inputs_fence;
    mod forgejo_auth_rotation;
    mod forgejo_job_migration;
    mod forgejo_job_worker;
    mod forgejo_jobs_isolation;
    mod forgejo_lifetime;
    mod forgejo_pool;
    mod forgejo_pool_fakes;
    mod forgejo_pool_fences;
    mod forgejo_pool_support;
    mod forgejo_weighted;
    mod listener_activity;
    mod listener_lifecycle;
    pub(crate) mod listener_messages;
    mod listener_recovery;
    mod migration_format;
    mod persistence;
    mod profile_retirement;
    mod profile_retirement_refs;
    mod profile_retirement_support;
    mod profiles;
    mod profiles_attestation;
    mod runner_lifetime_migration;
    mod runtime_observations;
    mod runtime_sessions;
    mod scale_set_ownership;
    mod session_support;
    mod template_activation;
    mod template_activation_support;
    mod template_scan;
    mod template_source_migration;
    mod template_source_migration_support;
    mod write_contention;
}

mod personal_tokens;

mod diagnostics;
