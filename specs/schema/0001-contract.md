# Schema Contract v1

Status: active · Contract version: **1** · Supersedes: none
唯一事实源（single source of truth）。`holtfs-schema` crate 的 DDL 必须与本文件逐字一致；runtime（`holtfs-db`/`holtfs-core`）按本文件假设表形状，永不执行 DDL。锚点：`specs/feat/0001-holtfs-design.md` §5/§6。

**逻辑契约 vs canonical managed DDL**（2026-08-23，ADR-0010/0011）：本文件固定的是**逻辑字段、关系与值语义**（列、类型、nullability、约束、不变量）——这是 `DbLayout` 两种物理布局共享的逻辑契约。其中给出的 `holtfs.nodes` 等规范表名是 **canonical managed profile**（HoltFS 自有表的物理形态）；`bound` 布局（仅 PostgreSQL）可把逻辑表/列绑定到宿主既有合约兼容标识符，物理命名由 `DbLayout` 声明而语义不变（见 [`feat/0014-db-layout-design`](../feat/0014-db-layout-design.md)）。

**档位适用范围**（0022）：本文件是 `revision_chain: full`（缺省档）的事实源。bound `current_only` 档（宿主单表承载当前内容、无 revision 链、layout contract v2）的列形状、行级条件约束与写回执载荷以 [`0005-current-only-layout-contract`](./0005-current-only-layout-contract.md) 为准——0005 是纯 additive 的档位扩展，不改变本文件的任何既有约定。

## 1. 版本规则

- 契约版本为单调递增整数，本版为 **1**。runtime `open()` 要求 `SELECT max(version) FROM <schema>.schema_migrations` ≥ 其编译期 `SCHEMA_VERSION`，否则报结构化错误 `schema_version_too_old`（或 `schema_missing`，当表不存在且未关闭检查时）。
- additive 变更（新增可空列、新表、新索引）也升版本；runtime 只检查 `>= N`，因此旧版 runtime 可在更新版契约上运行，反之不行。
- 任何 DDL 变更 = 新版本号的契约文档 + `holtfs-schema` 中新迁移文件 + 本文件修订，三者同一 commit 落地。

## 2. 引擎要求

| 方言 | 要求 |
|---|---|
| PostgreSQL | **≥ 15**（`NULLS NOT DISTINCT` 唯一约束）；推荐 pg_trgm 扩展（可选，见 §3.4） |
| SQLite | ≥ 3.35（部分索引、RETURNING）；必须 `PRAGMA foreign_keys = ON`；生产建议 WAL 模式 |

SQLite 方言差异的统一约定：**无 schema 概念，表名带 `holtfs_` 前缀**；`UUID` 存 `TEXT`（小写连字符格式）；`TIMESTAMPTZ` 存 `TEXT`（RFC 3339，UTC）；`JSONB` 存 `TEXT`（JSON 文本）；`BIGINT` 存 `INTEGER`。

## 3. 表

### 3.1 `workspaces` — 便利表（core API 只依赖 workspace_id）

```sql
-- postgres
CREATE TABLE holtfs.workspaces (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    owner_id    TEXT,
    name        TEXT,
    metadata    JSONB NOT NULL DEFAULT '{}',
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- sqlite
CREATE TABLE holtfs_workspaces (
    id          TEXT PRIMARY KEY,
    owner_id    TEXT,
    name        TEXT,
    metadata    TEXT NOT NULL DEFAULT '{}',
    created_at  TEXT NOT NULL
);
```

### 3.2 `nodes` — 稳定身份 + 树结构

