# Schema 契约 v2：staging、直传、对象租约与 revision 来源元数据

Status: Implemented · Version: 2 · Last updated: 2026-08-20

**逻辑契约 vs canonical managed DDL**（2026-08-23）：同 [v1](./0001-contract.md) 的分层约定——本文件固定的字段/关系/语义是逻辑契约；规范表名只是 canonical managed profile。`bound` 布局下 staging/upload/lease 协调表恒为 managed（0014 D4），不受物理绑定影响。

**档位适用范围**（0022）：本文件的两态结果与 GC 引用规则按 `revision_chain` 分形——full 档的持久结果沿用既有形状；`current_only` 档的 `StagedOpResult.revision_id` 为 null、upload 结果携带首次回执 envelope、GC 引用扫描覆盖全部持久 file 节点（含 tombstone），以 [`0005 §3.3/§4`](./0005-current-only-layout-contract.md) 为准。

## 1. 范围与不变量

本契约是 v1 的 additive migration；必须先满足 [`0001-contract.md`](./0001-contract.md)。v2 不改变 `nodes` / `revisions` / `op_log` 的既有列和约束，新增五张 HoltFS 独占表：

- `staging_sessions`：跨请求的多操作提交状态机；
- `staged_ops`：按 ordinal 排序、透明 JSON 表示的受限操作；
- `upload_requests`：浏览器直传授权与 finalize 幂等状态；
- `object_leases`：对象写入到 DB 引用建立之间的 GC 保护租约；
- `revision_metadata`：revision 的完整性级别与内容所有权。

负载性不变量：

1. open session 中的 op 不得写入 `nodes` / `revisions` / `op_log`；只有 `commit_staged` 在一个 DB 事务内按 ordinal 应用全部 op。
2. session 只能 `open → committed` 或 `open → aborted`；终态不可逆。过期等价于 abort，不得 commit。
3. 同一 session 的 `ordinal` 唯一；`op_id` 全局唯一。相同 `op_id` + 相同指纹是重放，不同指纹返回 `idempotency_conflict`。
4. `staged_ops.payload` 必须能反序列化为公开 `StagedOp`；adapter 在写入和读取两端验证。external write 的 `content_key` 冗余列必须与 payload 一致，供 GC 做参数化引用检查。
5. upload 只能 `pending → committed` 或 `pending → aborted`；finalize 必须逐字节计算 SHA-256 与 size，并与申请时声明值相等，之后才可提交 revision。
6. `object_leases` 只保护对象，不代表文件可见性。GC 必须把未过期 lease、未过期 open staged op、未过期 pending upload 与 committed revision 都视为引用；deadline 之后即使清理状态转换尚未执行，也不得永久阻挡孤儿回收。
7. `revision_metadata.integrity_status = declared` 表示 hash 由 adopt 调用方声明、仅用 HEAD 验证 size；`verified` 表示 HoltFS 已逐字节计算。`content_ownership = borrowed` 的对象永不由 HoltFS GC 删除。
8. 缺少 `revision_metadata` 行只允许作为 v1 兼容读取，解释为 `verified + managed`；v2 migration 必须为既有 revision 回填显式行。
9. `content/` 与 `staging/` 是 HoltFS 管理前缀。adopt 必须拒绝这两个前缀，避免 borrowed/managed 所有权歧义。

## 2. 规范 DDL：PostgreSQL

