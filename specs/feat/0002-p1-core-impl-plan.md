# P1 实施计划 —— core + db + storage 最小可用 API

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-08-20
Depends on: [0001-holtfs-design](./0001-holtfs-design.md)（anchor）、[schema/0001-contract](../schema/0001-contract.md)（契约 v1）、[ADR-0001~0004](../../docs/adr/README.md)、[spike-external-transaction-handle](../../docs/research/spike-external-transaction-handle.md)

## 0. Readiness assessment

已就绪：anchor spec、schema 契约 v1（双方言 DDL 完整且经真实 PG 17.6 + SQLite 双端实测通过）、四个 P0 spike（brush-parser/just-bash/object_store/SQLite NULLS 全 GO/PASS）、ADR-0001~0004（全部 Accepted）、仓库骨架（7 crate 可编译、CI 绿）。

P1 开工前无阻塞项。明确不在 P1：shell 层（P3）、SDK（P4）、`holtfs sh`/doctor（P2）、浏览器直传 staging 流程/存量 adopt（P2）、孤儿 sweeper（P2）、staging 两阶段提交的 DB 状态机（P2）。**P1 含最小 s3 adapter**（见 1.4，AGENTS.md 规则 5 的契约矩阵要求）。

**评审修订记录（2026-08-15）**：本计划经一轮 Codex review，9 条意见全部采纳并消化——依赖方向闭合（1.0.1）、路径零容忍（1.0.3）、契约双写完整（契约文档已补全双方言 DDL）、grep 双方言语义（1.2.2）、presign 能力门控（1.4.2）、写一致性改 hash 先行（1.4.3）、with_tx 完整实现（1.5.2）、幂等/CAS/日志同事务（1.5.3）、契约矩阵纳入 s3（1.6.1）。

**实施验证记录（2026-08-20）**：P1 统一实现评审完成，发现的问题均已修复；`make test-contract` 已在真实 PostgreSQL 17 + MinIO testcontainers 上跑通 db{sqlite,pg} × storage{memory,local,s3} 全部 6 组合，Phase 1.6 exit gate 关闭。

## 1. 为什么按依赖序而非功能序

两个例子：

- **`FsError` 必须先于一切**：它是三层 API 的公共契约（§8 结构化错误是差异化要点），若在 adapter 写完后再设计，所有 adapter 的错误映射要返工。
- **`holtfs-schema` 必须先于 `holtfs-db`**：契约测试要在真实建好的表上跑；schema crate 提供 provisioning，db crate 假设表已存在（§5 分层）。反过来写则 db 测试没有表可用。

## 2. 预估工作量

单人 3–3.5 周（含 s3 最小 adapter 与 with_tx 完整实现，较初版上调 0.5 周）。P1.1–P1.4 可与 P1.5 部分并行（schema/db 与 storage 无依赖）。

## 3. Phase 1.0 — 公共类型、port trait 与错误体系（地基，无依赖）

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.0.1 | 核心领域类型：`Node`/`NodeKind`/`Revision`/`Storage`/`OpEntry`/`OpKind`、`Actor`/`OpCtx`（写上下文）/`DbReadCtx`（事务内读上下文），二者的 `tx` 均为 `Option<&mut (dyn Any+Send)>`，形状按 spike-external-transaction-handle 决策 1。**`DbAdapter`/`StorageAdapter` 作为 port trait 定义在 core**——依赖方向 `db/storage → core ← shell`，core 不依赖任何 adapter crate，装配在 facade。无依赖环 | `holtfs-core/src/types.rs`、`holtfs-core/src/ports.rs` | 1d |
| 1.0.2 | `FsError` 结构化错误枚举：code/message/hint/path/constraint/retryable；serde 序列化为单行 JSON（供 L2 stderr）；`thiserror` 实现；错误码全集含 `dialect_mismatch`（spike 决策 4）、`idempotency_conflict`、`unsupported`、`conflict` | `holtfs-core/src/error.rs` | 1d |
| 1.0.3 | `WorkspacePath` 验证型 newtype（见下「路径边界」） | `holtfs-core/src/path.rs` | 1d |
| 1.0.4 | `FsConfig`/`DbConfig`/`StorageConfig`/`Limits`（配额结构先行，字段按设计文档 §10） | `holtfs-core/src/config.rs` | 0.5d |

