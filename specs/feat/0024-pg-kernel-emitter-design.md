# 0024-pg-kernel-emitter-design —— PostgreSQL 静态函数内核编译器与零 FFI 薄客户端契约

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-12-09
Depends on: [ADR-0013](../../docs/adr/0013-pg-static-function-kernel.md)、[ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)、[ADR-0012](../../docs/adr/0012-capability-profiles-not-migration-tools.md)、[0001-holtfs-design](./0001-holtfs-design.md)、[0009-agent-output-integrity-design](./0009-agent-output-integrity-design.md)、[0013-savepoint-session-undo-design](./0013-savepoint-session-undo-design.md)、[0014-db-layout-design](./0014-db-layout-design.md)、[0015-native-oss-design](./0015-native-oss-design.md)、[0019-bound-capability-profiles-design](./0019-bound-capability-profiles-design.md)、[schema/0004-layout-control-contract](../schema/0004-layout-control-contract.md)、[schema/0005-current-only-layout-contract](../schema/0005-current-only-layout-contract.md)
Evidence: [`docs/research/spike-pg-kernel-emitter.md`](../../docs/research/spike-pg-kernel-emitter.md)（PG 17.12 + Supabase `pg_tle 1.4.0` 实测 `GO-with-amendments`）

---

## 0. TL;DR

- 新增 Rust 编译模块 **`PgKernelEmitter`**（复用 `ContractDescriptor`、`ValidatedLayout` 与既有 SQL 投影/列 usage 机制），将 `managed`、`bound-full`、`bound-current_only` 三种 PostgreSQL 布局臂确定性编译为一组安装在可配 managed schema（默认 `holtfs`）内的**静态 PL/pgSQL 函数**。
- **安全边界零妥协**：全部函数声明 `SECURITY INVOKER` + `SET search_path = ''`，零 `EXECUTE`、零 `format()`、零 `SELECT *`/`RETURNING *`，所有表/列/schema/角色标识符在编译期经 `quote_pg_ident` 全限定；`bound` 表列级 `GRANT`、`check_bound_open_gates` 与未映射列零授权一毫米不退让。
- **混部与语义 SSOT**：明确关闭 Spike 全部 15 项修订——advisory lock key（`tree:{ws}` / `{ws}:{key}`）、canonical JSON 语义指纹、staging 内层幂等键（`staging:{session}:{op}`）、UUIDv7 / 时间戳语义、`ErrorCode → SQLSTATE (P0101..P0120)` 双射表、以及 `grep` 递归 CTE 环检测（`CYCLE`）与输出字节预算。
- **控制面与分发**：`holtfs migrate up` 负责安装/升级函数并向 `holtfs.control` 写入 `kernel_version` + `kernel_sql_sha256`（零新增 managed 表，不改 `SCHEMA_VERSION`）；`managed` 形态同步产出 **Supabase `database.dev`（`pg_tle`）** 与 **Pigsty `pgext`**（`trusted = true`）纯 SQL 安装包。
- **端到端体验**：多语言薄客户端（TypeScript / Python / Go）零 FFI、零 CGO，直接复用宿主原生 PG 事务连接调 `holtfs.op_*`，配合原生对象存储 SDK 与可编程虚拟 Bash（`edit`/`diff`/`savepoint`/`staging` 模式/自定义命令）交付完整端到端 Agent Bash Tool。

---

## 1. Purpose 与边界

### 1.1 解决的问题

1. **释放全语言同事务域**：消除「同事务提交仅限 Rust `sqlx`」的结构限制，让 Go（`pgx.Tx`/`*sql.Tx`）、TypeScript（`pg`/`Drizzle`）、Python（`asyncpg`/`psycopg`/`SQLAlchemy`）宿主在自有事务里与业务表原子提交。
2. **消除原生 FFI 分发壁垒**：摆脱跨平台 `.so`/`.node`/`.a`、glibc/musl、macOS arm64 与 `CGO_ENABLED=1` 门槛，同时打通 Supabase `database.dev` 与 Pigsty `pgext` 纯 SQL 分发通道。
3. **降低写路径网络往返**：将单次写入的 6–8 次客户端-数据库 RTT 折叠为 1 次函数调用（Spike 实测本地 PG 17 P50 延迟由 `2.860 ms` 降至 `0.598 ms`，4.8× 改善）。

### 1.2 红线与显式非目标

- **红线 4（runtime 永不 DDL）**：内核函数仅由 `holtfs migrate up` 或扩展安装路径写入；runtime 角色仅持 `EXECUTE` + 最小表/列 DML + `control` 只读。
- **红线 7（表所有权字段级边界）**：绝不使用 `SECURITY DEFINER`；绝不引用未映射业务列；绝不提供访问业务表的 SQL 逃生舱。
- **红线 8（`Arc<dyn DbAdapter>` object safety）**：Rust 侧薄 `PgRpcAdapter` 实现既有 `DbAdapter` trait，不引入任何泛型方法。
- **红线 9（库 / 能力沙箱）**：仍是受限写操作集，不引入 FUSE、部分写或任意用户代码执行。
- **显式非目标**：
  - 不覆盖 SQLite（SQLite 无 PL/pgSQL；既有 `SqliteAdapter` 保留给 `holtfs demo`、本地 CLI 与核心零依赖单测）；
  - 不在 PG 函数内执行任何外部网络 I/O（S3 / OSS / Supabase Storage 字节读写、presign、GC 删除留在宿主进程侧，符合 ADR-0007）；
  - 不在本阶段直接删除既有 `PostgresAdapter` 或 FFI SDK（过渡期并存，达退出门禁后再另立退场决策）。

---

