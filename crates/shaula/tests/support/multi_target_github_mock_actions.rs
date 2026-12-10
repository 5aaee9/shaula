//! Per-target Actions Service scale-set, session, queue, and agent endpoints.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use super::{MockRunnerEntry, MultiTargetGitHubMock};

pub(super) async fn handle_runner_registration(
    State(mock): State<Arc<MultiTargetGitHubMock>>,
    headers: HeaderMap,
) -> Response {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let Some(slug) = auth.strip_prefix("RemoteAuth reg:") else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    Json(json!({
        "url": format!("{}/actions/{slug}", mock.base),
        "token": mock.admin_token,
    }))
    .into_response()
}

pub(super) async fn get_scale_sets(
    State(mock): State<Arc<MultiTargetGitHubMock>>,
    Path(slug): Path<String>,
) -> Response {
    let Ok(guard) = mock.targets.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(b) = guard.get(&slug) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match &b.scale_set {
        Some(ss) => Json(json!({ "count": 1, "value": [ss] })).into_response(),
        None => Json(json!({ "count": 0, "value": [] })).into_response(),
    }
}

pub(super) async fn create_scale_set(
    State(mock): State<Arc<MultiTargetGitHubMock>>,
    Path(slug): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let Ok(mut guard) = mock.targets.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(b) = guard.get_mut(&slug) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    b.scale_set_creates += 1;
    let ss = json!({
        "id": b.fixed_scale_set_id,
        "name": body["name"],
        "runnerGroupId": body["runnerGroupId"],
        "runnerGroupName": "Default",
        "labels": body["labels"],
    });
    b.scale_set = Some(ss.clone());
    Json(ss).into_response()
}

pub(super) async fn put_scale_set(
    State(mock): State<Arc<MultiTargetGitHubMock>>,
    Path((slug, _id)): Path<(String, i64)>,
    Json(body): Json<Value>,
) -> Response {
    let Ok(mut guard) = mock.targets.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(b) = guard.get_mut(&slug) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(ss) = &mut b.scale_set {
        if let Some(labels) = body.get("labels") {
            ss["labels"] = labels.clone();
        }
        return Json(ss.clone()).into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

pub(super) async fn create_session(
    State(mock): State<Arc<MultiTargetGitHubMock>>,
    Path((slug, id)): Path<(String, i64)>,
) -> Response {
    let Ok(mut guard) = mock.targets.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(b) = guard.get_mut(&slug) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    b.session_creates += 1;
    let n = b.session_creates;
    let session_id = format!("6f9619ff-8b86-d011-b42d-{id:04}{n:08}");
    b.active_session = Some(session_id.clone());
    Json(json!({
        "sessionId": session_id,
        "ownerName": "shaula",
        "messageQueueUrl": format!("{}/actions/{slug}/queue/{n}", mock.base),
        "messageQueueAccessToken": format!("qtok-{slug}-{n}"),
        "statistics": { "totalAssignedJobs": b.last_assigned },
    }))
    .into_response()
}

pub(super) async fn delete_session(
    State(mock): State<Arc<MultiTargetGitHubMock>>,
    Path((slug, _id, _session)): Path<(String, i64, String)>,
) -> Response {
    let Ok(mut guard) = mock.targets.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if let Some(b) = guard.get_mut(&slug) {
        b.session_deletes += 1;
        b.active_session = None;
    }
    StatusCode::NO_CONTENT.into_response()
}

pub(super) async fn poll_queue(
    State(mock): State<Arc<MultiTargetGitHubMock>>,
    Path((slug, _q)): Path<(String, String)>,
) -> Response {
    let Ok(mut guard) = mock.targets.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(b) = guard.get_mut(&slug) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    b.polls += 1;
    if let Some(msg) = b.pending_messages.pop_front() {
        Json(json!({
            "messageId": msg.id,
            "messageType": "RunnerScaleSetJobMessages",
            "statistics": { "totalAssignedJobs": msg.total_assigned },
            "body": msg.body,
        }))
        .into_response()
    } else {
        StatusCode::ACCEPTED.into_response()
    }
}

pub(super) async fn ack_queue(
    State(mock): State<Arc<MultiTargetGitHubMock>>,
    Path((slug, _q, _msg)): Path<(String, String, i64)>,
) -> Response {
    let Ok(mut guard) = mock.targets.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if let Some(b) = guard.get_mut(&slug) {
        b.acks += 1;
    }
    StatusCode::NO_CONTENT.into_response()
}

pub(super) async fn acquire_jobs(
    State(mock): State<Arc<MultiTargetGitHubMock>>,
    Path((slug, _id)): Path<(String, i64)>,
    Json(ids): Json<Vec<i64>>,
) -> Response {
    let Ok(mut guard) = mock.targets.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if let Some(b) = guard.get_mut(&slug) {
        b.acquired_jobs.extend(ids.iter().copied());
    }
    Json(json!({ "count": ids.len(), "value": ids })).into_response()
}

pub(super) async fn generate_jit(
    State(mock): State<Arc<MultiTargetGitHubMock>>,
    Path((slug, id)): Path<(String, i64)>,
    Json(body): Json<Value>,
) -> Response {
    let Ok(mut guard) = mock.targets.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(b) = guard.get_mut(&slug) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    b.runner_creates += 1;
    let runner_id = b.runner_id_base + b.runner_creates as i64;
    let name = body["name"].as_str().unwrap_or("runner").to_string();
    b.runners.push(MockRunnerEntry {
        id: runner_id,
        name: name.clone(),
        scale_set_id: id,
        busy: false,
    });
    Json(json!({
        "runner": { "id": runner_id, "name": name, "runnerScaleSetId": id, "status": "online" },
        "encodedJITConfig": format!("jit-{slug}-{runner_id}"),
    }))
    .into_response()
}

pub(super) async fn list_agents(
    State(mock): State<Arc<MultiTargetGitHubMock>>,
    Path(slug): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let Ok(guard) = mock.targets.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(b) = guard.get(&slug) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let filter_name = query.get("agentName").map(String::as_str);
    let items: Vec<Value> = b
        .runners
        .iter()
        .filter(|r| filter_name.is_none_or(|n| r.name == n))
        .map(|r| {
            json!({
                "id": r.id,
                "name": r.name,
                "runnerScaleSetId": r.scale_set_id,
                "status": "online",
            })
        })
        .collect();
    Json(json!({ "count": items.len(), "value": items })).into_response()
}

pub(super) async fn remove_agent(
    State(mock): State<Arc<MultiTargetGitHubMock>>,
    Path((slug, runner_id)): Path<(String, i64)>,
) -> Response {
    let Ok(mut guard) = mock.targets.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(b) = guard.get_mut(&slug) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if b.runners.iter().any(|r| r.id == runner_id && r.busy) {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "typeName": "JobStillRunningException",
                "message": "Job is still running",
            })),
        )
            .into_response();
    }
    let before = b.runners.len();
    b.runners.retain(|r| r.id != runner_id);
    if b.runners.len() < before {
        b.runner_removals += 1;
    }
    StatusCode::NO_CONTENT.into_response()
}
