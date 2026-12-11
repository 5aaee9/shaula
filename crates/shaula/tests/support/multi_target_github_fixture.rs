//! Full-stack HTTP + SQLite + MultiTargetSupervisor harness for E2E verification.

#[path = "multi_target_github_supervisor.rs"]
mod supervisor;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use serde::Serialize;
use serde_json::{json, Value};
use shaula_core::ports::Clock;
use shaula_core::registry::{AuthProfileStore, ControlPlaneStore};
use shaula_daemon::auth_validation::github::{validate_v2, Verdict};
use shaula_daemon::effect_gate::FleetEffectGates;
use shaula_daemon::listener::FleetListener;
use shaula_daemon::service::ControlPlane;
use shaula_daemon::supervisor::LifecycleLimits;
use shaula_scaleset::validation::{GitHubValidation, WorkerEndpoints};
use shaula_store::registry_impl::SqliteControlPlane;
use shaula_store::Store;
use tokio::sync::Semaphore;
use tower::ServiceExt;

use super::mock::{MultiTargetGitHubMock, TargetBrokerSnapshot, TestResult, APP_ID};
use super::oidc;
use super::runtime::{
    build_attestation_body, build_template_artifact, write_engine_stub, ArtifactDirPublisher,
    RecordingRuntime, StepClock,
};

pub struct MultiTargetE2eHarness {
    _temp: tempfile::TempDir,
    pub app: Router,
    pub store: Arc<SqliteControlPlane>,
    pub mock: Arc<MultiTargetGitHubMock>,
    pub runtime: Arc<RecordingRuntime>,
    pub clock: Arc<StepClock>,
    engine: PathBuf,
    pub(self) work_root: PathBuf,
    pub(self) artifact_root: PathBuf,
    pub(self) gates: Arc<FleetEffectGates>,
    pub(self) limits: LifecycleLimits,
    pub(self) listeners: HashMap<(String, String), Arc<FleetListener>>,
}

impl MultiTargetE2eHarness {
    pub async fn new() -> TestResult<Self> {
        std::env::set_var("SHAULA_ENGINE_FENCE_EXE", env!("CARGO_BIN_EXE_shaula"));
        let temp = tempfile::tempdir()?;
        let artifact_root = temp.path().join("artifacts");
        let work_root = temp.path().join("work");
        let data_dir = temp.path().join("data");
        std::fs::create_dir_all(&artifact_root)?;
        std::fs::create_dir_all(&work_root)?;
        std::fs::create_dir_all(&data_dir)?;

        let db = Store::open(&data_dir.join("shaula.db")).await?;
        db.migrate().await?;
        let store = Arc::new(SqliteControlPlane::new(db, artifact_root.clone()));
        let clock = Arc::new(StepClock(AtomicI64::new(1_800_000_000_000)));
        let clock_dyn: Arc<dyn Clock> = clock.clone();
        let engine = write_engine_stub(&temp.path().join("engine"))?;
        let service = Arc::new(ControlPlane::new(
            store.clone(),
            clock_dyn,
            b"test-bindings-key".to_vec(),
            100,
            engine.clone(),
        ));
        service.set_ready(true);
        let gates = service.effect_gates();
        let provider = oidc::provider();
        let token_oidc = provider.oidc().await;
        let app = shaula_http::router::build_router(shaula_http::router::AppState {
            access_tokens: None,
            auth_installation_link: None,
            fleets: service.clone(),
            profiles: service.clone(),
            pools: service.clone(),
            health: service,
            oidc: token_oidc,
            body_limit: 64 * 1024 * 1024,
            request_body_limit: 64 * 1024 * 1024,
            jobs: None,
            logs: None,
            artifact_publisher: Arc::new(ArtifactDirPublisher {
                root: artifact_root.clone(),
            }),
        });
        let mock = MultiTargetGitHubMock::start().await?;
        let harness = Self {
            _temp: temp,
            app,
            store,
            mock,
            runtime: Arc::new(RecordingRuntime::new()),
            clock,
            engine,
            work_root,
            artifact_root,
            gates,
            limits: LifecycleLimits {
                create: Arc::new(Semaphore::new(4)),
                destroy: Arc::new(Semaphore::new(4)),
                template_create: Default::default(),
            },
            listeners: HashMap::new(),
        };
        harness.seed_template_and_auth().await?;
        Ok(harness)
    }

