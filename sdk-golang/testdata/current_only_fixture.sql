-- current_only_fixture.sql —— bound `current_only` 档位的宿主单表（schema/0005 §2）：
-- 内容直接挂在文件行上，无 revision 链。宿主拥有本 DDL（红线 4：HoltFS 永不生成
-- 或执行 bound DDL）；open 门禁按定义核对全部约束，doctor 复核存量行。
--
-- 本 fixture 与 `holtfs_schema::fixture::emit_current_only_fixture` 同形（门禁与
-- 契约测试双向钉住漂移）。

CREATE SCHEMA IF NOT EXISTS legacy_co;
CREATE TABLE IF NOT EXISTS legacy_co.files (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id        UUID NOT NULL,
    parent_file_id      UUID REFERENCES legacy_co.files(id) ON DELETE RESTRICT,
    basename            TEXT NOT NULL,
    node_kind           TEXT NOT NULL,
    current_version_id  UUID,
    deleted_at          TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    content             TEXT,
    object_key          TEXT,
    content_hash        TEXT,
    size                BIGINT,
    mime                TEXT,
    actor               TEXT,
    integrity_status    TEXT,
    content_ownership   TEXT,
    -- 宿主扩展列：零授权（红线 7 的越权边界由权限系统承载）。
    asset_name          TEXT,
    -- name/kind 约束不降级（契约 v1/v3 同语义）。
    CONSTRAINT files_co_basename_rules CHECK (
        length(basename) > 0 AND length(basename) <= 255
        AND basename NOT LIKE '%/%' AND basename <> '.' AND basename <> '..'
    ),
    CONSTRAINT files_co_basename_no_control_chars CHECK (basename !~ '[\x01-\x1F\x7F]'),
    CONSTRAINT files_co_kind_values CHECK (node_kind IN ('file','directory')),
    -- current 指针恒 NULL（D19-4：为未来的档位演进留位）。
    CONSTRAINT files_co_no_current_revision CHECK (current_version_id IS NULL),
    -- schema/0005 §2 的条件形状：目录 8 内容列全 NULL；file 显式必填 + text/key
    -- 严格 XOR + 非负 size + provenance 枚举（SQL NULL 不得放过半成品文件）。
    CONSTRAINT files_co_content_shape CHECK (
        (node_kind = 'directory'
            AND content IS NULL AND object_key IS NULL AND content_hash IS NULL
            AND size IS NULL AND mime IS NULL AND actor IS NULL
            AND integrity_status IS NULL AND content_ownership IS NULL)
        OR (node_kind = 'file'
            AND content_hash IS NOT NULL AND size IS NOT NULL AND mime IS NOT NULL
            AND integrity_status IS NOT NULL AND content_ownership IS NOT NULL
            AND (content IS NOT NULL) <> (object_key IS NOT NULL)
            AND size >= 0
            AND integrity_status IN ('declared','verified')
            AND content_ownership IN ('managed','borrowed'))
    )
);

-- sibling 唯一（契约 D1：NULLS NOT DISTINCT 覆盖根级；软删除行不占位）。
CREATE UNIQUE INDEX IF NOT EXISTS files_co_sibling_uniq ON legacy_co.files
    (workspace_id, parent_file_id, basename) NULLS NOT DISTINCT WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS files_co_children_idx ON legacy_co.files (workspace_id, parent_file_id)
    WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS files_co_ws_idx ON legacy_co.files (workspace_id) WHERE deleted_at IS NULL;

-- 独立的 managed 命名空间（与 full bound fixture 的 `holtfs` 隔离——fingerprint
-- claim 是每 managed schema 一行，两个档位不得共用 control 行）。表结构由
-- `holtfs migrate`（client open with Migrate）填充。
--
-- 收窄的 per-column manifest（0022 D-impl-9；current_only 只授 nodes 单表）。
-- 角色自建且幂等：本 fixture 独立可跑，不依赖 bound-fixture 的先行顺序。
-- 注意顺序：角色必须先于一切引用它的 GRANT 创建。
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'holtfs_runtime') THEN
        CREATE ROLE holtfs_runtime LOGIN PASSWORD 'holtfs-runtime';
    END IF;
END $$;

CREATE SCHEMA IF NOT EXISTS holtfs_co;
GRANT USAGE ON SCHEMA holtfs_co TO holtfs_runtime;
GRANT CREATE ON SCHEMA holtfs_co TO holtfs_runtime;

GRANT USAGE ON SCHEMA legacy_co TO holtfs_runtime;
GRANT SELECT (id, workspace_id, parent_file_id, basename, node_kind,
              current_version_id, deleted_at, created_at, updated_at,
              content, object_key, content_hash, size, mime, actor,
              integrity_status, content_ownership),
      INSERT (id, workspace_id, parent_file_id, basename, node_kind,
              content, object_key, content_hash, size, mime, actor,
              integrity_status, content_ownership),
      UPDATE (parent_file_id, basename, deleted_at, updated_at,
              content, object_key, content_hash, size, mime, actor,
              integrity_status, content_ownership)
  ON legacy_co.files TO holtfs_runtime;
