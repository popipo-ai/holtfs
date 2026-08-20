-- HoltFS schema contract v2 — SQLite dialect
-- Requires contract v1. Idempotent and safe to resume.

CREATE TABLE IF NOT EXISTS holtfs_staging_sessions (
    id                  TEXT PRIMARY KEY,
    workspace_id        TEXT NOT NULL,
    status              TEXT NOT NULL CHECK (status IN ('open','committed','aborted')),
    actor               TEXT,
    idempotency_key     TEXT,
    request_fingerprint TEXT NOT NULL,
    expires_at          TEXT NOT NULL,
    result              TEXT,
    created_at          TEXT NOT NULL,
    finalized_at        TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS staging_sessions_idem_idx
    ON holtfs_staging_sessions (workspace_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS staging_sessions_expiry_idx
    ON holtfs_staging_sessions (status, expires_at);

CREATE TABLE IF NOT EXISTS holtfs_staged_ops (
    op_id               TEXT PRIMARY KEY,
    session_id          TEXT NOT NULL REFERENCES holtfs_staging_sessions(id) ON DELETE RESTRICT,
    ordinal             INTEGER NOT NULL CHECK (ordinal >= 0),
    op                  TEXT NOT NULL CHECK (op IN ('write','mkdir','move','delete','restore')),
    payload             TEXT NOT NULL,
    content_key         TEXT,
    request_fingerprint TEXT NOT NULL,
    created_at          TEXT NOT NULL,
    UNIQUE (session_id, ordinal)
);
CREATE INDEX IF NOT EXISTS staged_ops_session_idx
    ON holtfs_staged_ops (session_id, ordinal);
CREATE INDEX IF NOT EXISTS staged_ops_content_idx
    ON holtfs_staged_ops (content_key) WHERE content_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS holtfs_upload_requests (
    id                  TEXT PRIMARY KEY,
    workspace_id        TEXT NOT NULL,
    path                TEXT NOT NULL,
    staging_key         TEXT NOT NULL UNIQUE,
    expected_hash       TEXT NOT NULL,
    expected_size       INTEGER NOT NULL CHECK (expected_size >= 0),
    mime_type           TEXT NOT NULL,
    base_revision_id    TEXT,
    status              TEXT NOT NULL CHECK (status IN ('pending','committed','aborted')),
    actor               TEXT,
    idempotency_key     TEXT,
    request_fingerprint TEXT NOT NULL,
    expires_at          TEXT NOT NULL,
    result              TEXT,
    created_at          TEXT NOT NULL,
    finalized_at        TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS upload_requests_idem_idx
    ON holtfs_upload_requests (workspace_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS upload_requests_expiry_idx
    ON holtfs_upload_requests (status, expires_at);

CREATE TABLE IF NOT EXISTS holtfs_object_leases (
    id           TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    content_key  TEXT NOT NULL,
    expires_at   TEXT NOT NULL,
    created_at   TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS object_leases_key_expiry_idx
    ON holtfs_object_leases (content_key, expires_at);

CREATE TABLE IF NOT EXISTS holtfs_revision_metadata (
    revision_id       TEXT PRIMARY KEY REFERENCES holtfs_revisions(id) ON DELETE RESTRICT,
    integrity_status  TEXT NOT NULL CHECK (integrity_status IN ('verified','declared')),
    content_ownership TEXT NOT NULL CHECK (content_ownership IN ('managed','borrowed')),
    created_at        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS revision_metadata_integrity_idx
    ON holtfs_revision_metadata (integrity_status);
CREATE INDEX IF NOT EXISTS revision_metadata_ownership_idx
    ON holtfs_revision_metadata (content_ownership);

INSERT OR IGNORE INTO holtfs_revision_metadata
    (revision_id, integrity_status, content_ownership, created_at)
SELECT id, 'verified', 'managed', strftime('%Y-%m-%dT%H:%M:%fZ','now')
FROM holtfs_revisions;

INSERT OR IGNORE INTO holtfs_schema_migrations (version, applied_at, checksum)
VALUES (2, strftime('%Y-%m-%dT%H:%M:%fZ','now'), '$CHECKSUM$');
