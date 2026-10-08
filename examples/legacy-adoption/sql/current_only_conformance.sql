-- current_only_conformance.sql —— current_only 场景的 additive 合约化与两侧授权。
-- documents_compliant 零 DDL（已合规，本文件不含它的任何 ALTER）；documents_deficient
-- 走 additive-first：先 nullable 列，再宿主审阅的存量回填，再收紧约束。
-- documents_frozen 不出现——宿主拒绝变更，永不合约化（不可接管）。

-- ---- documents_deficient：补保留列与 provenance 列（nullable 先行） ----
ALTER TABLE legacy_co.documents_deficient
    ADD COLUMN IF NOT EXISTS current_version_id UUID,
    ADD COLUMN IF NOT EXISTS integrity_status TEXT,
    ADD COLUMN IF NOT EXISTS content_ownership TEXT;

-- 存量行回填（宿主 migration 体系内的显式步骤，0021 §2.5）：既有 file 行按
-- verified + managed 补齐 provenance——仅新增 nullable 列不算满足内容契约。
UPDATE legacy_co.documents_deficient
SET integrity_status = 'verified', content_ownership = 'managed'
WHERE document_kind = 'file' AND integrity_status IS NULL;

-- ---- 契约 CHECK 与 FK（名字随意；verify/doctor 按定义核对） ----
ALTER TABLE legacy_co.documents_deficient ADD CONSTRAINT documents_deficient_title_rules CHECK (
    length(title) > 0 AND length(title) <= 255
    AND title NOT LIKE '%/%' AND title <> '.' AND title <> '..'
);
ALTER TABLE legacy_co.documents_deficient
    ADD CONSTRAINT documents_deficient_title_no_control_chars
    CHECK (title !~ '[\x01-\x1F\x7F]');
ALTER TABLE legacy_co.documents_deficient ADD CONSTRAINT documents_deficient_kind_values
    CHECK (document_kind IN ('file','directory'));
ALTER TABLE legacy_co.documents_deficient
    ADD CONSTRAINT documents_deficient_no_current_version CHECK (current_version_id IS NULL);
ALTER TABLE legacy_co.documents_deficient
    ADD CONSTRAINT documents_deficient_parent_fk
    FOREIGN KEY (parent_document_id) REFERENCES legacy_co.documents_deficient(id) ON DELETE RESTRICT;
ALTER TABLE legacy_co.documents_deficient ADD CONSTRAINT documents_deficient_content_shape CHECK (
    (document_kind = 'directory'
        AND body IS NULL AND object_key IS NULL AND content_hash IS NULL AND size IS NULL
        AND mime IS NULL AND actor IS NULL AND integrity_status IS NULL
        AND content_ownership IS NULL)
    OR (document_kind = 'file'
        AND content_hash IS NOT NULL AND size IS NOT NULL AND mime IS NOT NULL
        AND integrity_status IS NOT NULL AND content_ownership IS NOT NULL
        AND (body IS NOT NULL) <> (object_key IS NOT NULL)
        AND size >= 0
        AND integrity_status IN ('declared','verified')
        AND content_ownership IN ('managed','borrowed'))
);

-- ---- sibling 唯一（契约 D1：NULLS NOT DISTINCT 覆盖根级；软删除行不占位） ----
CREATE UNIQUE INDEX IF NOT EXISTS documents_deficient_sibling_uniq ON legacy_co.documents_deficient
    (workspace_id, parent_document_id, title) NULLS NOT DISTINCT WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS documents_deficient_children_idx ON legacy_co.documents_deficient
    (workspace_id, parent_document_id) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS documents_deficient_ws_idx ON legacy_co.documents_deficient
    (workspace_id) WHERE deleted_at IS NULL;

-- ---- managed 侧授权（0021 §2.1：provision 之后；control 只读收紧） ----
GRANT USAGE ON SCHEMA holtfs_co TO holtfs_runtime_co;
GRANT ALL ON ALL TABLES IN SCHEMA holtfs_co TO holtfs_runtime_co;
REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON holtfs_co.control FROM holtfs_runtime_co;

-- ---- bound 侧：两张候选表的 per-column manifest（current_only 收窄到 nodes 单表；
-- identity/创建事实不可 UPDATE；恒 NULL 的 current 指针与 DB default 时间列不可写） ----
GRANT SELECT (id, workspace_id, parent_document_id, title, document_kind,
              current_version_id, deleted_at, created_at, updated_at,
              body, object_key, content_hash, size, mime, actor,
              integrity_status, content_ownership),
      INSERT (id, workspace_id, parent_document_id, title, document_kind,
              body, object_key, content_hash, size, mime, actor,
              integrity_status, content_ownership),
      UPDATE (parent_document_id, title, deleted_at, updated_at,
              body, object_key, content_hash, size, mime, actor,
              integrity_status, content_ownership)
  ON legacy_co.documents_compliant TO holtfs_runtime_co;
GRANT SELECT (id, workspace_id, parent_document_id, title, document_kind,
              current_version_id, deleted_at, created_at, updated_at,
              body, object_key, content_hash, size, mime, actor,
              integrity_status, content_ownership),
      INSERT (id, workspace_id, parent_document_id, title, document_kind,
              body, object_key, content_hash, size, mime, actor,
              integrity_status, content_ownership),
      UPDATE (parent_document_id, title, deleted_at, updated_at,
              body, object_key, content_hash, size, mime, actor,
              integrity_status, content_ownership)
  ON legacy_co.documents_deficient TO holtfs_runtime_co;
-- 业务扩展列（asset_label / tenant_note）与 documents_frozen：零授权——权限系统钉死边界。
