//! End-to-end verification of TemplatePool member health circuit-breaking
//! (spec 0037 §6):
//! - After 2 consecutive startup failures (`WaitingOnline -> CleanupRequired`),
//!   a `redistribute` pool excludes the broken template revision for its
//!   cooldown window and routes 100% of draws to healthy members.
//! - When cooldown expires, exactly one half-open probe is admitted while
//!   concurrent draws stay on healthy members (no thundering herd).
//! - A failed probe doubles the cooldown (`15m -> 30m`); a probe that reaches
//!   `Idle` immediately restores normal weighted selection.
//! - Under `backpressure`, drawing an unhealthy member pauses admission
//!   instead of silently redistributing.
//!
//! Writes verifiable evidence to
//! `$CARGO_TARGET_TMPDIR/pool-member-health/report.json`.

use sea_orm::{ConnectionTrait, DbBackend, Statement};
use shaula_core::lifecycle::GenerationState as G;
use shaula_core::registry::{FleetRuntimeGuard, FleetStore, GenerationRecord, LifecycleStore};
use shaula_store::registry_impl::SqliteControlPlane;
use shaula_store::{Store, POOL_HEALTH_BASE_COOLDOWN_MS};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn make_record(fleet_key: &str, revision: i64, now: i64) -> GenerationRecord {
    let id = uuid::Uuid::new_v4().to_string();
    GenerationRecord {
        id: id.clone(),
        fleet_key: fleet_key.into(),
        target_key: Some("organization:example-org".into()),
        runner_name: format!("shaula-{fleet_key}-{}", &id[..8]),
        generation_name: format!("s{}", id.replace('-', "")),
        fleet_revision: revision,
        template_profile_key: String::new(),
        pool_member_key: None,
        template_revision: 0,
        template_artifact_digest: String::new(),
        attestation_id: String::new(),
        inputs_digest: "sha256:inputs".into(),
        state: G::CreatePending,
        github_runner_id: None,
        workspace_path: format!("/tmp/work/{id}"),
        created_at: now,
        updated_at: now,
    }
}

async fn seed_shared_pool_and_fleet(
    db: &sea_orm::DatabaseConnection,
    pool_key: &str,
    fleet_key: &str,
    failure_policy: &str,
) -> TestResult {
    let pool_spec = serde_json::json!({
        "members": [
            {"key": "broken", "template_profile_ref": "broken-pve", "weight": 1000, "template_inputs": {}},
            {"key": "healthy", "template_profile_ref": "healthy-pve", "weight": 1, "template_inputs": {}}
        ],
        "failure_policy": failure_policy
    })
    .to_string();
    let fleet_spec = serde_json::json!({
        "github": {
            "target": {"kind": "organization", "owner": "example-org"},
            "auth_profile_ref": "prod-app",
            "scale_set_name": fleet_key,
            "runner_group": "Default",
            "labels": ["self-hosted", "linux"]
        },
        "capacity": {"min_runners": 0, "max_runners": 100},
        "template_pool_ref": pool_key
    })
    .to_string();

    db.execute(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO template_pools (key, incarnation, desired_revision, phase, deletion_marker, tombstone, created_at, updated_at) VALUES (?, ?, 1, 'Ready', 0, 0, 1, 1)",
        vec![pool_key.into(), format!("inc-{pool_key}").into()],
    ))
    .await?;
    db.execute(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO template_pool_revisions (pool_key, revision, spec_json, failure_policy, created_at) VALUES (?, 1, ?, ?, 1)",
        vec![pool_key.into(), pool_spec.into(), failure_policy.into()],
    ))
    .await?;
    for (member, profile, weight) in [
        ("broken", "broken-pve", 1000_i64),
        ("healthy", "healthy-pve", 1),
    ] {
        db.execute(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO template_pool_members (pool_key, pool_revision, member_key, template_profile_key, template_revision, template_artifact_digest, template_attestation_id, template_inputs_json, inputs_digest, weight, max_runners) VALUES (?, 1, ?, ?, 1, 'sha256:art', 'att-1', '{}', 'sha256:in', ?, NULL)",
            vec![pool_key.into(), member.into(), profile.into(), weight.into()],
        ))
        .await?;
    }
    db.execute(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO fleets (key, incarnation, desired_revision, observed_revision, mutation_fence, deletion_marker, phase, tombstone, created_at, updated_at) VALUES (?, ?, 1, 1, 1, 0, 'Ready', 0, 1, 1)",
        vec![fleet_key.into(), format!("inc-{fleet_key}").into()],
    ))
    .await?;
    db.execute(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO fleet_revisions (fleet_key, incarnation, revision, spec_json, auth_desired_profile_key, auth_desired_revision, template_pool_ref, template_pool_revision, inputs_digest, created_at) VALUES (?, ?, 1, ?, 'prod-app', 1, ?, 1, 'sha256:in', 1)",
        vec![
            fleet_key.into(),
            format!("inc-{fleet_key}").into(),
            fleet_spec.into(),
            pool_key.into(),
        ],
    ))
    .await?;
    Ok(())
}