**路径边界（评审修订后定案）**：core 的解析边界是**拒绝**而非 clamp——`WorkspacePath::new()` 拒绝空段、`.`、`..`、NUL、绝对路径之外的相对形态，以及契约 §3.2 的全部 name 约束；通过验证的值才让类型系统放行（解析即验证，AGENTS.md「reject, don't sanitize」）。**clamp（`..` 越根截断）不是 core 的行为**——它是 just-bash `IFileSystem` 契约要求的语义，只在 sdk-node 的适配层实现（P4），适配层 clamp 之后交给 core 的永远是已规整路径。两层语义不混淆。

**Exit gate**：`cargo test -p holtfs-core` 覆盖路径边界的拒绝用例（`..` 任意位置拒绝、null byte 拒绝、斜杠/`.`/`..`/空段拒绝、255 长度上限、合法路径放行）；`FsError` 单行 JSON 序列化形状钉死（serde_json 快照测试）；`Arc<dyn DbAdapter>`/`Arc<dyn StorageAdapter>` 编译期断言（AGENTS.md 规则 8）。

## 4. Phase 1.1 — schema crate（迁移落地）

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.1.1 | 双方言 DDL 文件内嵌（`migrations/postgres/0001_init.sql`、`migrations/sqlite/0001_init.sql`），与契约 v1 逐字一致（契约已双方言完整列出，唯一事实源无歧义） | `holtfs-schema/migrations/` | 0.5d |
| 1.1.2 | `SCHEMA_VERSION = 1`；`migrate()`/`status()`/`verify()`/只读 `ensure_schema()` API（幂等、`--dry-run` 语义在 CLI 层）；`schema_migrations` 记账 + checksum；`verify()` 同时核对真实列类型、必要索引与 PG 当前 revision FK，不能只相信记账行 | `holtfs-schema/src/lib.rs` | 1d |
| 1.1.3 | 契约测试：在 sqlite（内存）与 pg（testcontainers）各跑一遍 migrate + verify | `holtfs-schema/src/lib.rs`（SQLite 快测）、`crates/facade/tests/contract_matrix.rs`（PG） | 0.5d |

**Exit gate**：对空库 migrate 两次幂等；verify 检出人为 drift（手改一列后 verify 报不匹配）；PG 侧跑过契约 §3.2 的全部行为断言（唯一性/CHECK/软删重建）。

## 5. Phase 1.2 — DbAdapter SQLite 实现（先拿快反馈）

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.2.1 | `DbAdapter` port trait（在 core，1.0.1）的 SQLite 实现：resolve_path（逐段）/get_node/list_children/read_current/create_node/write_revision（CAS）/move_node/soft_delete/restore/find（recursive CTE）/grep/query_ops；op log 仅由写方法在内部同事务追加，不暴露独立 append API | `holtfs-db/src/sqlite.rs` | 2d |
| 1.2.2 | grep 双方言一致语义实现：**大小写敏感子串匹配**（SQLite `instr(content_text, ?) > 0`，PG `position(? in content_text) > 0`）；`-i` 走 `LOWER()` 双侧；pattern 一律参数化绑定；无正则无 LIKE 通配符（无转义无 ReDoS 面）。语义的规范表述见 anchor spec §7 | `holtfs-db/src/sqlite.rs` | （并入 1.2.1） |
| 1.2.3 | **写方法的单事务原子性**：create_node/write_revision/move_node/soft_delete/restore 在同一个 DB 事务内完成「并发幂等键串行化 → 指纹检查（同键同指纹→返回首次结果快照；同键不同指纹→`idempotency_conflict`）→ 数据变更 → op log 写入」。树结构变更按 workspace 串行化（SQLite `BEGIN IMMEDIATE`；PG transaction advisory lock），避免父节点校验与递归删除交错产生存活孤儿。递归恢复只处理与根节点同一删除批次的后代，不复活此前独立删除的节点。加入宿主事务时每个 op 使用嵌套 savepoint，失败不遗留半成品也不中止外层事务；core 不在操作后补写日志 | `holtfs-db/src/sqlite.rs` | （并入 1.2.1） |
| 1.2.4 | SQLite 行为测试：含 spike-sqlite-unique-nulls 的 10 断言固化（唯一性/软删重建/竞态恰一胜）+ 路径解析全边界 + 幂等冲突用例 | `holtfs-db/tests/sqlite.rs` | 1d |