```sql
-- postgres
CREATE TABLE holtfs.nodes (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id        UUID NOT NULL,
    parent_id           UUID REFERENCES holtfs.nodes(id) ON DELETE RESTRICT,
    name                TEXT NOT NULL CHECK (
                            length(name) > 0 AND length(name) <= 255
                            AND name NOT LIKE '%/%'
                            AND name <> '.' AND name <> '..'
                        ),
    kind                TEXT NOT NULL CHECK (kind IN ('file','directory')),
    current_revision_id UUID,
    deleted_at          TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    modified_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- 同级唯一性：NULLS NOT DISTINCT 使 parent_id IS NULL 的根级条目也参与去重；
-- WHERE deleted_at IS NULL 使软删除行不占位（rm 后可在原位重建同名文件）。
-- 表级 UNIQUE 约束无法携带谓词，故用唯一索引表达（强制力等同）。
CREATE UNIQUE INDEX nodes_uniq_idx ON holtfs.nodes (workspace_id, parent_id, name)
    NULLS NOT DISTINCT WHERE deleted_at IS NULL;
CREATE INDEX nodes_children_idx ON holtfs.nodes (workspace_id, parent_id)
    WHERE deleted_at IS NULL;
CREATE INDEX nodes_ws_idx ON holtfs.nodes (workspace_id) WHERE deleted_at IS NULL;
-- current_revision_id → revisions(id) 的外键在 revisions 建表后补：
-- ALTER TABLE holtfs.nodes ADD CONSTRAINT nodes_current_revision_fk
--     FOREIGN KEY (current_revision_id) REFERENCES holtfs.revisions(id);

-- sqlite
CREATE TABLE holtfs_nodes (
    id                  TEXT PRIMARY KEY,
    workspace_id        TEXT NOT NULL,
    parent_id           TEXT REFERENCES holtfs_nodes(id) ON DELETE RESTRICT,
    name                TEXT NOT NULL CHECK (
                            length(name) > 0 AND length(name) <= 255
                            AND instr(name, '/') = 0 AND instr(name, char(0)) = 0
                            AND name <> '.' AND name <> '..'
                        ),
    kind                TEXT NOT NULL CHECK (kind IN ('file','directory')),
    -- 内联前向引用 FK（SQLite 无 ALTER TABLE ADD CONSTRAINT；建表顺序
    -- 不影响约束声明，DML 时目标表已存在即正常强制——已实测验证）：
    current_revision_id TEXT REFERENCES holtfs_revisions(id),
    deleted_at          TEXT,
    created_at          TEXT NOT NULL,
    modified_at         TEXT NOT NULL
);
-- SQLite 无 NULLS NOT DISTINCT（NULL 互不相等），用两个部分唯一索引模拟；
-- 与 PG 侧一致排除软删除行（deleted_at IS NULL）：
CREATE UNIQUE INDEX nodes_uniq_parent ON holtfs_nodes (workspace_id, parent_id, name)
    WHERE parent_id IS NOT NULL AND deleted_at IS NULL;
CREATE UNIQUE INDEX nodes_uniq_root ON holtfs_nodes (workspace_id, name)
    WHERE parent_id IS NULL AND deleted_at IS NULL;
CREATE INDEX nodes_children_idx ON holtfs_nodes (workspace_id, parent_id)
    WHERE deleted_at IS NULL;
```

**双方言唯一性语义（D1）**：PG 用一条带谓词的 `NULLS NOT DISTINCT` 唯一索引同时覆盖「有父/无父」两种情况；SQLite 无 `NULLS NOT DISTINCT`（NULL 互不相等），拆成「有父 / 无父」两个部分唯一索引。两侧都排除 `deleted_at IS NOT NULL` 的行——**软删除的行不参与唯一性**，否则 `rm` 后无法在同位置重建同名文件（软删后唯一约束仍占位是显而易见的可用性缺陷）。该语义由 `docs/research/spike-sqlite-unique-nulls.md` 验证。

### 3.3 `revisions` — 不可变内容版本链

```sql
-- postgres
CREATE TABLE holtfs.revisions (
    id               UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    node_id          UUID NOT NULL REFERENCES holtfs.nodes(id),
    base_revision_id UUID,                -- 乐观并发边界；写时声明基于哪个版本
    storage          TEXT NOT NULL CHECK (storage IN ('inline','external')),
    content_text     TEXT,                -- inline 正文（≤ inline_threshold，默认 64KB）
    content_key      TEXT,                -- 对象存储 key（非 URL；finalize 后形如 content/<sha256>）
    content_hash     TEXT NOT NULL,       -- sha256 hex；inline/external 均必填
    size_bytes       BIGINT NOT NULL CHECK (size_bytes >= 0),
    mime_type        TEXT NOT NULL,
    status           TEXT NOT NULL DEFAULT 'committed'
                     CHECK (status IN ('committed','staging','abandoned')),
    actor            TEXT,                -- 如 "agent:<session>/<turn>"
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (storage = 'inline'   AND content_text IS NOT NULL AND content_key IS NULL
        OR storage = 'external' AND content_key  IS NOT NULL)
);
CREATE INDEX revisions_node_idx ON holtfs.revisions (node_id, created_at DESC);

-- sqlite（UUID/TIMESTAMPTZ 按 §2 约定映射为 TEXT）
CREATE TABLE holtfs_revisions (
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
CREATE INDEX revisions_node_idx ON holtfs_revisions (node_id, created_at DESC);
```