## 2. 编译器架构（`PgKernelEmitter`）

### 2.1 输入、输出与参数化（关闭 Spike 修订 #14）

`PgKernelEmitter` 定义在 `holtfs-schema`（或独立内部模块 `holtfs-schema::kernel`），依赖 `holtfs-core` 的 `ContractDescriptor` 与 `ValidatedLayout`——**核心不依赖 adapter，依赖方向符合红线 2**。

输入配置（全部经边界校验与 `quote_pg_ident`）：

| 参数 | 校验规则 | 用途 |
|---|---|---|
| `managed_schema: &str` | `validate_schema_name` | 协调表与全部内核函数所在 schema（不再硬编码 `holtfs`） |
| `layout: &ValidatedLayout` | `DbLayout::validate(Dialect::Postgres)` | 决定 `managed` / `bound-full` / `bound-current_only` 分支与物理标识符 |
| `runtime_role: Option<&str>` | `validate_pg_ident`（若给出） | 生成 `grants.sql`（`GRANT EXECUTE ON FUNCTION ... TO "<role>"` + manifest GRANT） |
| `kernel_version: KernelVersion` | 语义化版本常量（如 `1.0.0`） | 写入 `capabilities()` 返回值与 `holtfs.control` |

输出产物（`EmittedKernelBundle`）：

1. `kernel_sql: String` — 完整函数定义 SQL（纯 `CREATE OR REPLACE FUNCTION`，无表 DDL，无 `CREATE EXTENSION`）；
2. `kernel_sql_sha256: String` — `kernel_sql` 规范化字节（LF 换行、无尾随空格）的 SHA-256 hex；
3. `grants_sql: Vec<String>` — `runtime_role` 所需的 `USAGE ON SCHEMA`、`EXECUTE ON FUNCTION`、`control` 只读与协调表/bound 表列级 manifest 授权；
4. `column_usage: ColumnUsageMap` — 编译期机械聚合的 `(table, column, UseContext)` 清单，与 `ContractDescriptor` manifest 交叉校验；
5. `packaging: Option<ManagedExtensionPackage>`（仅 `managed` 臂）— `pgtle_extension.sql`（`pgtle.install_extension` 载荷）与传统纯 SQL 扩展文件（`holtfs.control` + `holtfs--<ver>.sql`）。

### 2.2 生成器模块化分层与静态门禁（关闭 Spike 修订 #7）

完整 ~20 个 op 生成的 SQL 预计 150–250 KB。禁止单文件巨型 `format!` 拼接，编译器必须拆分为独立模块：

```text
crates/schema/src/kernel/
  mod.rs          # PgKernelEmitter 入口、EmittedKernelBundle、checksum 计算
  ident.rs        # TableRefs（复用 descriptor/ValidatedLayout，fail-fast 查列，沿用 D-007）
  helpers.rs      # 共享底层函数模板（_raise_fs_error / _uuid_v7 / _validate_name / _canonical_fp / _lock_*）
  ops_tree.rs     # resolve_path / stat / list_children / find / grep
  ops_write.rs    # create_node / write_content / edit_text / move_node / soft_delete / restore
  ops_history.rs  # query_ops / read_current / read_revision / undo_node / undo_to / log_operation
  ops_coord.rs    # staging_* / upload_* / lease_* / referenced_object_keys
  meta.rs         # capabilities() + control 记录辅助
  packaging.rs    # pg_tle 载荷 + Pigsty .control / 版本化 SQL 打包
```

**编译期与 CI 静态扫描门禁（必过，不可豁免）**：
1. 剥离注释与字符串字面量后，`kernel_sql` 中 `EXECUTE` 计数必须为 `0`、`format(` 计数必须为 `0`、`SELECT *` / `RETURNING *` 计数必须为 `0`；
2. 每个 `CREATE OR REPLACE FUNCTION` 必须同时包含 `SECURITY INVOKER` 与 `SET search_path = ''`；
3. 任意 SQL 语句中对表与内部函数的引用必须全限定并经 `quote_pg_ident` 转义；
4. `column_usage` 必须与 `ContractDescriptor` 按 profile 聚合的 manifest 100% 匹配（任何未登记的列访问在单测阶段直接红）；
5. 每个函数有独立 golden 快照测试，确保评审 diff 局部可见。

### 2.3 `TableRefs` 查列与 bound 权限证明（关闭 Spike 修订 #10）

沿用 [9000 D-007](./9000-deferred-findings-review.md) 与 [ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md) §Decision 4 纪律：
- `TableRefs::col(logical)` 对未知逻辑列或缺失映射立即返回 `ErrorCode::Internal`，不存在回退 canonical 名的静默路径；
- `current_only` 臂不编译 `revisions` / `revision_metadata` 任何 SQL，`op_read_revision` / `op_undo_node` / `op_undo_to` 编译为极简存根函数，直接 `_raise_fs_error('P0105', ...)` 抛出 `unsupported`；
- 生成的每条语句都登记 `(table, column, privilege)`，确保契约测试里以 `BoundFixture::grant_sql("holtfs_runtime")` 构造的最小权限角色能零冗余跑通全部函数，且撤销任意一列必需权限立刻触发 PG `42501`。

---

## 3. 函数内核公开面（完整 Op 映射）

全部公开函数位于 `"<managed_schema>"` 下，以 `op_*` 命名（与只读自省函数 `capabilities()` 区分）；内部辅助函数以 `_` 前缀命名且**不授予** `runtime_role` `EXECUTE` 权限（仅由公开函数在同事务内调用；或因 `SECURITY INVOKER` 仅授予必要内部 helper 最小 `EXECUTE` 并在文档明示不构成公开 API）。

