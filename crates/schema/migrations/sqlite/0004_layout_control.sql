-- HoltFS schema contract v4 — SQLite dialect
-- Single source of truth: specs/schema/0004-layout-control-contract.md (must match verbatim)
-- Requires contract v3. Idempotent and safe to resume.

-- 契约 v4：SQLite 同构（JSONB → TEXT；时间戳由写入方给 RFC 3339 UTC 文本，同 op_log 惯例）。
CREATE TABLE IF NOT EXISTS holtfs_control (
    key         TEXT PRIMARY KEY,
    value       TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

INSERT OR IGNORE INTO holtfs_schema_migrations (version, applied_at, checksum)
VALUES (4, strftime('%Y-%m-%dT%H:%M:%fZ','now'), '$CHECKSUM$');