**Exit gate**：sqlite 后端过全部契约测试（见 1.6 的套件）；`Arc<dyn DbAdapter>` 编译期断言在 CI 绿。

## 6. Phase 1.3 — PostgreSQL 实现

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.3.1 | PG 实现（同 SQLite 接口面）；`NULLS NOT DISTINCT` 唯一索引；grep 用 `position()`（pg_trgm 可选加速留 P2） | `holtfs-db/src/postgres.rs` | 2d |
| 1.3.2 | PG 行为测试纳入统一契约矩阵，由固定 PostgreSQL 17 镜像的 testcontainer 提供真实实例 | `crates/facade/tests/contract_matrix.rs` | 1d |
| 1.3.3 | 方言不匹配错误映射：`dialect_mismatch` 结构化错误（spike 决策 4），消息带期望与实际方言名 | `holtfs-db/src/error.rs` | 0.5d |

**Exit gate**：pg 后端过与 sqlite 完全相同的契约测试套件（同一套参数化用例跑两后端）。

## 7. Phase 1.4 — StorageAdapter memory/local-fs/**s3（最小）**

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.4.1 | `StorageAdapter` port trait（在 core，1.0.1）+ `StorageCaps` 能力声明（`presign_get`/`presign_put`/`range_read`/`list`）；三后端统一逻辑 key 语法和 `list` 返回值（S3 配置前缀不外泄） | `holtfs-core/src/ports.rs` | 0.5d |
| 1.4.2 | memory 实现（测试用）+ local-fs 实现（开发用）。两者 `capabilities()` 均返回 `presign_*=false`，presign 方法返回结构化 `unsupported`——**不返回 `file://` 伪装 URL**（暴露宿主路径且绕过访问边界）。L1 `read_url` 先查 capability，无能力返回结构化 `unsupported` | `holtfs-storage/src/{memory,local_fs}.rs` | 1d |
| 1.4.3 | **s3 最小实现进 P1**（评审修订）：put/get/range/list/delete + presign_get/presign_put（spike 已验证 object_store 0.12 在 MinIO/Supabase 全通）。浏览器直传 staging 流程、存量 adopt、孤儿 sweeper 仍归 P2 | `holtfs-storage/src/s3.rs` | 1.5d |
| 1.4.4 | **服务端写一致性：hash 先行、直写终态**（评审修订）：先算 sha256，字节写内容寻址终态 key（`content/<sha256>`，对象级原子 put），再在单 DB 事务提交 revision + op log + 幂等占位。**P1 不建 staging→finalize 状态机、不放 sweeper 骨架**——DB 提交失败产生的孤儿对象由 P2 sweeper 回收；不存在「committed revision 指向被移走的暂态 key」的窗口 | `holtfs-core/src/ops.rs`（编排） | 1d |

**Exit gate**：memory/local/s3 三后端过 storage 契约测试（put/get/range/list；presign 在 s3 上实测、在 memory/local 上断言结构化 `unsupported`）；服务端写路径在「DB 提交失败」注入测试下不产生悬空 revision。