### 3.1 公开函数清单（24 个入口）

| 分组 | 函数名 | 对应 `DbAdapter` / L1 语义 | `current_only` 行为 |
|---|---|---|---|
| **自省** | `capabilities()` | 返回 `JSONB`：`layout_mode`, `revision_chain`, `kernel_version`, `layout_contract_version`, `layout_fingerprint`, `schema_version` | 正常（`revision_chain = "current_only"`） |
| **树与读** | `op_resolve_path(ws, path, include_deleted)` | `resolve_path` / `resolve_path_any` | 正常 |
| | `op_get_node(ws, node_id, include_deleted)` | `get_node` / `get_node_any` | 正常 |
| | `op_list_children(ws, parent_id)` | `list_children` | 正常 |
| | `op_read_current(node_id)` | `read_current`（返回两态 `JSONB` envelope：`versioned` / `unversioned`） | 返回 `unversioned` 快照 |
| | `op_read_revision(revision_id)` | `read_revision` | 抛 `P0105` (`unsupported`) |
| **写与树变更** | `op_create_node(ws, parent_id, name, kind, rev_json, ctx_json, max_nodes)` | `create_node`（单事务完成锁/配额/幂等/写树+内容/`op_log`） | 单条 INSERT 写齐树+8内容列+首次回执 |
| | `op_write_content(ws, node_id, rev_json, ctx_json)` | `write_content`（含 `lookup_write_result` 路径无关回执预查） | 拒绝 `base_revision_id`（`P0105`）；无 base 整体覆写+首次回执 |
| | `op_edit_text(ws, node_id, old_text, new_text, base_rev, ctx_json, max_file_size)` | **新增原子单 RTT `edit`**（inline 文本读→精确单次匹配替换→重算 hash/size→写回；解决 L2 `edit` 多 RTT 问题） | 无 CAS 覆写（同 0019 §4.1） |
| | `op_move_node(ws, node_id, new_parent, new_name, ctx_json)` | `move_node`（含祖先链环检测 + 同级唯一 + `from_parent`/`from_name` 进 `op_log`） | 正常 |
| | `op_soft_delete(ws, node_id, recursive, ctx_json)` | `soft_delete`（非空非递归抛 `not_empty`；递归 CTE 软删返回计数） | 正常 |
| | `op_restore(ws, node_id, ctx_json)` | `restore`（恢复节点/子树 + 同级名冲突检测） | 正常 |
| **检索** | `op_find(ws, under_id, glob, limit)` | `find`（`limit + 1` 探测超限抛 `quota_exceeded`，INV-2） | 正常 |
| | `op_grep(ws, under_id, pattern, ignore_case, limit, max_output_bytes)` | `grep`（`CYCLE` 环检测 + `strpos`/`LOWER()` + `limit + 1` + 输出字节预算） | 直读 `nodes` 内容列 |
| **审计与回滚** | `op_query_ops(ws, filter_json)` | `query_ops` | 正常 |
| | `op_log_operation(ws, record_json, ctx_json)` | `log_operation`（审计 marker） | 正常 |
| | `op_lookup_write_result(ws, key, fingerprint)` | `lookup_write_result`（路径无关回执预查） | `full` 档抛 `P0105`；`current_only` 正常 |
| | `op_undo_node(ws, node_id, to_revision_id, ctx_json)` | 单节点 undo（追加指向旧内容的 committed revision） | 抛 `P0105` (`unsupported`) |
| | `op_undo_to(ws, watermark_log_id, policy, ctx_json)` | 0013 会话级 savepoint 前滚补偿（`abort` 策略全原子，单 RTT！） | 抛 `P0105` (`unsupported`) |
| **Staging** | `op_begin_staging(ws, ttl_ms, ctx_json)` | `begin_staging` | 正常 |
| | `op_get_staging(session_id)` | `get_staging` | 正常 |
| | `op_append_staged(ws, session_id, op_id, op_json, ctx_json)` | `append_staged` | 正常 |
| | `op_commit_staged(ws, session_id, ctx_json, max_nodes)` | `commit_staged`（全 6 种 op 类型，见 §3.2） | 正常（write 落覆写，revision 为 null） |
| | `op_abort_staged(ws, session_id, expire_before_ts, ctx_json)` | `abort_staged` / `expire_staging` | 正常 |
| **Upload & GC** | `op_upload_lifecycle(action, ws, payload_json, ctx_json)` | `create_upload` / `get_upload` / `commit_upload` / `abort_upload` / `expire_upload`（可拆分为 4 个具名函数，见 impl-plan） | 正常（`StoredUploadResult` envelope） |
| | `op_lease_lifecycle(action, lease_json, ctx_json)` / `op_referenced_object_keys(keys, now_ts)` | `acquire_object_lease` / `release_object_lease` / `referenced_object_keys` | `referenced_seg1` 含 tombstone（schema/0005 §4） |

> 注：函数入参采用「标量核心参数 + 结构化可选 `JSONB` 参数（如 `ctx_json`、`rev_json`）」，返回 `JSONB` 或 `TABLE(...)`，兼顾 PG 参数数量限制与未来 additive 演进。`ctx_json` 固定键为 `{actor, idempotency_key}`。
>
> 读侧按 id 寻址的函数（`op_read_current` / `op_read_revision` / `op_get_staging` / `op_get_upload` 等）不重复携带 `p_ws`：调用方（Rust adapter 或零 FFI 客户端）必须在返回后校验对象归属当前 workspace，越界一律按 `not_found` 处理。Phase 6 的 `@holtfs/pg` 已对 revision 与 staging session 实施该归属门禁。

### 3.2 `op_commit_staged` 完整 Op 覆盖（关闭 Spike 修订 #3）