**语义不变量**：
- revision 一旦 `committed` 不可变（content_* 字段不再 UPDATE；只允许 `staging → committed|abandoned` 的状态迁移）。
- `nodes.current_revision_id` 只指向 `status='committed'` 的行。
- `base_revision_id` 是 CAS 边界：写操作声明「我认为当前是 rev X」，若 `current_revision_id ≠ X` 则冲突，返回结构化错误 `conflict`。

### 3.4 `op_log` — 审计 + 幂等

```sql
-- postgres
CREATE TABLE holtfs.op_log (
    log_id          UUID PRIMARY KEY,                 -- UUIDv7（时间有序）
    workspace_id    UUID NOT NULL,
    node_id         UUID,
    op              TEXT NOT NULL CHECK (op IN
                    ('create','write','mkdir','move','delete','restore','commit','undo')),
    actor           TEXT,
    idempotency_key TEXT,                             -- 调用方提供；重复提交返回首次结果
    from_revision_id UUID,
    to_revision_id   UUID,
    detail          JSONB NOT NULL DEFAULT '{}',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX op_log_idem_idx ON holtfs.op_log (workspace_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX op_log_ws_time_idx ON holtfs.op_log (workspace_id, created_at DESC);
CREATE INDEX op_log_node_idx  ON holtfs.op_log (node_id, created_at DESC);

-- sqlite（同构 TEXT 映射；部分索引 SQLite 同样支持）
CREATE TABLE holtfs_op_log (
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
CREATE UNIQUE INDEX op_log_idem_idx ON holtfs_op_log (workspace_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX op_log_ws_time_idx ON holtfs_op_log (workspace_id, created_at DESC);
CREATE INDEX op_log_node_idx  ON holtfs_op_log (node_id, created_at DESC);
```

**语义不变量**：`op_log` 只插不改不删（append-only）；唯一索引 `(workspace_id, idempotency_key)` 是 at-most-once 的物理保证——重复键冲突时读回首次条目返回。

**detail 增补（2026-08-23，0013 §3.1）**：`move` 的 detail 必记 `from_parent` / `from_name`（会话级 undo 的逆映射数据源；既有行的这两个字段缺省为 null，兼容读取——缺失时 move 不可补偿，按冲突如实报告）。JSONB additive 字段，无 DDL。

### 3.5 `schema_migrations` — 迁移记账 + runtime 只读检查

```sql
-- postgres
CREATE TABLE holtfs.schema_migrations (
    version     INT PRIMARY KEY,
    applied_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    checksum    TEXT NOT NULL              -- 迁移文件内容的 sha256，用于 drift 检测
);

-- sqlite
CREATE TABLE holtfs_schema_migrations (
    version     INTEGER PRIMARY KEY,
    applied_at  TEXT NOT NULL,
    checksum    TEXT NOT NULL
);
```

`schema_version()` 是 runtime 的只读门禁：记账表缺失/空表返回 0，其余数据库错误不得伪装成 0；`ensure_schema()` 将 0 映射为结构化 `schema_missing`，低于编译期版本映射为 `schema_version_too_old`。`verify()` 不只比较记账 checksum，还必须核对双方言的实际契约列/类型和必要索引（PG 另核对 `nodes_current_revision_fk`），以便在 checksum 未变但表被手工修改时报告 drift。PG 可配 schema 名进入限定标识符前必须通过未加引号 ASCII SQL identifier 校验，禁止拼接任意调用方文本。

