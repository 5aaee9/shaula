//! Per-target [`FleetSupervisor`] leg inspection and construction.

use std::collections::HashMap;
use std::sync::Arc;

use shaula_core::auth_context::ResolvedAuthContext;
use shaula_core::error::{CoreError, CoreResult, ReasonCode};
use shaula_core::fleet::FleetSpec;
use shaula_core::github::{GitHubTarget, Label, ScaleSetIdentity};
use shaula_core::ports::GitHubAccessPort;
use shaula_core::registry::{FleetRevisionRow, FleetRuntimeGuard};
use shaula_daemon::apply_intent::LedgerApplyIntentSink;
use shaula_daemon::listener::{FleetListener, ListenerConfig, ListenerDeps};
use shaula_daemon::supervisor::{FleetSupervisor, FleetSupervisorConfig, FleetSupervisorDeps};

use crate::wiring::SupervisorWiring;

#[derive(Hash, PartialEq, Eq, Clone)]
pub(crate) struct LegCacheKey {
    pub target_key: String,
    pub is_draining: bool,
    pub desired: (String, i64),
    pub observed: Option<(String, i64)>,
    pub desired_context: Option<String>,
    pub observed_context: Option<String>,
    pub execution_contexts: Vec<(String, i64, Option<String>)>,
}

pub(crate) struct PreparedLeg {
    pub target: GitHubTarget,
    pub is_primary: bool,
    pub is_draining: bool,
    pub cache_key: LegCacheKey,
    pub exec_profile: String,
    pub exec_revision: i64,
    pub execution_ready: bool,
    pub observed_context: Option<ResolvedAuthContext>,
    pub execution_context_map: HashMap<(String, i64), ResolvedAuthContext>,
}