`staged_ops.operation` 的 JSON payload 与既有 `holtfs_core::StagedOp` 契约 100% 共享，**禁止分叉解释**。`op_commit_staged` 按 `ordinal ASC` 在同一事务内逐条应用全部 6 种变体：

1. `write` — 解析路径（父目录须存在），不存在则调 `op_create_node`，存在则调 `op_write_content`；
2. `edit` — 解析目标文件，调 `op_edit_text`（带/不带 `base_revision_id` 按档位规则处理）；
3. `mkdir` — 支持 `parents: true|false`，复用 `_ensure_dir` / `op_create_node`；
4. `move` — 解析 `src` 与 `dst` 父目录，调 `op_move_node`；
5. `remove` — 解析路径，调 `op_soft_delete(..., recursive)`；
6. `restore` — `include_deleted = true` 解析路径，调 `op_restore`。

任意一步失败抛出对应 `P0xxx` 异常，整次 `op_commit_staged` 事务自动回滚，`staging_sessions.status` 保持 `open`、`result` 保持 `NULL`，可修正或重放；全部成功后原子更新 `status = 'committed'` 并写入 `result` JSON，重复调用直接返回持久化的 `result`。

---

## 4. 混部单一事实源（SSOT）与语义对齐

本节逐条关闭 Spike 发现的 6 个混部一致性高风险项（修订 #4、#5、#11、#12、#13、#15），保证 Rust `PostgresAdapter` 与 PG 函数内核同时连接同一数据库时**并发互斥、幂等互通、审计同形**。

### 4.1 Advisory Lock Key 与加锁顺序（关闭 Spike 修订 #4 / #11）