### 3.6 可选：pg_trgm 加速（仅 postgres）

```sql
-- 可选；缺失时 grep 降级为 ILIKE（行为不变，性能不同）
CREATE EXTENSION IF NOT EXISTS pg_trgm;
CREATE INDEX revisions_content_trgm_idx ON holtfs.revisions
    USING gin (content_text gin_trgm_ops)
    WHERE storage = 'inline';
```

`holtfs doctor` 检测 pg_trgm 可用性并在缺失时提示；SQLite 方言无对应索引。

## 4. 负载约束（为什么每条约束承载语义）

| 约束 | 承载的语义 | 缺了会怎样 |
|---|---|---|
| `UNIQUE (workspace_id, parent_id, name)`（含 NULLS 语义与软删除排除） | `create_node` 的原子占位与幂等：同名冲突在 DB 层报 `already_exists`，不靠「先查后写」的 TOCTOU 竞态 | 并发创建同名文件产生重复节点；rm 后无法重建同名文件 |
| `name` 的 CHECK（非空/≤255/无 `/`/无 NUL/非 `.` `..`） | 树完整性的最后防线。应用层校验可被绕过（直连 DB、bug），DB 层 CHECK 不可绕过 | 脏数据进入树后，路径解析产生歧义或安全问题 |
| `parent_id` 自引用 FK `ON DELETE RESTRICT` | 目录非空不能物理删除；`rm -rf` 只能走软删除路径 | 误物理删除留下孤儿子树 |
| `revisions` 的 storage/CHECK 对 | `inline ⇔ content_text 有值且 content_key 为空`；`external ⇒ content_key 非空` | 内容位置二义性，read 路径无法决策 |
| `content_hash NOT NULL` | 去重、CAS、finalize 后内容寻址 key（`content/<sha256>`）、孤儿 GC 的一致性校验 | 去重与校验无从谈起 |
| `op_log` 幂等唯一索引 | at-most-once 重试安全——agent 重试网络超时的写操作不会产生重复效果 | 重试双写 |
| `current_revision_id` 指针 | CAS 的仲裁点；`base_revision_id` 与之比较 | 乐观并发无锚点 |
| `revisions` 的不可变约定（committed 后不改内容列） | revision 链即历史，undo = 追加指向旧内容的新 revision | 历史被改写，审计与 undo 失效 |

## 5. 决策记录

- **D1（2026-08-15）**：`nodes` 同级唯一性**排除软删除行**（`WHERE deleted_at IS NULL`），双方言一致；PG 用 `NULLS NOT DISTINCT` 部分唯一索引单条覆盖，SQLite 拆「有父/无父」两条部分唯一索引。理由：`rm` 后重建同名文件是高频操作（agent 重写临时文件、任务看板流转），软删除行占唯一位会造成明显的可用性缺陷。验证：spike-sqlite-unique-nulls + 真 PG 17.6 行为套件（本文件 §3.2 的全部 CHECK/唯一性语义已在 PG 17.6 实例上逐条通过）。
- **D1a（2026-08-15，实测修订）**：PG 侧 `name` 的 CHECK **不含** NUL 字符检查——`TEXT` 类型在输入层即拒绝 NUL（`null character not permitted`），CHECK 里写 `chr(0)` 会在 DDL 执行期报错。SQLite 侧 `TEXT` 可含 NUL，因此 `instr(name, char(0)) = 0` 检查保留且必要。双方言此处不对称是类型系统差异所致，非疏漏。
- **D2**：`id` 用 UUIDv4（节点/revision），`log_id` 用 UUIDv7（op_log，时间有序利于审计分页）。SQLite 方言由应用层生成。
- **D3**：`current_revision_id` 的物理 FK（`nodes → revisions`）在双方言中均**建立**（循环依赖以后置 `ALTER TABLE` 解决）；这与「宿主业务表对 `nodes.id` 只做逻辑引用、不建外键」是两回事——后者见设计文档 §6 业务集成契约。
- **D4**：`workspaces` 是便利表。core 所有 API 只要求 `workspace_id` 参数；宿主可完全自行管理 workspace 生命周期而不写这张表（契约仍要求表存在，以保持查询形状一致）。
