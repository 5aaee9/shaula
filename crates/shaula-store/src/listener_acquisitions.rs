//! Durable at-most-once acquisition attempts and old-session classification.
use sea_orm::{
    sea_query::{Expr, OnConflict, SimpleExpr},
    ActiveValue::Set,
    ColumnTrait, DatabaseTransaction, EntityTrait, QueryFilter, QuerySelect,
};
use shaula_core::ports::PollMessage;
use shaula_core::registry::SessionEffectContext;

use crate::entities::listener::listener_acquisitions as acquisitions;
use crate::query_ext::col;
use crate::{Store, StoreError, StoreResult};

fn target_key_candidates(target_key: &str) -> Vec<&str> {
    if target_key.is_empty() {
        vec![""]
    } else {
        vec![target_key, ""]
    }
}

impl Store {
    pub(crate) async fn listener_acquisitions_insert_tx(
        &self,
        tx: &DatabaseTransaction,
        fleet: &str,
        target_key: &str,
        epoch: i64,
        message: &PollMessage,
        now: i64,
    ) -> StoreResult<()> {
        for job in &message.job_available {
            if job.runner_request_id <= 0 {
                return Err(StoreError::Corrupt("invalid runner request ID".into()));
            }
            acquisitions::Entity::insert(acquisitions::ActiveModel {
                fleet_key: Set(fleet.to_owned()),
                target_key: Set(target_key.to_owned()),
                epoch: Set(epoch),
                message_id: Set(message.message_id),
                runner_request_id: Set(job.runner_request_id),
                state: Set("Pending".to_owned()),
                updated_at: Set(now),
            })
            .on_conflict(
                OnConflict::columns([
                    acquisitions::Column::FleetKey,
                    acquisitions::Column::TargetKey,
                    acquisitions::Column::Epoch,
                    acquisitions::Column::RunnerRequestId,
                ])
                .do_nothing()
                .to_owned(),
            )
            .exec_without_returning(tx)
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn listener_acquire_start(
        &self,
        fleet: &str,
        context: &SessionEffectContext,
        message_id: i64,
        now: i64,
    ) -> StoreResult<Option<Vec<i64>>> {
        let tx = self.begin().await?;
        if !self
            .listener_context_current_tx(&tx, fleet, context)
            .await?
        {
            return Ok(None);
        }
        let Some(row) = self
            .listener_message_tx(&tx, fleet, context, message_id)
            .await?
        else {
            return Err(StoreError::Corrupt(
                "acquisition message not persisted".into(),
            ));
        };
        if row.acked == 0 {
            return Err(StoreError::Corrupt("acquisition before message ACK".into()));
        }
        let ids = self
            .listener_message_view_tx(
                &tx,
                fleet,
                &row.target_key,
                context.epoch,
                row.message_id,
                true,
            )
            .await?
            .pending_request_ids;
        acquisitions::Entity::update_many()
            .col_expr(acquisitions::Column::State, Expr::value("AcquireStarting"))
            .col_expr(acquisitions::Column::UpdatedAt, Expr::value(now))
            .filter(acquisitions::Column::FleetKey.eq(fleet))
            .filter(acquisitions::Column::TargetKey.eq(&row.target_key))
            .filter(acquisitions::Column::Epoch.eq(context.epoch))
            .filter(acquisitions::Column::MessageId.eq(message_id))
            .filter(acquisitions::Column::State.eq("Pending"))
            .exec(&tx)
            .await?;
        tx.commit().await?;
        Ok(Some(ids))
    }

    pub(crate) async fn listener_acquire_complete(
        &self,
        fleet: &str,
        context: &SessionEffectContext,
        message_id: i64,
        accepted: Option<&[i64]>,
        now: i64,
    ) -> StoreResult<bool> {
        let tx = self.begin().await?;
        let Some(msg_row) = self
            .listener_message_tx(&tx, fleet, context, message_id)
            .await?
        else {
            return Err(StoreError::Corrupt(
                "acquisition completion message missing".into(),
            ));
        };
        let rows = acquisitions::Entity::find()
            .select_only()
            .columns([
                acquisitions::Column::RunnerRequestId,
                acquisitions::Column::State,
            ])
            .filter(acquisitions::Column::FleetKey.eq(fleet))
            .filter(acquisitions::Column::TargetKey.eq(&msg_row.target_key))
            .filter(acquisitions::Column::Epoch.eq(context.epoch))
            .filter(acquisitions::Column::MessageId.eq(message_id))
            .into_tuple::<(i64, String)>()
            .all(&tx)
            .await?;
        let ids = rows.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        if accepted.is_some_and(|values| values.iter().any(|id| !ids.contains(id))) {
            return Err(StoreError::Corrupt(
                "acquisition result includes an unrequested job".into(),
            ));
        }
        for (id, previous) in rows {
            if !matches!(previous.as_str(), "AcquireStarting" | "Uncertain") {
                continue;
            }
            let state = match accepted {
                None => "Uncertain",
                Some(ids) if ids.contains(&id) => "Acquired",
                Some(_) => "Rejected",
            };
            acquisitions::Entity::update_many()
                .col_expr(acquisitions::Column::State, Expr::value(state))
                .col_expr(acquisitions::Column::UpdatedAt, Expr::value(now))
                .filter(acquisitions::Column::FleetKey.eq(fleet))
                .filter(acquisitions::Column::TargetKey.eq(&msg_row.target_key))
                .filter(acquisitions::Column::Epoch.eq(context.epoch))
                .filter(acquisitions::Column::RunnerRequestId.eq(id))
                .exec(&tx)
                .await?;
        }
        let current = self.listener_context_current_tx(&tx, fleet, context).await;
        tx.commit().await?;
        current
    }

    pub(crate) async fn listener_session_end_tx(
        &self,
        tx: &DatabaseTransaction,
        fleet: &str,
        target_key: &str,
        epoch: i64,
    ) -> StoreResult<()> {
        let ended: SimpleExpr =
            Expr::case(col(acquisitions::Column::State).eq("Pending"), "Cancelled")
                .finally("Uncertain")
                .into();
        acquisitions::Entity::update_many()
            .col_expr(acquisitions::Column::State, ended)
            .filter(acquisitions::Column::FleetKey.eq(fleet))
            .filter(acquisitions::Column::TargetKey.is_in(target_key_candidates(target_key)))
            .filter(acquisitions::Column::Epoch.eq(epoch))
            .filter(acquisitions::Column::State.is_in(["Pending", "AcquireStarting"]))
            .exec(tx)
            .await?;
        Ok(())
    }

    pub(crate) async fn listener_reconcile_old_tx(
        &self,
        tx: &DatabaseTransaction,
        fleet: &str,
        target_key: &str,
        epoch: i64,
        now: i64,
    ) -> StoreResult<()> {
        acquisitions::Entity::update_many()
            .col_expr(
                acquisitions::Column::State,
                Expr::value("ReconciledUncertain"),
            )
            .col_expr(acquisitions::Column::UpdatedAt, Expr::value(now))
            .filter(acquisitions::Column::FleetKey.eq(fleet))
            .filter(acquisitions::Column::TargetKey.is_in(target_key_candidates(target_key)))
            .filter(acquisitions::Column::Epoch.lt(epoch))
            .filter(acquisitions::Column::State.eq("Uncertain"))
            .exec(tx)
            .await?;
        Ok(())
    }
}
