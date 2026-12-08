//! Additive performance indexes across hot query paths (jobs, metrics,
//! workers, listener ACKs, operation logs, audits, profile changes, retirement).
//! Purely additive; no table schema or constraint changes.
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE INDEX IF NOT EXISTS idx_lifecycle_workers_phase
                    ON lifecycle_workers(phase);
                 CREATE INDEX IF NOT EXISTS idx_lifecycle_workers_unreaped
                    ON lifecycle_workers(generation_id)
                    WHERE phase = 'completed' AND workspace_reaped = 0;
                 CREATE INDEX IF NOT EXISTS idx_fleet_changes_fleet_rev
                    ON fleet_changes(fleet_key, revision, state);
                 CREATE INDEX IF NOT EXISTS idx_listener_messages_unacked
                    ON listener_messages(fleet_key, epoch, message_id)
                    WHERE acked = 0;
                 CREATE INDEX IF NOT EXISTS idx_audit_records_resource_action
                    ON audit_records(resource_kind, resource_key, action);
                 CREATE INDEX IF NOT EXISTS idx_profile_changes_lookup
                    ON profile_changes(resource_kind, profile_key, revision, state);
                 CREATE INDEX IF NOT EXISTS idx_workflow_jobs_updated
                    ON workflow_jobs(updated_at, id);
                 CREATE INDEX IF NOT EXISTS idx_forgejo_jobs_updated
                    ON forgejo_workflow_jobs(updated_at, id);
                 CREATE INDEX IF NOT EXISTS idx_gitlab_jobs_updated
                    ON gitlab_workflow_jobs(updated_at, id);
                 CREATE INDEX IF NOT EXISTS idx_forgejo_jobs_scope_status
                    ON forgejo_workflow_jobs(scope_key, status);
                 CREATE INDEX IF NOT EXISTS idx_forgejo_jobs_task
                    ON forgejo_workflow_jobs(
                        scope_key,
                        json_extract(summary_json, '$.forgejo.repository_id'),
                        json_extract(summary_json, '$.forgejo.task_id')
                    );
                 CREATE INDEX IF NOT EXISTS idx_workflow_jobs_metrics
                    ON workflow_jobs(fleet_key, status, json_extract(summary_json, '$.reported_result'));
                 CREATE INDEX IF NOT EXISTS idx_forgejo_jobs_metrics
                    ON forgejo_workflow_jobs(fleet_key, status, json_extract(summary_json, '$.reported_result'));
                 CREATE INDEX IF NOT EXISTS idx_gitlab_jobs_metrics
                    ON gitlab_workflow_jobs(fleet_key, status, json_extract(summary_json, '$.reported_result'));
                 CREATE INDEX IF NOT EXISTS idx_workflow_jobs_fleet_nocase
                    ON workflow_jobs(fleet_key COLLATE NOCASE, status, created_at DESC, id DESC);
                 CREATE INDEX IF NOT EXISTS idx_forgejo_jobs_fleet_nocase
                    ON forgejo_workflow_jobs(fleet_key COLLATE NOCASE, status, created_at DESC, id DESC);
                 CREATE INDEX IF NOT EXISTS idx_gitlab_jobs_fleet_nocase
                    ON gitlab_workflow_jobs(fleet_key COLLATE NOCASE, status, created_at DESC, id DESC);
                 CREATE INDEX IF NOT EXISTS idx_runner_generations_template
                    ON runner_generations(template_profile_key, state);
                 CREATE INDEX IF NOT EXISTS idx_runner_generations_fleet_created
                    ON runner_generations(fleet_key, created_at);
                 CREATE INDEX IF NOT EXISTS idx_runner_generations_fleet_nocase
                    ON runner_generations(fleet_key COLLATE NOCASE, state, created_at DESC, id DESC);
                 CREATE INDEX IF NOT EXISTS idx_runner_operations_gen_kind_created
                    ON runner_operations(generation_id, kind, created_at DESC);
                 CREATE INDEX IF NOT EXISTS idx_op_log_invocations_prune
                    ON operation_log_invocations(sealed_at, id)
                    WHERE sealed_at IS NOT NULL AND retained_bytes > 0;
                 CREATE INDEX IF NOT EXISTS idx_op_log_invocations_gen_started
                    ON operation_log_invocations(
                        generation_id,
                        json_extract(record_json, '$.started_at') DESC,
                        id DESC
                    );
                 CREATE INDEX IF NOT EXISTS idx_outbox_unprocessed
                    ON outbox(id)
                    WHERE processed_at IS NULL;
                 CREATE INDEX IF NOT EXISTS idx_template_sources_digest
                    ON template_sources(artifact_digest);
                 CREATE INDEX IF NOT EXISTS idx_tpl_revisions_digest
                    ON template_profile_revisions(artifact_digest, profile_key, revision);
                 CREATE INDEX IF NOT EXISTS idx_fleet_handoffs_desired
                    ON fleet_auth_handoffs(desired_profile_key);
                 CREATE INDEX IF NOT EXISTS idx_fleet_revisions_tpl_key
                    ON fleet_revisions(template_profile_key);
                 CREATE INDEX IF NOT EXISTS idx_fleet_revisions_auth_key
                    ON fleet_revisions(auth_desired_profile_key);
                 CREATE INDEX IF NOT EXISTS idx_fleet_pool_members_tpl
                    ON fleet_revision_pool_members(template_profile_key);
                 CREATE INDEX IF NOT EXISTS idx_tpl_pool_members_tpl
                    ON template_pool_members(template_profile_key);
                 CREATE INDEX IF NOT EXISTS idx_pat_active_expiry
                    ON personal_access_tokens(expires_at)
                    WHERE revoked_at IS NULL;",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, _: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Custom("migrations are forward-only".into()))
    }
}
