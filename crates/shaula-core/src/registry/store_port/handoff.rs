//! Fleet auth handoff tuples and Resolved Auth Context persistence.

use async_trait::async_trait;

use super::{AuthHandoffRow, FleetAuthContextRow};
use crate::error::CoreResult;
use crate::registry::auth_port::FleetContextAck;

#[async_trait]
pub trait HandoffStore: Send + Sync {
    async fn handoff_get(&self, fleet_key: &str) -> CoreResult<Option<AuthHandoffRow>>;
    /// Durably advances the observed auth tuple after successful
    /// classification. With `context_json` (a v2 exact Resolved Auth
    /// Context), the observed context advances in the SAME transaction
    /// after the durable-pin check; a pin conflict writes NOTHING and
    /// reports [`FleetContextAck::IdentityDrift`].
    async fn handoff_acknowledge(
        &self,
        fleet_key: &str,
        profile_key: &str,
        revision: i64,
        context_json: Option<&str>,
        expectation: &crate::registry::AuthHandoffExpectation,
    ) -> CoreResult<FleetContextAck>;
    /// Records a failed proof only while its captured authority is current.
    /// False means stale work was discarded without changing either rollout.
    async fn handoff_mark_blocked(
        &self,
        fleet_key: &str,
        authority: &(String, i64),
        expectation: &crate::registry::AuthHandoffExpectation,
        reason: &str,
        retry_at: i64,
    ) -> CoreResult<bool>;
    /// The persisted desired/observed Resolved Auth Context of a fleet.
    async fn fleet_auth_context_get(
        &self,
        fleet_key: &str,
    ) -> CoreResult<Option<FleetAuthContextRow>>;
    /// Marks the context resolution blocked with a sanitized reason and
    /// bounded retry deadline.
    async fn fleet_auth_context_block(
        &self,
        fleet_key: &str,
        reason: &str,
        retry_at: i64,
        now: i64,
    ) -> CoreResult<()>;

    async fn handoff_target_get(
        &self,
        fleet_key: &str,
        _target_key: &str,
    ) -> CoreResult<Option<AuthHandoffRow>> {
        self.handoff_get(fleet_key).await
    }
    async fn handoff_list(&self, fleet_key: &str) -> CoreResult<Vec<AuthHandoffRow>> {
        Ok(self.handoff_get(fleet_key).await?.into_iter().collect())
    }
    async fn handoff_target_acknowledge(
        &self,
        fleet_key: &str,
        _target_key: &str,
        profile_key: &str,
        revision: i64,
        context_json: Option<&str>,
        expectation: &crate::registry::AuthHandoffExpectation,
    ) -> CoreResult<FleetContextAck> {
        self.handoff_acknowledge(fleet_key, profile_key, revision, context_json, expectation)
            .await
    }
    async fn handoff_target_mark_blocked(
        &self,
        fleet_key: &str,
        _target_key: &str,
        authority: &(String, i64),
        expectation: &crate::registry::AuthHandoffExpectation,
        reason: &str,
        retry_at: i64,
    ) -> CoreResult<bool> {
        self.handoff_mark_blocked(fleet_key, authority, expectation, reason, retry_at)
            .await
    }
    /// Removes a `cleanup_only` target handoff/context row once the removed
    /// target has drained all generations, sessions and open acquisitions.
    async fn handoff_target_delete_cleanup(
        &self,
        _fleet_key: &str,
        _target_key: &str,
    ) -> CoreResult<bool> {
        Ok(false)
    }
    async fn fleet_auth_context_target_get(
        &self,
        fleet_key: &str,
        _target_key: &str,
    ) -> CoreResult<Option<FleetAuthContextRow>> {
        self.fleet_auth_context_get(fleet_key).await
    }
    async fn fleet_auth_context_list(
        &self,
        fleet_key: &str,
    ) -> CoreResult<Vec<FleetAuthContextRow>> {
        Ok(self
            .fleet_auth_context_get(fleet_key)
            .await?
            .into_iter()
            .collect())
    }
    async fn fleet_auth_context_target_block(
        &self,
        fleet_key: &str,
        _target_key: &str,
        reason: &str,
        retry_at: i64,
        now: i64,
    ) -> CoreResult<()> {
        self.fleet_auth_context_block(fleet_key, reason, retry_at, now)
            .await
    }
}