    async fn seed_template_and_auth(&self) -> TestResult {
        let (digest, bytes) = build_template_artifact()?;
        let art_req = Request::builder()
            .method("PUT")
            .uri(format!("/api/v1/template-artifacts/{digest}"))
            .header("authorization", Self::bearer_header())
            .body(Body::from(bytes))?;
        let art_resp = self.app.clone().oneshot(art_req).await?;
        if art_resp.status() != StatusCode::CREATED {
            return Err(format!("artifact publish failed: {}", art_resp.status()).into());
        }
        let tpl_body = json!({
            "artifact_digest": digest,
            "engine_ref": "terraform",
            "bindings": { "namespace": "actions-runners", "kubeconfig": "secret-kubeconfig" },
            "fleet_input_policy": {}
        });
        let (tpl_status, _, _) = self
            .http(
                "PUT",
                "/api/v1/template-profiles/k8s-linux",
                Some("*"),
                None,
                Some(tpl_body.to_string()),
            )
            .await?;
        if tpl_status != StatusCode::ACCEPTED {
            return Err(format!("template PUT failed: {tpl_status}").into());
        }
        self.store.periodic_scan(self.now_ms() + 1_000).await?;
        let att_body =
            build_attestation_body(&self.store, &digest, "k8s-linux", 1, &self.engine).await?;
        let (att_status, _, att_err) = self
            .http(
                "PUT",
                "/api/v1/template-profiles/k8s-linux/revisions/1/attestations/att",
                Some("*"),
                None,
                Some(att_body),
            )
            .await?;
        if att_status != StatusCode::CREATED {
            return Err(format!("attestation PUT failed: {att_status} {att_err}").into());
        }

        let pem_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../shaula-scaleset/tests/fixtures/app.private.pem");
        let pem = std::fs::read_to_string(pem_path)?;
        let auth_body = json!({
            "kind": "github_app",
            "schema_version": 2,
            "app_id": APP_ID.to_string(),
            "private_key": pem,
            "target_policy": [
                { "kind": "organization", "owner": "acme-org" },
                { "kind": "repository", "owner": "acme-org", "repository": "service-api" },
                { "kind": "organization", "owner": "beta-labs" }
            ]
        });
        let (status, _, _) = self
            .http(
                "PUT",
                "/api/v1/github-auth-profiles/multi-app",
                Some("*"),
                None,
                Some(auth_body.to_string()),
            )
            .await?;
        if status != StatusCode::ACCEPTED {
            return Err(format!("auth PUT failed: {status}").into());
        }
        let cp_store: Arc<dyn ControlPlaneStore> = self.store.clone();
        let clock_dyn: Arc<dyn Clock> = self.clock.clone();
        let row = self
            .store
            .auth_revision_get("multi-app", 1)
            .await?
            .ok_or("missing auth revision")?;
        let endpoints = WorkerEndpoints {
            api_base: self.mock.base.clone(),
            allow_test_endpoints: true,
        };
        let validator = GitHubValidation::new(endpoints, clock_dyn.clone())?;
        let verdict = validate_v2(&cp_store, &clock_dyn, "multi-app", &row, &validator).await?;
        if verdict != Verdict::Accepted {
            return Err(format!("expected Verdict::Accepted, got {verdict:?}").into());
        }
        Ok(())
    }

    fn bearer_header() -> String {
        let provider = oidc::provider();
        let token = oidc::sign(
            oidc::claims(&provider.issuer, "api", "ops", oidc::SCOPES),
            "at+jwt",
            "test-key",
        );
        format!("Bearer {token}")
    }

