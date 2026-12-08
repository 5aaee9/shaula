//! Read-model projections over the GitHub, Forgejo and GitLab job tables
//! and the Generation ledger. Callers select from them as subqueries.
use sea_orm::{
    sea_query::{
        Alias, Asterisk, BinOper, Expr, Func, IntoColumnRef, Keyword, Order, Query,
        SelectStatement, SimpleExpr, UnionType,
    },
    ColumnTrait,
};
use shaula_core::jobs::JobsQuery;

use super::query::PageQuery;

#[path = "views_generations.rs"]
mod generations_view;

pub(super) use generations_view::generations;

use crate::entities::{
    jobs::{
        forgejo_job_polls as forgejo_polls, forgejo_workflow_jobs as forgejo_jobs,
        gitlab_workflow_jobs as gitlab_jobs, workflow_job_observations as observations,
        workflow_jobs as github_jobs,
    },
    lifecycle::runner_generations as generations,
};
use crate::query_ext::{col, json_extract, probe, same};

/// `json_extract` on the observation row in scope.
fn observed(path: &'static str) -> Expr {
    Expr::expr(json_extract(
        observations::Column::DataJson.as_column_ref(),
        path,
    ))
}

fn null() -> SimpleExpr {
    SimpleExpr::Keyword(Keyword::Null)
}

/// A GitHub job last observed `running` whose every verified Generation is
/// Destroyed can no longer be running there; its Completed was never observed
/// (e.g. lost across a listener restart). Spec 0019 §2.2: report the status as
/// unknown/stale and keep the retained observations, never invent a completion.
pub(super) fn runner_retired() -> SimpleExpr {
    let verified = |state: SimpleExpr| {
        probe(observations::Entity)
            .inner_join(
                generations::Entity,
                col(generations::Column::Id).eq(observed("$.generation_id")),
            )
            .and_where(same(
                observations::Column::JobRecordId,
                github_jobs::Column::Id,
            ))
            .and_where(observed("$.association_status").eq("verified"))
            .and_where(state)
            .to_owned()
    };
    col(github_jobs::Column::Status)
        .eq("running")
        .and(Expr::exists(verified(
            col(generations::Column::State).eq("Destroyed"),
        )))
        .and(Expr::exists(verified(col(generations::Column::State).ne("Destroyed"))).not())
}

struct JobColumns<C: IntoColumnRef + Clone> {
    id: C,
    fleet: C,
    repository: C,
    job_name: C,
    created_at: C,
}

fn apply_job_filters<C: IntoColumnRef + Clone>(
    select: &mut SelectStatement,
    query: &JobsQuery,
    page: &PageQuery,
    cols: JobColumns<C>,
) {
    if let Some(since) = page.since {
        select.and_where(Expr::col(cols.created_at.clone()).gte(since));
    }
    if let Some(until) = page.until {
        select.and_where(Expr::col(cols.created_at.clone()).lte(until));
    }
    if let Some((cursor_ts, cursor_id)) = &page.cursor_pos {
        select.and_where(
            Expr::col(cols.created_at.clone())
                .lt(*cursor_ts)
                .or(Expr::col(cols.created_at.clone())
                    .eq(*cursor_ts)
                    .and(Expr::col(cols.id.clone()).lt(cursor_id.as_str()))),
        );
    }
    if let Some(fleet_key) = query.fleet_key.as_deref() {
        select.and_where(Expr::col(cols.fleet).binary(
            BinOper::Equal,
            Expr::cust_with_expr("? COLLATE NOCASE", Expr::val(fleet_key)),
        ));
    }
    if let Some(repo) = query.repository.as_deref() {
        select.and_where(Expr::col(cols.repository).binary(
            BinOper::Equal,
            Expr::cust_with_expr("? COLLATE NOCASE", Expr::val(repo)),
        ));
    }
    if let Some(name) = query.job_name.as_deref() {
        let pos = Func::cust(Alias::new("instr"))
            .arg(Func::lower(Expr::col(cols.job_name)))
            .arg(Func::lower(Expr::val(name)));
        select.and_where(Expr::expr(pos).gt(0));
    }
    select
        .order_by(cols.created_at, Order::Desc)
        .order_by(cols.id, Order::Desc)
        .limit(page.limit as u64 + 1);
}

