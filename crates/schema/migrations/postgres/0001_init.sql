-- HoltFS schema contract v1 — PostgreSQL dialect
-- Single source of truth: specs/schema/0001-contract.md (must match verbatim)
-- Idempotent: safe to run twice (IF NOT EXISTS throughout).

CREATE SCHEMA IF NOT EXISTS holtfs;

CREATE TABLE IF NOT EXISTS holtfs.workspaces (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    owner_id    TEXT,
    name        TEXT,
    metadata    JSONB NOT NULL DEFAULT '{}',
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS holtfs.nodes (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id        UUID NOT NULL,
    parent_id           UUID REFERENCES holtfs.nodes(id) ON DELETE RESTRICT,
    name                TEXT NOT NULL CHECK (
                            length(name) > 0 AND length(name) <= 255
                            AND name NOT LIKE '%/%'
                            AND name <> '.' AND name <> '..'
                        ),
    kind                TEXT NOT NULL CHECK (kind IN ('file','directory')),
    -- current_revision_id 的后置 FK 在本文件末尾补（循环依赖）
    current_revision_id UUID,
    deleted_at          TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    modified_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- 同级唯一性：NULLS NOT DISTINCT 覆盖根级（parent_id IS NULL）；
-- WHERE deleted_at IS NULL 使软删除行不占位（契约 D1）。
CREATE UNIQUE INDEX IF NOT EXISTS nodes_uniq_idx ON holtfs.nodes (workspace_id, parent_id, name)
    NULLS NOT DISTINCT WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS nodes_children_idx ON holtfs.nodes (workspace_id, parent_id)
    WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS nodes_ws_idx ON holtfs.nodes (workspace_id) WHERE deleted_at IS NULL;

CREATE TABLE IF NOT EXISTS holtfs.revisions (
    id               UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    node_id          UUID NOT NULL REFERENCES holtfs.nodes(id),
    base_revision_id UUID,
    storage          TEXT NOT NULL CHECK (storage IN ('inline','external')),
    content_text     TEXT,
    content_key      TEXT,
    content_hash     TEXT NOT NULL,
    size_bytes       BIGINT NOT NULL CHECK (size_bytes >= 0),
    mime_type        TEXT NOT NULL,
    status           TEXT NOT NULL DEFAULT 'committed'
                     CHECK (status IN ('committed','staging','abandoned')),
    actor            TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (storage = 'inline'   AND content_text IS NOT NULL AND content_key IS NULL
        OR storage = 'external' AND content_key  IS NOT NULL)
);
CREATE INDEX IF NOT EXISTS revisions_node_idx ON holtfs.revisions (node_id, created_at DESC);

ALTER TABLE holtfs.nodes DROP CONSTRAINT IF EXISTS nodes_current_revision_fk;
ALTER TABLE holtfs.nodes ADD CONSTRAINT nodes_current_revision_fk
    FOREIGN KEY (current_revision_id) REFERENCES holtfs.revisions(id);

CREATE TABLE IF NOT EXISTS holtfs.op_log (
    log_id          UUID PRIMARY KEY,
    workspace_id    UUID NOT NULL,
    node_id         UUID,
    op              TEXT NOT NULL CHECK (op IN
                    ('create','write','mkdir','move','delete','restore','commit','undo')),
    actor           TEXT,
    idempotency_key TEXT,
    from_revision_id UUID,
    to_revision_id   UUID,
    detail          JSONB NOT NULL DEFAULT '{}',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS op_log_idem_idx ON holtfs.op_log (workspace_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS op_log_ws_time_idx ON holtfs.op_log (workspace_id, created_at DESC);
CREATE INDEX IF NOT EXISTS op_log_node_idx  ON holtfs.op_log (node_id, created_at DESC);

CREATE TABLE IF NOT EXISTS holtfs.schema_migrations (
    version     INT PRIMARY KEY,
    applied_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    checksum    TEXT NOT NULL
);

-- 可选：pg_trgm 加速 grep（缺失时降级 ILIKE，见契约 §3.6）。
CREATE EXTENSION IF NOT EXISTS pg_trgm;
CREATE INDEX IF NOT EXISTS revisions_content_trgm_idx ON holtfs.revisions
    USING gin (content_text gin_trgm_ops)
    WHERE storage = 'inline';

INSERT INTO holtfs.schema_migrations (version, applied_at, checksum)
VALUES (1, now(), '$CHECKSUM$')
ON CONFLICT (version) DO NOTHING;