```sql
-- HoltFS schema contract v2 — PostgreSQL dialect
-- Requires contract v1. Idempotent and safe to resume.

CREATE TABLE IF NOT EXISTS holtfs.staging_sessions (
    id                  UUID PRIMARY KEY,
    workspace_id        UUID NOT NULL,
    status              TEXT NOT NULL CHECK (status IN ('open','committed','aborted')),
    actor               TEXT,
    idempotency_key     TEXT,
    request_fingerprint TEXT NOT NULL,
    expires_at          TIMESTAMPTZ NOT NULL,
    result              JSONB,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    finalized_at        TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS staging_sessions_idem_idx
    ON holtfs.staging_sessions (workspace_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS staging_sessions_expiry_idx
    ON holtfs.staging_sessions (status, expires_at);

CREATE TABLE IF NOT EXISTS holtfs.staged_ops (
    op_id               UUID PRIMARY KEY,
    session_id          UUID NOT NULL REFERENCES holtfs.staging_sessions(id) ON DELETE RESTRICT,
    ordinal             BIGINT NOT NULL CHECK (ordinal >= 0),
    op                  TEXT NOT NULL CHECK (op IN ('write','mkdir','move','delete','restore')),
    payload             JSONB NOT NULL,
    content_key         TEXT,
    request_fingerprint TEXT NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (session_id, ordinal)
);
CREATE INDEX IF NOT EXISTS staged_ops_session_idx
    ON holtfs.staged_ops (session_id, ordinal);
CREATE INDEX IF NOT EXISTS staged_ops_content_idx
    ON holtfs.staged_ops (content_key) WHERE content_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS holtfs.upload_requests (
    id                  UUID PRIMARY KEY,
    workspace_id        UUID NOT NULL,
    path                TEXT NOT NULL,
    staging_key         TEXT NOT NULL UNIQUE,
    expected_hash       TEXT NOT NULL,
    expected_size       BIGINT NOT NULL CHECK (expected_size >= 0),
    mime_type           TEXT NOT NULL,
    base_revision_id    UUID,
    status              TEXT NOT NULL CHECK (status IN ('pending','committed','aborted')),
    actor               TEXT,
    idempotency_key     TEXT,
    request_fingerprint TEXT NOT NULL,
    expires_at          TIMESTAMPTZ NOT NULL,
    result              JSONB,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    finalized_at        TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS upload_requests_idem_idx
    ON holtfs.upload_requests (workspace_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS upload_requests_expiry_idx
    ON holtfs.upload_requests (status, expires_at);

CREATE TABLE IF NOT EXISTS holtfs.object_leases (
    id           UUID PRIMARY KEY,
    workspace_id UUID NOT NULL,
    content_key  TEXT NOT NULL,
    expires_at   TIMESTAMPTZ NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS object_leases_key_expiry_idx
    ON holtfs.object_leases (content_key, expires_at);

CREATE TABLE IF NOT EXISTS holtfs.revision_metadata (
    revision_id       UUID PRIMARY KEY REFERENCES holtfs.revisions(id) ON DELETE RESTRICT,
    integrity_status  TEXT NOT NULL CHECK (integrity_status IN ('verified','declared')),
    content_ownership TEXT NOT NULL CHECK (content_ownership IN ('managed','borrowed')),
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS revision_metadata_integrity_idx
    ON holtfs.revision_metadata (integrity_status);
CREATE INDEX IF NOT EXISTS revision_metadata_ownership_idx
    ON holtfs.revision_metadata (content_ownership);

INSERT INTO holtfs.revision_metadata (revision_id, integrity_status, content_ownership)
SELECT id, 'verified', 'managed' FROM holtfs.revisions
ON CONFLICT (revision_id) DO NOTHING;

INSERT INTO holtfs.schema_migrations (version, applied_at, checksum)
VALUES (2, now(), '$CHECKSUM$')
ON CONFLICT (version) DO NOTHING;
```

## 3. 规范 DDL：SQLite

