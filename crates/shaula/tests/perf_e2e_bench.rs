//! Repeatable E2E performance benchmark across Shaula's real crates.
//! Run with:
//!   SHAULA_BENCH_OUT=/path/to/out.json cargo test --release --test perf_e2e_bench -- --ignored --nocapture

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use sha2::{Digest, Sha256};
use shaula_core::jobs::{JobsQuery, JobsReadPort};
use shaula_core::operation_log::{
    AppendLog, BeginInvocation, FinishInvocation, LogConfig, LogQuery, OperationLogReadPort,
    OperationLogSink,
};
use shaula_core::state_backend::StateDocument;
use shaula_daemon::service::ControlPlane;
use shaula_observability::{prometheus, MetricOperation, MetricResult, TelemetryHandle};
use shaula_store::operation_logs::OperationLogArchive;
use shaula_store::registry_impl::SqliteControlPlane;
use shaula_store::Store;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct FixedClock;
impl shaula_core::ports::Clock for FixedClock {
    fn now_unix_ms(&self) -> i64 {
        1_800_000_000_000
    }
}

fn package_dir(dir: &Path) -> TestResult<(Vec<u8>, String)> {
    fn add_dir(
        tar: &mut tar::Builder<&mut flate2::write::GzEncoder<Vec<u8>>>,
        root: &Path,
        current: &Path,
    ) -> TestResult {
        for entry in std::fs::read_dir(current)? {
            let entry = entry?;
            let path = entry.path();
            let rel = path.strip_prefix(root)?;
            if entry.file_type()?.is_dir() {
                add_dir(tar, root, &path)?;
            } else if entry.file_type()?.is_file() {
                tar.append_path_with_name(&path, rel)?;
            }
        }
        Ok(())
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    {
        let mut tar = tar::Builder::new(&mut encoder);
        add_dir(&mut tar, dir, dir)?;
        tar.finish()?;
    }
    let bytes = encoder.finish()?;
    let digest = format!("sha256:{}", hex::encode(Sha256::digest(&bytes)));
    Ok((bytes, digest))
}

async fn bench_jobs_and_metrics(
    store: &Store,
    control: Arc<ControlPlane>,
    first_gen_id: &str,
) -> TestResult<BTreeMap<String, f64>> {
    let mut results = BTreeMap::new();
    let mut sql = String::from("BEGIN;");
    for f in 0..20 {
        let key = format!("fleet-{f}");
        let spec = format!(
            r#"{{"kind":"github","target":{{"type":"org","org":"org-{f}"}},"auth_profile":"auth-1","template_profile":"tpl-1","capacity":{{"min":0,"max":10,"idle_ttl_seconds":60}}}}"#
        );
        sql.push_str(&format!(
            "INSERT INTO fleets(key,incarnation,desired_revision,observed_revision,mutation_fence,phase,deletion_marker,tombstone,created_at,updated_at) VALUES('{key}','inc-{f}',1,1,1,'Converged',0,0,1000,1000);"
        ));
        sql.push_str(&format!(
            "INSERT INTO fleet_revisions(fleet_key,incarnation,revision,spec_json,template_profile_key,template_revision,auth_desired_profile_key,auth_desired_revision,inputs_digest,created_at) VALUES('{key}','inc-{f}',1,'{spec}','tpl-1',1,'auth-1',1,'sha256:in',1000);"
        ));
        sql.push_str(&format!(
            "INSERT INTO fleet_demand(fleet_key,total_assigned_jobs,updated_at) VALUES('{key}',{},1000);",
            f % 5
        ));
    }
    for i in 0..2_000 {
        let f = i % 20;
        let ts = 1_700_000_000_000_i64 + i64::from(i) * 1000;
        let status = if (i / 20) % 5 == 0 {
            "running"
        } else {
            "completed"
        };
        let summary = format!(
            r#"{{"id":"gh-{i}","fleet_key":"fleet-{f}","fleet_incarnation":"inc-{f}","protocol_job_id":"p-{i}","repository":"org/repo","job_name":"ci-build","observed_status":"{status}","reported_result":"Success","freshness":"live","association_status":"verified","github_run_url":null,"actions_job_id":null,"workflow_run_attempt":null,"github_conclusion":null,"created_at":{ts},"updated_at":{ts}}}"#
        );
        let fj_summary = format!(
            r#"{{"id":"fj-{i}","fleet_key":"fleet-{f}","fleet_incarnation":"inc-{f}","backend":"forgejo","protocol_job_id":"fp-{i}","repository":"org/repo","job_name":"ci-build","observed_status":"{status}","reported_result":"Success","freshness":"live","association_status":"unverified","github_run_url":null,"actions_job_id":null,"workflow_run_attempt":null,"github_conclusion":null,"created_at":{ts},"updated_at":{ts}}}"#
        );
        let gl_summary = format!(
            r#"{{"id":"gl-{i}","fleet_key":"fleet-{f}","fleet_incarnation":"inc-{f}","backend":"gitlab","protocol_job_id":"gp-{i}","repository":"org/repo","job_name":"ci-build","observed_status":"{status}","reported_result":"Success","freshness":"live","association_status":"unverified","github_run_url":null,"actions_job_id":null,"workflow_run_attempt":null,"github_conclusion":null,"created_at":{ts},"updated_at":{ts}}}"#
        );
        sql.push_str(&format!(
            "INSERT INTO workflow_jobs(id,scope_key,fleet_key,fleet_incarnation,scale_set_id,protocol_job_id,summary_json,status,repository,job_name,created_at,updated_at) VALUES('gh-{i}','scope-{f}','fleet-{f}','inc-{f}',{f},'p-{i}','{summary}','{status}','org/repo','ci-build',{ts},{ts});"
        ));
        sql.push_str(&format!(
            "INSERT INTO forgejo_workflow_jobs(id,scope_key,fleet_key,fleet_incarnation,protocol_job_id,summary_json,status,repository,job_name,in_snapshot,created_at,updated_at) VALUES('fj-{i}','fscope-{f}','fleet-{f}','inc-{f}','fp-{i}','{fj_summary}','{status}','org/repo','ci-build',1,{ts},{ts});"
        ));
        sql.push_str(&format!(
            "INSERT INTO gitlab_workflow_jobs(id,scope_key,fleet_key,fleet_incarnation,protocol_job_id,summary_json,status,repository,job_name,created_at,updated_at) VALUES('gl-{i}','gscope-{f}','fleet-{f}','inc-{f}','gp-{i}','{gl_summary}','{status}','org/repo','ci-build',{ts},{ts});"
        ));
    }
    for g in 0..200 {
        let f = g % 20;
        let state = if g % 4 == 0 { "Idle" } else { "Destroyed" };
        let ts = 1_700_000_000_000_i64 + i64::from(g) * 1000;
        let gen_id = if g == 0 {
            first_gen_id.to_owned()
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        sql.push_str(&format!(
            "INSERT INTO runner_generations(id,fleet_key,runner_name,generation_name,fleet_revision,template_profile_key,template_revision,template_artifact_digest,attestation_id,inputs_digest,state,workspace_path,created_at,updated_at) VALUES('{gen_id}','fleet-{f}','runner-{g}','gen-{g}',1,'tpl-1',1,'sha256:art','att-1','sha256:in','{state}','/tmp/ws-{g}',{ts},{ts});"
        ));
    }
    sql.push_str("COMMIT;");
    store.execute_for_tests(&sql).await?;

    let start = Instant::now();
    for _ in 0..20 {
        let page = store
            .list_jobs(JobsQuery {
                fleet_key: Some("fleet-0".into()),
                status: Some("completed".into()),
                limit: Some(50),
                ..JobsQuery::default()
            })
            .await?;
        assert_eq!(page.items.len(), 50);
    }
    results.insert(
        "jobs_list_filtered_20x_ms".into(),
        start.elapsed().as_secs_f64() * 1000.0,
    );

    let start = Instant::now();
    for _ in 0..20 {
        let page = store
            .list_jobs(JobsQuery {
                limit: Some(50),
                ..JobsQuery::default()
            })
            .await?;
        assert_eq!(page.items.len(), 50);
    }
    results.insert(
        "jobs_list_unfiltered_20x_ms".into(),
        start.elapsed().as_secs_f64() * 1000.0,
    );

    control.set_ready(true);
    let scrape = shaula_http::metrics::Scrape {
        ledger: Arc::new(store.clone()),
        fleets: control.clone(),
        health: control,
        started_at: 1_800_000_000.0,
        worker_limits: None,
    };
    let start = Instant::now();
    for _ in 0..20 {
        assert!(scrape.render().await?.contains("shaula_up 1"));
    }
    results.insert(
        "prometheus_scrape_20x_ms".into(),
        start.elapsed().as_secs_f64() * 1000.0,
    );

    Ok(results)
}

async fn bench_operation_logs(
    store: &Store,
    dir: &Path,
    gen_id: &str,
) -> TestResult<BTreeMap<String, f64>> {
    let mut results = BTreeMap::new();
    let archive =
        OperationLogArchive::open(store.clone(), dir.join("logs"), LogConfig::default()).await?;

    // Pre-seed 150 sealed invocations (realistic history)
    for i in 0..150_i64 {
        let id = archive
            .begin(BeginInvocation {
                generation_id: gen_id.into(),
                operation: "Create".into(),
                started_at: 1_700_000_000_000 + i * 100,
            })
            .await?;
        archive
            .append(AppendLog {
                invocation_id: id.clone(),
                command_ordinal: 1,
                phase: "apply".into(),
                stream: "stdout".into(),
                sequence: 1,
                text: "Apply complete! Resources: 1 added, 0 changed, 0 destroyed.\n".into(),
                observed_at: 1_700_000_000_050 + i * 100,
                withheld: false,
            })
            .await?;
        archive
            .finish(FinishInvocation {
                invocation_id: id,
                execution_outcome: "succeeded".into(),
                ended_at: 1_700_000_000_100 + i * 100,
                lost_bytes: 0,
                partial: false,
            })
            .await?;
    }

    // Benchmark 4: append 150 chunks to one active invocation
    let active_id = archive
        .begin(BeginInvocation {
            generation_id: gen_id.into(),
            operation: "Create".into(),
            started_at: 1_700_001_000_000,
        })
        .await?;
    let start = Instant::now();
    for seq in 1..=150_u64 {
        archive
            .append(AppendLog {
                invocation_id: active_id.clone(),
                command_ordinal: 1,
                phase: "apply".into(),
                stream: "stdout".into(),
                sequence: seq,
                text: format!("aws_instance.runner: Still creating... [{seq}s elapsed]\n"),
                observed_at: 1_700_001_000_000 + seq as i64 * 1000,
                withheld: false,
            })
            .await?;
    }
    results.insert(
        "operation_logs_append_150_chunks_ms".into(),
        start.elapsed().as_secs_f64() * 1000.0,
    );

    // Benchmark 5: list_invocations (20 iterations across 151 invocations)
    let start = Instant::now();
    for _ in 0..20 {
        let items = archive.list_invocations(gen_id).await?;
        assert!(items.len() >= 150);
    }
    results.insert(
        "operation_logs_list_151_20x_ms".into(),
        start.elapsed().as_secs_f64() * 1000.0,
    );

    // Capture a live cursor at sequence 150, then benchmark read_page (50 iterations)
    let initial = archive
        .read_page(
            &active_id,
            LogQuery {
                cursor: None,
                phase: Some("apply".into()),
                stream: Some("stdout".into()),
                limit_bytes: Some(256 * 1024),
            },
        )
        .await?;
    let tail_cursor = initial.next_cursor.clone();
    let start = Instant::now();
    for _ in 0..50 {
        let page = archive
            .read_page(
                &active_id,
                LogQuery {
                    cursor: tail_cursor.clone(),
                    phase: Some("apply".into()),
                    stream: Some("stdout".into()),
                    limit_bytes: Some(256 * 1024),
                },
            )
            .await?;
        assert!(page.entries.is_empty());
    }
    results.insert(
        "operation_logs_read_page_50x_ms".into(),
        start.elapsed().as_secs_f64() * 1000.0,
    );

    Ok(results)
}

fn bench_cpu_hotpaths(dir: &Path) -> TestResult<BTreeMap<String, f64>> {
    let mut results = BTreeMap::new();

    // Benchmark 7: artifact_cache::ensure_cached (50 iterations on bundled docker template)
    let bundled = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates/docker");
    let (tar_bytes, digest) = package_dir(&bundled)?;
    let cache_root = dir.join("artifacts");
    std::fs::create_dir_all(&cache_root)?;
    shaula_template::artifact_cache::ensure_cached(&cache_root, &tar_bytes, &digest)?;
    let elapsed_ms = |start: Instant| start.elapsed().as_secs_f64() * 1000.0;
    let start = Instant::now();
    for _ in 0..50 {
        shaula_template::artifact_cache::ensure_cached(&cache_root, &tar_bytes, &digest)?;
    }
    results.insert("artifact_ensure_cached_50x_ms".into(), elapsed_ms(start));

    let payload_str = "x".repeat(4096);
    let resources: Vec<_> = (0..200)
        .map(|i| {
            serde_json::json!({
                "mode": "managed", "type": "aws_instance", "name": format!("runner_{i}"),
                "provider": "provider[\"registry.terraform.io/hashicorp/aws\"]",
                "instances": [{ "schema_version": 1, "attributes": {
                    "id": format!("i-0123456789abcdef{i}"), "user_data": payload_str,
                    "tags": {"Name": format!("runner-{i}"), "Fleet": "prod"}, "metadata": payload_str,
                }}]
            })
        })
        .collect();
    let state_json = serde_json::to_vec(&serde_json::json!({
        "version": 4, "terraform_version": "1.9.0", "serial": 7,
        "lineage": "11111111-2222-3333-4444-555555555555",
        "outputs": {"shaula_result": {"value": {"instance_id": "i-1"}, "type": ["object", {"instance_id": "string"}]}},
        "resources": resources
    }))?;
    let start = Instant::now();
    for _ in 0..50 {
        assert_eq!(StateDocument::parse(state_json.clone())?.serial(), 7);
    }
    results.insert("state_document_parse_2mb_50x_ms".into(), elapsed_ms(start));

    let telemetry = TelemetryHandle::new();
    let start = Instant::now();
    for _ in 0..200_000 {
        telemetry.record(MetricOperation::Http, MetricResult::Ok, 1);
    }
    results.insert("telemetry_record_200k_ms".into(), elapsed_ms(start));
    let _ = prometheus::Exposition::new().finish();

    Ok(results)
}

#[tokio::test]
#[ignore = "repeatable performance benchmark; run with --release --test perf_e2e_bench -- --ignored --nocapture"]
async fn shaula_e2e_performance_benchmark() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = Store::open(&temp.path().join("shaula.db")).await?;
    store.migrate().await?;
    let plane = Arc::new(SqliteControlPlane::new(
        store.clone(),
        temp.path().join("artifacts"),
    ));
    let control = Arc::new(ControlPlane::new(
        plane,
        Arc::new(FixedClock),
        b"bench-bindings-key".to_vec(),
        100,
        temp.path().join("unused-engine"),
    ));

    let first_gen_id = uuid::Uuid::new_v4().to_string();
    let mut all = BTreeMap::new();
    all.extend(bench_jobs_and_metrics(&store, control, &first_gen_id).await?);
    all.extend(bench_operation_logs(&store, temp.path(), &first_gen_id).await?);
    all.extend(bench_cpu_hotpaths(temp.path())?);

    println!("\n=== SHAULA E2E PERFORMANCE BENCHMARK ===");
    for (name, ms) in &all {
        println!("{name:42} {:10.2} ms", ms);
    }
    if let Ok(out) = std::env::var("SHAULA_BENCH_OUT") {
        std::fs::write(&out, serde_json::to_string_pretty(&all)?)?;
        println!("Wrote benchmark artifact to {out}");
    }
    Ok(())
}
