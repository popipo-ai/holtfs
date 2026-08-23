-- legacy_baseline.sql —— 一个既有 workspace 产品的文件层（接入 HoltFS 之前的形态）。
--
-- 这是虚构但真实感的 legacy schema：flat path 文件表 + 版本表 + 业务表直接 FK。
-- 接入的目标形态：不改主键、不动业务 FK、不复制行，原地补齐逻辑契约（见
-- additive_conformance.sql），然后由 HoltFS bound layout 接管映射字段。

CREATE SCHEMA IF NOT EXISTS legacy;

-- 既有文件表：flat path 模型（path 是全路径，历史形态），业务扩展列并存。
CREATE TABLE legacy.files (
    id                  UUID PRIMARY KEY,
    workspace_id        UUID NOT NULL,
    path                TEXT NOT NULL,
    current_version_id  UUID,
    deleted_at          TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- 业务扩展列：HoltFS 永不读写（列级授权保证），但它们是 extra-column
    -- insertability 的真实形态（nullable 与 NOT NULL DEFAULT）。
    asset_name          TEXT,
    tenant_slug         TEXT NOT NULL DEFAULT 'acme'
);
CREATE UNIQUE INDEX files_path_uniq ON legacy.files (workspace_id, path)
    WHERE deleted_at IS NULL;

CREATE TABLE legacy.file_versions (
    id               UUID PRIMARY KEY,
    file_id          UUID NOT NULL REFERENCES legacy.files(id),
    base_version_id  UUID,
    storage          TEXT NOT NULL,
    content          TEXT,
    object_key       TEXT,
    content_hash     TEXT NOT NULL,
    size             BIGINT NOT NULL,
    mime             TEXT NOT NULL,
    commit_status    TEXT NOT NULL DEFAULT 'committed',
    actor            TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 业务表：直接 FK 到文件表。no-copy 接管的关键证明点——这些 FK 全程不动。
CREATE TABLE legacy.assets (
    id           UUID PRIMARY KEY,
    workspace_id UUID NOT NULL,
    file_id      UUID REFERENCES legacy.files(id) ON DELETE SET NULL,
    kind         TEXT NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 样例数据：两个文件（三个版本）、一个目录占位、一条业务 FK。
INSERT INTO legacy.files (id, workspace_id, path, current_version_id, deleted_at, asset_name) VALUES
    ('11111111-1111-1111-1111-111111111111', 'aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa',
     '/files/uploads/cover.png', '22222222-2222-2222-2222-222222222222', NULL, '首页封面'),
    ('33333333-3333-3333-3333-333333333333', 'aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa',
     '/files/uploads/cover-v2.png', '44444444-4444-4444-4444-444444444444', NULL, '首页封面'),
    ('55555555-5555-5555-5555-555555555555', 'aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa',
     '/files/generated/summary.md', '66666666-6666-6666-6666-666666666666', NULL, NULL);

INSERT INTO legacy.file_versions
    (id, file_id, base_version_id, storage, content, object_key, content_hash, size, mime, actor) VALUES
    ('22222222-2222-2222-2222-222222222222', '11111111-1111-1111-1111-111111111111', NULL,
     'external', NULL, 'prod/user/cover.png',
     'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855', 42, 'image/png', 'user:7'),
    ('44444444-4444-4444-4444-444444444444', '33333333-3333-3333-3333-333333333333', NULL,
     'external', NULL, 'prod/user/cover-v2.png',
     'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855', 42, 'image/png', 'user:7'),
    ('66666666-6666-6666-6666-666666666666', '55555555-5555-5555-5555-555555555555', NULL,
     'inline', '# Summary
', NULL, 'a3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b866', 9, 'text/markdown', 'agent:s1');

INSERT INTO legacy.assets (id, workspace_id, file_id, kind) VALUES
    ('77777777-7777-7777-7777-777777777777', 'aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa',
     '11111111-1111-1111-1111-111111111111', 'image');

-- runtime 角色先存在（无授权）：doctor 的投票阶段需要可连接的最小身份；
-- manifest 授权在 additive_conformance.sql 中补齐（角色若已存在则跳过）。
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'holtfs_runtime') THEN
        CREATE ROLE holtfs_runtime LOGIN PASSWORD 'holtfs-runtime';
    END IF;
END $$;

-- 投票阶段的最小身份补全：连接 + schema USAGE（不含任何表权限——恰好是 privilege
-- 门在投票阶段应看到的「待授权」形态；manifest 列级授权在 conformance 中补齐）。
GRANT CONNECT ON DATABASE postgres TO holtfs_runtime;
GRANT USAGE ON SCHEMA legacy TO holtfs_runtime;
