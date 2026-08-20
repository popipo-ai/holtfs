# P2 实施计划 —— staging、直传/adopt、孤儿 GC、facade 与 CLI

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-08-20

## 0. Readiness assessment

P0/P1 已关闭并通过 PostgreSQL 17 + MinIO 六组合约矩阵。P2 的主要设计风险不是 CRUD，而是四个跨系统窗口：多 op 提交前的可见性、直传对象与 DB finalize、服务端对象写与 metadata commit、GC 与在途写。schema v1 只有 revision status，没有 session 分组、新路径占位或非内容 op 表示，不能安全承载完整 staging；因此 P2 先落 additive schema v2，再实现状态机。

当前依赖核验（2026-08-20）：`object_store 0.14.1` 已提供 async `head` / `copy` 与流式 `GetResult`；`config 0.15.25` 支持 YAML + Environment 分层；`clap 4.6.x` derive API 是当前 v4 线。新增依赖必须显式 feature、锁文件评审并过 cargo-deny/audit。

## 1. 规范修订与依赖顺序

调用/依赖方向保持 `CLI/shell → facade → core → port`，具体 adapter 在 facade 装配。P2 按以下顺序实施：

1. 领域状态与 schema v2；
2. StorageAdapter 流式对象机制；
3. DbAdapter staging/upload/lease 机制；
4. core L0/L1 编排与配额；
5. facade open/config；
6. CLI migrate/doctor/demo；
7. 全矩阵与可用性验证。

`holtfs sh` 依赖 P3 的 `CommandRegistry` 与受限执行器，不能在 P2 伪造占位实现；phase 表修订为 P2 交付 CLI 基础、migrate/doctor/demo，P3 同时交付 shell L2 与 `sh`。

## 2. Phase 2.0 — schema v2 与领域类型

| # | Deliverable | Lands in |
|---|---|---|
| 2.0.1 ✅ | 双方言 v2 migration + checksum + `SCHEMA_VERSION=2`；empty→v2、v1→v2、重跑、drift 验证 | `specs/schema/0002-staging-contract.md`、`holtfs-schema` |
| 2.0.2 ✅ | staging 类型：`StagingStatus`、`StagingSessionInfo`、`StagedOp`、`StagedOpRecord`、`StagedCommit`/result；公开类型 serde + `Debug` + `#[non_exhaustive]` | `holtfs-core/src/types.rs` |
| 2.0.3 ✅ | upload/adopt/GC 类型：`UploadRequest`/`UploadTicket`/status、`IntegrityStatus`、`ContentOwnership`、`AdoptMode`、`ObjectInfo`、`ObjectLease`、`GcOptions`/`GcReport` | `holtfs-core` |
| 2.0.4 ✅ | `Revision`/`NewRevision` 显式携带 integrity + ownership；v1 行缺 metadata 时只在兼容读取中映射为 verified+managed | `holtfs-core`、`holtfs-db` |

Exit gate：非法状态/转换在构造边界被拒绝；`StagedOp` JSON roundtrip/property tests 通过；所有新增 DB 表只在 `holtfs-schema` 的 DDL 中出现。

## 3. Phase 2.1 — StorageAdapter 流式机制

| # | Deliverable | Lands in |
|---|---|---|
| 2.1.1 ✅ | 新增 object-safe `head`、owned byte stream、object-info stream、`copy`；保留 `get/list` 为有界 convenience API，不在 GC 中 collect 全 bucket | `holtfs-core::ports` |
| 2.1.2 ✅ | memory/local/s3 三实现统一 key、size、last_modified、not-found 与 copy 语义；local 继续拒绝 symlink 逃逸 | `holtfs-storage` |
| 2.1.3 ✅ | 浏览器 finalize 的 SHA-256 流式校验 helper：checked size 累加，超过 `max_file_size` 立即失败 | `holtfs-core::ops` |

Exit gate：三后端跑同一 head/copy/stream/list-stream 契约；S3 在 MinIO 上验证服务端 copy；任何公开读取聚合都受 size limit 约束。

## 4. Phase 2.2 — DbAdapter 状态机

`DbAdapter` 继续 object-safe，新增方法只接受具体领域类型，不引入泛型 executor/closure：