## 8. Phase 1.5 — L0 ops + L1 语义接口 + op log + with_tx

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.5.1 | L0 ops：组合 port 的原语操作（resolve/create/write/move/delete/restore + inline/external 分流 + inline 阈值 + hash 先行编排） | `holtfs-core/src/ops.rs` | 2d |
| 1.5.2 | L1 `WorkspaceFs` 语义接口（§8 全方法签名）**含 `with_tx` 完整实现**（评审修订——不留 stub，AGENTS.md 禁占位）：`ScopedFs` 与 `WorkspaceFs` 同形，写经 `OpCtx.tx`、读/路径解析经 `DbReadCtx.tx` 落在同一宿主连接并提供 read-your-writes；spike 的「回滚贯穿 + 自治模式」及失败 op savepoint 场景直接搬进契约测试 | `holtfs-core/src/fs.rs` | 2d |
| 1.5.3 | op log 写入在写 adapter 的单事务内完成（见 1.2.3）；幂等键冲突：同指纹返回首次结果、异指纹 `idempotency_conflict` | `holtfs-db`（各后端） | 1d |
| 1.5.4 | CAS 冲突检测（base_revision_id 比较，冲突返回结构化 `conflict` 错误） | `holtfs-core/src/ops.rs` | 0.5d |

**Exit gate**：L1 端到端——mkdir→write(inline)→read→write(external 经 memory storage)→read_url（s3 上真 URL；memory 上结构化 unsupported）→grep→mv→rm→restore→undo 全链路在 sqlite+memory 组合下通过；op_log 每步各一条且 actor 正确；同键同指纹重放返回首次结果；同键异指纹报 `idempotency_conflict`；`with_tx` 宿主回滚贯穿（HoltFS 写入随宿主 ROLLBACK 消失）。

## 9. Phase 1.6 — 契约测试矩阵 + CI 接线

| # | Deliverable | Lands in | Effort |
|---|---|---|---|
| 1.6.1 | adapter 契约测试套件：同一组 DB、storage 与 L1 行为函数参数化跑遍 **db{sqlite,pg} × storage{memory,local,s3}** 全部 6 组合；固定 PostgreSQL 17 与 MinIO testcontainers，缺少 Docker 时明确失败 | `crates/facade/tests/contract_matrix.rs` | 1.5d |
| 1.6.2 | 自动化与 CI 接入：`make test` 保持 SQLite + memory/local 零依赖快反馈；`make test-contract` 显式执行 Docker 全矩阵；CI 将两者拆为独立 job | `Makefile`、`.github/workflows/ci.yml` | 0.5d |

**Exit gate**：`make test-contract` 与 CI contract-matrix job 全 6 组合绿；AGENTS.md 规则 5（adapter 改动必跑全矩阵）可执行。

## 10. P1 完成定义（Definition of Done）

1. 上述全部 exit gate 通过，CI 绿（含 PostgreSQL 17 + MinIO testcontainers）
2. `cargo doc` 无警告；每个公开 API 有 `///` 文档
3. 独立 review subagent 按 impl skill §7 过一遍，P0/P1 问题修复完毕
4. `specs/feat/0001-holtfs-design.md` 的 §12 P1 行勾掉；本文件 Status 转 `Implemented`

## Cross-references

- ← Depends on: [0001-holtfs-design](./0001-holtfs-design.md)、[schema/0001-contract](../schema/0001-contract.md)、[ADR-0001~0004](../../docs/adr/README.md)
- ↔ Related research: [spike-external-transaction-handle](../../docs/research/spike-external-transaction-handle.md)（OpCtx.tx 形状）、[spike-sqlite-unique-nulls](../../docs/research/spike-sqlite-unique-nulls.md)（唯一性测试用例）、[spike-object-store-presign](../../docs/research/spike-object-store-presign.md)（s3 presign 已验证）
