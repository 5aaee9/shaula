//! End-to-end verification of multi-target GitHub Fleets across HTTP, SQLite,
//! GitHub App v2 auth handoffs, per-target scale sets & broker listeners,
//! shared fair capacity, online target add/remove with busy-runner draining,
//! single-target wire compatibility, and repeatable SHA-256 verification artifact.

#[path = "support/multi_target_github_fixture.rs"]
mod fixture;
#[path = "support/multi_target_github_mock.rs"]
mod mock;
#[path = "../../shaula-http/tests/support/mod.rs"]
mod oidc;
#[path = "support/multi_target_github_runtime.rs"]
mod runtime;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use serde_json::json;
use sha2::{Digest, Sha256};
use shaula_core::lifecycle::GenerationState;
use shaula_core::registry::{CapacityStore, FleetStore, HandoffStore, LifecycleStore};

use fixture::{
    fleet_payload, MultiTargetE2eHarness, MultiTargetE2eReport, OnlineDrainSnapshot,
    RepeatableArtifact,
};
use mock::{TestResult, SLUG_ORG_ACME, SLUG_ORG_BETA, SLUG_REPO_API};

const FLEET_URI: &str = "/api/v1/fleets/multi-ci";
const FLEET_STATUS_URI: &str = "/api/v1/fleets/multi-ci/status";
const FLEET_DIAGNOSTICS_URI: &str = "/api/v1/fleets/multi-ci/diagnostics";
const TK_ACME: &str = "organization:acme-org";
const TK_API: &str = "repository:acme-org/service-api";
const TK_BETA: &str = "organization:beta-labs";

