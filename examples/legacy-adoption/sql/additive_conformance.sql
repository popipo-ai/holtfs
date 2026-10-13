-- additive_conformance.sql —— 原地合约化：保留原主键、原业务 FK、原数据行，
-- 只补逻辑契约要求的字段、约束与 provenance（study §12.3 的最小形态）。
--
-- 顺序：additive-first（先 nullable/defaulted，再回填，再收紧）——生产上每一步
-- 都应配 `holtfs doctor` 验证，本示例为单步可重复执行。

-- ---- 树字段（nodes 逻辑字段；由 flat path 回填 basename） ----
ALTER TABLE legacy.files
    ADD COLUMN IF NOT EXISTS parent_file_id UUID REFERENCES legacy.files(id) ON DELETE RESTRICT,
    ADD COLUMN IF NOT EXISTS node_kind TEXT NOT NULL DEFAULT 'file',
    ADD COLUMN IF NOT EXISTS basename TEXT;

UPDATE legacy.files SET basename = regexp_replace(path, '^.*/', '') WHERE basename IS NULL;
ALTER TABLE legacy.files ALTER COLUMN basename SET NOT NULL;

-- ---- extra-column insertability：未映射的 NOT NULL 列必须可填充 ----
-- legacy `path`（flat 全路径的历史形态）在接管后只是兼容读取字段：HoltFS 的
-- INSERT 不提供它，NOT NULL 无 default 会在运行期炸——改为 nullable（study §12.3：
-- 「宿主必须在 flip 前把它们改为 nullable/default/generated」）。
ALTER TABLE legacy.files ALTER COLUMN path DROP NOT NULL;

-- ---- 契约 CHECK（名字随意；doctor 按定义核对） ----
ALTER TABLE legacy.files ADD CONSTRAINT files_basename_rules CHECK (
    length(basename) > 0 AND length(basename) <= 255
    AND basename NOT LIKE '%/%' AND basename <> '.' AND basename <> '..'
);
-- 契约 v3：控制字符禁令（PostgreSQL 侧）。
ALTER TABLE legacy.files ADD CONSTRAINT files_basename_no_control_chars
    CHECK (basename !~ '[\x01-\x1F\x7F]');
ALTER TABLE legacy.files ADD CONSTRAINT files_kind_values
    CHECK (node_kind IN ('file','directory'));
ALTER TABLE legacy.file_versions ADD CONSTRAINT versions_storage_values
    CHECK (storage IN ('inline','external'));
ALTER TABLE legacy.file_versions ADD CONSTRAINT versions_size_nonneg CHECK (size >= 0);
ALTER TABLE legacy.file_versions ADD CONSTRAINT versions_status_values
    CHECK (commit_status IN ('committed','staging','abandoned'));
ALTER TABLE legacy.file_versions ADD CONSTRAINT versions_storage_content CHECK (
    storage = 'inline'   AND content IS NOT NULL AND object_key IS NULL
 OR storage = 'external' AND object_key IS NOT NULL
);

-- ---- sibling 唯一（契约 D1：NULLS NOT DISTINCT 覆盖根级；软删除行不占位） ----
CREATE UNIQUE INDEX IF NOT EXISTS files_sibling_uniq ON legacy.files
    (workspace_id, parent_file_id, basename) NULLS NOT DISTINCT WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS files_children_idx ON legacy.files (workspace_id, parent_file_id)
    WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS files_ws_idx ON legacy.files (workspace_id) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS versions_file_idx ON legacy.file_versions (file_id, created_at DESC);

-- ---- current pointer FK（节点当前版本必须指向自身版本的 committed revision） ----
ALTER TABLE legacy.files ADD CONSTRAINT files_current_version_fk
    FOREIGN KEY (current_version_id) REFERENCES legacy.file_versions(id);

-- ---- provenance（revision_metadata 的宿主对应物） ----
CREATE TABLE IF NOT EXISTS legacy.file_version_provenance (
    revision_id       UUID PRIMARY KEY REFERENCES legacy.file_versions(id) ON DELETE RESTRICT,
    integrity_status  TEXT NOT NULL CHECK (integrity_status IN ('verified','declared')),
    content_ownership TEXT NOT NULL CHECK (content_ownership IN ('managed','borrowed')),
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- 既有版本全部按 verified + managed 补齐（与 holtfs-schema v2 迁移语义一致）。
INSERT INTO legacy.file_version_provenance (revision_id, integrity_status, content_ownership)
SELECT id, 'verified', 'managed' FROM legacy.file_versions
ON CONFLICT (revision_id) DO NOTHING;
CREATE INDEX IF NOT EXISTS provenance_integrity_idx
    ON legacy.file_version_provenance (integrity_status);
CREATE INDEX IF NOT EXISTS provenance_ownership_idx
    ON legacy.file_version_provenance (content_ownership);

-- ---- 最小权限 runtime 角色（descriptor manifest 形态；列清单按 privilege 逐个给出） ----
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'holtfs_runtime') THEN
        CREATE ROLE holtfs_runtime LOGIN PASSWORD 'holtfs-runtime';
    END IF;
END $$;

GRANT CONNECT ON DATABASE postgres TO holtfs_runtime;
-- managed 协调表由 HoltFS 拥有（holtfs migrate 创建在 holtfs schema）。
GRANT USAGE ON SCHEMA holtfs TO holtfs_runtime;
GRANT ALL ON ALL TABLES IN SCHEMA holtfs TO holtfs_runtime;
-- control 只读收紧（0021 §2.1/§2.4）：GRANT ALL 覆盖了 control 的写权限，而写 control
-- 等于 claim 权威——runtime 只需 SELECT（fingerprint 比对），写权限必须归零。
-- managed 表由 `holtfs migrate` 创建，可能晚于本脚本首跑（如契约测试 lane）；脚本幂等
-- 可重入，表尚不存在时跳过，migrate 之后重跑本文件即完成收紧。
DO $$
BEGIN
    IF EXISTS (
        SELECT 1
          FROM pg_class c
          JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'holtfs' AND c.relname = 'control'
    ) THEN
        REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON holtfs.control FROM holtfs_runtime;
    END IF;
END $$;

-- file_graph：per-column manifest。identity/创建事实不可 UPDATE；
-- immutable revision 与 append-only provenance 只 SELECT + INSERT。
GRANT USAGE ON SCHEMA legacy TO holtfs_runtime;
GRANT SELECT (id, workspace_id, parent_file_id, basename, node_kind,
              current_version_id, deleted_at, created_at, updated_at),
      INSERT (id, workspace_id, parent_file_id, basename, node_kind),
      UPDATE (parent_file_id, basename, updated_at, deleted_at, current_version_id)
  ON legacy.files TO holtfs_runtime;
GRANT SELECT (id, file_id, base_version_id, storage, content, object_key,
              content_hash, size, mime, commit_status, actor, created_at),
      INSERT (id, file_id, base_version_id, storage, content, object_key,
              content_hash, size, mime, commit_status, actor)
  ON legacy.file_versions TO holtfs_runtime;
GRANT SELECT (revision_id, integrity_status, content_ownership, created_at),
      INSERT (revision_id, integrity_status, content_ownership)
  ON legacy.file_version_provenance TO holtfs_runtime;
-- 业务扩展列（asset_name / tenant_slug / path）：零授权——权限系统钉死边界。
