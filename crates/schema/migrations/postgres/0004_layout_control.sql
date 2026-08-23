-- HoltFS schema contract v4 — PostgreSQL dialect
-- Single source of truth: specs/schema/0004-layout-control-contract.md (must match verbatim)
-- Requires contract v3. Idempotent and safe to resume.

-- 契约 v4：managed 控制记录表。通用 key/value 形态，首键 layout_fingerprint。
CREATE TABLE IF NOT EXISTS holtfs.control (
    key         TEXT PRIMARY KEY,
    value       JSONB NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

INSERT INTO holtfs.schema_migrations (version, applied_at, checksum)
VALUES (4, now(), '$CHECKSUM$')
ON CONFLICT (version) DO NOTHING;