async fn run_scenario_once() -> TestResult<RepeatableArtifact> {
    let mut h = MultiTargetE2eHarness::new().await?;
    let mut rejections = BTreeMap::new();

    // 1. Admission validation gates.
    let dup = fleet_payload(
        json!([
            { "kind": "organization", "owner": "acme-org" },
            { "kind": "organization", "owner": "ACME-ORG" }
        ]),
        0,
        4,
    );
    let (s_dup, _, _) = h.http("PUT", FLEET_URI, Some("*"), None, Some(dup)).await?;
    assert_eq!(s_dup, StatusCode::UNPROCESSABLE_ENTITY);
    rejections.insert("duplicate_case_insensitive_targets".into(), s_dup.as_u16());

    let nonzero_min = fleet_payload(
        json!([
            { "kind": "organization", "owner": "acme-org" },
            { "kind": "organization", "owner": "beta-labs" }
        ]),
        1,
        4,
    );
    let (s_min, _, _) = h
        .http("PUT", FLEET_URI, Some("*"), None, Some(nonzero_min))
        .await?;
    assert_eq!(s_min, StatusCode::UNPROCESSABLE_ENTITY);
    rejections.insert("multi_target_nonzero_min_runners".into(), s_min.as_u16());

    let denied_policy = fleet_payload(
        json!([
            { "kind": "organization", "owner": "acme-org" },
            { "kind": "organization", "owner": "untrusted-org" }
        ]),
        0,
        4,
    );
    let (s_pol, _, _) = h
        .http("PUT", FLEET_URI, Some("*"), None, Some(denied_policy))
        .await?;
    assert!(s_pol.is_client_error());
    rejections.insert("unlisted_target_outside_auth_policy".into(), s_pol.as_u16());

    // 2. Create 2-target fleet (org + repo) with shared max_runners = 3.
    let initial = fleet_payload(
        json!([
            { "kind": "organization", "owner": "acme-org" },
            { "kind": "repository", "owner": "acme-org", "repository": "service-api" }
        ]),
        0,
        3,
    );
    let (s_create, etag_r1, _) = h
        .http("PUT", FLEET_URI, Some("*"), None, Some(initial))
        .await?;
    assert_eq!(s_create, StatusCode::ACCEPTED);
    let etag_r1 = etag_r1.ok_or("missing revision-1 ETag")?;

    let (s_get, _, fleet_r1) = h.http("GET", FLEET_URI, None, None, None).await?;
    assert_eq!(s_get, StatusCode::OK);
    let wire_uses_targets = fleet_r1["spec"]["github"]["targets"].is_array()
        && fleet_r1["spec"]["github"].get("target").is_none();
    assert!(wire_uses_targets);

    for _ in 0..4 {
        h.tick_fleet("multi-ci").await?;
    }
    let (_, _, status_ready) = h.http("GET", FLEET_STATUS_URI, None, None, None).await?;
    let ready_phase = status_ready["phase"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert_eq!(ready_phase, "Ready");

    // Wait for async diagnostic snapshot writer to flush tick 4's Ready scale_up observation.
    let expected_observed =
        shaula_core::diagnostics::timestamp(h.now_ms()).ok_or("valid test time")?;
    let mut ready_scale_up_outcome = String::new();
    for _ in 0..200 {
        let (s_diag, _, diag_body) = h
            .http("GET", FLEET_DIAGNOSTICS_URI, None, None, None)
            .await?;
        assert_eq!(s_diag, StatusCode::OK);
        if let Some(scale_up) = diag_body["questions"]
            .as_array()
            .and_then(|qs| qs.iter().find(|q| q["question"] == "scale_up"))
        {
            if scale_up["basis"]["kind"] == "recorded_decision"
                && scale_up["basis"]["observedAt"].as_str() == Some(expected_observed.as_str())
            {
                let reasons = scale_up["reasons"]
                    .as_array()
                    .map(|rs| {
                        rs.iter()
                            .filter_map(|r| r["code"].as_str())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                ready_scale_up_outcome =
                    scale_up["outcome"].as_str().unwrap_or_default().to_string();
                assert!(
                    !reasons.contains(&"control.demand_unavailable"),
                    "multi-target fleet with fresh demand must not report control.demand_unavailable: {scale_up}"
                );
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(ready_scale_up_outcome, "satisfied");

    // 3. Independent broker demand (2 + 2 = 4) under shared max_runners = 3 -> fair 2 + 1 creates.
    h.mock.enqueue_demand(SLUG_ORG_ACME, 2, &[101, 102])?;
    h.mock.enqueue_demand(SLUG_REPO_API, 2, &[201, 202])?;
    h.tick_fleet("multi-ci").await?;
    // Second tick reconciles WaitingOnline -> Idle after online inventory check.
    h.tick_fleet("multi-ci").await?;

    let agg_demand = h.store.demand_get("multi-ci").await?.unwrap_or(0);
    assert_eq!(agg_demand, 4);

    let gens_after_scale = h.store.generations_for_fleet("multi-ci").await?;
    let mut alloc = BTreeMap::new();
    for tk in [TK_ACME, TK_API] {
        let count = gens_after_scale
            .iter()
            .filter(|g| !g.state.is_terminal() && g.target_key.as_deref() == Some(tk))
            .count();
        alloc.insert(tk.to_string(), count);
    }
    assert_eq!(alloc.get(TK_ACME).copied(), Some(2));
    assert_eq!(alloc.get(TK_API).copied(), Some(1));

    // 4. Case-only target rewrite rejected with 409 IdentityConflict.
    let case_rewrite = fleet_payload(
        json!([
            { "kind": "organization", "owner": "ACME-ORG" },
            { "kind": "repository", "owner": "acme-org", "repository": "service-api" }
        ]),
        0,
        3,
    );
    let (s_case, _, _) = h
        .http("PUT", FLEET_URI, None, Some(&etag_r1), Some(case_rewrite))
        .await?;
    assert_eq!(s_case, StatusCode::CONFLICT);

    // 5. Online target removal (service-api with Busy runner) + addition (beta-labs).
    let api_gen = gens_after_scale
        .iter()
        .find(|g| !g.state.is_terminal() && g.target_key.as_deref() == Some(TK_API))
        .ok_or("missing service-api generation")?
        .id
        .clone();
    h.store
        .generation_advance(&api_gen, GenerationState::Busy, h.now_ms())
        .await?;
    h.mock.set_all_runners_busy(SLUG_REPO_API, true)?;

    let (_, etag_cur, _) = h.http("GET", FLEET_URI, None, None, None).await?;
    let etag_cur = etag_cur.ok_or("missing current ETag")?;
    let online_edit = fleet_payload(
        json!([
            { "kind": "organization", "owner": "acme-org" },
            { "kind": "organization", "owner": "beta-labs" }
        ]),
        0,
        4,
    );
    let (s_edit, _, _) = h
        .http("PUT", FLEET_URI, None, Some(&etag_cur), Some(online_edit))
        .await?;
    assert_eq!(s_edit, StatusCode::ACCEPTED);

    for _ in 0..3 {
        h.tick_fleet("multi-ci").await?;
    }
    h.mock.enqueue_demand(SLUG_ORG_BETA, 1, &[301])?;
    h.tick_fleet("multi-ci").await?;
    h.tick_fleet("multi-ci").await?;

    let acme_mid = h.mock.snapshot(SLUG_ORG_ACME)?;
    let api_mid = h.mock.snapshot(SLUG_REPO_API)?;
    let beta_mid = h.mock.snapshot(SLUG_ORG_BETA)?;
    let api_handoff_mid = h
        .store
        .handoff_target_get("multi-ci", TK_API)
        .await?
        .ok_or("expected draining handoff row while busy")?;
    let api_demand_mid = h
        .store
        .target_demand_get("multi-ci", TK_API)
        .await?
        .total_assigned_jobs;

    let drain_snap = OnlineDrainSnapshot {
        acme_active_session: acme_mid.has_active_session,
        acme_live_runners: acme_mid.live_runners,
        removed_api_session_deletes: api_mid.session_deletes,
        removed_api_active_session: api_mid.has_active_session,
        removed_api_cleanup_only: api_handoff_mid.cleanup_only,
        removed_api_demand_after_stop: api_demand_mid,
        removed_api_busy_runners_preserved: api_mid.live_runners,
        added_beta_scale_set_id: beta_mid.scale_set_id,
        added_beta_active_session: beta_mid.has_active_session,
        added_beta_live_runners: beta_mid.live_runners,
    };
    assert!(drain_snap.acme_active_session);
    assert_eq!(drain_snap.acme_live_runners, 2);
    assert_eq!(drain_snap.removed_api_session_deletes, 1);
    assert!(!drain_snap.removed_api_active_session);
    assert!(drain_snap.removed_api_cleanup_only);
    assert_eq!(drain_snap.removed_api_demand_after_stop, 0);
    assert_eq!(drain_snap.removed_api_busy_runners_preserved, 1);
    assert_eq!(drain_snap.added_beta_scale_set_id, Some(3003));
    assert!(drain_snap.added_beta_active_session);
    assert_eq!(drain_snap.added_beta_live_runners, 1);

    // Finish busy job on removed service-api -> generation drains and cleanup_only rows prune.
    h.mock.set_all_runners_busy(SLUG_REPO_API, false)?;
    h.store
        .generation_advance(&api_gen, GenerationState::Retiring, h.now_ms())
        .await?;
    for _ in 0..2 {
        h.tick_fleet("multi-ci").await?;
    }
    let pruned = h
        .store
        .handoff_target_get("multi-ci", TK_API)
        .await?
        .is_none();
    assert!(pruned);
    assert_eq!(h.mock.snapshot(SLUG_REPO_API)?.live_runners, 0);

    // 6. Contract back to 1 target with min_runners=1 -> legacy "target" wire preserved & warm floor respected.
    let beta_handoff_active = h
        .store
        .handoff_target_get("multi-ci", TK_BETA)
        .await?
        .ok_or("expected active beta-labs handoff")?;
    assert!(!beta_handoff_active.cleanup_only);
    h.mock.enqueue_demand(SLUG_ORG_ACME, 0, &[])?;
    h.mock.enqueue_demand(SLUG_ORG_BETA, 0, &[])?;
    h.tick_fleet("multi-ci").await?;

    let (_, etag_pre_single, _) = h.http("GET", FLEET_URI, None, None, None).await?;
    let etag_pre_single = etag_pre_single.ok_or("missing pre-single ETag")?;
    let single_body = fleet_payload(json!({ "kind": "organization", "owner": "acme-org" }), 1, 2);
    let (s_single, _, _) = h
        .http(
            "PUT",
            FLEET_URI,
            None,
            Some(&etag_pre_single),
            Some(single_body),
        )
        .await?;
    assert_eq!(s_single, StatusCode::ACCEPTED);

    let (_, etag_single, single_view) = h.http("GET", FLEET_URI, None, None, None).await?;
    let etag_single = etag_single.ok_or("missing single-target ETag")?;
    let legacy_wire = single_view["spec"]["github"]["target"].is_object()
        && single_view["spec"]["github"].get("targets").is_none();
    assert!(legacy_wire);

    for _ in 0..3 {
        h.tick_fleet("multi-ci").await?;
    }
    assert!(h
        .store
        .handoff_target_get("multi-ci", TK_BETA)
        .await?
        .is_none());
    assert_eq!(h.mock.snapshot(SLUG_ORG_ACME)?.live_runners, 1);

    // 7. Full Fleet DELETE decommission.
    let (s_del, _, _) = h
        .http("DELETE", FLEET_URI, None, Some(&etag_single), None)
        .await?;
    assert_eq!(s_del, StatusCode::ACCEPTED);
    for _ in 0..3 {
        h.tick_fleet("multi-ci").await?;
    }
    let final_head = h
        .store
        .fleet_get("multi-ci")
        .await?
        .ok_or("missing fleet head")?;
    assert!(final_head.tombstone);
    assert_eq!(final_head.phase, "Decommissioned");

    let mut final_brokers = BTreeMap::new();
    for slug in [SLUG_ORG_ACME, SLUG_REPO_API, SLUG_ORG_BETA] {
        final_brokers.insert(slug.to_string(), h.mock.snapshot(slug)?);
    }

    let report = MultiTargetE2eReport {
        schema_version: 1,
        scenario: "multi_target_github_fleet_full_lifecycle",
        admission_rejections: rejections,
        initial_ready_phase: ready_phase,
        initial_ready_scale_up_outcome: ready_scale_up_outcome,
        initial_wire_uses_targets_array: wire_uses_targets,
        shared_capacity_allocation: alloc,
        aggregated_fleet_demand: agg_demand,
        case_only_rewrite_status: s_case.as_u16(),
        online_mutation_while_draining_busy: drain_snap,
        post_drain_cleanup_pruned_removed_handoff: pruned,
        contracted_single_target_uses_legacy_wire_field: legacy_wire,
        final_decommissioned_tombstone: final_head.tombstone,
        total_template_creates: h.runtime.creates.load(Ordering::SeqCst),
        total_template_destroys: h.runtime.destroys.load(Ordering::SeqCst),
        final_brokers,
    };
    let canonical = serde_json::to_vec(&report)?;
    let report_sha256 = format!("sha256:{}", hex::encode(Sha256::digest(&canonical)));
    Ok(RepeatableArtifact {
        report,
        report_sha256,
    })
}

fn default_artifact_path() -> PathBuf {
    std::env::var("SHAULA_E2E_ARTIFACT_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/e2e-artifacts/multi-target-github-fleet.json")
        })
}

#[tokio::test]
async fn e2e_multi_target_github_fleet_lifecycle_and_repeatable_artifact_test() -> TestResult {
    let run_1 = run_scenario_once().await?;
    let run_2 = run_scenario_once().await?;
    assert_eq!(
        run_1, run_2,
        "E2E verification artifact must be 100% repeatable"
    );

    let out_path = default_artifact_path();
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let pretty = serde_json::to_string_pretty(&run_1)?;
    std::fs::write(&out_path, &pretty)?;

    let persisted: serde_json::Value = serde_json::from_slice(&std::fs::read(&out_path)?)?;
    assert_eq!(
        persisted["report_sha256"].as_str(),
        Some(run_1.report_sha256.as_str())
    );
    Ok(())
}
