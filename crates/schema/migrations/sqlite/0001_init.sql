-- HoltFS schema contract v1 — SQLite dialect
-- Single source of truth: specs/schema/0001-contract.md (must match verbatim)
-- Idempotent: safe to run twice (IF NOT EXISTS throughout).
-- NOTE: requires `PRAGMA foreign_keys = ON` per connection (holtfs-db 负责).

CREATE TABLE IF NOT EXISTS holtfs_workspaces (
    id          TEXT PRIMARY KEY,
    owner_id    TEXT,
    name        TEXT,
    metadata    TEXT NOT NULL DEFAULT '{}',
    created_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS holtfs_nodes (
    id                  TEXT PRIMARY KEY,
    workspace_id        TEXT NOT NULL,
    parent_id           TEXT REFERENCES holtfs_nodes(id) ON DELETE RESTRICT,
    name                TEXT NOT NULL CHECK (
                            length(name) > 0 AND length(name) <= 255
                            AND instr(name, '/') = 0 AND instr(name, char(0)) = 0
                            AND name <> '.' AND name <> '..'
                        ),
    kind                TEXT NOT NULL CHECK (kind IN ('file','directory')),
    -- 内联前向引用 FK（SQLite 无 ALTER TABLE ADD CONSTRAINT；实测成立，
    -- 见 docs/research/spike-sqlite-unique-nulls.md）
    current_revision_id TEXT REFERENCES holtfs_revisions(id),
    deleted_at          TEXT,
    created_at          TEXT NOT NULL,
    modified_at         TEXT NOT NULL
);
-- SQLite 无 NULLS NOT DISTINCT，拆「有父/无父」两个部分唯一索引（契约 D1）。
CREATE UNIQUE INDEX IF NOT EXISTS nodes_uniq_parent ON holtfs_nodes (workspace_id, parent_id, name)
    WHERE parent_id IS NOT NULL AND deleted_at IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS nodes_uniq_root ON holtfs_nodes (workspace_id, name)
    WHERE parent_id IS NULL AND deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS nodes_children_idx ON holtfs_nodes (workspace_id, parent_id)
    WHERE deleted_at IS NULL;

CREATE TABLE IF NOT EXISTS holtfs_revisions (
    id               TEXT PRIMARY KEY,
    node_id          TEXT NOT NULL REFERENCES holtfs_nodes(id),
    base_revision_id TEXT,
    storage          TEXT NOT NULL CHECK (storage IN ('inline','external')),
    content_text     TEXT,
    content_key      TEXT,
    content_hash     TEXT NOT NULL,
    size_bytes       INTEGER NOT NULL CHECK (size_bytes >= 0),
    mime_type        TEXT NOT NULL,
    status           TEXT NOT NULL DEFAULT 'committed'
                     CHECK (status IN ('committed','staging','abandoned')),
    actor            TEXT,
    created_at       TEXT NOT NULL,
    CHECK (storage = 'inline'   AND content_text IS NOT NULL AND content_key IS NULL
        OR storage = 'external' AND content_key  IS NOT NULL)
);
CREATE INDEX IF NOT EXISTS revisions_node_idx ON holtfs_revisions (node_id, created_at DESC);

CREATE TABLE IF NOT EXISTS holtfs_op_log (
    log_id          TEXT PRIMARY KEY,
    workspace_id    TEXT NOT NULL,
    node_id         TEXT,
    op              TEXT NOT NULL CHECK (op IN
                    ('create','write','mkdir','move','delete','restore','commit','undo')),
    actor           TEXT,
    idempotency_key TEXT,
    from_revision_id TEXT,
    to_revision_id   TEXT,
    detail          TEXT NOT NULL DEFAULT '{}',
    created_at      TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS op_log_idem_idx ON holtfs_op_log (workspace_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS op_log_ws_time_idx ON holtfs_op_log (workspace_id, created_at DESC);
CREATE INDEX IF NOT EXISTS op_log_node_idx  ON holtfs_op_log (node_id, created_at DESC);

CREATE TABLE IF NOT EXISTS holtfs_schema_migrations (
    version     INTEGER PRIMARY KEY,
    applied_at  TEXT NOT NULL,
    checksum    TEXT NOT NULL
);

INSERT OR IGNORE INTO holtfs_schema_migrations (version, applied_at, checksum)
VALUES (1, strftime('%Y-%m-%dT%H:%M:%fZ','now'), '$CHECKSUM$');