```sql
-- HoltFS schema contract v2 — SQLite dialect
-- Requires contract v1. Idempotent and safe to resume.

CREATE TABLE IF NOT EXISTS holtfs_staging_sessions (
    id                  TEXT PRIMARY KEY,
    workspace_id        TEXT NOT NULL,
    status              TEXT NOT NULL CHECK (status IN ('open','committed','aborted')),
    actor               TEXT,
    idempotency_key     TEXT,
    request_fingerprint TEXT NOT NULL,
    expires_at          TEXT NOT NULL,
    result              TEXT,
    created_at          TEXT NOT NULL,
    finalized_at        TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS staging_sessions_idem_idx
    ON holtfs_staging_sessions (workspace_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS staging_sessions_expiry_idx
    ON holtfs_staging_sessions (status, expires_at);

CREATE TABLE IF NOT EXISTS holtfs_staged_ops (
    op_id               TEXT PRIMARY KEY,
    session_id          TEXT NOT NULL REFERENCES holtfs_staging_sessions(id) ON DELETE RESTRICT,
    ordinal             INTEGER NOT NULL CHECK (ordinal >= 0),
    op                  TEXT NOT NULL CHECK (op IN ('write','mkdir','move','delete','restore')),
    payload             TEXT NOT NULL,
    content_key         TEXT,
    request_fingerprint TEXT NOT NULL,
    created_at          TEXT NOT NULL,
    UNIQUE (session_id, ordinal)
);
CREATE INDEX IF NOT EXISTS staged_ops_session_idx
    ON holtfs_staged_ops (session_id, ordinal);
CREATE INDEX IF NOT EXISTS staged_ops_content_idx
    ON holtfs_staged_ops (content_key) WHERE content_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS holtfs_upload_requests (
    id                  TEXT PRIMARY KEY,
    workspace_id        TEXT NOT NULL,
    path                TEXT NOT NULL,
    staging_key         TEXT NOT NULL UNIQUE,
    expected_hash       TEXT NOT NULL,
    expected_size       INTEGER NOT NULL CHECK (expected_size >= 0),
    mime_type           TEXT NOT NULL,
    base_revision_id    TEXT,
    status              TEXT NOT NULL CHECK (status IN ('pending','committed','aborted')),
    actor               TEXT,
    idempotency_key     TEXT,
    request_fingerprint TEXT NOT NULL,
    expires_at          TEXT NOT NULL,
    result              TEXT,
    created_at          TEXT NOT NULL,
    finalized_at        TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS upload_requests_idem_idx
    ON holtfs_upload_requests (workspace_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS upload_requests_expiry_idx
    ON holtfs_upload_requests (status, expires_at);

CREATE TABLE IF NOT EXISTS holtfs_object_leases (
    id           TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    content_key  TEXT NOT NULL,
    expires_at   TEXT NOT NULL,
    created_at   TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS object_leases_key_expiry_idx
    ON holtfs_object_leases (content_key, expires_at);

CREATE TABLE IF NOT EXISTS holtfs_revision_metadata (
    revision_id       TEXT PRIMARY KEY REFERENCES holtfs_revisions(id) ON DELETE RESTRICT,
    integrity_status  TEXT NOT NULL CHECK (integrity_status IN ('verified','declared')),
    content_ownership TEXT NOT NULL CHECK (content_ownership IN ('managed','borrowed')),
    created_at        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS revision_metadata_integrity_idx
    ON holtfs_revision_metadata (integrity_status);
CREATE INDEX IF NOT EXISTS revision_metadata_ownership_idx
    ON holtfs_revision_metadata (content_ownership);

INSERT OR IGNORE INTO holtfs_revision_metadata
    (revision_id, integrity_status, content_ownership, created_at)
SELECT id, 'verified', 'managed', strftime('%Y-%m-%dT%H:%M:%fZ','now')
FROM holtfs_revisions;

INSERT OR IGNORE INTO holtfs_schema_migrations (version, applied_at, checksum)
VALUES (2, strftime('%Y-%m-%dT%H:%M:%fZ','now'), '$CHECKSUM$');
```

## 4. 状态转换与事务边界

### 4.1 Staging session

`begin_staging` 只插入 session；`append_staged` 在 session 行锁/SQLite `BEGIN IMMEDIATE` 下分配 ordinal 并插入 op。`commit_staged` 必须锁住 session 与 workspace tree，逐条应用 op，并在同一事务内写 per-op log、commit marker、session result 和 `status='committed'`。任一 CAS、路径或配额错误回滚整个事务，session 保持 open，便于调用方修正或 abort。

### 4.2 Upload request

申请时先插入 pending row，再返回 `staging/<workspace>/<upload-id>` 的 presigned PUT。finalize 在对象层完成逐字节 hash/size 验证和内容寻址 copy，在一个 DB 事务内创建/更新 node+revision、写 op log、写 result 并转 committed。删除 staging object 是提交后的幂等清理；失败不回滚已提交 DB 状态，由 GC 收敛。

### 4.3 Object GC

GC 只扫描 `content/` 与 `staging/`；从不枚举或删除 borrowed adopt key。候选对象必须同时满足：last_modified 早于 grace cutoff；不被 committed revision、未过期 open staged op、未过期 pending upload 或未过期 object lease 引用。引用查询按固定小批次参数化绑定；删除失败逐项记录并继续，不静默吞掉。

## 5. 版本规则

- `SCHEMA_VERSION = 2`。
- empty → v2 与 v1 → v2 都必须可执行；中断后重跑不得报重复对象。
- `verify()` 必须核对五张新增表的全部列、上述索引、既有 revision 的 metadata 回填，以及 migration checksum。
- runtime 仍只读 `SELECT max(version)` 并要求 `>= 2`；DDL 仍只允许 `holtfs-schema` 执行。
