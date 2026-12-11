//! End-to-end verification of `OperationLogArchive` retention pruning,
//! empty-directory cleanup, single-pass orphan reaping, and quota recovery.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use sha2::{Digest, Sha256};
use shaula_core::operation_log::{
    AppendLog, BeginInvocation, FinishInvocation, LogConfig, LogQuery, OperationLogReadPort,
    OperationLogSink,
};
use shaula_store::{operation_logs::OperationLogArchive, Store};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct MaintenanceReport {
    schema_version: u32,
    scenario: &'static str,
    expired_dirs_removed_by_prune: bool,
    expired_metadata_removed: bool,
    active_chunks_readable_after_prune: usize,
    stale_orphan_file_removed: bool,
    stale_empty_dirs_removed: usize,
    fresh_empty_dir_preserved: bool,
    post_reap_append_retained_bytes: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct RepeatableArtifact {
    report: MaintenanceReport,
    report_sha256: String,
}

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(0)
}

fn chunk(id: &str, sequence: u64, text: &str) -> AppendLog {
    AppendLog {
        invocation_id: id.into(),
        command_ordinal: 0,
        phase: "apply".into(),
        stream: "stdout".into(),
        sequence,
        text: text.into(),
        observed_at: now_ms(),
        withheld: false,
    }
}

