use sea_orm::{
    sea_query::{Alias, Expr, Func, Query, SelectStatement},
    ColumnTrait,
};

use super::observed;
use crate::entities::{
    gitlab::gitlab_runner_identities as gitlab_identities,
    jobs::{
        gitlab_job_generations as gitlab_links, workflow_generation_identity as identity,
        workflow_job_observations as observations,
    },
    lifecycle::{
        forgejo_runner_identities as forgejo_identities, runner_generations as generations,
    },
};
use crate::query_ext::{col, probe, same};

/// Generation summaries with backend runner identities and the strongest
/// job association evidence: ambiguous, then verified, else unverified.
pub(in crate::jobs) fn generations() -> SelectStatement {
    let ambiguous = probe(observations::Entity)
        .and_where(same(
            observations::Column::ScopeKey,
            identity::Column::ScopeKey,
        ))
        .and_where(same(
            observations::Column::RunnerId,
            identity::Column::GithubRunnerId,
        ))
        .and_where(observed("$.association_status").eq("ambiguous"))
        .to_owned();
    let verified = probe(observations::Entity)
        .and_where(observed("$.generation_id").equals(generations::Column::Id.as_column_ref()))
        .and_where(observed("$.association_status").eq("verified"))
        .to_owned();
    let linked = probe(gitlab_links::Entity)
        .and_where(same(
            gitlab_links::Column::GenerationId,
            generations::Column::Id,
        ))
        .to_owned();
    Query::select()
        .columns(
            [
                generations::Column::Id,
                generations::Column::FleetKey,
                generations::Column::RunnerName,
                generations::Column::GenerationName,
                generations::Column::State,
                generations::Column::Subphase,
                generations::Column::TemplateProfileKey,
                generations::Column::TemplateRevision,
                generations::Column::CreatedAt,
                generations::Column::UpdatedAt,
            ]
            .map(|column| column.as_column_ref()),
        )
        .column(identity::Column::FleetIncarnation.as_column_ref())
        .expr_as(
            col(forgejo_identities::Column::RunnerId),
            Alias::new("forgejo_runner_id"),
        )
        .expr_as(
            col(gitlab_identities::Column::RunnerId),
            Alias::new("gitlab_runner_id"),
        )
        .expr_as(
            Func::coalesce([
                col(identity::Column::GithubRunnerId).into(),
                col(generations::Column::GithubRunnerId).into(),
            ]),
            Alias::new("github_runner_id"),
        )
        .expr_as(
            Expr::case(Expr::exists(ambiguous), "ambiguous")
                .case(Expr::exists(verified), "verified")
                .case(Expr::exists(linked), "verified")
                .finally("unverified"),
            Alias::new("association_status"),
        )
        .from(generations::Entity)
        .left_join(
            identity::Entity,
            same(identity::Column::GenerationId, generations::Column::Id),
        )
        .left_join(
            forgejo_identities::Entity,
            same(
                forgejo_identities::Column::GenerationId,
                generations::Column::Id,
            ),
        )
        .left_join(
            gitlab_identities::Entity,
            same(
                gitlab_identities::Column::GenerationId,
                generations::Column::Id,
            ),
        )
        .to_owned()
}
