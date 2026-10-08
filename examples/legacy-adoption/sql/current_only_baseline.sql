-- current_only_baseline.sql —— 第二种 legacy 形态：单表挂内容、无版本链（0021 §2.5
-- 的 current_only 默认候选）。三张表覆盖 R8 的三条路径：
--
--   documents_compliant  已满足完整 current_only profile——零 bound DDL 即可接管
--                        （唯一需要的只是授权）；
--   documents_deficient  平表：缺保留列（current_version_id）、缺 provenance 列、
--                        缺全部条件约束——verify 先 FAIL，宿主接受 additive
--                        conformance（含存量行回填）后通过；
--   documents_frozen     与 deficient 同形但宿主拒绝变更——永不合约化，
--                        verify 持续 FAIL = 明确不可接管。
--
-- 接入目标：不改主键、不动业务列、不复制行；映射列由 HoltFS 独占 mutation
-- authority，业务扩展列（asset_label / tenant_note）零授权。

CREATE SCHEMA IF NOT EXISTS legacy_co;

-- ---- 已合规表：完整 profile 已在（9 树列 + 8 内容列 + 全部条件约束） ----
CREATE TABLE legacy_co.documents_compliant (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id        UUID NOT NULL,
    parent_document_id  UUID REFERENCES legacy_co.documents_compliant(id) ON DELETE RESTRICT,
    title               TEXT NOT NULL CHECK (
                            length(title) > 0 AND length(title) <= 255
                            AND title NOT LIKE '%/%' AND title <> '.' AND title <> '..'
                        ),
    document_kind       TEXT NOT NULL CHECK (document_kind IN ('file','directory')),
    current_version_id  UUID,
    deleted_at          TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- 8 个内容列物理上全部 nullable；按 kind 分支的条件约束在下面。
    body                TEXT,
    object_key          TEXT,
    content_hash        TEXT,
    size                BIGINT,
    mime                TEXT,
    actor               TEXT,
    integrity_status    TEXT,
    content_ownership   TEXT,
    -- 业务扩展列：nullable（extra-column insertability 的合法形态），零授权。
    asset_label         TEXT,
    CONSTRAINT documents_compliant_no_current_version CHECK (current_version_id IS NULL),
    CONSTRAINT documents_compliant_content_shape CHECK (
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
            AND content_ownership IN ('managed','borrowed')))
);
ALTER TABLE legacy_co.documents_compliant
    ADD CONSTRAINT documents_compliant_title_no_control_chars
    CHECK (title !~ '[\x01-\x1F\x7F]');
CREATE UNIQUE INDEX documents_compliant_sibling_uniq ON legacy_co.documents_compliant
    (workspace_id, parent_document_id, title) NULLS NOT DISTINCT WHERE deleted_at IS NULL;
CREATE INDEX documents_compliant_children_idx ON legacy_co.documents_compliant
    (workspace_id, parent_document_id) WHERE deleted_at IS NULL;
CREATE INDEX documents_compliant_ws_idx ON legacy_co.documents_compliant
    (workspace_id) WHERE deleted_at IS NULL;

-- ---- 平表：缺保留列 / provenance 列 / 条件约束（宿主接受合约化时的起点） ----
CREATE TABLE legacy_co.documents_deficient (
    id                  UUID PRIMARY KEY,
    workspace_id        UUID NOT NULL,
    parent_document_id  UUID,
    title               TEXT NOT NULL,
    document_kind       TEXT NOT NULL,
    deleted_at          TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    body                TEXT,
    object_key          TEXT,
    content_hash        TEXT,
    size                BIGINT,
    mime                TEXT,
    actor               TEXT,
    tenant_note         TEXT
);

-- ---- 冻结表：与 deficient 同形，宿主拒绝任何变更（诚实拒绝路径的机械面） ----
CREATE TABLE legacy_co.documents_frozen (
    id                  UUID PRIMARY KEY,
    workspace_id        UUID NOT NULL,
    parent_document_id  UUID,
    title               TEXT NOT NULL,
    document_kind       TEXT NOT NULL,
    deleted_at          TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    body                TEXT,
    object_key          TEXT,
    content_hash        TEXT,
    size                BIGINT,
    mime                TEXT,
    actor               TEXT,
    tenant_note         TEXT
);

-- 样例数据（workspace bbbb…）。compliant：目录 + inline 文件 + external borrowed 文件。
INSERT INTO legacy_co.documents_compliant
    (id, workspace_id, parent_document_id, title, document_kind, asset_label) VALUES
    ('dddddddd-0000-0000-0000-000000000001', 'bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb',
     NULL, 'handbook', 'directory', '员工手册');
INSERT INTO legacy_co.documents_compliant
    (id, workspace_id, parent_document_id, title, document_kind, body, object_key, content_hash,
     size, mime, actor, integrity_status, content_ownership) VALUES
    ('dddddddd-0000-0000-0000-000000000002', 'bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb',
     'dddddddd-0000-0000-0000-000000000001', 'readme.md', 'file', '# Handbook
', NULL,
     'a3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b866', 10, 'text/markdown',
     'user:3', 'verified', 'managed'),
    ('dddddddd-0000-0000-0000-000000000003', 'bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb',
     'dddddddd-0000-0000-0000-000000000001', 'chart.png', 'file', NULL, 'prod/hr/chart.png',
     'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855', 42, 'image/png',
     'user:3', 'declared', 'borrowed');

-- deficient/frozen：目录行（actor 为 NULL，回填后可满足条件约束）+ inline 文件行。
-- 文件行此时没有 integrity_status / content_ownership 列——回填是宿主审阅的
-- conformance 的一部分（0021 §2.5：仅新增 nullable 列不算满足契约）。
INSERT INTO legacy_co.documents_deficient
    (id, workspace_id, parent_document_id, title, document_kind, tenant_note) VALUES
    ('eeeeeeee-0000-0000-0000-000000000001', 'bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb',
     NULL, 'policies', 'directory', '法务目录');
INSERT INTO legacy_co.documents_deficient
    (id, workspace_id, parent_document_id, title, document_kind, body, content_hash, size,
     mime, actor) VALUES
    ('eeeeeeee-0000-0000-0000-000000000002', 'bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb',
     'eeeeeeee-0000-0000-0000-000000000001', 'leave.md', 'file', '# Leave
',
     'a3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b866', 8, 'text/markdown',
     'user:9');

INSERT INTO legacy_co.documents_frozen
    (id, workspace_id, parent_document_id, title, document_kind, tenant_note) VALUES
    ('ffffffff-0000-0000-0000-000000000001', 'bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb',
     NULL, 'archive', 'directory', '封存目录');

-- runtime 角色先存在（无授权）：verify 的角色参数化探测需要它已存在；
-- manifest 授权在 current_only_conformance.sql 中补齐。
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'holtfs_runtime_co') THEN
        CREATE ROLE holtfs_runtime_co LOGIN PASSWORD 'holtfs-runtime-co';
    END IF;
END $$;

-- 投票阶段的最小身份补全：连接 + schema USAGE（不含任何表权限）。
GRANT CONNECT ON DATABASE postgres TO holtfs_runtime_co;
GRANT USAGE ON SCHEMA legacy_co TO holtfs_runtime_co;