async fn run_scenario_once() -> TestResult<RepeatableArtifact> {
    let temp = tempfile::tempdir()?;
    let store = Store::open(&temp.path().join("shaula.db")).await?;
    store.migrate().await?;
    store
        .execute_for_tests(
            "INSERT INTO fleets(key,incarnation,desired_revision,observed_revision,mutation_fence,deletion_marker,phase,tombstone,created_at,updated_at) \
             VALUES('fleet','inc',1,1,1,0,'Ready',0,1,1)",
        )
        .await?;

    let old_gen = uuid::Uuid::new_v4().to_string();
    let live_gen = uuid::Uuid::new_v4().to_string();
    let old_ts = now_ms() - 120 * 86_400_000;
    for (gid, rname, state, ts) in [
        (&old_gen, "runner-old", "Destroyed", old_ts),
        (&live_gen, "runner-live", "Idle", now_ms()),
    ] {
        store
            .execute_for_tests(&format!(
                "INSERT INTO runner_generations(id,fleet_key,runner_name,generation_name,fleet_revision,template_profile_key,template_revision,template_artifact_digest,attestation_id,inputs_digest,state,workspace_path,created_at,updated_at) \
                 VALUES('{gid}','fleet','{rname}','gen-{rname}',1,'tpl',1,'art','att','in','{state}','ws',{ts},{ts})"
            ))
            .await?;
    }

    let root = temp.path().join("logs");
    let config = LogConfig {
        invocation_bytes: 128 * 1024,
        quota_bytes: 128 * 1024,
        ..LogConfig::default()
    };

    // Pre-create a stale orphan file inside an orphan dir, plus 3 stale empty dirs and 1 fresh empty dir.
    let stale_time = SystemTime::now() - Duration::from_secs(600);
    let stale_orphan_dir = root.join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&stale_orphan_dir)?;
    let stale_orphan_file = stale_orphan_dir.join("00000000000000000000.log");
    std::fs::write(&stale_orphan_file, vec![b'x'; 65536])?;

    let mut stale_empty_dirs = Vec::new();
    for _ in 0..3 {
        let dir = root.join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&dir)?;
        stale_empty_dirs.push(dir);
    }
    let fresh_empty_dir = root.join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&fresh_empty_dir)?;

    let archive = OperationLogArchive::open(store.clone(), root.clone(), config).await?;

    // Create 2 expired sealed invocations on old_gen.
    let mut expired_ids = Vec::new();
    for _ in 0..2 {
        let id = archive
            .begin(BeginInvocation {
                generation_id: old_gen.clone(),
                operation: "Create".into(),
                started_at: old_ts,
            })
            .await?;
        archive
            .append(chunk(&id, 0, "expired log output\n"))
            .await?;
        archive
            .finish(FinishInvocation {
                invocation_id: id.clone(),
                execution_outcome: "succeeded".into(),
                ended_at: old_ts + 1000,
                lost_bytes: 0,
                partial: false,
            })
            .await?;
        store
            .execute_for_tests(&format!(
                "UPDATE operation_log_invocations SET sealed_at = {old_ts}, record_json = json_set(record_json, '$.capture_sealed_at', {old_ts}) WHERE id = '{id}'"
            ))
            .await?;
        expired_ids.push(id);
    }

    // Create 1 active invocation on live_gen (64 KiB).
    let active_id = archive
        .begin(BeginInvocation {
            generation_id: live_gen.clone(),
            operation: "Create".into(),
            started_at: now_ms(),
        })
        .await?;
    archive
        .append(chunk(&active_id, 0, &"a".repeat(65536)))
        .await?;

    // Fast indexed prune must delete expired chunks, remove their now-empty dirs, and prune metadata.
    archive.prune().await?;
    let expired_dirs_removed_by_prune = expired_ids.iter().all(|id| !root.join(id).exists());
    assert!(
        expired_dirs_removed_by_prune,
        "pruned expired invocation directories must be removed"
    );
    let remaining_expired = archive.list_invocations(&old_gen).await?.len();
    let expired_metadata_removed = remaining_expired == 0;
    assert!(expired_metadata_removed);

    let active_page = archive.read_page(&active_id, LogQuery::default()).await?;
    let active_chunks_readable_after_prune = active_page.entries.len();
    assert_eq!(active_chunks_readable_after_prune, 1);

    // Age orphan file + empty dirs past the 300s safety grace window and run full maintenance.
    let stale_times = std::fs::FileTimes::new().set_modified(stale_time);
    std::fs::File::options()
        .write(true)
        .open(&stale_orphan_file)?
        .set_times(stale_times)?;
    std::fs::File::open(&stale_orphan_dir)?.set_times(stale_times)?;
    for dir in &stale_empty_dirs {
        std::fs::File::open(dir)?.set_times(stale_times)?;
    }

    archive.maintenance().await?;

    let stale_orphan_file_removed = !stale_orphan_file.exists();
    assert!(stale_orphan_file_removed);
    let stale_empty_dirs_removed = stale_empty_dirs.iter().filter(|d| !d.exists()).count();
    assert_eq!(stale_empty_dirs_removed, 3);
    let fresh_empty_dir_preserved = fresh_empty_dir.exists();
    assert!(fresh_empty_dir_preserved);

    // Reclaimed orphan quota must allow appending another 64 KiB chunk (total 128 KiB == quota).
    archive
        .append(chunk(&active_id, 1, &"b".repeat(65536)))
        .await?;
    let active_invocations = archive.list_invocations(&live_gen).await?;
    let post_reap_append_retained_bytes = active_invocations[0].retained_bytes;
    assert_eq!(post_reap_append_retained_bytes, 128 * 1024);

    let report = MaintenanceReport {
        schema_version: 1,
        scenario: "operation_log_prune_and_single_pass_maintenance",
        expired_dirs_removed_by_prune,
        expired_metadata_removed,
        active_chunks_readable_after_prune,
        stale_orphan_file_removed,
        stale_empty_dirs_removed,
        fresh_empty_dir_preserved,
        post_reap_append_retained_bytes,
    };
    let canonical = serde_json::to_vec(&report)?;
    let report_sha256 = format!("sha256:{}", hex::encode(Sha256::digest(&canonical)));
    Ok(RepeatableArtifact {
        report,
        report_sha256,
    })
}

fn default_artifact_path() -> PathBuf {
    std::env::var("SHAULA_OP_LOG_E2E_ARTIFACT_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/e2e-artifacts/operation-log-maintenance.json")
        })
}

#[tokio::test]
async fn e2e_operation_log_maintenance_and_empty_dir_reap_artifact_test() -> TestResult {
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
    std::fs::write(&out_path, serde_json::to_string_pretty(&run_1)?)?;
    let persisted: serde_json::Value = serde_json::from_slice(&std::fs::read(&out_path)?)?;
    assert_eq!(
        persisted["report_sha256"].as_str(),
        Some(run_1.report_sha256.as_str())
    );
    Ok(())
}
