//! Scrape-time aggregates for the Prometheus endpoint. Only counts leave
//! the store, grouped by fleet and fixed status codes; rows, IDs and
//! payloads never do.

use sea_orm::{
    sea_query::{Expr, Func, SimpleExpr},
    ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
};
use shaula_core::error::CoreResult;
use shaula_core::ports::ledger_metrics::{
    FleetMetricRow, GenerationCount, JobCount, LedgerMetricsPort, WorkerPhaseCount,
};

use crate::entities::{
    fleet::{fleet_revisions, fleets},
    http_state::lifecycle_workers,
    jobs::{forgejo_workflow_jobs, gitlab_workflow_jobs, workflow_jobs},
    lifecycle::{fleet_demand, runner_generations as generations},
};
use crate::query_ext::{json_extract, same, JoinOn};
use crate::registry_impl::core_err;
use crate::Store;

fn count_star() -> SimpleExpr {
    Func::count(Expr::val(1)).into()
}

macro_rules! job_counts {
    ($db:expr, $table:ident, $backend:literal) => {{
        let reported = || json_extract($table::Column::SummaryJson, "$.reported_result");
        let rows: Vec<(String, String, Option<String>, i64)> = $table::Entity::find()
            .select_only()
            .column($table::Column::FleetKey)
            .column($table::Column::Status)
            .expr(reported())
            .expr(count_star())
            .group_by($table::Column::FleetKey)
            .group_by($table::Column::Status)
            .group_by(reported())
            .into_tuple()
            .all($db)
            .await
            .map_err(|e| core_err(e.into()))?;
        rows.into_iter()
            .map(|(fleet_key, status, result, count)| JobCount {
                fleet_key,
                backend: $backend,
                status,
                result,
                count,
            })
    }};
}

#[async_trait::async_trait]
impl LedgerMetricsPort for Store {
    async fn generation_counts(&self) -> CoreResult<Vec<GenerationCount>> {
        let rows: Vec<(String, String, i64)> = generations::Entity::find()
            .select_only()
            .column(generations::Column::FleetKey)
            .column(generations::Column::State)
            .expr(count_star())
            .group_by(generations::Column::FleetKey)
            .group_by(generations::Column::State)
            .into_tuple()
            .all(self.connection())
            .await
            .map_err(|e| core_err(e.into()))?;
        Ok(rows
            .into_iter()
            .map(|(fleet_key, state, count)| GenerationCount {
                fleet_key,
                state,
                count,
            })
            .collect())
    }

    async fn job_counts(&self) -> CoreResult<Vec<JobCount>> {
        let db = self.connection();
        let (gh, fj, gl) = tokio::try_join!(
            async {
                Ok::<_, shaula_core::error::CoreError>(
                    job_counts!(db, workflow_jobs, "github").collect::<Vec<_>>(),
                )
            },
            async {
                Ok::<_, shaula_core::error::CoreError>(
                    job_counts!(db, forgejo_workflow_jobs, "forgejo").collect::<Vec<_>>(),
                )
            },
            async {
                Ok::<_, shaula_core::error::CoreError>(
                    job_counts!(db, gitlab_workflow_jobs, "gitlab").collect::<Vec<_>>(),
                )
            },
        )?;
        let mut counts = Vec::with_capacity(gh.len() + fj.len() + gl.len());
        counts.extend(gh);
        counts.extend(fj);
        counts.extend(gl);
        Ok(counts)
    }

    async fn worker_phase_counts(&self) -> CoreResult<Vec<WorkerPhaseCount>> {
        let rows: Vec<(String, i64)> = lifecycle_workers::Entity::find()
            .select_only()
            .column(lifecycle_workers::Column::Phase)
            .expr(count_star())
            .group_by(lifecycle_workers::Column::Phase)
            .into_tuple()
            .all(self.connection())
            .await
            .map_err(|e| core_err(e.into()))?;
        Ok(rows
            .into_iter()
            .map(|(phase, count)| WorkerPhaseCount { phase, count })
            .collect())
    }

    async fn fleet_metrics(&self) -> CoreResult<Option<Vec<FleetMetricRow>>> {
        let latest = sea_orm::sea_query::Query::select()
            .expr(
                Expr::col((
                    sea_orm::sea_query::Alias::new("h"),
                    fleet_revisions::Column::Revision,
                ))
                .max(),
            )
            .from_as(fleet_revisions::Entity, sea_orm::sea_query::Alias::new("h"))
            .and_where(
                Expr::col((
                    sea_orm::sea_query::Alias::new("h"),
                    fleet_revisions::Column::FleetKey,
                ))
                .equals((fleets::Entity, fleets::Column::Key)),
            )
            .to_owned();
        let rows: Vec<(String, String, i64, i64, Option<i64>, Option<String>)> =
            fleets::Entity::find()
                .select_only()
                .columns([
                    fleets::Column::Key,
                    fleets::Column::Phase,
                    fleets::Column::DesiredRevision,
                    fleets::Column::ObservedRevision,
                ])
                .column(fleet_demand::Column::TotalAssignedJobs)
                .column(fleet_revisions::Column::SpecJson)
                .left_join_on(
                    fleet_demand::Entity,
                    same(fleet_demand::Column::FleetKey, fleets::Column::Key),
                )
                .left_join_on(
                    fleet_revisions::Entity,
                    same(fleet_revisions::Column::FleetKey, fleets::Column::Key).and(
                        Expr::col((fleet_revisions::Entity, fleet_revisions::Column::Revision))
                            .in_subquery(latest),
                    ),
                )
                .filter(fleets::Column::Tombstone.eq(false))
                .order_by_asc(fleets::Column::Key)
                .into_tuple()
                .all(self.connection())
                .await
                .map_err(|e| core_err(e.into()))?;
        Ok(Some(
            rows.into_iter()
                .map(
                    |(
                        fleet_key,
                        phase,
                        desired_revision,
                        observed_revision,
                        assigned_demand,
                        spec_json,
                    )| FleetMetricRow {
                        fleet_key,
                        phase,
                        desired_revision,
                        observed_revision,
                        assigned_demand: assigned_demand.unwrap_or(0),
                        spec_json,
                    },
                )
                .collect(),
        ))
    }
}
