//! Spec 0028 with the real worker and Terraform: a Destroy that fails every
//! time fences its worker, stays retryable, and can be finalized by an
//! operator between two attempts. Evidence is written to
//! `$CARGO_TARGET_TMPDIR/refused-destroy.json`.
use super::artifact::Template;
use super::fixture::{Fixture, TestResult};
use shaula_core::{
    lifecycle::GenerationState as G,
    registry::{Actor, AuthenticationContext, CapacityStore, LifecycleStore, MutationError, Scope},
    worker::*,
};

async fn finalize(fixture: &Fixture, now: i64) -> TestResult<Result<(), MutationError>> {
    let actor = Actor {
        authentication: AuthenticationContext::OidcSession,
        name: "operator".into(),
        scopes: vec![Scope::FleetRetire],
    };
    Ok(fixture
        .control
        .commit_generation_finalize(
            &fixture.id.to_string(),
            &actor,
            "verified absent",
            None,
            now,
        )
        .await?)
}

async fn phase(fixture: &Fixture) -> TestResult<(String, ProcessObservation)> {
    let records = fixture.backend.recovery_records().await?;
    let record = records.first().ok_or("worker missing")?;
    let identity = record.identity()?.ok_or("identity missing")?;
    Ok((
        record.phase.clone(),
        fixture.executor.observe(&identity).await,
    ))
}

#[tokio::test]
#[ignore = "requires SHAULA_TEST_CGROUP and SHAULA_TEST_TERRAFORM"]
async fn refused_destroy_is_fenced_retried_and_finalized_by_an_operator() -> TestResult {
    let fixture = Fixture::with_template(Template::RefusesDestroy).await?;
    let id = fixture.id.to_string();
    let created = fixture.create().await?;
    let (stop, watch) = tokio::sync::watch::channel(false);
    let workers = fixture.workers.clone();
    let supervisor = tokio::spawn(async move { workers.supervise(watch).await });
    assert!(finalize(&fixture, 4).await?.is_err(), "a live runner stays");

    let mut errors = Vec::new();
    for attempt in 0..2 {
        // `destroy` moves the row to Destroying, as the supervisor does.
        let error = fixture
            .destroy(&created)
            .await
            .err()
            .ok_or("the Destroy must fail")?
            .to_string();
        assert!(
            finalize(&fixture, 5).await?.is_err(),
            "Destroying is refused"
        );
        let (phase, process) = phase(&fixture).await?;
        assert_eq!(phase, "fenced", "attempt {attempt}: {error}");
        assert_ne!(process, ProcessObservation::Live);
        fixture
            .control
            .generation_advance(&id, G::DestroyPending, 6)
            .await?;
        errors.push(error);
    }
    assert_eq!(errors[0], errors[1], "the retry reaches Terraform again");
    assert!(!fixture.state().await?.managed_empty());

    finalize(&fixture, 7)
        .await?
        .map_err(|error| format!("finalize refused: {error:?}"))?;
    let row = fixture
        .control
        .generation_get(&id)
        .await?
        .ok_or("generation missing")?;
    assert_eq!(row.state, G::Destroyed);
    assert!(
        fixture
            .control
            .generation_advance(&id, G::Destroying, 8)
            .await
            .is_err(),
        "a finalized generation never restarts cleanup"
    );
    // The daemon exits when supervision fails, so it must outlive a finalize.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert!(!supervisor.is_finished(), "supervision survives a finalize");
    stop.send(true)?;
    supervisor.await??;
    std::fs::write(
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("refused-destroy.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "generation": id, "destroy_errors": errors, "worker_phase": "fenced",
            "final_state": row.state.as_str_repr(),
        }))?,
    )?;
    fixture.close().await
}