impl SupervisorWiring {
    pub(crate) async fn inspect_target_leg(
        &self,
        key: &str,
        latest: &FleetRevisionRow,
        target: GitHubTarget,
        is_primary: bool,
        is_draining: bool,
    ) -> CoreResult<Option<PreparedLeg>> {
        let target_key = target.target_key();
        let handoff = self.store.handoff_target_get(key, &target_key).await?;
        let context_row = self
            .store
            .fleet_auth_context_target_get(key, &target_key)
            .await?;
        let desired = handoff
            .as_ref()
            .map(|h| h.desired.clone())
            .unwrap_or_else(|| latest.auth_desired.clone());
        let observed = handoff.as_ref().and_then(|h| h.observed.clone());
        let (exec_profile, exec_revision) = observed.clone().unwrap_or_else(|| desired.clone());
        let exec_row = self
            .store
            .auth_revision_get(&exec_profile, exec_revision)
            .await?;
        if exec_row
            .as_ref()
            .is_none_or(|r| r.schema_version != 2 || r.kind != "github_app")
        {
            return Ok(None);
        }
        let mut observed_context = None;
        if let Some(row) = &context_row {
            if row.observed.as_ref() == Some(&(exec_profile.clone(), exec_revision)) {
                if let Some(json) = &row.observed_context_json {
                    let Ok(ctx) = serde_json::from_str::<ResolvedAuthContext>(json) else {
                        return Ok(None);
                    };
                    observed_context = Some(ctx);
                }
            }
        }
        if observed.is_some() {
            let Some(ctx) = &observed_context else {
                return Ok(None);
            };
            if ctx.profile_key != exec_profile
                || ctx.revision != exec_revision
                || !ctx.target.same_target(&target)
                || !ctx.has_complete_identity()
            {
                return Ok(None);
            }
        }
        let execution_ready = observed.is_some();
        let mut execution_contexts = Vec::new();
        let mut execution_context_map = HashMap::new();
        for (profile, rev) in self.store.auth_execution_refs(key).await? {
            let context = self
                .store
                .auth_target_execution_context_get(key, &target_key, &profile, rev)
                .await?;
            let json = context
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|_| {
                    CoreError::new(
                        ReasonCode::Internal,
                        "execution context serialization failed",
                    )
                })?;
            if let Some(ctx) = context {
                execution_context_map.insert((profile.clone(), rev), ctx);
            }
            execution_contexts.push((profile, rev, json));
        }
        execution_contexts.sort();
        let actual_target = observed_context
            .as_ref()
            .map(|c| c.target.clone())
            .unwrap_or(target);
        Ok(Some(PreparedLeg {
            target: actual_target,
            is_primary,
            is_draining,
            cache_key: LegCacheKey {
                target_key,
                is_draining,
                desired,
                observed,
                desired_context: context_row
                    .as_ref()
                    .and_then(|r| r.desired_context_json.clone()),
                observed_context: context_row
                    .as_ref()
                    .and_then(|r| r.observed_context_json.clone()),
                execution_contexts,
            },
            exec_profile,
            exec_revision,
            execution_ready,
            observed_context,
            execution_context_map,
        }))
    }

    pub(crate) async fn build_target_leg(
        &mut self,
        key: &str,
        spec: &FleetSpec,
        guard: &FleetRuntimeGuard,
        mut leg: PreparedLeg,
    ) -> CoreResult<Option<Arc<FleetSupervisor>>> {
        let Some(credential) = crate::wiring_credential::build_credential(
            &self.store,
            &leg.exec_profile,
            leg.exec_revision,
            &leg.target,
        )
        .await?
        else {
            return Ok(None);
        };
        let client = self
            .auth_worker_endpoints
            .probe_client(leg.target.clone(), credential, self.clock.clone())?
            .with_expected_context(leg.observed_context.clone());
        let github: Arc<dyn GitHubAccessPort> = Arc::new(client);
        let mut revision_clients = HashMap::new();
        for (profile, rev, _) in &leg.cache_key.execution_contexts {
            if profile == &leg.exec_profile && *rev == leg.exec_revision && leg.execution_ready {
                revision_clients.insert((profile.clone(), *rev), github.clone());
                continue;
            }
            let context = leg.execution_context_map.remove(&(profile.clone(), *rev));
            let row = self.store.auth_revision_get(profile, *rev).await?;
            if row.as_ref().is_none_or(|r| {
                r.schema_version != 2 || r.kind != "github_app" || context.is_none()
            }) {
                continue;
            }
            if context.as_ref().is_none_or(|c| {
                c.profile_key != *profile
                    || c.revision != *rev
                    || !c.target.same_target(&leg.target)
                    || !c.has_complete_identity()
            }) {
                continue;
            }
            let Some(cred) =
                crate::wiring_credential::build_credential(&self.store, profile, *rev, &leg.target)
                    .await?
            else {
                continue;
            };
            let rc = self
                .auth_worker_endpoints
                .probe_client(leg.target.clone(), cred, self.clock.clone())?
                .with_expected_context(context);
            revision_clients.insert(
                (profile.clone(), *rev),
                Arc::new(rc) as Arc<dyn GitHubAccessPort>,
            );
        }
        let Some(desired_credential) = crate::wiring_credential::build_credential(
            &self.store,
            &leg.cache_key.desired.0,
            leg.cache_key.desired.1,
            &leg.target,
        )
        .await?
        else {
            return Ok(None);
        };
        let handoff_github = Arc::new(self.auth_worker_endpoints.probe_client(
            leg.target.clone(),
            desired_credential,
            self.clock.clone(),
        )?);
        let identity = ScaleSetIdentity {
            target: leg.target.clone(),
            runner_group: spec.github.runner_group.clone(),
            scale_set_name: spec.github.scale_set_name.clone(),
        };
        let labels = spec
            .github
            .labels
            .iter()
            .map(|name| Label {
                name: name.clone(),
                label_type: "System".to_string(),
            })
            .collect();
        let listener_map_key = (key.to_owned(), leg.cache_key.target_key.clone());
        let listener = leg.observed_context.map(|auth_context| {
            if let Some(existing) = self.listeners.get(&listener_map_key) {
                if existing.matches(guard, &auth_context) {
                    return existing.clone();
                }
            }
            let created = Arc::new(FleetListener::new(
                ListenerConfig {
                    fleet_key: key.to_owned(),
                    guard: guard.clone(),
                    auth_context,
                    max_capacity: spec.capacity.max_runners,
                },
                ListenerDeps {
                    store: self.lifecycle.clone(),
                    github: github.clone(),
                    retained_clients: revision_clients.clone(),
                    gates: self.gates.clone(),
                    clock: self.clock.clone(),
                },
            ));
            self.listeners.insert(listener_map_key, created.clone());
            created
        });
        let sup = FleetSupervisor::new(
            FleetSupervisorDeps {
                limits: self.limits.clone(),
                store: self.lifecycle.clone(),
                handoff: self.store.clone(),
                github,
                runtime: self.runtime.clone(),
            },
            FleetSupervisorConfig {
                fleet_key: key.to_string(),
                capacity: shaula_core::capacity::CapacityPolicy {
                    min_runners: spec.capacity.min_runners,
                    max_runners: spec.capacity.max_runners,
                },
                work_root: self.work_root.clone(),
                operation_timeout: self.operation_timeout,
                artifact_root: self.artifact_root.clone(),
                apply_intent_sink: Arc::new(LedgerApplyIntentSink {
                    store: self.lifecycle.clone(),
                    gates: self.gates.clone(),
                }),
                labels,
                auth_profile_key: leg.exec_profile,
                auth_revision: leg.exec_revision,
            },
            identity,
        )
        .with_primary_target(leg.is_primary && !leg.is_draining)
        .with_runner_max_lifetime(self.runner_max_lifetime)
        .with_destroy_backoff(Arc::clone(&self.destroy_backoff))
        .with_handoff_github(handoff_github)
        .with_setup_info_issuer(self.setup_info_issuer.clone())
        .with_clock(self.clock.clone())
        .with_handoff_authority(leg.cache_key.desired)
        .with_execution_ready(leg.execution_ready)
        .with_runtime_guard(guard.clone())
        .with_listener(listener)
        .with_revision_clients(revision_clients);
        Ok(Some(Arc::new(sup)))
    }

    pub(crate) async fn resolve_draining_target(
        &self,
        key: &str,
        target_key: &str,
    ) -> CoreResult<Option<GitHubTarget>> {
        if let Some(ctx_row) = self
            .store
            .fleet_auth_context_target_get(key, target_key)
            .await?
        {
            if let Some(json) = ctx_row.observed_context_json.as_deref() {
                if let Ok(ctx) = serde_json::from_str::<ResolvedAuthContext>(json) {
                    return Ok(Some(ctx.target));
                }
            }
            if let Some(json) = ctx_row.desired_context_json.as_deref() {
                if let Ok(intent) = serde_json::from_str::<ResolvedAuthContext>(json) {
                    return Ok(Some(intent.target));
                }
            }
        }
        Ok(GitHubTarget::from_target_key(target_key))
    }
}