严格对齐 [`crates/db/src/postgres/locks.rs`](../../crates/db/src/postgres/locks.rs#L32-L60)：

| 锁类型 | Key 格式（与 Rust 逐字节一致） | PG 调用 | 作用域 |
|---|---|---|---|
| 幂等锁 | `ws::text || ':' || idempotency_key` | `pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended(..., 0))` | workspace 级（仅当 `idempotency_key IS NOT NULL`） |
| 树结构锁 | `'tree:' || ws::text` | `pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended(..., 0))` | workspace 级 |

**强制加锁顺序（防死锁）**：
1. 先取 **workspace 级幂等锁**（若有 `idempotency_key`），再查 `op_log` 幂等记录；
2. 需要树结构变更（`create_node`、`move_node`、`soft_delete`、`restore`、`commit_staged`）时，再取 **workspace 级树锁**；
3. 最后按需 `SELECT ... FOR UPDATE` 锁定具体 `nodes` / `staging_sessions` / `upload_requests` 行。

严禁使用 Spike 原型里的 `'holtfs:tree:'` 或 node 级幂等锁。

### 4.2 语义指纹 SSOT（关闭 Spike 修订 #12）

现有 [`crates/db/src/shared/fingerprint.rs`](../../crates/db/src/shared/fingerprint.rs#L8-L14) 的算法是将 `(key, value)` 写入 `serde_json::Map`（按 key 字典序排列）后序列化为**紧凑无空白 JSON 字符串**（例如 `{"kind":"file","name":"a.txt","parent":""}`）。

> **PostgreSQL 陷阱**：`jsonb::text` 会按「key 长度优先再字典序」重排且插入冒号/逗号后空格；`json_build_object(...)::text` 同样插入 ` : ` 空格。两者都**不等于** `serde_json` 输出。

**规范解法（确定性逐字节一致）**：
- 在共享 helper `_canonical_fp(keys text[], vals text[]) RETURNS text`（或每 op 在编译器侧按字典序排好固定键名）中，按严格字典序逐对拼装：
  ```sql
  '{' || string_agg(
      pg_catalog.to_json(k)::text || ':' || pg_catalog.to_json(v)::text,
      ',' ORDER BY k COLLATE "C"
  ) || '}'
  ```
- `pg_catalog.to_json(text)::text` 按 RFC 8259 转义控制字符、引号与反斜杠，且不附加外围空白；`ORDER BY k COLLATE "C"` 与 Rust `str::cmp` 字节序一致。
- **强制验证**：新增 `proptest` 一致性测试，随机生成含引号、换行、Unicode、反斜杠、空串的 `(k, v)` 对，断言 Rust `fingerprint(pairs)` 与 PG `_canonical_fp(keys, vals)` 输出**逐字节相等**。

### 4.3 路径与节点名校验 SSOT（关闭 Spike 修订 #4）

`_validate_name(name text)` 由 Rust 编译器从核心常量生成，强制与 `WorkspacePath` / INV-1（0009）一致：
- 长度 `1..=255` 字节（`octet_length`）或按既有 `char_length` 契约对齐（以 `schema/0001` & `schema/0003` 为唯一事实源）；
- 禁止 `'/'`、`'.'`、`'..'`、`NUL` 及全部 Unicode `Cc` 控制字符（`[\x00-\x1F\x7F-\x9F]`，与 `schema/0003` CHECK 正则逐字一致）；
- 违反立即抛 `P0108` (`invalid_path`)，不清洗、不截断（满足 R2）。

### 4.4 UUIDv7 与时间戳语义对齐（关闭 Spike 修订 #5）

- **UUIDv7**：PostgreSQL 15–17 未内置 `uuidv7()`（PG 18 引入）。内核提供纯 SQL helper `_uuid_v7() RETURNS uuid`（基于 `clock_timestamp()` 48-bit 毫秒时间戳 + `version = 7` + `variant = 10xx` + `gen_random_uuid()` 随机尾位填充），不依赖任何 C 扩展；`op_log.id`、`staging_sessions.id` 等既有使用 UUIDv7 的表统一调用 `_uuid_v7()`，节点与 revision 按既有 adapter 约定对齐。
- **时间戳**：单次 op 内使用一致的 `now()`（事务级时间戳）与 `statement_timestamp()` 约定，与既有 `PostgresAdapter` 对齐，避免同一事务内 `created_at > modified_at` 或 `op_log` 时序倒挂。

### 4.5 `commit_staged` 内层幂等键对齐（关闭 Spike 修订 #13）

`op_commit_staged` 在逐条执行 staged op 时，必须以 `format('staging:%s:%s', p_session_id, rec.id)` 等价的静态拼接 `'staging:' || p_session_id::text || ':' || rec.id::text` 作为内层 `op_create_node` / `op_write_content` / `op_move_node` / `op_soft_delete` / `op_restore` 的 `idempotency_key`（不用 `format()`，避免触犯门禁 1 静态扫描）。

### 4.6 `op_grep` 递归环检测与输出预算（关闭 Spike 修订 #15）

- **环检测**：子树遍历递归 CTE 必须携带 PostgreSQL 14+ 原生 `CYCLE` 子句：
  ```sql
  WITH RECURSIVE subtree(id, rel_path) AS (
      ...
  ) CYCLE id SET is_cycle USING path_ids
  ```
  一旦命中 `is_cycle = true`，立即抛出 `P0120` (`internal`，message: `"cycle detected in workspace node tree"`)，确保在损坏的父子链上 fail-closed 而非无限递归。
- **结果条数上界（INV-2）**：沿用 `LIMIT p_limit + 1`，实际返回超过 `p_limit` 时抛出 `P0111` (`quota_exceeded`，`constraint = "max_grep_results"`)，绝不静默截断。
- **输出字节上界（R8）**：`op_grep` 接受 `p_max_output_bytes BIGINT`（可空；非空时在行级累加 `octet_length(line) + octet_length(path)`），超出即抛出 `P0111` (`quota_exceeded`，`constraint = "max_output_bytes"`)，防止单行超大文本突破输出预算。
- **退化参数拒绝（INV-3）**：`p_pattern = ''` 或包含控制字符时直接抛出 `P0107` (`invalid_input`)。

---

## 5. 错误契约与客户端事务约定

### 5.1 `ErrorCode → SQLSTATE` 穷尽双射表（关闭 Spike 修订 #4）

全部 20 个 [`ErrorCode`](../../crates/core/src/error.rs#L16-L57) 映射到 PostgreSQL 保留给应用自定义的 `P01xx` 区间，**由 Rust 枚举单一事实源生成**（新增 `ErrorCode` variant 时一致性测试强制同步本表与生成模板）：

| `ErrorCode` | `as_str()` | `SQLSTATE` | 默认 `retryable` |
|---|---|---|:---:|
| `NotFound` | `not_found` | `P0101` | `false` |
| `AlreadyExists` | `already_exists` | `P0102` | `false` |
| `Conflict` | `conflict` | `P0103` | `false` |
| `IdempotencyConflict` | `idempotency_conflict` | `P0104` | `false` |
| `Unsupported` | `unsupported` | `P0105` | `false` |
| `UnsupportedSyntax` | `unsupported_syntax` | `P0106` | `false` |
| `InvalidInput` | `invalid_input` | `P0107` | `false` |
| `InvalidPath` | `invalid_path` | `P0108` | `false` |
| `WrongKind` | `wrong_kind` | `P0109` | `false` |
| `NotEmpty` | `not_empty` | `P0110` | `false` |
| `QuotaExceeded` | `quota_exceeded` | `P0111` | `false` |
| `IsDirectory` | `is_directory` | `P0112` | `false` |
| `Timeout` | `timeout` | `P0113` | `true` |
| `Backend` | `backend` | `P0114` | `true` |
| `DialectMismatch` | `dialect_mismatch` | `P0115` | `false` |
| `SchemaMissing` | `schema_missing` | `P0116` | `false` |
| `SchemaVersionTooOld` | `schema_version_too_old` | `P0117` | `false` |
| `LayoutInvalid` | `layout_invalid` | `P0118` | `false` |
| `LayoutContractViolation` | `layout_contract_violation` | `P0119` | `false` |
| `Internal` | `internal` | `P0120` | `false` |

### 5.2 `DETAIL` 载荷与脱敏纪律（满足 R1 / R10）

`_raise_fs_error(...)` 统一抛出：
- `ERRCODE` = 上表 `P01xx`；
- `MESSAGE` = 脱敏后的 `FsError.message`；
- `DETAIL` = 固定 6 键 JSON（`code`、`message`、`hint`、`path`、`constraint`、`retryable`），绝不包含物理表名、列名、SQL 片段、连接串或宿主路径；
- 默认 `hint` 由 Rust `ErrorCode::default_hint()` 在编译期注入生成器常量表，保证与 `docs/errors.md` / `skills/holtfs/errors.md` 一致。

**薄客户端错误解包规则**：
1. 捕获 PG 异常：若 `SQLSTATE` 命中 `P0101..P0120` → 解析 `DETAIL` JSON 还原 `FsError`（**严禁读取 `CONTEXT` 字段**，以免把服务端函数名与行号泄漏给 agent）；
2. 若 `SQLSTATE` 为 `57014`（`query_canceled` / statement timeout）→ 映射为 `Timeout`（`retryable = true`）；
3. 其余原生 PG 错误（如 `42501` 权限拒绝、`08xxx` 连接错误、`40001` 序列化失败）→ 走固定分类短语映射为脱敏 `Backend` 错误，原始驱动错误只记宿主日志通道。

### 5.3 宿主事务中的 `SAVEPOINT` 约定（关闭 Spike 修订 #1）

PostgreSQL 中任何未捕获的 `RAISE EXCEPTION` 都会使当前事务进入 `aborted` 状态。

**规范约定（见决策记录 D24-1）**：
- **默认契约（异常模式）**：所有 `op_*` 函数通过 `RAISE EXCEPTION` 报错（保持原生 SQL 语义清晰、单 op 失败自动回滚自身全部副作用）。
- **薄客户端义务**：
  - 当调用在**自治模式**（薄客户端自带连接池，单条语句隐式事务）运行时：无需额外 savepoint；
  - 当调用在**宿主事务模式**（`fs.withTx(hostTx)`）运行时：薄客户端包装器必须在调用内核函数前自动发出 `SAVEPOINT holtfs_op`，成功则 `RELEASE SAVEPOINT holtfs_op`，捕获任意错误则 `ROLLBACK TO SAVEPOINT holtfs_op` 后再将还原的 `FsError` 抛出给宿主业务代码。宿主由此可以按普通错误处理逻辑决定「忽略/重试并继续提交外层业务事务」或「让外层事务整体回滚」，与现有 Rust `PostgresWriteConnection::Host` 的行为完全一致。
- **不默认生成 `_safe` 双份函数**：避免函数数量与 SQL 体积翻倍；若未来出现不支持 `SAVEPOINT` 的特定 ORM 场景，再以独立可选配置评估 `_safe` 包装层。

---

## 6. 权限模型与 `bound` 门禁（关闭 Spike 修订 #2 / #10 / #14）

### 6.1 最小权限模型

`grants.sql` 由编译器机械生成，对配置的 `"<runtime_role>"` 仅授予：

1. **Managed schema 侧**：
   - `GRANT USAGE ON SCHEMA "<managed_schema>" TO "<runtime_role>";`
   - 仅对公开 `op_*` 与 `capabilities()`（及确有必要被 `SECURITY INVOKER` 间接调用的内部 helper）授予 `GRANT EXECUTE ON FUNCTION ...`；
   - 协调表（`op_log` / `staging_sessions` / `staged_ops` / `upload_requests` / `object_leases` / `workspaces`）按既有最小 DML 授权；
   - `holtfs.control` **仅授 `SELECT`**（若宿主批授过表权限，附带显式 `REVOKE INSERT, UPDATE, DELETE, TRUNCATE`）。
2. **`file_graph` 侧**：
   - `managed` 臂：规范表按 manifest 授权；
   - `bound` 臂（`full` / `current_only`）：严格沿用 [ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md) 的**列级 `GRANT` manifest**（来自 `ContractDescriptor` + `column_usage` 核对），未映射业务列零授权。

### 6.2 `check_bound_open_gates` 与 `doctor` 扩展

- 既有 `check_bound_open_gates`（relkind / RLS / trigger / 约束 / 列形状 / 列级权限 / `layout_fingerprint`）**全部保留**，不因改用函数内核而跳过任何一项；
- 新增内核一致性检查（open 廉价点查 + `doctor` 全量诊断）：
  - **open（只读）**：调用 `SELECT * FROM "<managed_schema>"."capabilities"()` 并比对 `holtfs.control` 中的 `pg_kernel` 控制行（见 §7）；版本低于客户端下限或 `layout_fingerprint` 不匹配即 fail-closed 拒绝（`schema_version_too_old` / `layout_contract_violation`）；
  - **`doctor`（只读）**：除校验 `pg_kernel` 控制行外，从 `pg_proc` 检查已安装全部函数的 `prosecdef = false`（确为 `SECURITY INVOKER`）、`proconfig` 包含 `search_path=""`、函数集合完备性及函数体规范化 checksum 与 `kernel_sql_sha256` 一致（防人工 `CREATE OR REPLACE` 篡改或漏刷新）。

---

## 7. 控制面、迁移与版本握手（关闭 Spike 修订 #6）

复用 [schema/0004-layout-control-contract](../schema/0004-layout-control-contract.md) 已确立的通用键值表 `holtfs.control`（**无新增表、无 managed DDL 变更，`SCHEMA_VERSION` 保持 4**），新增控制键 **`pg_kernel`**：

```json
{
  "kernel_contract_version": 1,
  "kernel_version": "0.3.0",
  "layout_mode": "bound",
  "revision_chain": "current_only",
  "layout_fingerprint": "<64-hex>",
  "kernel_sql_sha256": "<64-hex>",
  "function_count": 24
}
```

**生命周期规则（与 D4-3 严格一致）**：
1. **安装与升级归 `holtfs migrate up`**（operator/migration 角色）：在完成 managed 表迁移与 bound `layout_fingerprint` claim 后，安装编译生成的 `kernel_sql` 并原子 upsert `holtfs.control['pg_kernel']`；
2. **`bound` 布局轮换**：修改 `layout.yaml` 后重跑 `holtfs migrate up` 同步更新函数定义、`layout_fingerprint` 与 `pg_kernel` 控制行；
3. **只读握手**：薄客户端 `connect()` / `open()` 只读调用 `capabilities()` 验证 `kernel_contract_version` 兼容性与期望布局匹配，永不执行 DDL；
4. **`managed` 扩展模式**：`pg_tle` / `pgext` 扩展脚本安装时同样写入 `holtfs.control['pg_kernel']`（记录 `managed` canonical fingerprint 与 `kernel_sql_sha256`），使 `doctor` 与薄客户端对「CLI 安装」和「扩展安装」走同一套验证逻辑。

---

## 8. 扩展打包与分发（关闭 Spike 修订 #2 / #8 / #9）

### 8.1 Supabase `database.dev`（`pg_tle`）

- 产出 `pgtle_extension.sql`（仅 `managed` 臂），由 `pgtle.install_extension('holtfs', '<ver>', ...)` 封装；
- **严格零外部扩展依赖**：不含 `CREATE EXTENSION pg_trgm`（`grep` 用内置 `strpos` + `LOWER()`，与 Spike 门禁 5 一致），不含任何 C 函数或 superuser 专属语句；
- **显式 Post-Install 授权包（关闭修订 #2）**：因为绝不降级为 `SECURITY DEFINER`，`database.dev` 发布文档与生成产物必须附带独立的 `post_install_grants.sql` 模板（创建或绑定目标 runtime role，如 Supabase 的 `authenticated` / 专用服务角色，并授予 `USAGE`、`EXECUTE`、表 DML 与 `control` 只读），明确标注「安装扩展 ≠ 已对业务角色放权」。

### 8.2 Pigsty `pgext`（纯 SQL 扩展）

- 产出标准 PG 扩展文件：`holtfs.control`（`trusted = true`、`superuser = false`、`relocatable = false`、`schema = 'holtfs'`）+ `holtfs--<ver>.sql` + 升级脚本模板；
- `superuser = false` 是必需的：只有它让**安装者本人**执行扩展脚本并拥有扩展对象；若沿用默认 `superuser = true`，PostgreSQL 会以 bootstrap superuser 身份运行脚本，非 superuser 的数据库 owner 随后无法执行 `post_install_grants.sql`，也无法把函数授权给 runtime 角色（Phase 5 容器实测证据）；
- 对应 `pgext` 目录形态：`kind=puresql`、`lang=SQL`、`has_lib=false`、`has_bin=false`、`need_ddl=true`；
- 非 superuser 的数据库 owner 可直接执行 `CREATE EXTENSION holtfs;`。

### 8.3 `bound` 部署安装形态

- `bound` 布局因物理表/列名属于宿主，不作为通用扩展包发布到公共目录，而是由宿主运行 `holtfs migrate up --config <bound-claim.yaml>`（或 `holtfs kernel emit --config <layout.yaml> --out ./migrations/` 输出确定性 SQL 交由宿主自家迁移流水线审阅并应用）。

---

## 9. 零 FFI 薄客户端与端到端 Agent Bash 接缝

### 9.1 薄客户端职责边界（Go / TypeScript / Python）

每门语言薄客户端不含 FFI、不含原生二进制、不含复杂 DB 状态机，核心约 1,000–1,500 行，只做 5 件事：

1. **连接与事务注入**：接受原生连接池（自治模式）或宿主原生事务句柄（`withTx(tx)`，自动包裹 `SAVEPOINT`），调用 `"<schema>"."op_*"`；
2. **错误解包与脱敏**：解析 `P0101..P0120` + `DETAIL` JSON 为语言惯用 `HoltFsError`，屏蔽 `CONTEXT` 与底层 PG 原文；
3. **输入边界前置校验（R2）**：路径规范校验、限额校验，与共享 `sdk-contract/fixture-v1.json` 保持行为一致；
4. **外部对象存储薄适配**：使用各语言官方原生 S3 / 阿里云 OSS / Supabase Storage SDK 实现 `put / get / head / copy / delete / presign` 与 `Managed | Borrowed` locator 防线（0015 §2.4），编排大文件直写（`acquire_lease → put → write_content → release_lease`）、浏览器直传（`create_upload → presign_put → finalize`）、`adopt` 与 `gc_orphans`；
5. **端到端 Agent Bash Harness（上层产品面）**：
   - 在 L1 之上提供可编程虚拟 Bash（`ls/cat/grep/find/mv/cp/rm/restore/log/undo` + 新增 **`edit` / `diff` / `savepoint`** + **`readonly | staging | direct` 写模式** + **`registerCommand()` 宿主自定义业务命令**）；
   - 提供一行接入主流 Agent 框架的 Tool 工厂（如 TS 的 Vercel AI SDK / LangGraph 适配、Python 的 LangGraph / DeepAgents / OpenAI Agents SDK 适配），自动注入精炼版 `skills/holtfs/` 提示词并执行输出 Token 预算控制。

### 9.2 Rust `PgRpcAdapter`（契约验证桥）

在 `holtfs-db` 中新增内部/可选的 `PgRpcAdapter`（实现既有 `DbAdapter` trait，不破坏 object safety），把每个 trait 方法转发为单条 `SELECT * FROM "<schema>"."op_*"(...)`。它的首要价值是：**让现有的全部 PG 三臂契约测试矩阵、INV-1/2/3、Savepoint/Undo、Staging/Upload、Adoption 与 `layout_gates` 无需重写测试逻辑即可直接验收生成的 PG 函数内核。**

---

## 10. 验证矩阵与退出判据（关闭 Spike 修订 #9）

实施阶段（后续 `impl-plan` 细化）必须全部通过以下验证才可进入 Implemented：

1. **静态安全门禁**：3 臂 × 全量函数通过 `0 EXECUTE` / `0 format()` / `0 SELECT *` / 全 `SECURITY INVOKER` / 全 `SET search_path = ''` / 全限定 quoted 标识符扫描；`column_usage` 与 `ContractDescriptor` manifest 100% 匹配。
2. **既有契约矩阵全复跑**：通过 `PgRpcAdapter` 在 PG 17 上跑通 `managed` / `bound-full` / `bound-current_only` × `{memory, local, s3, oss}` 全部行为套件（含 `layout_gates` 13+ 负例、`doctor_contract`、`adopt_contract`、`examples/legacy-adoption`）。
3. **混部并发与 SSOT 专项测试（针对 Spike 最高风险项）**：
   - 双连接并发测试：连接 A 走 Rust `PostgresAdapter`、连接 B 走 PG 函数内核，同时对同一 workspace 发起同幂等键不同载荷的 `create_node` / `write_content` 与并发 `move` + `soft_delete`，断言锁严格互斥、幂等指纹 100% 互通（同键同载荷重放、同键异载荷 `idempotency_conflict`）；
   - `proptest` 断言 `_canonical_fp` 与 Rust `fingerprint()` 逐字节一致；
   - `ErrorCode → SQLSTATE` 全 20 变体一致性测试；
   - `grep` 损坏父子环数据测试（断言 `CYCLE` 触发 `internal`，不死循环）与 `max_output_bytes` 截断拦截测试。
4. **多版本 PG 与打包矩阵**：
   - PG 15 / 16 / 17 回归测试（验证 `_uuid_v7`、`CYCLE`、`NULLS NOT DISTINCT`、`hashtextextended`）；
   - Supabase `pg_tle`（1.4.x / 1.5.x）非 superuser 安装 + `post_install_grants.sql` + 最小权限运行验证；
   - 传统纯 SQL 扩展 `CREATE EXTENSION holtfs;` 非 superuser DB owner 安装 + Pigsty `pgext` recipe/构建验证。
5. **大样本计划缓存复测**：在 10k+ 节点倾斜分布的 workspace 上复测 `op_write_content` / `op_find` / `op_grep` 在 `auto` / `force_generic_plan` / `force_custom_plan` 下的 `EXPLAIN ANALYZE` 计划，确认不退化为大表 Seq Scan。
6. **零 FFI 跨语言同事务验证**：至少一个纯原生薄客户端（优先 TypeScript `pg`）在无任何 Rust FFI 依赖下通过共享 parity fixture、`withTx` 同事务提交/回滚/savepoint 恢复测试，以及 macOS arm64 + Linux x64/arm64 零编译安装验收。

---

## 11. 决策记录

- **D24-1 · 默认 `RAISE EXCEPTION` + 客户端 `SAVEPOINT`，不默认双发 `_safe` 函数**：异常模式在 PG 内天然保证单次函数内失败自动回滚自身全部副作用，且保持 SQL 语义直观；薄客户端在 `withTx` 下自动包裹 `SAVEPOINT` 成本极低（与现有 `sqlx` 行为一致），避免了为 24 个函数维护双份 48 个入口的体积膨胀。
- **D24-2 · 语义指纹在内核内以固定字典序 `to_json` 拼装，不依赖 `jsonb::text`**：`jsonb::text` 与 `json_build_object` 均会引入空白或按长度重排键序，与 Rust `serde_json` 不一致；按 `ORDER BY k COLLATE "C"` + `pg_catalog.to_json(v)::text` 拼装紧凑 JSON 可做到逐字节一致，并用 `proptest` 钉死。
- **D24-3 · `pg_kernel` 元信息写入既有 `holtfs.control`，不升 `SCHEMA_VERSION`**：沿用 `schema/0004` D4-1「通用控制表」设计，保持 v4 表契约零 DDL 变更；对旧 runtime 完全透明。
- **D24-4 · `op_edit_text` 下沉至内核**：L1 既有 `edit` 需「读当前 → 应用替换 → CAS 写回」多轮往返；在内核提供原子 `op_edit_text` 使 Agent 高频局部编辑降为单 RTT，同时直接支撑 L2 Shell 新增 `edit` 命令。
- **D24-5 · `pg_tle` 剥离可选 `pg_trgm` 依赖**：`pg_tle` 扩展脚本禁止嵌套 `CREATE EXTENSION`，`grep` 统一走内置 `strpos` + `LOWER()`；用户仍可自行在业务表/managed 表上建 `gin_trgm_ops` 索引作为可选加速（不构成契约强依赖）。
- **D24-6 · 渐进并存，不提前移除 FFI 桥与 SQLite**：以 `PgRpcAdapter` 跑通现有全套 PG 契约矩阵为内核等价判据；FFI 退役作为后续独立决策，不在本 spec 范围内强行绑定。

---

## 12. Cross-references

- ← [ADR-0013](../../docs/adr/0013-pg-static-function-kernel.md)（架构决策）
- ← [`docs/research/spike-pg-kernel-emitter.md`](../../docs/research/spike-pg-kernel-emitter.md)（Step 1 取证与 15 项修订清单来源）
- ← [`0014-db-layout-design`](./0014-db-layout-design.md)、[`0019-bound-capability-profiles-design`](./0019-bound-capability-profiles-design.md)（`DbLayout` 与两档能力语义）
- ← [`schema/0004-layout-control-contract`](../schema/0004-layout-control-contract.md)（`holtfs.control` 复用约定）、[`schema/0005-current-only-layout-contract`](../schema/0005-current-only-layout-contract.md)（`current_only` 回执与结果 JSON 契约）
- ← [`0009-agent-output-integrity-design`](./0009-agent-output-integrity-design.md)（INV-1/2/3）、[`0012-security-policy-design`](./0012-security-policy-design.md)（R1..R10）、[`0013-savepoint-session-undo-design`](./0013-savepoint-session-undo-design.md)（`undo_to` 语义）
- ← [`crates/db/src/postgres/locks.rs`](../../crates/db/src/postgres/locks.rs)、[`crates/db/src/shared/fingerprint.rs`](../../crates/db/src/shared/fingerprint.rs)、[`crates/core/src/error.rs`](../../crates/core/src/error.rs)（SSOT 锚点）
