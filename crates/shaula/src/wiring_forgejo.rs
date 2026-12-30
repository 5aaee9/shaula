//! Forgejo composition never enters the GitHub handoff/session path.

use super::SupervisorWiring;
use shaula_core::error::{CoreError, CoreResult, ReasonCode};
use shaula_core::fleet::FleetProviderKind;
use shaula_core::registry::FleetRuntimeGuard;
use shaula_daemon::apply_intent::LedgerApplyIntentSink;
use shaula_daemon::forgejo_supervisor::{ForgejoPoolSupervisor, ForgejoPoolSupervisorDeps};
use std::sync::Arc;

impl SupervisorWiring {
    pub(super) async fn forgejo_supervisor_for(
        &mut self,
        key: &str,
        revision: i64,
    ) -> CoreResult<Option<Arc<ForgejoPoolSupervisor>>> {
        let Some(head) = self.store.fleet_get(key).await? else {
            return Ok(None);
        };
        use shaula_core::diagnostics::*;
        let mut diagnostic = Capture::start(
            self.store.diagnostic_sink(),
            Guard::fleet(key, &FleetRuntimeGuard::from(&head)),
            Lane::Assembly,
            QuestionId::ScaleUp,
            self.clock.now_unix_ms(),
        );
        diagnostic.reason(Code::ControlDependencyUnavailable, StageId::Authority, true);
        let Some(latest) = self.store.fleet_revision_latest(key).await? else {
            return Ok(None);
        };
        // DELETE advances the head/fence, not the immutable specification.
        if head.tombstone
            || head.desired_revision != revision
            || (!head.deletion_marker && latest.revision != revision)
        {
            return Ok(None);
        }
        let spec = serde_json::from_str::<shaula_core::fleet::FleetSpec>(&latest.spec_json)
            .map_err(|_| CoreError::new(ReasonCode::SpecInvalid, "stored Fleet spec is invalid"))?;
        if spec.kind != FleetProviderKind::Forgejo {
            return Ok(None);
        }
        let Some(section) = spec.forgejo.as_ref() else {
            return Ok(None);
        };
        let (profile, mut auth_revision) = latest.auth_desired;
        // A revoked predecessor must not strand a deleting Fleet. Forgejo
        // profile targets (and User principal IDs) are immutable on rotation.
        if head.deletion_marker {
            if let Some(active) = self
                .store
                .auth_profile_get(&profile)
                .await?
                .and_then(|p| p.active_revision)
            {
                auth_revision = active;
            }
        }
        let cache_key = super::PoolCacheKey {
            fleet: key.to_owned(),
            incarnation: head.incarnation.clone(),
            desired_revision: head.desired_revision,
            mutation_fence: head.mutation_fence,
            deletion_marker: head.deletion_marker,
            auth_profile: profile.clone(),
            auth_revision,
        };
        if let Some(cached) = self.forgejo_cache.get(&cache_key) {
            diagnostic.0 = None;
            return Ok(Some(Arc::clone(cached)));
        }
        let Some(forgejo) = crate::wiring_credential::build_forgejo_client(
            &self.store,
            &profile,
            auth_revision,
            &section.target(),
        )
        .await?
        else {
            return Ok(None);
        };
        let supervisor = Arc::new(
            ForgejoPoolSupervisor::new(
                key,
                section,
                spec.capacity,
                ForgejoPoolSupervisorDeps {
                    guard: FleetRuntimeGuard::from(&head),
                    auth: (profile, auth_revision),
                    gates: self.gates.clone(),
                    store: self.store.clone(),
                    lifecycle: self.lifecycle.clone(),
                    forgejo,
                    clock: self.clock.clone(),
                    runtime: self.runtime.clone(),
                    apply_intent_sink: Arc::new(LedgerApplyIntentSink {
                        store: self.lifecycle.clone(),
                        gates: self.gates.clone(),
                    }),
                    create_limit: self.limits.create.clone(),
                    destroy_limit: self.limits.destroy.clone(),
                    template_create: self.limits.template_create.clone(),
                    work_root: self.work_root.clone(),
                    artifact_root: self.artifact_root.clone(),
                    operation_timeout: self.operation_timeout,
                    setup_info_issuer: self.setup_info_issuer.clone(),
                },
            )?
            .with_runner_max_lifetime(self.runner_max_lifetime)
            .with_destroy_backoff(Arc::clone(&self.destroy_backoff)),
        );
        self.forgejo_cache.retain(|k, _| k.fleet != key);
        self.forgejo_cache
            .insert(cache_key, Arc::clone(&supervisor));
        diagnostic.0 = None;
        Ok(Some(supervisor))
    }
}
