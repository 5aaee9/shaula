//! Multi-target GitHub REST + Actions Scale Set + Broker loopback server.

#[path = "multi_target_github_mock_actions.rs"]
mod actions;

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use base64::Engine;
use serde::Serialize;
use serde_json::{json, Value};

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub const APP_ID: i64 = 4_863_460;
pub const SLUG_ORG_ACME: &str = "org-acme";
pub const SLUG_REPO_API: &str = "repo-acme-api";
pub const SLUG_ORG_BETA: &str = "org-beta";

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct QueuedBrokerMessage {
    pub id: i64,
    pub total_assigned: i64,
    pub body: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct MockRunnerEntry {
    pub id: i64,
    pub name: String,
    pub scale_set_id: i64,
    pub busy: bool,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct TargetBrokerSnapshot {
    pub scale_set_id: Option<i64>,
    pub scale_set_creates: usize,
    pub session_creates: usize,
    pub session_deletes: usize,
    pub has_active_session: bool,
    pub polls: usize,
    pub acks: usize,
    pub acquired_jobs: Vec<i64>,
    pub runner_creates: usize,
    pub runner_removals: usize,
    pub live_runners: usize,
}

pub(super) struct TargetBroker {
    pub fixed_scale_set_id: i64,
    pub runner_id_base: i64,
    pub scale_set: Option<Value>,
    pub scale_set_creates: usize,
    pub session_creates: usize,
    pub session_deletes: usize,
    pub active_session: Option<String>,
    pub next_message_id: i64,
    pub last_assigned: i64,
    pub pending_messages: VecDeque<QueuedBrokerMessage>,
    pub polls: usize,
    pub acks: usize,
    pub acquired_jobs: Vec<i64>,
    pub runner_creates: usize,
    pub runner_removals: usize,
    pub runners: Vec<MockRunnerEntry>,
}

impl TargetBroker {
    fn new(fixed_scale_set_id: i64, runner_id_base: i64) -> Self {
        Self {
            fixed_scale_set_id,
            runner_id_base,
            scale_set: None,
            scale_set_creates: 0,
            session_creates: 0,
            session_deletes: 0,
            active_session: None,
            next_message_id: 1,
            last_assigned: 0,
            pending_messages: VecDeque::new(),
            polls: 0,
            acks: 0,
            acquired_jobs: Vec::new(),
            runner_creates: 0,
            runner_removals: 0,
            runners: Vec::new(),
        }
    }
}

pub struct MultiTargetGitHubMock {
    pub base: String,
    pub(super) admin_token: String,
    pub(super) targets: Mutex<BTreeMap<String, TargetBroker>>,
}

impl MultiTargetGitHubMock {
    pub async fn start() -> TestResult<Arc<Self>> {
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", tcp.local_addr()?);
        let payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"exp":1800007200}"#);
        let admin_token = format!("e30.{payload}.sig");
        let mut map = BTreeMap::new();
        map.insert(SLUG_ORG_ACME.to_string(), TargetBroker::new(3001, 10_000));
        map.insert(SLUG_REPO_API.to_string(), TargetBroker::new(3002, 20_000));
        map.insert(SLUG_ORG_BETA.to_string(), TargetBroker::new(3003, 30_000));
        let state = Arc::new(Self {
            base,
            admin_token,
            targets: Mutex::new(map),
        });
        let router = build_routes(state.clone());
        tokio::spawn(async move {
            let _ = axum::serve(tcp, router).await;
        });
        Ok(state)
    }

    pub fn enqueue_demand(
        &self,
        slug: &str,
        total_assigned: i64,
        request_ids: &[i64],
    ) -> TestResult {
        let mut guard = self.targets.lock().map_err(|_| "mock lock poisoned")?;
        let broker = guard.get_mut(slug).ok_or("unknown target slug")?;
        let id = broker.next_message_id;
        broker.next_message_id += 1;
        broker.last_assigned = total_assigned;
        let jobs: Vec<Value> = request_ids
            .iter()
            .map(|req_id| {
                json!({
                    "messageType": "JobAvailable",
                    "runnerRequestId": req_id,
                    "jobId": format!("job-{slug}-{req_id}"),
                })
            })
            .collect();
        broker.pending_messages.push_back(QueuedBrokerMessage {
            id,
            total_assigned,
            body: serde_json::to_string(&jobs)?,
        });
        Ok(())
    }

    pub fn set_all_runners_busy(&self, slug: &str, busy: bool) -> TestResult {
        let mut guard = self.targets.lock().map_err(|_| "mock lock poisoned")?;
        let broker = guard.get_mut(slug).ok_or("unknown target slug")?;
        for runner in &mut broker.runners {
            runner.busy = busy;
        }
        Ok(())
    }

    pub fn snapshot(&self, slug: &str) -> TestResult<TargetBrokerSnapshot> {
        let guard = self.targets.lock().map_err(|_| "mock lock poisoned")?;
        let b = guard.get(slug).ok_or("unknown target slug")?;
        Ok(TargetBrokerSnapshot {
            scale_set_id: b.scale_set.as_ref().and_then(|v| v["id"].as_i64()),
            scale_set_creates: b.scale_set_creates,
            session_creates: b.session_creates,
            session_deletes: b.session_deletes,
            has_active_session: b.active_session.is_some(),
            polls: b.polls,
            acks: b.acks,
            acquired_jobs: b.acquired_jobs.clone(),
            runner_creates: b.runner_creates,
            runner_removals: b.runner_removals,
            live_runners: b.runners.len(),
        })
    }
}

fn installation_json(id: i64, account_id: i64, login: &str) -> Value {
    json!({
        "id": id,
        "app_id": APP_ID,
        "account": { "id": account_id, "login": login, "type": "Organization" },
        "repository_selection": "all",
        "suspended_at": null,
        "permissions": {
            "metadata": "read",
            "administration": "write",
            "organization_self_hosted_runners": "write"
        }
    })
}

fn build_routes(mock: Arc<MultiTargetGitHubMock>) -> Router {
    Router::new()
        .route("/app", get(|| async { Json(json!({ "id": APP_ID })) }))
        .route("/orgs/acme-org", get(|| async { Json(json!({"id": 1010, "login": "acme-org"})) }))
        .route("/orgs/beta-labs", get(|| async { Json(json!({"id": 2020, "login": "beta-labs"})) }))
        .route("/repos/acme-org/service-api", get(|| async {
            Json(json!({"id": 5002, "name": "service-api", "owner": {"id": 1010, "login": "acme-org"}}))
        }))
        .route("/orgs/acme-org/installation", get(|| async { Json(installation_json(101, 1010, "acme-org")) }))
        .route("/repos/acme-org/service-api/installation", get(|| async { Json(installation_json(101, 1010, "acme-org")) }))
        .route("/orgs/beta-labs/installation", get(|| async { Json(installation_json(202, 2020, "beta-labs")) }))
        .route("/app/installations/101", get(|| async { Json(installation_json(101, 1010, "acme-org")) }))
        .route("/app/installations/202", get(|| async { Json(installation_json(202, 2020, "beta-labs")) }))
        .route("/app/installations/{id}/access_tokens", post(|Path(id): Path<i64>| async move {
            (StatusCode::CREATED, Json(json!({"token": format!("ghs_{id}"), "expires_at": "2027-01-01T00:00:00Z"})))
        }))
        .route("/installation/repositories", get(|| async {
            Json(json!({"total_count": 1, "repositories": [{"id": 5002, "name": "service-api", "owner": {"id": 1010, "login": "acme-org"}}]}))
        }))
        .route("/orgs/acme-org/actions/runners/registration-token", post(|| async {
            (StatusCode::CREATED, Json(json!({"token": format!("reg:{SLUG_ORG_ACME}")})))
        }))
        .route("/repos/acme-org/service-api/actions/runners/registration-token", post(|| async {
            (StatusCode::CREATED, Json(json!({"token": format!("reg:{SLUG_REPO_API}")})))
        }))
        .route("/orgs/beta-labs/actions/runners/registration-token", post(|| async {
            (StatusCode::CREATED, Json(json!({"token": format!("reg:{SLUG_ORG_BETA}")})))
        }))
        .route("/actions/runner-registration", post(actions::handle_runner_registration))
        .route("/actions/{slug}/_apis/runtime/runnergroups/", get(|| async {
            Json(json!({"count": 1, "value": [{"id": 7, "name": "Default"}]}))
        }))
        .route("/actions/{slug}/_apis/runtime/runnerscalesets", get(actions::get_scale_sets).post(actions::create_scale_set))
        .route("/actions/{slug}/_apis/runtime/runnerscalesets/{id}", put(actions::put_scale_set).patch(actions::put_scale_set))
        .route("/actions/{slug}/_apis/runtime/runnerscalesets/{id}/sessions", post(actions::create_session))
        .route("/actions/{slug}/_apis/runtime/runnerscalesets/{id}/sessions/{session}", delete(actions::delete_session))
        .route("/actions/{slug}/_apis/runtime/runnerscalesets/{id}/acquirejobs", post(actions::acquire_jobs))
        .route("/actions/{slug}/_apis/runtime/runnerscalesets/{id}/generatejitconfig", post(actions::generate_jit))
        .route("/actions/{slug}/_apis/distributedtask/pools/0/agents", get(actions::list_agents))
        .route("/actions/{slug}/_apis/distributedtask/pools/0/agents/{runner_id}", delete(actions::remove_agent))
        .route("/actions/{slug}/queue/{q}", get(actions::poll_queue))
        .route("/actions/{slug}/queue/{q}/{msg_id}", delete(actions::ack_queue))
        .with_state(mock)
}
