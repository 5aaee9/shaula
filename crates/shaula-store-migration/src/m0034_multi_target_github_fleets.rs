//! Target-scoped persistence for multi-target GitHub Fleets.
//! Re-keys per-target runtime, auth handoff/context, session and listener
//! tables on `(fleet_key, target_key)` while preserving single-target rows
//! and introducing `fleet_target_demand` + `runner_generations.target_key`.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const MIGRATION_SQL: &str = r#"
ALTER TABLE runner_generations ADD COLUMN target_key VARCHAR(160);

UPDATE runner_generations
SET target_key = (
    SELECT CASE json_extract(r.spec_json, '$.github.target.kind')
        WHEN 'organization' THEN 'organization:' || lower(json_extract(r.spec_json, '$.github.target.owner'))
        WHEN 'repository' THEN 'repository:' || lower(json_extract(r.spec_json, '$.github.target.owner')) || '/' || lower(json_extract(r.spec_json, '$.github.target.repository'))
        ELSE NULL
    END
    FROM fleet_revisions r
    WHERE r.fleet_key = runner_generations.fleet_key
      AND r.revision = runner_generations.fleet_revision
    LIMIT 1
);

CREATE INDEX IF NOT EXISTS idx_runner_generations_fleet_target
    ON runner_generations(fleet_key, target_key, state);

CREATE TABLE fleet_target_demand (
    fleet_key VARCHAR(128) NOT NULL,
    target_key VARCHAR(160) NOT NULL DEFAULT '',
    total_assigned_jobs BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    PRIMARY KEY (fleet_key, target_key)
);

INSERT INTO fleet_target_demand (fleet_key, target_key, total_assigned_jobs, updated_at)
SELECT
    d.fleet_key,
    COALESCE((
        SELECT CASE json_extract(r.spec_json, '$.github.target.kind')
            WHEN 'organization' THEN 'organization:' || lower(json_extract(r.spec_json, '$.github.target.owner'))
            WHEN 'repository' THEN 'repository:' || lower(json_extract(r.spec_json, '$.github.target.owner')) || '/' || lower(json_extract(r.spec_json, '$.github.target.repository'))
            ELSE NULL
        END
        FROM fleet_revisions r
        WHERE r.fleet_key = d.fleet_key
        ORDER BY r.revision DESC
        LIMIT 1
    ), ''),
    d.total_assigned_jobs,
    d.updated_at
FROM fleet_demand d
WHERE EXISTS (
    SELECT 1 FROM fleet_revisions r
    WHERE r.fleet_key = d.fleet_key
      AND json_extract(r.spec_json, '$.github.target.kind') IS NOT NULL
);

-- 1. scale_set_state
CREATE TABLE scale_set_state_new (
    fleet_key VARCHAR(128) NOT NULL,
    target_key VARCHAR(160) NOT NULL DEFAULT '',
    scale_set_id BIGINT NULL,
    owned_scale_set_id BIGINT NULL,
    name VARCHAR(128) NOT NULL,
    runner_group VARCHAR(128) NOT NULL,
    fingerprint VARCHAR(128) NOT NULL,
    state VARCHAR(64) NOT NULL DEFAULT 'Unbound',
    attempt_id VARCHAR(64) NULL,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    PRIMARY KEY (fleet_key, target_key)
);
INSERT INTO scale_set_state_new (
    fleet_key, target_key, scale_set_id, owned_scale_set_id, name, runner_group,
    fingerprint, state, attempt_id, created_at, updated_at
)
SELECT
    s.fleet_key,
    COALESCE((
        SELECT CASE json_extract(r.spec_json, '$.github.target.kind')
            WHEN 'organization' THEN 'organization:' || lower(json_extract(r.spec_json, '$.github.target.owner'))
            WHEN 'repository' THEN 'repository:' || lower(json_extract(r.spec_json, '$.github.target.owner')) || '/' || lower(json_extract(r.spec_json, '$.github.target.repository'))
            ELSE NULL
        END
        FROM fleet_revisions r
        WHERE r.fleet_key = s.fleet_key
        ORDER BY r.revision DESC
        LIMIT 1
    ), ''),
    s.scale_set_id, s.owned_scale_set_id, s.name, s.runner_group,
    s.fingerprint, s.state, s.attempt_id, s.created_at, s.updated_at
FROM scale_set_state s;
DROP TABLE scale_set_state;
ALTER TABLE scale_set_state_new RENAME TO scale_set_state;

-- 2. fleet_auth_handoffs
CREATE TABLE fleet_auth_handoffs_new (
    fleet_key VARCHAR(128) NOT NULL,
    target_key VARCHAR(160) NOT NULL DEFAULT '',
    desired_profile_key VARCHAR(128) NOT NULL,
    desired_revision BIGINT NOT NULL,
    observed_profile_key VARCHAR(128) NULL,
    observed_revision BIGINT NULL,
    state VARCHAR(48) NOT NULL DEFAULT 'Pending',
    cleanup_only BOOLEAN NOT NULL DEFAULT 0,
    attempts BIGINT NOT NULL DEFAULT 0,
    next_retry_at BIGINT NULL,
    lease_owner VARCHAR(128) NULL,
    lease_expires_at BIGINT NULL,
    reason VARCHAR(128) NULL,
    PRIMARY KEY (fleet_key, target_key)
);
INSERT INTO fleet_auth_handoffs_new (
    fleet_key, target_key, desired_profile_key, desired_revision,
    observed_profile_key, observed_revision, state, cleanup_only,
    attempts, next_retry_at, lease_owner, lease_expires_at, reason
)
SELECT
    h.fleet_key,
    COALESCE((
        SELECT CASE json_extract(r.spec_json, '$.github.target.kind')
            WHEN 'organization' THEN 'organization:' || lower(json_extract(r.spec_json, '$.github.target.owner'))
            WHEN 'repository' THEN 'repository:' || lower(json_extract(r.spec_json, '$.github.target.owner')) || '/' || lower(json_extract(r.spec_json, '$.github.target.repository'))
            ELSE NULL
        END
        FROM fleet_revisions r
        WHERE r.fleet_key = h.fleet_key
        ORDER BY r.revision DESC
        LIMIT 1
    ), ''),
    h.desired_profile_key, h.desired_revision,
    h.observed_profile_key, h.observed_revision, h.state, h.cleanup_only,
    h.attempts, h.next_retry_at, h.lease_owner, h.lease_expires_at, h.reason