/// Pushes predicates, index-backed ordering, and `LIMIT (limit + 1)` into each
/// backend table before merging at most `3 * (limit + 1)` rows.
pub(super) fn jobs_page(query: &JobsQuery, page: &PageQuery) -> SelectStatement {
    let mut github = Query::select();
    github
        .columns([
            github_jobs::Column::Id.as_column_ref(),
            github_jobs::Column::SummaryJson.as_column_ref(),
            github_jobs::Column::CreatedAt.as_column_ref(),
        ])
        .expr_as(null(), Alias::new("poll_time"))
        .expr_as(null(), Alias::new("poll_failed"))
        .from(github_jobs::Entity);
    match query.status.as_deref() {
        Some("unknown") => {
            github.expr_as(
                Expr::case(col(github_jobs::Column::Status).eq("running"), 1).finally(0),
                Alias::new("runner_retired"),
            );
            github.and_where(
                col(github_jobs::Column::Status)
                    .eq("unknown")
                    .or(col(github_jobs::Column::Status)
                        .eq("running")
                        .and(runner_retired())),
            );
        }
        Some("running") => {
            github.expr_as(Expr::val(0), Alias::new("runner_retired"));
            github.and_where(
                col(github_jobs::Column::Status)
                    .eq("running")
                    .and(runner_retired().not()),
            );
        }
        Some(other) => {
            github.expr_as(Expr::val(0), Alias::new("runner_retired"));
            github.and_where(col(github_jobs::Column::Status).eq(other));
        }
        None => {
            github.expr_as(runner_retired(), Alias::new("runner_retired"));
        }
    }
    apply_job_filters(
        &mut github,
        query,
        page,
        JobColumns {
            id: github_jobs::Column::Id.as_column_ref(),
            fleet: github_jobs::Column::FleetKey.as_column_ref(),
            repository: github_jobs::Column::Repository.as_column_ref(),
            job_name: github_jobs::Column::JobName.as_column_ref(),
            created_at: github_jobs::Column::CreatedAt.as_column_ref(),
        },
    );

    let mut forgejo = Query::select();
    forgejo
        .columns([
            forgejo_jobs::Column::Id.as_column_ref(),
            forgejo_jobs::Column::SummaryJson.as_column_ref(),
            forgejo_jobs::Column::CreatedAt.as_column_ref(),
        ])
        .expr_as(
            col(forgejo_polls::Column::ObservedAt),
            Alias::new("poll_time"),
        )
        .expr_as(
            col(forgejo_polls::Column::Failed),
            Alias::new("poll_failed"),
        )
        .expr_as(Expr::val(0), Alias::new("runner_retired"))
        .from(forgejo_jobs::Entity)
        .left_join(
            forgejo_polls::Entity,
            same(
                forgejo_polls::Column::ScopeKey,
                forgejo_jobs::Column::ScopeKey,
            ),
        );
    if let Some(status) = query.status.as_deref() {
        forgejo.and_where(col(forgejo_jobs::Column::Status).eq(status));
    }
    apply_job_filters(
        &mut forgejo,
        query,
        page,
        JobColumns {
            id: forgejo_jobs::Column::Id.as_column_ref(),
            fleet: forgejo_jobs::Column::FleetKey.as_column_ref(),
            repository: forgejo_jobs::Column::Repository.as_column_ref(),
            job_name: forgejo_jobs::Column::JobName.as_column_ref(),
            created_at: forgejo_jobs::Column::CreatedAt.as_column_ref(),
        },
    );

    let mut gitlab = Query::select();
    gitlab
        .columns([
            gitlab_jobs::Column::Id.as_column_ref(),
            gitlab_jobs::Column::SummaryJson.as_column_ref(),
            gitlab_jobs::Column::CreatedAt.as_column_ref(),
        ])
        .expr_as(null(), Alias::new("poll_time"))
        .expr_as(null(), Alias::new("poll_failed"))
        .expr_as(Expr::val(0), Alias::new("runner_retired"))
        .from(gitlab_jobs::Entity);
    if let Some(status) = query.status.as_deref() {
        gitlab.and_where(col(gitlab_jobs::Column::Status).eq(status));
    }
    apply_job_filters(
        &mut gitlab,
        query,
        page,
        JobColumns {
            id: gitlab_jobs::Column::Id.as_column_ref(),
            fleet: gitlab_jobs::Column::FleetKey.as_column_ref(),
            repository: gitlab_jobs::Column::Repository.as_column_ref(),
            job_name: gitlab_jobs::Column::JobName.as_column_ref(),
            created_at: gitlab_jobs::Column::CreatedAt.as_column_ref(),
        },
    );

    let mut merged = from_view(github);
    merged
        .union(UnionType::All, from_view(forgejo))
        .union(UnionType::All, from_view(gitlab));
    keyset(&mut merged, Order::Desc)
        .limit(page.limit as u64 + 1)
        .to_owned()
}

