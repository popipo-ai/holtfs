# P1 实施计划 —— core + db + storage 最小可用 API

Status: draft · Owner: holtfs 团队 · Last updated: 2026-08-15
Depends on: [0001-holtfs-design](./0001-holtfs-design.md)（anchor）、[schema/0001-contract](../schema/0001-contract.md)（契约 v1）、[ADR-0001~0004](../../docs/adr/README.md)、[spike-external-transaction-handle](../../docs/research/spike-external-transaction-handle.md)

## 0. Readiness assessment

已就绪：anchor spec、schema 契约 v1（PG17.6 实测通过）、四个 P0 spike（brush-parser/just-bash/object_store/SQLite NULLS 全 GO/PASS）、ADR-0001~0004、仓库骨架（7 crate 可编译、CI 绿）。

P1 开工前无阻塞项。明确不在 P1：shell 层（P3）、s3 adapter（P2）、SDK（P4）、`holtfs sh`/doctor（P2）、`OpCtx.tx` 外部事务句柄（API 形状先定、实现可 P1 末或 P2 初）、staging 两阶段提交（P2 与 s3 同期）、浏览器直传/存量 adopt（P2）。

## 1. 为什么按依赖序而非功能序

两个例子：

- **`FsError` 必须先于一切**：它是三层 API 的公共契约（§8 结构化错误是差异化要点），若在 adapter 写完后再设计，所有 adapter 的错误映射要返工。
- **`holtfs-schema` 必须先于 `holtfs-db`**：契约测试要在真实建好的表上跑；schema crate 提供 provisioning，db crate 假设表已存在（§5 分层）。反过来写则 db 测试没有表可用。

## 2. 预估工作量

单人 2.5–3 周。P1.1–P1.4 可与 P1.5 部分并行（schema/db 与 storage 无依赖）。

## 3. Phase 1.0 — 公共类型与错误体系（地基，无依赖）

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.0.1 | 核心类型：`Node`/`NodeKind`/`Revision`/`Storage`/`OpEntry`/`OpKind`、`Actor`/`OpCtx`（含 `tx: Option<&mut (dyn Any+Send)>`，形状按 spike-external-transaction-handle 决策 1） | `holtfs-core/src/types.rs` | 0.5d |
| 1.0.2 | `FsError` 结构化错误枚举：code/message/hint/path/constraint/retryable；serde 序列化为单行 JSON（供 L2 stderr）；`thiserror` 实现 | `holtfs-core/src/error.rs` | 1d |
| 1.0.3 | 路径解析与规范化：clamp 语义（`..` 越根截断，同 spike-just-bash 契约）、null byte 拒绝、name 校验（契约 §3.2 CHECK 的应用层对应） | `holtfs-core/src/path.rs` | 1d |
| 1.0.4 | `FsConfig`/`DbConfig`/`StorageConfig`/`Limits`（配额结构先行，字段按设计文档 §10） | `holtfs-core/src/config.rs` | 0.5d |

**Exit gate**：`cargo test -p holtfs-core` 覆盖路径解析的边界用例（越根 clamp、null byte、斜杠/`.`/`..` 拒绝、255 长度上限）；`FsError` 序列化为单行 JSON 的形状钉死（serde_json 快照测试）。

## 4. Phase 1.1 — schema crate（迁移落地）

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.1.1 | 双方言 DDL 文件内嵌（`migrations/postgres/0001_init.sql`、`migrations/sqlite/0001_init.sql`），与契约 v1 逐字一致 | `holtfs-schema/migrations/` | 0.5d |
| 1.1.2 | `SCHEMA_VERSION = 1`；`migrate()`/`status()`/`verify()` API（幂等、`--dry-run` 语义在 CLI 层）；`schema_migrations` 记账 + checksum | `holtfs-schema/src/lib.rs` | 1d |
| 1.1.3 | 契约测试：在 sqlite（内存）与 pg（testcontainers 或本地 54399）各跑一遍 migrate + verify | `holtfs-schema/tests/` | 0.5d |

**Exit gate**：对空库 migrate 两次幂等；verify 检出人为 drift（手改一列后 verify 报不匹配）；PG 侧跑过契约 §3.2 的全部行为断言（唯一性/CHECK/软删重建）。

## 5. Phase 1.2 — DbAdapter trait + SQLite 实现（先拿快反馈）

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.2.1 | `DbAdapter` trait 定稿（§7 形状 + `OpCtx<'_>`）；object-safety 编译期断言测试（AGENTS.md 规则 8） | `holtfs-db/src/adapter.rs` | 1d |
| 1.2.2 | SQLite 实现：resolve_path（逐段）/get_node/list_children/read_current/create_node/write_revision（CAS）/move_node/soft_delete/restore/find（recursive CTE）/grep（ILIKE）/append_op/query_ops | `holtfs-db/src/sqlite.rs` | 2d |
| 1.2.3 | SQLite 行为测试：含 spike-sqlite-unique-nulls 的 10 断言固化（唯一性/软删重建/竞态恰一胜）+ 路径解析全边界 | `holtfs-db/tests/sqlite.rs` | 1d |

