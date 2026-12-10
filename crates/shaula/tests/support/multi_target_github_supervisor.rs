//! Per-target MultiTargetSupervisor assembly for the E2E harness.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use shaula_core::auth_context::{
    resolve_desired_context, DesiredContextResolution, ResolvedAuthContext,
};
use shaula_core::fleet::FleetSpec;
use shaula_core::github::{GitHubTarget, Label, ScaleSetIdentity};
use shaula_core::ports::{Clock, GitHubAccessPort};
use shaula_core::registry::{
    AuthExecutionStore, AuthProfileStore, FleetRuntimeGuard, FleetStore, HandoffStore,
    LifecycleStore,
};
use shaula_core::secret::SecretString;
use shaula_daemon::apply_intent::LedgerApplyIntentSink;
use shaula_daemon::listener::{FleetListener, ListenerConfig, ListenerDeps};
use shaula_daemon::multi_target_supervisor::MultiTargetSupervisor;
use shaula_daemon::supervisor::{FleetSupervisor, FleetSupervisorConfig, FleetSupervisorDeps};
use shaula_scaleset::client::production_http_client;
use shaula_scaleset::{Credential, ScalesetClient};

use super::super::mock::TestResult;
use super::MultiTargetE2eHarness;

struct LegBuildSpec<'a> {
    fleet_key: &'a str,
    fallback_desired: &'a (String, i64),
    spec: &'a FleetSpec,
    guard: &'a FleetRuntimeGuard,
    target: GitHubTarget,
    is_primary: bool,
    is_draining: bool,
}

impl MultiTargetE2eHarness {
    pub(super) async fn build_supervisor(
        &mut self,
        key: &str,
    ) -> TestResult<Option<MultiTargetSupervisor>> {
        let Some(head) = self.store.fleet_get(key).await? else {
            return Ok(None);
        };
        if head.tombstone {
            return Ok(None);
        }
        let Some(latest) = self.store.fleet_revision_latest(key).await? else {
            return Ok(None);
        };
        let spec: FleetSpec = serde_json::from_str(&latest.spec_json)?;
        let guard = FleetRuntimeGuard::from(&head);
        let desired_keys: BTreeSet<String> =
            spec.github.targets.iter().map(|t| t.target_key()).collect();
        let mut active = Vec::new();
        for (idx, target) in spec.github.targets.iter().enumerate() {
            let leg_spec = LegBuildSpec {
                fleet_key: key,
                fallback_desired: &latest.auth_desired,
                spec: &spec,
                guard: &guard,
                target: target.clone(),
                is_primary: idx == 0,
                is_draining: false,
            };
            if let Some(leg) = self.build_leg(&leg_spec).await? {
                active.push(leg);
            }
        }
        let mut draining_keys = BTreeSet::new();
        for row in self.store.handoff_list(key).await? {
            if !row.target_key.is_empty() && !desired_keys.contains(&row.target_key) {
                draining_keys.insert(row.target_key);
            }
        }
        for gen in self.store.generations_for_fleet(key).await? {
            if !gen.state.is_terminal() {
                if let Some(tk) = gen.target_key {
                    if !tk.is_empty() && !desired_keys.contains(&tk) {
                        draining_keys.insert(tk);
                    }
                }
            }
        }
        let mut draining = Vec::new();
        for tk in draining_keys {
            if let Some(target) = GitHubTarget::from_target_key(&tk) {
                let leg_spec = LegBuildSpec {
                    fleet_key: key,
                    fallback_desired: &latest.auth_desired,
                    spec: &spec,
                    guard: &guard,
                    target,
                    is_primary: false,
                    is_draining: true,
                };
                if let Some(leg) = self.build_leg(&leg_spec).await? {
                    draining.push(leg);
                }
            }
        }
        Ok(Some(MultiTargetSupervisor::new(active, draining)))
    }

