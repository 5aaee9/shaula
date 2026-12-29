//! Test-only transport outage at the real Terraform final POST boundary.
use shaula_core::state_backend::*;
use shaula_core::worker::{wire::*, ControlCapability};
use shaula_store::http_state::SqliteStateBackend;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use uuid::Uuid;

/// Uses up one of the remaining faults; false when none is left.
fn take_one(remaining: &AtomicUsize) -> bool {
    let mut current = remaining.load(Ordering::Acquire);
    while current > 0 {
        match remaining.compare_exchange_weak(
            current,
            current - 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
    false
}

/// Signals `entered`, then withholds the message until `release`.
pub type Hold = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

pub struct ControlFaults {
    pub workers: Arc<shaula_daemon::workers::Workers>,
    pub lost_receipts: AtomicUsize,
    /// Delays the next Spawned acknowledgement: the apply has spawned but the
    /// daemon has not yet resolved its handover.
    pub hold_spawned: std::sync::Mutex<Option<Hold>>,
}

#[async_trait::async_trait]
impl WorkerControl for ControlFaults {
    async fn authenticate(&self, generation: Uuid, token: &ControlCapability) -> StateResult<()> {
        self.workers.authenticate(generation, token).await
    }
    async fn material(
        &self,
        generation: Uuid,
        token: &ControlCapability,
        id: Uuid,
    ) -> StateResult<Vec<u8>> {
        self.workers.material(generation, token, id).await
    }
    async fn logs(
        &self,
        generation: Uuid,
        token: &ControlCapability,
        request: LogRequest,
    ) -> StateResult<LogResponse> {
        self.workers.logs(generation, token, request).await
    }
    async fn call(
        &self,
        token: &ControlCapability,
        request: ControlRequest,
    ) -> StateResult<ControlResponse> {
        if matches!(request.message, ControlMessage::Spawned(_)) {
            let hold = self
                .hold_spawned
                .lock()
                .map_err(|_| StateError::Unavailable)?
                .take();
            if let Some((entered, release)) = hold {
                entered.notify_one();
                release.notified().await;
            }
        }
        let response = self.workers.call(token, request).await?;
        if matches!(response, ControlResponse::Desired(Directive::Complete(_)))
            && take_one(&self.lost_receipts)
        {
            // Durable completion has committed but the client sees a transport
            // failure instead of its acknowledgement. Retry must not reopen it.
            return Err(StateError::Unavailable);
        }
        Ok(response)
    }
}

pub struct StateFaults {
    pub backend: SqliteStateBackend,
    pub reject_empty_writes: AtomicBool,
    pub rejected: AtomicUsize,
}

#[async_trait::async_trait]
impl StateBackend for StateFaults {
    async fn authenticate(&self, access: &StateAccess) -> StateResult<()> {
        self.backend.authenticate(access).await
    }
    async fn read(&self, access: &StateAccess) -> StateResult<Option<StateSnapshot>> {
        self.backend.read(access).await
    }
    async fn lock(&self, access: &StateAccess, info: LockInfo) -> StateResult<()> {
        self.backend.lock(access, info).await
    }
    async fn unlock(&self, access: &StateAccess, id: &LockId) -> StateResult<()> {
        self.backend.unlock(access, id).await
    }
    async fn write(
        &self,
        access: &StateAccess,
        id: &LockId,
        document: StateDocument,
    ) -> StateResult<i64> {
        if document.managed_empty() && self.reject_empty_writes.load(Ordering::Acquire) {
            self.rejected.fetch_add(1, Ordering::AcqRel);
            return Err(StateError::Unavailable);
        }
        self.backend.write(access, id, document).await
    }
}
pub struct ReaperFaults {
    pub failures: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    pub inner: shaula_template::cleanup::ReceiptWorkspaceReaper,
}

#[async_trait::async_trait]
impl shaula_core::worker::cleanup::WorkspaceReaper for ReaperFaults {
    async fn reap(
        &self,
        request: shaula_core::worker::cleanup::WorkspaceCleanup,
    ) -> shaula_core::state_backend::StateResult<shaula_core::worker::cleanup::CleanupOutcome> {
        if take_one(&self.failures) {
            return Err(shaula_core::state_backend::StateError::Unavailable);
        }
        self.inner.reap(request).await
    }
}