**Exit gate**：sqlite 后端过全部契约测试（见 1.5 的套件）；`Arc<dyn DbAdapter>` 编译期断言在 CI 绿。

## 6. Phase 1.3 — PostgreSQL 实现

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.3.1 | PG 实现（同 SQLite 接口面）；`NULLS NOT DISTINCT` 唯一索引；grep 用 ILIKE（pg_trgm 可选加速留 P2） | `holtfs-db/src/postgres.rs` | 2d |
| 1.3.2 | PG 行为测试（testcontainers 或本地 54399 实例，CI 用 service container） | `holtfs-db/tests/postgres.rs` | 1d |
| 1.3.3 | 方言不匹配错误映射：`dialect_mismatch` 结构化错误（spike 决策 4） | `holtfs-db/src/error.rs` | 0.5d |

**Exit gate**：pg 后端过与 sqlite 完全相同的契约测试套件（同一套参数化用例跑两后端）。

## 7. Phase 1.4 — StorageAdapter + memory/local-fs

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.4.1 | `StorageAdapter` trait 定稿（§7 形状，含 presign_get/presign_put/list） | `holtfs-storage/src/adapter.rs` | 0.5d |
| 1.4.2 | memory 实现（测试用）+ local-fs 实现（开发用）；presign 对 local-fs 返回 `file://` 或结构化 `unsupported` 并文档化 | `holtfs-storage/src/{memory,local}.rs` | 1d |
| 1.4.3 | staging→finalize 写一致性流程（先传 staging key → 同事务写 revision → 后台 finalize）+ 孤儿 sweeper 骨架（s3 后端在 P2 接入） | `holtfs-storage/src/staging.rs` | 1d |

**Exit gate**：memory/local 后端过 storage 契约测试（put/get/range/list/presign 行为一致或显式 unsupported）。

## 8. Phase 1.5 — L0 ops + L1 语义接口 + op log

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.5.1 | L0 ops：组合 DbAdapter+StorageAdapter 的原语操作（resolve/create/write/move/delete/restore + inline/external 分流 + inline 阈值） | `holtfs-core/src/ops.rs` | 2d |
| 1.5.2 | L1 `WorkspaceFs` 语义接口（§8 全方法签名，含 `with_tx` 门面的类型形状——事务贯穿实现可留 stub 标记 P2，但形状必须现在对） | `holtfs-core/src/fs.rs` | 2d |
| 1.5.3 | op log 写入（每写操作一条，含 actor/幂等键/from-to revision）；幂等键冲突返回首次结果 | `holtfs-core/src/oplog.rs` | 1d |
| 1.5.4 | CAS 冲突检测（base_revision_id 比较，冲突返回结构化 `conflict` 错误） | `holtfs-core/src/ops.rs` | 0.5d |

**Exit gate**：L1 端到端——mkdir→write(inline)→read→write(external 经 memory storage)→read_url→grep→mv→rm→restore→undo 全链路在 sqlite+memory 组合下通过；op_log 每步各一条且 actor 正确；重复 idempotency_key 返回首次结果。

## 9. Phase 1.6 — 契约测试矩阵 + CI 接线

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.6.1 | adapter 契约测试套件：行为用例参数化，跑遍 db{sqlite,pg} × storage{memory,local} 全组合 | `crates/*/tests/contract.rs` | 1.5d |
| 1.6.2 | CI 接入：ci.yml 加 pg service container，契约矩阵进 CI | `.github/workflows/ci.yml` | 0.5d |

**Exit gate**：CI 全矩阵绿；AGENTS.md 规则 5（adapter 改动必跑全矩阵）可执行。

## 10. P1 完成定义（Definition of Done）

1. 上述全部 exit gate 通过，CI 绿（含 pg service）
2. `cargo doc` 无警告；每个公开 API 有 `///` 文档
3. 独立 review subagent 按 impl skill §7 过一遍，P0/P1 问题修复完毕
4. `specs/feat/0001-holtfs-design.md` 的 §12 P1 行勾掉；本文件 Status 转 `Implemented`

## Cross-references

- ← Depends on: [0001-holtfs-design](./0001-holtfs-design.md)、[schema/0001-contract](../schema/0001-contract.md)、[ADR-0001~0004](../../docs/adr/README.md)
- ↔ Related research: [spike-external-transaction-handle](../../docs/research/spike-external-transaction-handle.md)（OpCtx.tx 形状）、[spike-sqlite-unique-nulls](../../docs/research/spike-sqlite-unique-nulls.md)（唯一性测试用例）
