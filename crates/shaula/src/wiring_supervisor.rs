//! Multi-target Fleet client construction from exact desired and observed auth authority.

use std::collections::BTreeSet;
use std::sync::Arc;

use shaula_core::error::CoreResult;
use shaula_core::registry::FleetRuntimeGuard;
use shaula_daemon::multi_target_supervisor::MultiTargetSupervisor;

use super::SupervisorWiring;
use leg::LegCacheKey;

#[path = "wiring_supervisor_leg.rs"]
mod leg;

#[derive(Hash, PartialEq, Eq, Clone)]
pub(super) struct SupervisorCacheKey {
    pub fleet: String,
    phase: String,
    fleet_revision: i64,
    fence: i64,
    legs: Vec<LegCacheKey>,
}

#[cfg(test)]
#[path = "wiring_unsupported_auth_tests.rs"]
mod unsupported_auth_tests;

impl SupervisorWiring {
    pub(super) async fn supervisor_for(
        &mut self,
        key: &str,
        revision: i64,
        phase: &str,
    ) -> CoreResult<Option<Arc<MultiTargetSupervisor>>> {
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
        if head.desired_revision != revision || head.tombstone {
            return Ok(None);
        }
        let Some(latest) = self.store.fleet_revision_latest(key).await? else {
            return Ok(None);
        };
        if head.deletion_marker {
            if latest.revision >= head.desired_revision {
                return Ok(None);
            }
        } else if latest.revision != head.desired_revision {
            return Ok(None);
        }
        let Ok(spec) = serde_json::from_str::<shaula_core::fleet::FleetSpec>(&latest.spec_json)
        else {
            return Ok(None);
        };
        let desired_keys: BTreeSet<String> =
            spec.github.targets.iter().map(|t| t.target_key()).collect();
        let mut prepared_active = Vec::with_capacity(spec.github.targets.len());
        for (idx, target) in spec.github.targets.iter().enumerate() {
            let Some(leg) = self
                .inspect_target_leg(key, &latest, target.clone(), idx == 0, false)
                .await?
            else {
                return Ok(None);
            };
            prepared_active.push(leg);
        }
        let mut draining_keys = BTreeSet::new();
        for row in self.store.handoff_list(key).await? {
            if !row.target_key.is_empty() && !desired_keys.contains(&row.target_key) {
                draining_keys.insert(row.target_key);
            }
        }
        for gen in self.lifecycle.generations_for_fleet(key).await? {
            if !gen.state.is_terminal() {
                if let Some(tk) = gen.target_key {
                    if !tk.is_empty() && !desired_keys.contains(&tk) {
                        draining_keys.insert(tk);
                    }
                }
            }
        }
        let mut prepared_draining = Vec::new();
        for tk in &draining_keys {
            if let Some(target) = self.resolve_draining_target(key, tk).await? {
                if let Some(leg) = self
                    .inspect_target_leg(key, &latest, target, false, true)
                    .await?
                {
                    prepared_draining.push(leg);
                }
            }
        }
        let guard = FleetRuntimeGuard::from(&head);
        let mut legs_key = Vec::with_capacity(prepared_active.len() + prepared_draining.len());
        for leg in prepared_active.iter().chain(prepared_draining.iter()) {
            legs_key.push(leg.cache_key.clone());
        }
        let cache_key = SupervisorCacheKey {
            fleet: key.to_string(),
            phase: phase.to_string(),
            fleet_revision: revision,
            fence: guard.mutation_fence,
            legs: legs_key,
        };
        if !self.cache.contains_key(&cache_key) {
            let mut active = Vec::with_capacity(prepared_active.len());
            for leg in prepared_active {
                let Some(sup) = self.build_target_leg(key, &spec, &guard, leg).await? else {
                    return Ok(None);
                };
                active.push(sup);
            }
            let mut draining = Vec::with_capacity(prepared_draining.len());
            for leg in prepared_draining {
                if let Some(sup) = self.build_target_leg(key, &spec, &guard, leg).await? {
                    draining.push(sup);
                }
            }
            let live_leg_targets: BTreeSet<String> = active
                .iter()
                .chain(draining.iter())
                .map(|s| s.target_key())
                .collect();
            self.listeners
                .retain(|(fk, tk), _| fk != key || live_leg_targets.contains(tk));
            self.cache.retain(|k, _| k.fleet != key);
            self.cache.insert(
                cache_key.clone(),
                Arc::new(MultiTargetSupervisor::new(active, draining)),
            );
        }
        let supervisor = self.cache[&cache_key].clone();
        diagnostic.0 = None;
        Ok(Some(supervisor))
    }
}