    pub fn now_ms(&self) -> i64 {
        self.clock.0.load(Ordering::SeqCst)
    }

    pub fn advance_ms(&self, delta: i64) -> i64 {
        self.clock.0.fetch_add(delta, Ordering::SeqCst) + delta
    }

    pub async fn http(
        &self,
        method: &str,
        uri: &str,
        if_none_match: Option<&str>,
        if_match: Option<&str>,
        body: Option<String>,
    ) -> TestResult<(StatusCode, Option<String>, Value)> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", Self::bearer_header());
        if let Some(inm) = if_none_match {
            req = req.header("if-none-match", inm);
        }
        if let Some(im) = if_match {
            req = req.header("if-match", im);
        }
        if body.is_some() {
            req = req.header("content-type", "application/json");
        }
        let request = req.body(match body {
            Some(b) => Body::from(b),
            None => Body::empty(),
        })?;
        let resp = self.app.clone().oneshot(request).await?;
        let status = resp.status();
        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let bytes = to_bytes(resp.into_body(), 1 << 20).await?;
        let parsed = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        Ok((status, etag, parsed))
    }

    pub async fn tick_fleet(&mut self, fleet_key: &str) -> TestResult {
        let now = self.advance_ms(1_000);
        let Some(supervisor) = self.build_supervisor(fleet_key).await? else {
            return Ok(());
        };
        for (_tk, listener) in supervisor.listeners() {
            listener.poll_once().await?;
        }
        supervisor.tick(now).await?;
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct MultiTargetE2eReport {
    pub schema_version: u32,
    pub scenario: &'static str,
    pub admission_rejections: BTreeMap<String, u16>,
    pub initial_ready_phase: String,
    pub initial_ready_scale_up_outcome: String,
    pub initial_wire_uses_targets_array: bool,
    pub shared_capacity_allocation: BTreeMap<String, usize>,
    pub aggregated_fleet_demand: i64,
    pub case_only_rewrite_status: u16,
    pub online_mutation_while_draining_busy: OnlineDrainSnapshot,
    pub post_drain_cleanup_pruned_removed_handoff: bool,
    pub contracted_single_target_uses_legacy_wire_field: bool,
    pub final_decommissioned_tombstone: bool,
    pub total_template_creates: usize,
    pub total_template_destroys: usize,
    pub final_brokers: BTreeMap<String, TargetBrokerSnapshot>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct OnlineDrainSnapshot {
    pub acme_active_session: bool,
    pub acme_live_runners: usize,
    pub removed_api_session_deletes: usize,
    pub removed_api_active_session: bool,
    pub removed_api_cleanup_only: bool,
    pub removed_api_demand_after_stop: i64,
    pub removed_api_busy_runners_preserved: usize,
    pub added_beta_scale_set_id: Option<i64>,
    pub added_beta_active_session: bool,
    pub added_beta_live_runners: usize,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RepeatableArtifact {
    pub report: MultiTargetE2eReport,
    pub report_sha256: String,
}

pub fn fleet_payload(targets: Value, min_runners: i64, max_runners: i64) -> String {
    let github = if targets.is_array() {
        json!({
            "targets": targets,
            "auth_profile_ref": "multi-app",
            "scale_set_name": "shaula-multi",
            "runner_group": "Default",
            "labels": ["shaula-multi", "linux-x64"]
        })
    } else {
        json!({
            "target": targets,
            "auth_profile_ref": "multi-app",
            "scale_set_name": "shaula-multi",
            "runner_group": "Default",
            "labels": ["shaula-multi", "linux-x64"]
        })
    };
    json!({
        "github": github,
        "capacity": { "min_runners": min_runners, "max_runners": max_runners },
        "template_profile_ref": "k8s-linux",
        "template_inputs": {}
    })
    .to_string()
}