- begin/get/append/commit/abort/expire staging；
- create/get/commit/abort/expire upload；
- acquire/release object lease；
- 对一批候选 key 返回被 DB 状态保护的 key；
- 严格节点配额检查在 workspace tree lock 内执行。

| # | Deliverable | Lands in |
|---|---|---|
| 2.2.1 ✅ | SQLite 状态机：`BEGIN IMMEDIATE` 锁 session/workspace；commit 逐 ordinal 复用 P1 写机制的 savepoint，任一失败全回滚 | `holtfs-db/src/sqlite.rs` |
| 2.2.2 ✅ | PostgreSQL 状态机：session row `FOR UPDATE` + workspace advisory lock；与 SQLite 同一转换/错误/重放语义 | `holtfs-db/src/postgres.rs` |
| 2.2.3 ✅ | commit 每个 staged op 使用稳定内部幂等键并写原操作 log；末尾追加一条 `commit` marker。abort/expiry 记录在 session/upload 自身，不伪造文件 op | `holtfs-db` |
| 2.2.4 ✅ | upload finalize 与 upload status/result 在同一 DB 事务；并发 finalize 恰一执行、其余返回首次结果 | `holtfs-db` |
| 2.2.5 ✅ | 候选 key 引用查询覆盖 committed revision、未过期 open staged op、未过期 pending upload、未过期 lease；全部参数化绑定、固定批大小 | `holtfs-db` |

Exit gate：staged 新节点在 commit 前不可见；多 op 中任一 CAS/路径/配额失败时 nodes/revisions/op_log 零部分提交且 session 仍 open；commit/abort/finalize 幂等；双方言共用同一行为测试函数。

## 5. Phase 2.3 — L0/L1 staging、直传、adopt 与 GC ✅

### 5.1 StagingSession ✅

`WorkspaceFs::stage(ttl, idempotency_key)` 创建持久 session；返回的 `StagingSession` 提供 `write/edit/mkdir/move/remove/restore`、`commit`、`abort`。每个追加 op 带稳定 `op_id`；edit 在追加时读取当前正文并把当前 revision 钉成 CAS base。external 内容先取得 object lease，再写 `content/<sha256>`，append 成功后释放 lease；失败租约自然过期。

### 5.2 Browser upload ✅

`request_upload(path, expected_sha256, expected_size, mime, ttl, opts)` 先写 pending request，再返回 presigned PUT ticket。`finalize_upload(id)` 流式重算 hash/size，copy 到 `content/<sha256>`，在 lease 保护下提交 DB，随后尽力删除 staging key；清理失败由 GC 收敛，不能把已提交结果改报失败。memory/local 返回结构化 `unsupported`。

### 5.3 Adopt ✅

`adopt(path, key, mode, opts)` 只登记 borrowed external revision，不搬字节，且拒绝 `content/`、`staging/` 保留前缀：

- `Verify`：流式计算 hash/size，`integrity=verified`；
- `Declare { sha256, size }`：HEAD 必须匹配 size，hash 明确标记 `integrity=declared`。

两种模式都做 CAS、幂等与 op log；borrowed key 永不进入 HoltFS GC 删除候选。

### 5.4 GC ✅

`gc_orphans(options)` 流式扫描两个保留前缀，先按 last_modified + grace 筛选，再分批问 DB 引用，最后逐项删除。失败记录进 report 并继续。`orphan_grace` 必须大于 `operation_timeout`；所有对象写在 lease 或 pending/upload/staged DB 记录保护下。

Exit gate ✅：L1 happy/error path 齐全；hash/size mismatch 不提交 revision；adopt 不复制且读回正常；GC 不删除任何引用/lease/borrowed/in-flight 对象，只删除超过 grace 的真实孤儿。

## 6. Phase 2.4 — limits、facade open 与配置 ✅