async fn fail_waiting_online(control: &SqliteControlPlane, id: &str, now: i64) -> TestResult {
    control.generation_advance(id, G::Creating, now).await?;
    control
        .generation_advance(id, G::WaitingOnline, now + 1)
        .await?;
    control
        .generation_advance(id, G::CleanupRequired, now + 2)
        .await?;
    Ok(())
}

#[tokio::test]
async fn pool_member_health_redistributes_probes_recovers_and_backpressures() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let db_path = tmp.path().join("pool-health.db");
    let store = Store::open(&db_path).await?;
    store.migrate().await?;
    let control = SqliteControlPlane::new(store, tmp.path().join("artifacts"));
    let db = sea_orm::Database::connect(format!("sqlite://{}?mode=rw", db_path.display())).await?;

    seed_shared_pool_and_fleet(&db, "pool-redist", "fleet-redist", "redistribute").await?;
    seed_shared_pool_and_fleet(&db, "pool-bp", "fleet-bp", "backpressure").await?;

    let head = control
        .fleet_get("fleet-redist")
        .await?
        .ok_or("fleet-redist missing")?;
    let guard = FleetRuntimeGuard::from(&head);

    // 1. Two consecutive readiness timeouts trip `broken-pve` into cooldown.
    let mut broken_ids = Vec::new();
    let mut now = 1_000_000_i64;
    while broken_ids.len() < 2 {
        let adm = control
            .generation_admit_pool(
                make_record("fleet-redist", head.desired_revision, now),
                &guard,
            )
            .await?
            .ok_or("expected initial admission")?;
        if adm.generation.pool_member_key.as_deref() == Some("broken") {
            fail_waiting_online(&control, &adm.generation.id, now).await?;
            broken_ids.push(adm.generation.id);
        }
        now += 100;
    }

    // 2. During the 15m cooldown, 100% of draws redistribute to `healthy`
    // despite the 1000:1 weight in favor of `broken`.
    let mut healthy_during_cooldown = 0_u32;
    for i in 0..20 {
        let adm = control
            .generation_admit_pool(
                make_record("fleet-redist", head.desired_revision, now + 10_000 + i),
                &guard,
            )
            .await?
            .ok_or("redistribute must admit healthy member")?;
        assert_eq!(adm.generation.pool_member_key.as_deref(), Some("healthy"));
        healthy_during_cooldown += 1;
    }

    // 3. After 15m cooldown expires, admit a burst at the same timestamp:
    // at most ONE half-open probe lands on `broken`, the rest stay on `healthy`.
    let probe_at = now + POOL_HEALTH_BASE_COOLDOWN_MS + 10;
    let mut probe_id = None;
    let mut burst_broken = 0_u32;
    for _ in 0..10 {
        let adm = control
            .generation_admit_pool(
                make_record("fleet-redist", head.desired_revision, probe_at),
                &guard,
            )
            .await?
            .ok_or("burst admission expected")?;
        if adm.generation.pool_member_key.as_deref() == Some("broken") {
            burst_broken += 1;
            probe_id = Some(adm.generation.id);
        }
    }
    assert_eq!(burst_broken, 1, "exactly one half-open probe may enter");
    let probe_id = probe_id.ok_or("probe missing")?;

    // 4. Failing the probe doubles cooldown to 30m: at +20m it is still excluded.
    fail_waiting_online(&control, &probe_id, probe_at + 100).await?;
    let still_cooling = probe_at + 100 + POOL_HEALTH_BASE_COOLDOWN_MS + 5 * 60 * 1000;
    for i in 0..10 {
        let adm = control
            .generation_admit_pool(
                make_record("fleet-redist", head.desired_revision, still_cooling + i),
                &guard,
            )
            .await?
            .ok_or("still in 30m doubled cooldown")?;
        assert_eq!(adm.generation.pool_member_key.as_deref(), Some("healthy"));
    }

    // 5. Backpressure policy pauses Creates when the drawn member is unhealthy.
    let bp_head = control
        .fleet_get("fleet-bp")
        .await?
        .ok_or("fleet-bp missing")?;
    let bp_guard = FleetRuntimeGuard::from(&bp_head);
    let mut bp_paused = 0_u32;
    for i in 0..10 {
        let adm = control
            .generation_admit_pool(
                make_record("fleet-bp", bp_head.desired_revision, still_cooling + i),
                &bp_guard,
            )
            .await?;
        if adm.is_none() {
            bp_paused += 1;
        }
    }
    assert!(
        bp_paused >= 8,
        "backpressure must pause when unhealthy 1000:1 member is drawn (paused={bp_paused})"
    );

    // 6. After 30m doubled cooldown expires, a probe reaches Idle and restores
    // full weighted routing immediately.
    let recover_at = probe_at + 100 + 2 * POOL_HEALTH_BASE_COOLDOWN_MS + 10;
    let mut recovered_probe = None;
    for _ in 0..5 {
        let adm = control
            .generation_admit_pool(
                make_record("fleet-redist", head.desired_revision, recover_at),
                &guard,
            )
            .await?
            .ok_or("recovery probe admission")?;
        if adm.generation.pool_member_key.as_deref() == Some("broken") {
            recovered_probe = Some(adm.generation.id);
            break;
        }
    }
    let recovered_probe = recovered_probe.ok_or("expected second recovery probe")?;
    control
        .generation_advance(&recovered_probe, G::Creating, recover_at + 1)
        .await?;
    control
        .generation_advance(&recovered_probe, G::WaitingOnline, recover_at + 2)
        .await?;
    control
        .generation_advance(&recovered_probe, G::Idle, recover_at + 3)
        .await?;

    let mut post_recovery_broken = 0_u32;
    for i in 0..5 {
        let adm = control
            .generation_admit_pool(
                make_record("fleet-redist", head.desired_revision, recover_at + 10 + i),
                &guard,
            )
            .await?
            .ok_or("post-recovery admission")?;
        if adm.generation.pool_member_key.as_deref() == Some("broken") {
            post_recovery_broken += 1;
        }
    }
    assert!(
        post_recovery_broken >= 4,
        "healthy recovery must immediately restore weighted draws"
    );

    let report_dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("pool-member-health");
    std::fs::create_dir_all(&report_dir)?;
    std::fs::write(
        report_dir.join("report.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "healthy_during_cooldown": healthy_during_cooldown,
            "half_open_burst_broken": burst_broken,
            "backpressure_paused": bp_paused,
            "post_recovery_broken": post_recovery_broken,
        }))?,
    )?;
    Ok(())
}
