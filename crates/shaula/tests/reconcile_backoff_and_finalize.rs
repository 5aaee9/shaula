//! End-to-end verification of failed-Create reconcile recovery regressions:
//! - A transiently failing `reconcile.discover` transitions back to
//!   `DestroyPending` so an operator can finalize it between attempts
//!   (spec 0028), rather than trapping the generation in `Destroying`.
//! - A shared `Arc<DestroyBackoff>` survives `FleetSupervisor` cache rebuilds
//!   (e.g. fleet phase flips `Ready <-> Reconciling`), keeping exponential
//!   backoff intact instead of resetting to 15s on every job.
//! - Retrying a failed reconcile from `DestroyPending` honors the backoff
//!   without re-waiting `settle_delay_secs`.
//!
//! Writes verifiable evidence to
//! `$CARGO_TARGET_TMPDIR/reconcile-backoff-and-finalize/report.json`.

#[path = "support/reconcile_fixture.rs"]
mod fixture;
#[path = "support/reconcile_guards.rs"]
mod guards;

use std::sync::{atomic::Ordering, Arc};

use shaula_core::lifecycle::GenerationState as G;
use shaula_core::ports::{ReconcileClassification, TemplateOutcomeError};
use shaula_core::registry::{Actor, AuthenticationContext, CapacityStore, LifecycleStore, Scope};
use shaula_daemon::supervisor::{
    DestroyBackoff, FleetSupervisor, FleetSupervisorConfig, FleetSupervisorDeps, LifecycleLimits,
};
use shaula_store::http_state::{SqliteStateBackend, WorkerAdmissions};
use shaula_store::registry_impl::SqliteControlPlane;
use shaula_store::Store;

use fixture::{make_reconcile_artifact, seed_failed_create, ScriptedRuntime, SeedOpts, TestResult};
use guards::{seed_registry_rows, verify_static_reconcile_guards, StubGitHub};

fn build_supervisor(
    control: &Arc<SqliteControlPlane>,
    runtime: &Arc<ScriptedRuntime>,
    backoff: &Arc<DestroyBackoff>,
    work_root: std::path::PathBuf,
    artifact_root: std::path::PathBuf,
) -> TestResult<FleetSupervisor> {
    Ok(FleetSupervisor::new(
        FleetSupervisorDeps {
            limits: LifecycleLimits {
                create: Arc::new(tokio::sync::Semaphore::new(2)),
                destroy: Arc::new(tokio::sync::Semaphore::new(2)),
                template_create: Default::default(),
            },
            store: control.clone(),
            handoff: control.clone(),
            github: Arc::new(StubGitHub),
            runtime: runtime.clone(),
        },
        FleetSupervisorConfig {
            fleet_key: "f1".into(),
            capacity: shaula_core::capacity::CapacityPolicy {
                min_runners: 0,
                max_runners: 10,
            },
            work_root,
            artifact_root,
            operation_timeout: std::time::Duration::from_secs(5),
            apply_intent_sink: Arc::new(shaula_daemon::apply_intent::LedgerApplyIntentSink {
                store: control.clone(),
                gates: Arc::new(shaula_daemon::effect_gate::FleetEffectGates::default()),
            }),
            labels: vec![shaula_core::github::Label::system("shaula-x64")],
            auth_profile_key: "prod-app".into(),
            auth_revision: 1,
        },
        shaula_core::github::ScaleSetIdentity {
            target: shaula_core::github::GitHubTarget::organization("example-org")?,
            runner_group: "Default".into(),
            scale_set_name: "shaula-x64".into(),
        },
    )
    .with_destroy_backoff(Arc::clone(backoff)))
}