| # | Deliverable | Lands in |
|---|---|---|
| 2.4.1 ✅ | `Limits` 增加 operation timeout、staging/upload TTL、orphan grace、GC batch；构造时验证非零及 grace > timeout | `holtfs-core::config` |
| 2.4.2 ✅ | `max_file_size` 覆盖 write/stage/upload/adopt；`max_nodes_per_workspace` 在 adapter tree lock 内严格检查；find/grep 在 SQL limit + Tokio timeout 双层限制 | core + db |
| 2.4.3 ✅ | facade `open(config, workspace, actor)` 只读 ensure schema v2 后装配 adapter；显式 `open_with_migration` 只在 migrate feature 下可用；移除旧的半组合签名 | `crates/facade` |
| 2.4.4 ✅ | YAML 文件 + `HOLTFS_*` env + CLI flag 三层配置，优先级 flag > env > YAML；代码构造仍直接使用 `FsConfig` builder；Debug/错误不泄露 secret | `holtfs-cli` |

Exit gate ✅：open 对 v1 返回 `schema_version_too_old` 且不执行 DDL；migration convenience 升到 v2；配置优先级与 secret redaction 有测试；全部超限返回 `quota_exceeded`/结构化错误。

## 7. Phase 2.5 — CLI migrate、doctor、demo ✅

| # | Deliverable | Lands in |
|---|---|---|
| 2.5.1 ✅ | `holtfs migrate up|status [--dry-run]`：PG/SQLite、可配 schema；dry-run 只输出版本/checksum/SQL，不连接执行 DDL | `holtfs-cli` + `holtfs-schema::plan` |
| 2.5.2 ✅ | `doctor`：DB 连通、PG≥15、schema conformance、trgm 提示、超额表权限告警；storage put/get/head/list/copy/delete + S3 presign PUT/GET 真请求；orphan 只扫描不删除 | `holtfs-cli` |
| 2.5.3 ✅ | `demo`：SQLite shared-memory + memory storage 零依赖完成 mkdir→write→read→grep→move→remove→restore→undo，并输出稳定摘要 | `holtfs-cli` |
| 2.5.4 ✅ | human 与 `--json` 输出；顶层错误转稳定退出码并可选单行结构化 JSON，连接串/secret/底层 SQL 不回显 | `holtfs-cli` |

Exit gate ✅：CLI parser/help 快照、SQLite migrate/status/dry-run、零依赖 demo 全通过；doctor 在真实 PG17+MinIO 通过，并能识别 schema drift、错误 bucket、hash mismatch 与超额权限 warning。

## 8. Phase 2.6 — 合约矩阵、可用性与文档 ✅

1. ✅ 现有 db{sqlite,pg} × storage{memory,local,s3} 六组合全部加入 staging/adopt/GC 行为；浏览器 presign 流程只在 s3 成功，其他后端断言 structured unsupported。
2. ✅ 增加 SQLite 与 PostgreSQL v1→v2 upgrade fixture，证明既有节点/revision/op log 可读且 metadata 回填正确。
3. ✅ README 状态更新为 P2；anchor P2 行勾选；本 spec 转 Implemented。
4. ✅ Rust 门禁：build/test/nightly fmt/clippy strict/doc/audit/deny/typos + Docker full matrix。
5. ✅ 代表可用性流程：CLI migrate→doctor→demo；Rust API multi-file atomic commit；真实 presigned PUT→finalize→read；adopt→read；制造过期孤儿→dry-run/report→delete。

## 9. Definition of Done

- schema v2、状态机、直传、adopt、GC、facade/config、migrate/doctor/demo 全部实现，无占位命令；
- commit 前零可见、失败零部分提交、重试返回首次结果；
- 不引入业务表访问、同步阻塞、adapter DDL、泛型 trait 方法或保留前缀外删除；
- 全矩阵与 CLI 真实端点验证绿；anchor/spec/index/README 与实现一致；
- 完成统一 code review，修复所有 P0/P1 回归与 P2 问题后提交。

## Cross-references

- ← [`0001-holtfs-design`](./0001-holtfs-design.md)
- ← [`0002-p1-core-impl-plan`](./0002-p1-core-impl-plan.md)
- ↔ [`schema/0002-staging-contract`](../schema/0002-staging-contract.md)
- ↔ [ADR-0002](../../docs/adr/0002-direct-use-not-sync.md)、[ADR-0007](../../docs/adr/0007-db-authority-external-bytes.md)、[ADR-0008](../../docs/adr/0008-schema-contract-migration-ownership.md)