FROM fleet_auth_handoffs h;
DROP TABLE fleet_auth_handoffs;
ALTER TABLE fleet_auth_handoffs_new RENAME TO fleet_auth_handoffs;
CREATE INDEX IF NOT EXISTS idx_fleet_handoffs_desired
    ON fleet_auth_handoffs(desired_profile_key);

-- 3. fleet_auth_contexts
CREATE TABLE fleet_auth_contexts_new (
    fleet_key VARCHAR(128) NOT NULL,
    target_key VARCHAR(160) NOT NULL DEFAULT '',
    desired_profile_key VARCHAR(128) NULL,
    desired_revision BIGINT NULL,
    desired_fence BIGINT NULL,
    desired_context_json TEXT NULL,
    observed_profile_key VARCHAR(128) NULL,
    observed_revision BIGINT NULL,
    observed_context_json TEXT NULL,
    state VARCHAR(32) NOT NULL DEFAULT 'Pending',
    reason VARCHAR(128) NULL,
    attempts BIGINT NOT NULL DEFAULT 0,
    next_retry_at BIGINT NULL,
    updated_at BIGINT NOT NULL,
    PRIMARY KEY (fleet_key, target_key)
);
INSERT INTO fleet_auth_contexts_new (
    fleet_key, target_key, desired_profile_key, desired_revision, desired_fence,
    desired_context_json, observed_profile_key, observed_revision, observed_context_json,
    state, reason, attempts, next_retry_at, updated_at
)
SELECT
    c.fleet_key,
    COALESCE(
        CASE json_extract(COALESCE(c.desired_context_json, c.observed_context_json), '$.target.kind')
            WHEN 'organization' THEN 'organization:' || lower(json_extract(COALESCE(c.desired_context_json, c.observed_context_json), '$.target.owner'))
            WHEN 'repository' THEN 'repository:' || lower(json_extract(COALESCE(c.desired_context_json, c.observed_context_json), '$.target.owner')) || '/' || lower(json_extract(COALESCE(c.desired_context_json, c.observed_context_json), '$.target.repository'))
            ELSE NULL
        END,
        (
            SELECT CASE json_extract(r.spec_json, '$.github.target.kind')
                WHEN 'organization' THEN 'organization:' || lower(json_extract(r.spec_json, '$.github.target.owner'))
                WHEN 'repository' THEN 'repository:' || lower(json_extract(r.spec_json, '$.github.target.owner')) || '/' || lower(json_extract(r.spec_json, '$.github.target.repository'))
                ELSE NULL
            END
            FROM fleet_revisions r
            WHERE r.fleet_key = c.fleet_key
            ORDER BY r.revision DESC
            LIMIT 1
        ),
        ''
    ),
    c.desired_profile_key, c.desired_revision, c.desired_fence,
    c.desired_context_json, c.observed_profile_key, c.observed_revision, c.observed_context_json,
    c.state, c.reason, c.attempts, c.next_retry_at, c.updated_at
FROM fleet_auth_contexts c;
DROP TABLE fleet_auth_contexts;
ALTER TABLE fleet_auth_contexts_new RENAME TO fleet_auth_contexts;

-- 4. fleet_auth_context_history
CREATE TABLE fleet_auth_context_history_new (
    fleet_key TEXT NOT NULL,
    target_key TEXT NOT NULL DEFAULT '',
    profile_key TEXT NOT NULL,
    revision BIGINT NOT NULL,
    context_json TEXT NOT NULL,
    PRIMARY KEY (fleet_key, target_key, profile_key, revision)
);
INSERT INTO fleet_auth_context_history_new (
    fleet_key, target_key, profile_key, revision, context_json
)
SELECT
    h.fleet_key,
    COALESCE(
        CASE json_extract(h.context_json, '$.target.kind')
            WHEN 'organization' THEN 'organization:' || lower(json_extract(h.context_json, '$.target.owner'))
            WHEN 'repository' THEN 'repository:' || lower(json_extract(h.context_json, '$.target.owner')) || '/' || lower(json_extract(h.context_json, '$.target.repository'))
            ELSE NULL
        END,
        ''
    ),
    h.profile_key, h.revision, h.context_json
FROM fleet_auth_context_history h;
DROP TABLE fleet_auth_context_history;
ALTER TABLE fleet_auth_context_history_new RENAME TO fleet_auth_context_history;

"#;

#[path = "m0034_multi_target_listener_tables.rs"]
mod listener_tables;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(MIGRATION_SQL)
            .await?;
        manager
            .get_connection()
            .execute_unprepared(listener_tables::LISTENER_MIGRATION_SQL)
            .await?;
        Ok(())
    }

    async fn down(&self, _: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Custom("migrations are forward-only".into()))
    }
}
