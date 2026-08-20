-- HoltFS schema contract v2 — PostgreSQL dialect
-- Requires contract v1. Idempotent and safe to resume.

CREATE TABLE IF NOT EXISTS holtfs.staging_sessions (
    id                  UUID PRIMARY KEY,
    workspace_id        UUID NOT NULL,
    status              TEXT NOT NULL CHECK (status IN ('open','committed','aborted')),
    actor               TEXT,
    idempotency_key     TEXT,
    request_fingerprint TEXT NOT NULL,
    expires_at          TIMESTAMPTZ NOT NULL,
    result              JSONB,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    finalized_at        TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS staging_sessions_idem_idx
    ON holtfs.staging_sessions (workspace_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS staging_sessions_expiry_idx
    ON holtfs.staging_sessions (status, expires_at);

CREATE TABLE IF NOT EXISTS holtfs.staged_ops (
    op_id               UUID PRIMARY KEY,
    session_id          UUID NOT NULL REFERENCES holtfs.staging_sessions(id) ON DELETE RESTRICT,
    ordinal             BIGINT NOT NULL CHECK (ordinal >= 0),
    op                  TEXT NOT NULL CHECK (op IN ('write','mkdir','move','delete','restore')),
    payload             JSONB NOT NULL,
    content_key         TEXT,
    request_fingerprint TEXT NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (session_id, ordinal)
);
CREATE INDEX IF NOT EXISTS staged_ops_session_idx
    ON holtfs.staged_ops (session_id, ordinal);
CREATE INDEX IF NOT EXISTS staged_ops_content_idx
    ON holtfs.staged_ops (content_key) WHERE content_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS holtfs.upload_requests (
    id                  UUID PRIMARY KEY,
    workspace_id        UUID NOT NULL,
    path                TEXT NOT NULL,
    staging_key         TEXT NOT NULL UNIQUE,
    expected_hash       TEXT NOT NULL,
    expected_size       BIGINT NOT NULL CHECK (expected_size >= 0),
    mime_type           TEXT NOT NULL,
    base_revision_id    UUID,
    status              TEXT NOT NULL CHECK (status IN ('pending','committed','aborted')),
    actor               TEXT,
    idempotency_key     TEXT,
    request_fingerprint TEXT NOT NULL,
    expires_at          TIMESTAMPTZ NOT NULL,
    result              JSONB,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    finalized_at        TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS upload_requests_idem_idx
    ON holtfs.upload_requests (workspace_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS upload_requests_expiry_idx
    ON holtfs.upload_requests (status, expires_at);

CREATE TABLE IF NOT EXISTS holtfs.object_leases (
    id           UUID PRIMARY KEY,
    workspace_id UUID NOT NULL,
    content_key  TEXT NOT NULL,
    expires_at   TIMESTAMPTZ NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS object_leases_key_expiry_idx
    ON holtfs.object_leases (content_key, expires_at);

CREATE TABLE IF NOT EXISTS holtfs.revision_metadata (
    revision_id       UUID PRIMARY KEY REFERENCES holtfs.revisions(id) ON DELETE RESTRICT,
    integrity_status  TEXT NOT NULL CHECK (integrity_status IN ('verified','declared')),
    content_ownership TEXT NOT NULL CHECK (content_ownership IN ('managed','borrowed')),
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS revision_metadata_integrity_idx
    ON holtfs.revision_metadata (integrity_status);
CREATE INDEX IF NOT EXISTS revision_metadata_ownership_idx
    ON holtfs.revision_metadata (content_ownership);

INSERT INTO holtfs.revision_metadata (revision_id, integrity_status, content_ownership)
SELECT id, 'verified', 'managed' FROM holtfs.revisions
ON CONFLICT (revision_id) DO NOTHING;

INSERT INTO holtfs.schema_migrations (version, applied_at, checksum)
VALUES (2, now(), '$CHECKSUM$')
ON CONFLICT (version) DO NOTHING;