#[tokio::test]
async fn failed_reconcile_returns_to_destroy_pending_and_preserves_backoff_across_rebuilds(
) -> TestResult {
    verify_static_reconcile_guards()?;
    let tmp = tempfile::tempdir()?;
    let artifact_root = tmp.path().join("artifacts");
    let work_root = tmp.path().join("work");
    let db_path = tmp.path().join("reconcile-regressions.db");
    let store = Store::open(&db_path).await?;
    store.migrate().await?;
    let backend = SqliteStateBackend::new(store.clone());
    backend.activate().await?;
    let admissions = Arc::new(WorkerAdmissions::new(16, 4)?);
    let control = Arc::new(
        SqliteControlPlane::new(store.clone(), artifact_root.clone())
            .with_worker_admissions(admissions.clone()),
    );
    let (reconcile_digest, _) = make_reconcile_artifact(&artifact_root, 65, true)?;
    let (plain_digest, _) = make_reconcile_artifact(&artifact_root, 0, false)?;
    let db = sea_orm::Database::connect(format!("sqlite://{}?mode=rw", db_path.display())).await?;
    seed_registry_rows(&db, &artifact_root, &reconcile_digest, &plain_digest).await?;

    let shared_backoff = Arc::new(DestroyBackoff::default());
    let runtime = Arc::new(ScriptedRuntime::new(vec![
        Err(TemplateOutcomeError::ExecutionFailed {
            phase: "reconcile.discover".into(),
        }),
        Err(TemplateOutcomeError::ExecutionFailed {
            phase: "reconcile.discover".into(),
        }),
        Err(TemplateOutcomeError::ExecutionFailed {
            phase: "reconcile.discover".into(),
        }),
    ]));

    // 1. Failing reconcile moves to DestroyPending so an operator can finalize.
    let finalizable = seed_failed_create(
        &control,
        &backend,
        &admissions,
        SeedOpts {
            profile_key: "pve-reconcile",
            digest: &reconcile_digest,
            resources: &[],
            leave_locked: true,
            recover_fenced: true,
            now: 10_000,
        },
    )
    .await?;
    let sup1 = build_supervisor(
        &control,
        &runtime,
        &shared_backoff,
        work_root.clone(),
        artifact_root.clone(),
    )?;
    sup1.tick(70_000).await?;
    sup1.tick(135_000).await?;
    assert_eq!(runtime.reconcile_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        control
            .generation_get(&finalizable.id.to_string())
            .await?
            .ok_or("finalizable gen")?
            .state,
        G::DestroyPending
    );

    let operator = Actor {
        authentication: AuthenticationContext::OidcSession,
        name: "operator".into(),
        scopes: vec![Scope::FleetRetire],
    };
    control
        .commit_generation_finalize(
            &finalizable.id.to_string(),
            &operator,
            "verified absent on pve-hkg-02",
            None,
            136_000,
        )
        .await?
        .map_err(|err| format!("finalize failed: {err:?}"))?;
    assert_eq!(
        control
            .generation_get(&finalizable.id.to_string())
            .await?
            .ok_or("finalized gen")?
            .state,
        G::Destroyed
    );

    // 2. Rebuilt supervisor shares DestroyBackoff: 15s -> 30s does not reset.
    let retrying = seed_failed_create(
        &control,
        &backend,
        &admissions,
        SeedOpts {
            profile_key: "pve-reconcile",
            digest: &reconcile_digest,
            resources: &[],
            leave_locked: true,
            recover_fenced: true,
            now: 200_000,
        },
    )
    .await?;
    sup1.tick(260_000).await?;
    sup1.tick(325_000).await?;
    assert_eq!(runtime.reconcile_calls.load(Ordering::SeqCst), 2);
    drop(sup1);

    // Rebuilt supervisor after a phase flip must honor the 15s backoff, then
    // retry at +15s without re-waiting settle_delay_secs (65s).
    let sup2 = build_supervisor(
        &control,
        &runtime,
        &shared_backoff,
        work_root.clone(),
        artifact_root.clone(),
    )?;
    sup2.tick(339_999).await?;
    assert_eq!(runtime.reconcile_calls.load(Ordering::SeqCst), 2);
    sup2.tick(340_000).await?;
    assert_eq!(runtime.reconcile_calls.load(Ordering::SeqCst), 3);
    drop(sup2);

    // Third supervisor after another rebuild must honor the doubled 30s backoff.
    runtime
        .reconcile_responses
        .lock()
        .map_err(|_| "lock")?
        .push_back(Ok(ReconcileClassification::Empty {
            state_lineage: retrying.lineage.clone(),
            state_serial: retrying.serial,
        }));
    let sup3 = build_supervisor(
        &control,
        &runtime,
        &shared_backoff,
        work_root,
        artifact_root,
    )?;
    sup3.tick(369_999).await?;
    assert_eq!(runtime.reconcile_calls.load(Ordering::SeqCst), 3);
    sup3.tick(370_000).await?;
    assert_eq!(runtime.reconcile_calls.load(Ordering::SeqCst), 4);
    assert_eq!(
        control
            .generation_get(&retrying.id.to_string())
            .await?
            .ok_or("retrying gen")?
            .state,
        G::Destroyed
    );

    let report_dir =
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("reconcile-backoff-and-finalize");
    std::fs::create_dir_all(&report_dir)?;
    std::fs::write(
        report_dir.join("report.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "finalizable_generation": finalizable.id.to_string(),
            "retrying_generation": retrying.id.to_string(),
            "backoff_preserved_across_rebuilds": true,
            "total_reconcile_calls": runtime.reconcile_calls.load(Ordering::SeqCst),
        }))?,
    )?;
    Ok(())
}
