//! Session and listener-ledger DDL for `m0034_multi_target_github_fleets`,
//! split to keep every migration file well below 400 lines.

pub(super) const LISTENER_MIGRATION_SQL: &str = r#"
-- 5. fleet_sessions and fleet_session_auth
CREATE TABLE fleet_sessions_new (
    fleet_key VARCHAR(128) NOT NULL,
    target_key VARCHAR(160) NOT NULL DEFAULT '',
    session_id VARCHAR(64) NOT NULL,
    epoch BIGINT NOT NULL,
    scale_set_id BIGINT NOT NULL,
    message_queue_url TEXT NULL,
    queue_token TEXT NULL,
    last_message_id BIGINT NOT NULL DEFAULT 0,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (fleet_key, target_key)
);
INSERT INTO fleet_sessions_new (
    fleet_key, target_key, session_id, epoch, scale_set_id,
    message_queue_url, queue_token, last_message_id, created_at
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
    s.session_id, s.epoch, s.scale_set_id,
    s.message_queue_url, s.queue_token, s.last_message_id, s.created_at
FROM fleet_sessions s;

CREATE TABLE fleet_session_auth_new (
    fleet_key TEXT NOT NULL,
    target_key TEXT NOT NULL DEFAULT '',
    profile_key TEXT NOT NULL,
    revision BIGINT NOT NULL,
    PRIMARY KEY (fleet_key, target_key)
);
INSERT INTO fleet_session_auth_new (fleet_key, target_key, profile_key, revision)
SELECT
    a.fleet_key,
    COALESCE(
        (SELECT s.target_key FROM fleet_sessions_new s WHERE s.fleet_key = a.fleet_key LIMIT 1),
        ''
    ),
    a.profile_key, a.revision
FROM fleet_session_auth a;
DROP TABLE fleet_session_auth;
ALTER TABLE fleet_session_auth_new RENAME TO fleet_session_auth;
DROP TABLE fleet_sessions;
ALTER TABLE fleet_sessions_new RENAME TO fleet_sessions;

-- 6. listener_messages, listener_acquisitions, listener_job_observations
CREATE TABLE listener_messages_new (
    fleet_key TEXT NOT NULL,
    target_key TEXT NOT NULL DEFAULT '',
    epoch INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    payload_digest TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    fleet_revision INTEGER NOT NULL,
    mutation_fence INTEGER NOT NULL,
    profile_key TEXT NOT NULL,
    auth_revision INTEGER NOT NULL,
    context_json TEXT NOT NULL,
    acked INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    payload_digest_version INTEGER NOT NULL DEFAULT 1 CHECK(payload_digest_version IN (1,2)),
    PRIMARY KEY (fleet_key, target_key, epoch, message_id)
);
INSERT INTO listener_messages_new (
    fleet_key, target_key, epoch, message_id, payload_digest, incarnation,
    fleet_revision, mutation_fence, profile_key, auth_revision, context_json,
    acked, created_at, updated_at, payload_digest_version
)
SELECT
    m.fleet_key,
    COALESCE(
        CASE json_extract(m.context_json, '$.target.kind')
            WHEN 'organization' THEN 'organization:' || lower(json_extract(m.context_json, '$.target.owner'))
            WHEN 'repository' THEN 'repository:' || lower(json_extract(m.context_json, '$.target.owner')) || '/' || lower(json_extract(m.context_json, '$.target.repository'))
            ELSE NULL
        END,
        ''
    ),
    m.epoch, m.message_id, m.payload_digest, m.incarnation,
    m.fleet_revision, m.mutation_fence, m.profile_key, m.auth_revision, m.context_json,
    m.acked, m.created_at, m.updated_at, m.payload_digest_version
FROM listener_messages m;

CREATE TABLE listener_acquisitions_tmp (
    fleet_key TEXT NOT NULL,
    target_key TEXT NOT NULL,
    epoch INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    runner_request_id INTEGER NOT NULL,
    state TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
INSERT INTO listener_acquisitions_tmp (
    fleet_key, target_key, epoch, message_id, runner_request_id, state, updated_at
)
SELECT
    a.fleet_key,
    COALESCE((
        SELECT m.target_key FROM listener_messages_new m
        WHERE m.fleet_key = a.fleet_key AND m.epoch = a.epoch AND m.message_id = a.message_id
        LIMIT 1
    ), ''),
    a.epoch, a.message_id, a.runner_request_id, a.state, a.updated_at
FROM listener_acquisitions a;

CREATE TABLE listener_job_observations_tmp (
    fleet_key TEXT NOT NULL,
    target_key TEXT NOT NULL,
    epoch INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    observation_kind TEXT NOT NULL,
    runner_request_id INTEGER NOT NULL,
    job_id TEXT NOT NULL,
    runner_name TEXT,
    observed_at INTEGER NOT NULL
);
INSERT INTO listener_job_observations_tmp (
    fleet_key, target_key, epoch, message_id, observation_kind,
    runner_request_id, job_id, runner_name, observed_at
)
SELECT
    o.fleet_key,
    COALESCE((
        SELECT m.target_key FROM listener_messages_new m
        WHERE m.fleet_key = o.fleet_key AND m.epoch = o.epoch AND m.message_id = o.message_id
        LIMIT 1
    ), ''),
    o.epoch, o.message_id, o.observation_kind,
    o.runner_request_id, o.job_id, o.runner_name, o.observed_at
FROM listener_job_observations o;

DROP TABLE listener_acquisitions;
DROP TABLE listener_job_observations;
DROP TABLE listener_messages;
ALTER TABLE listener_messages_new RENAME TO listener_messages;
CREATE INDEX IF NOT EXISTS idx_listener_messages_unacked
    ON listener_messages(fleet_key, target_key, epoch, message_id)
    WHERE acked = 0;

CREATE TABLE listener_acquisitions (
    fleet_key TEXT NOT NULL,
    target_key TEXT NOT NULL DEFAULT '',
    epoch INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    runner_request_id INTEGER NOT NULL,
    state TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (fleet_key, target_key, epoch, runner_request_id),
    FOREIGN KEY (fleet_key, target_key, epoch, message_id)
        REFERENCES listener_messages(fleet_key, target_key, epoch, message_id)
);
INSERT INTO listener_acquisitions (
    fleet_key, target_key, epoch, message_id, runner_request_id, state, updated_at
)
SELECT fleet_key, target_key, epoch, message_id, runner_request_id, state, updated_at
FROM listener_acquisitions_tmp;
DROP TABLE listener_acquisitions_tmp;
CREATE INDEX idx_listener_acquisition_message
    ON listener_acquisitions(fleet_key, target_key, epoch, message_id, state);

CREATE TABLE listener_job_observations (
    fleet_key TEXT NOT NULL,
    target_key TEXT NOT NULL DEFAULT '',
    epoch INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    observation_kind TEXT NOT NULL,
    runner_request_id INTEGER NOT NULL,
    job_id TEXT NOT NULL,
    runner_name TEXT,
    observed_at INTEGER NOT NULL,
    PRIMARY KEY (fleet_key, target_key, epoch, message_id, observation_kind, runner_request_id),
    FOREIGN KEY (fleet_key, target_key, epoch, message_id)
        REFERENCES listener_messages(fleet_key, target_key, epoch, message_id)
);
INSERT INTO listener_job_observations (
    fleet_key, target_key, epoch, message_id, observation_kind,
    runner_request_id, job_id, runner_name, observed_at
)
SELECT
    fleet_key, target_key, epoch, message_id, observation_kind,
    runner_request_id, job_id, runner_name, observed_at
FROM listener_job_observations_tmp;
DROP TABLE listener_job_observations_tmp;
"#;