    async fn build_leg(
        &mut self,
        req: &LegBuildSpec<'_>,
    ) -> TestResult<Option<Arc<FleetSupervisor>>> {
        let tk = req.target.target_key();
        let handoff = self.store.handoff_target_get(req.fleet_key, &tk).await?;
        let ctx_row = self
            .store
            .fleet_auth_context_target_get(req.fleet_key, &tk)
            .await?;
        let desired = handoff
            .as_ref()
            .map(|h| h.desired.clone())
            .unwrap_or_else(|| req.fallback_desired.clone());
        let observed = handoff.as_ref().and_then(|h| h.observed.clone());
        let (exec_p, exec_r) = observed.clone().unwrap_or_else(|| desired.clone());
        let observed_ctx = ctx_row
            .as_ref()
            .and_then(|r| r.observed_context_json.as_deref())
            .and_then(|j| serde_json::from_str::<ResolvedAuthContext>(j).ok());
        let actual_target = observed_ctx
            .as_ref()
            .map(|c| c.target.clone())
            .unwrap_or_else(|| req.target.clone());
        let Some(exec_cred) = self.credential(&exec_p, exec_r, &actual_target).await? else {
            return Ok(None);
        };
        let Some(desired_cred) = self
            .credential(&desired.0, desired.1, &actual_target)
            .await?
        else {
            return Ok(None);
        };
        let http = production_http_client()?;
        let clock_dyn: Arc<dyn Clock> = self.clock.clone();
        let client = ScalesetClient::with_local_servers(
            actual_target.clone(),
            exec_cred,
            self.mock.base.clone(),
            clock_dyn.clone(),
            http.clone(),
        )
        .with_expected_context(observed_ctx.clone());
        let github: Arc<dyn GitHubAccessPort> = Arc::new(client);
        let handoff_github = Arc::new(ScalesetClient::with_local_servers(
            actual_target.clone(),
            desired_cred,
            self.mock.base.clone(),
            clock_dyn.clone(),
            http,
        ));
        let mut rev_clients = HashMap::new();
        for (p, r) in self.store.auth_execution_refs(req.fleet_key).await? {
            if p == exec_p && r == exec_r && observed.is_some() {
                rev_clients.insert((p, r), github.clone());
            }
        }
        let listener_key = (req.fleet_key.to_string(), tk);
        let listener = observed_ctx.map(|auth_context| {
            if let Some(existing) = self.listeners.get(&listener_key) {
                if existing.matches(req.guard, &auth_context) {
                    return existing.clone();
                }
            }
            let created = Arc::new(FleetListener::new(
                ListenerConfig {
                    fleet_key: req.fleet_key.to_string(),
                    guard: req.guard.clone(),
                    auth_context,
                    max_capacity: req.spec.capacity.max_runners,
                },
                ListenerDeps {
                    store: self.store.clone(),
                    github: github.clone(),
                    retained_clients: rev_clients.clone(),
                    gates: self.gates.clone(),
                    clock: clock_dyn.clone(),
                },
            ));
            self.listeners.insert(listener_key, created.clone());
            created
        });
        let labels = req
            .spec
            .github
            .labels
            .iter()
            .map(|name| Label {
                name: name.clone(),
                label_type: "System".into(),
            })
            .collect();
        let sup = FleetSupervisor::new(
            FleetSupervisorDeps {
                limits: self.limits.clone(),
                store: self.store.clone(),
                handoff: self.store.clone(),
                github,
                runtime: self.runtime.clone(),
            },
            FleetSupervisorConfig {
                fleet_key: req.fleet_key.to_string(),
                capacity: req.spec.capacity,
                work_root: self.work_root.clone(),
                operation_timeout: Duration::from_secs(5),
                artifact_root: self.artifact_root.clone(),
                apply_intent_sink: Arc::new(LedgerApplyIntentSink {
                    store: self.store.clone(),
                    gates: self.gates.clone(),
                }),
                labels,
                auth_profile_key: exec_p,
                auth_revision: exec_r,
            },
            ScaleSetIdentity {
                target: actual_target,
                runner_group: req.spec.github.runner_group.clone(),
                scale_set_name: req.spec.github.scale_set_name.clone(),
            },
        )
        .with_primary_target(req.is_primary && !req.is_draining)
        .with_handoff_github(handoff_github)
        .with_clock(clock_dyn)
        .with_handoff_authority(desired)
        .with_execution_ready(observed.is_some())
        .with_runtime_guard(req.guard.clone())
        .with_listener(listener)
        .with_revision_clients(rev_clients);
        Ok(Some(Arc::new(sup)))
    }

    async fn credential(
        &self,
        profile: &str,
        rev: i64,
        target: &GitHubTarget,
    ) -> TestResult<Option<Credential>> {
        let Some(row) = self.store.auth_revision_get(profile, rev).await? else {
            return Ok(None);
        };
        let Some(policy) = row.target_policy()? else {
            return Ok(None);
        };
        let bindings = self.store.auth_bindings_get(profile, rev).await?;
        let app_id = row.app_id.unwrap_or_default();
        let DesiredContextResolution::Resolved(ctx) =
            resolve_desired_context(profile, rev, &app_id, &policy, &bindings, target)
        else {
            return Ok(None);
        };
        let Some(binding) = bindings
            .into_iter()
            .find(|b| ctx.matches_ref_and_binding(profile, rev, b))
        else {
            return Ok(None);
        };
        let Some(bytes) = self.store.auth_credential_bytes(profile, rev).await? else {
            return Ok(None);
        };
        Ok(Some(Credential::GitHubApp {
            client_id: app_id,
            installation_id: binding.installation_id,
            private_key: SecretString::new(String::from_utf8_lossy(&bytes).into_owned()),
        }))
    }
}