/// Primary-key lookup across the three job tables without a full-table union scan.
pub(super) fn job_by_id(id: &str) -> SelectStatement {
    let mut github = Query::select();
    github
        .columns([
            github_jobs::Column::Id.as_column_ref(),
            github_jobs::Column::SummaryJson.as_column_ref(),
        ])
        .expr_as(null(), Alias::new("poll_time"))
        .expr_as(null(), Alias::new("poll_failed"))
        .expr_as(runner_retired(), Alias::new("runner_retired"))
        .from(github_jobs::Entity)
        .and_where(col(github_jobs::Column::Id).eq(id));

    let mut forgejo = Query::select();
    forgejo
        .columns([
            forgejo_jobs::Column::Id.as_column_ref(),
            forgejo_jobs::Column::SummaryJson.as_column_ref(),
        ])
        .expr_as(
            col(forgejo_polls::Column::ObservedAt),
            Alias::new("poll_time"),
        )
        .expr_as(
            col(forgejo_polls::Column::Failed),
            Alias::new("poll_failed"),
        )
        .expr_as(Expr::val(0), Alias::new("runner_retired"))
        .from(forgejo_jobs::Entity)
        .left_join(
            forgejo_polls::Entity,
            same(
                forgejo_polls::Column::ScopeKey,
                forgejo_jobs::Column::ScopeKey,
            ),
        )
        .and_where(col(forgejo_jobs::Column::Id).eq(id));

    let mut gitlab = Query::select();
    gitlab
        .columns([
            gitlab_jobs::Column::Id.as_column_ref(),
            gitlab_jobs::Column::SummaryJson.as_column_ref(),
        ])
        .expr_as(null(), Alias::new("poll_time"))
        .expr_as(null(), Alias::new("poll_failed"))
        .expr_as(Expr::val(0), Alias::new("runner_retired"))
        .from(gitlab_jobs::Entity)
        .and_where(col(gitlab_jobs::Column::Id).eq(id));

    github
        .union(UnionType::All, forgejo)
        .union(UnionType::All, gitlab)
        .to_owned()
}

/// `SELECT * FROM (view)`, with view columns addressed unqualified.
pub(super) fn from_view(view: SelectStatement) -> SelectStatement {
    Query::select()
        .column(Asterisk)
        .from_subquery(view, Alias::new("view"))
        .to_owned()
}

/// The `created_at, id` keyset order shared by every list.
pub(super) fn keyset(select: &mut SelectStatement, order: Order) -> &mut SelectStatement {
    select
        .order_by(Alias::new("created_at"), order.clone())
        .order_by(Alias::new("id"), order)
}
