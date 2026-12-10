# 0025-pg-kernel-emitter-impl-plan —— PostgreSQL 静态函数内核与零 FFI 薄客户端实施计划

Status: Implemented · Owner: holtfs 团队 · Created: 2026-12-09
Depends on: [0024-pg-kernel-emitter-design](./0024-pg-kernel-emitter-design.md)（设计 SSOT——本计划只排期、拆模块与定退出判据，不重新设计）、[ADR-0013](../../docs/adr/0013-pg-static-function-kernel.md)、[docs/research/spike-pg-kernel-emitter.md](../../docs/research/spike-pg-kernel-emitter.md)

---

## 1. 范围与实施顺序

本计划按六阶段落地 [0024](./0024-pg-kernel-emitter-design.md)：

1. **Phase 1**：`ErrorCode ↔ SQLSTATE` SSOT + `PgKernelEmitter` 模块骨架 + 共享底层 helpers + 静态安全扫描门禁 + `_canonical_fp` 逐字节 `proptest`；
2. **Phase 2**：全量 24 个公开函数发射器（tree / write / edit / history / staging / upload / lease）+ `column_usage` 机械核对 + 函数级 golden 快照；
3. **Phase 3**：控制面接线（`migrate up` 安装内核并写 `holtfs.control['pg_kernel']`、`doctor` 校验函数漂移与 `SECURITY INVOKER`、`holtfs kernel emit` 导出审阅 SQL）；
4. **Phase 4**：Rust 薄 `PgRpcAdapter` 复跑全部既有 PG 三臂契约矩阵、`layout_gates`、混部双连接并发验证、大样本计划缓存与 PG 15/16/17 回归；
5. **Phase 5**：`pg_tle`（Supabase `database.dev`）+ `post_install_grants.sql` 与 Pigsty `pgext` 纯 SQL 扩展打包及非 superuser 实测；
6. **Phase 6**：首个零 FFI 纯原生薄客户端标杆（TypeScript：直连 `pg` / `withTx` 自动 `SAVEPOINT` / 原生存储适配 / 可编程虚拟 Bash + `edit`/`diff`/`savepoint`/`staging`/自定义命令 + Vercel AI SDK Tool）+ 文档/Skill 收口。

**本轮不做**（与 0024 §1.2 一致，不扩张）：
- 不覆盖 SQLite（保留既有 `SqliteAdapter` 服务 `holtfs demo` 与零依赖快测）；
- 不提前删除既有 `PostgresAdapter` 或 FFI crates（`sdk-ffi` / `sdk-node` / `sdk-python` / cgo `sdk-golang`），FFI 退役留作独立后续决策；
- Go 与 Python 零 FFI 薄客户端在 TypeScript 标杆跑通后再按同契约单独立项（本计划 Phase 6 锁定 TS 标杆 + 共享 parity 协议，避免三端同步拉长周期）；
- 不新增 managed 表，不升 `SCHEMA_VERSION`（恒为 4）。

**计划级决策记录**：

- **D-impl-1 · `PgKernelEmitter` 落位在 `holtfs-schema::kernel`，不污染 `holtfs-core` 与 `holtfs-db`。** 红线 4 规定 DDL/安装面只在 `holtfs-schema`，且 `holtfs-schema` 已持有 `ContractDescriptor` 消费、`BoundFixture` 与 `holtfs.control` 读写，落位于此无需改变 crate 依赖方向（`cli/facade → schema → core`）。
- **D-impl-2 · `ErrorCode ↔ SQLSTATE` 放在 `holtfs-core/src/error.rs` 成为唯一事实源。** `ErrorCode::pg_sqlstate(&self) -> &'static str`（`P0101..P0120`）与 `ErrorCode::from_pg_sqlstate(&str) -> Option<Self>` 在 core 定义，同时被 `PgKernelEmitter`（生成 `_raise_fs_error`）与 `PgRpcAdapter`（解包 PG 错误）消费，新增 variant 漏映射即编译失败。
- **D-impl-3 · `TableRefs` 查列与 `column_usage` 登记复用 `plan.rs` 同一 fail-fast 纪律（D-007）。** `ident.rs` 的 `TableRefs::col` / `pcol` / `projection` 全部返回 `Result<String, FsError>`，未知逻辑列或缺映射即 `ErrorCode::Internal`；任何语句访问的物理列必须登记进 `ColumnUsageMap`，单测机械断言其与 `ContractDescriptor` manifest 严格匹配。
- **D-impl-4 · `op_upload_lifecycle` 与 `op_lease_lifecycle` 拆分为具名函数。** 相比 0024 §3.1 的动作分发草图，具名函数（`op_create_upload` / `op_get_upload` / `op_commit_upload` / `op_abort_upload` / `op_acquire_lease` / `op_release_lease` / `op_referenced_object_keys`）类型更强、GRANT 粒度更细且每个函数更短小易评审；总公开函数数约 28 个，静态扫描与 golden 门禁同样覆盖。
- **D-impl-5 · `PgRpcAdapter` 初期挂在 `holtfs-db` 的 feature 或公开构造器，零侵入替换默认 `PostgresAdapter`。** 契约矩阵新增 `PostgresKernelManaged` / `PostgresKernelBoundFull` / `PostgresKernelBoundCurrentOnly` 验证入口（或环境变量切换跑通既有 3 臂全套行为用例），不破坏现有 `make test-contract` 16 组合。
- **D-impl-6 · 混部并发验证作为 Phase 4 硬退出判据，不可跳过。** Spike 明确暴露出混部锁/指纹分叉是最高风险回归；Phase 4 必须实跑「连接 A = `PostgresAdapter`，连接 B = `PgRpcAdapter`」的并发竞态套件（含同键异载荷、同键同载荷重放、并发 move + soft_delete）。
- **D-impl-7 · `sdk-node` 既有 `just-bash-fs.ts` 的 `current_only` `appendFile` bug 随 Phase 6 一并收口。** 无论走 FFI 还是零 FFI 薄客户端，`HoltFsFileSystem.appendFile` 均按 `capabilities().revision_chain` 分流，不再在 `current_only` 下因 `current_revision_id == null` 误报 `conflict`。

---

## 2. Phase 1 — SSOT 常量 + `PgKernelEmitter` 骨架 + 基础 helpers + 静态门禁

### 交付项

- **`crates/core/src/error.rs`**：
  - 为全部 20 个 `ErrorCode` 实现 `pub const fn pg_sqlstate(self) -> &'static str`（`P0101..P0120`，与 0024 §5.1 一一对应）及 `pub fn from_pg_sqlstate(state: &str) -> Option<Self>`；
  - 新增单测：`ALL_CODES` 双射无碰撞、全落 `P0101..=P0120` 区间。
- **`crates/schema/src/kernel/mod.rs` & `ident.rs`**：
  - 定义 `KernelEmitConfig { managed_schema, layout, runtime_role, kernel_version }`、`EmittedKernelBundle { kernel_sql, kernel_sql_sha256, grants_sql, column_usage, function_names }`、`KERNEL_CONTRACT_VERSION: u32 = 1`；
  - 实现 `TableRefs`（基于 `ContractDescriptor` + `ValidatedLayout`，`managed` / `bound-full` / `bound-current_only` 三臂），所有表/列/schema/role 标识符均经 `quote_pg_ident`；查列失败返回 `ErrorCode::Internal`（D-impl-3）。
- **`crates/schema/src/kernel/helpers.rs` & `meta.rs`**：
  - 生成基础共享函数（全部 `SECURITY INVOKER` + `SET search_path = ''`）：
    - `_raise_fs_error(p_sqlstate, p_code, p_message, p_hint, p_path, p_constraint, p_retryable)`：固定 6 键 JSON `DETAIL`，默认 hint 从 `ErrorCode::default_hint()` 注入；
    - `_canonical_fp(p_keys text[], p_vals text[]) RETURNS text`：`ORDER BY k COLLATE "C"` + `pg_catalog.to_json(v)::text` 紧凑 JSON；
    - `_uuid_v7() RETURNS uuid`：纯 SQL 48-bit 毫秒时间戳 + version 7 + variant `10xx`；
    - `_validate_name(p_name text)`：长度 `1..=255`、禁 `/` / `.` / `..` / NUL / Unicode `Cc`（与 `schema/0003` 一致）；
    - `_lock_idem(p_ws uuid, p_key text)`（`p_ws::text || ':' || p_key`）与 `_lock_tree(p_ws uuid)`（`'tree:' || p_ws::text`）；
    - `capabilities() RETURNS jsonb`（返回 `layout_mode` / `revision_chain` / `kernel_version` / `kernel_contract_version` / `layout_contract_version` / `layout_fingerprint` / `schema_version`）。
- **静态安全扫描测试（`crates/schema/src/kernel/tests.rs`）**：
  - 剥离注释与字面量后断言三臂均：`0 EXECUTE`、`0 format(`、`0 SELECT *`、`0 RETURNING *`、每个函数均含 `SECURITY INVOKER` 与 `SET search_path = ''`、无未 quote 的 schema 限定标识符；
  - PG 17 集成测试（`#[ignore]` 纳入 `test-contract`）：`proptest` 随机生成含引号/换行/Unicode/反斜杠的键值对，断言 PG `_canonical_fp` 与 Rust `holtfs_db::shared::fingerprint` **逐字节一致**；验证 `_uuid_v7()` 符合 RFC 9562 version 7 与单调序。

### 退出判据

- `cargo build && cargo test --workspace` 绿；
- `make fmt-check clippy clippy-strict error-redaction-lint doc` 全绿；
- PG 17 上 `_canonical_fp` `proptest` 与静态门禁全绿。

---

## 3. Phase 2 — 全量公开函数发射器 + Manifest 核对 + Golden 快照

### 交付项

- **`crates/schema/src/kernel/ops_tree.rs`**：
  - `op_resolve_path`、`op_get_node`、`op_list_children`、`op_find`（`limit + 1` → `P0111` `max_find_results`）、`op_grep`（PG 14+ `CYCLE id SET is_cycle USING path_ids` 环检测 → `P0120`；空/控制字符 pattern → `P0107`；`strpos`/`LOWER()`；`limit + 1` → `P0111` `max_grep_results`；`max_output_bytes` 字节预算累加 → `P0111` `max_output_bytes`）。
- **`crates/schema/src/kernel/ops_write.rs`**：
  - `op_create_node`（先 `_lock_idem` 再查 `op_log` 再 `_lock_tree`、配额检查、树+内容写入、`current_only` 单条 INSERT + 首次回执）；
  - `op_write_content`（`full` 档 CAS + revision/metadata 写入；`current_only` 拒绝 `base_revision_id`、无 base 覆写 + 首次回执）；
  - `op_edit_text`（单 RTT 原子 inline 文本精确替换 + 重算 sha256/size + 按档位写回）；
  - `op_move_node`（祖先链环检测 + 同级唯一 + `op_log.detail` 记录 `from_parent`/`from_name`）；
  - `op_soft_delete`（非空非递归 → `P0110` `not_empty`；递归 CTE 软删返回计数）；
  - `op_restore`（恢复节点/子树 + 同级唯一检测）。
- **`crates/schema/src/kernel/ops_history.rs`**：
  - `op_read_current`（两态 `versioned` / `unversioned` envelope）、`op_read_revision`（`current_only` 存根抛 `P0105`）、`op_query_ops`、`op_log_operation`、`op_lookup_write_result`（`full` 存根抛 `P0105`）、`op_undo_node`（`current_only` 抛 `P0105`）、`op_undo_to`（0013 会话级 savepoint 前滚补偿，`abort` 策略单事务原子，`current_only` 抛 `P0105`）。
- **`crates/schema/src/kernel/ops_coord.rs`**：
  - Staging：`op_begin_staging`、`op_get_staging`、`op_append_staged`、`op_commit_staged`（完整支持 `write` / `edit` / `mkdir` / `move` / `remove` / `restore` 6 种 `StagedOp`，内层幂等键严格为 `'staging:' || p_session_id::text || ':' || rec.id::text`）、`op_abort_staged`（含 `expire_before` 分支）；
  - Upload：`op_create_upload`、`op_get_upload`、`op_commit_upload`（按档位返回 `StoredUploadResult` envelope）、`op_abort_upload`（含 `expire_before`）；
  - Lease & GC：`op_acquire_lease`、`op_release_lease`、`op_referenced_object_keys`（`current_only` 包含 tombstone，`schema/0005` §4）。
- **门禁与测试**：
  - 三臂 `column_usage` 与 `ContractDescriptor` manifest 机械核对单测；
  - 函数级 golden 快照测试（覆盖 `managed`、`bound-full`、`bound-current_only`）；
  - 全量静态安全扫描（Phase 1 门禁扩至全 28 函数）。

### 退出判据

- 全量 3 臂 × 全函数在真实 PG 17 上 `CREATE OR REPLACE FUNCTION` 语法与类型检查零报错；
- 静态安全门禁、`column_usage == manifest` 断言、golden 快照、`make fmt-check clippy-strict error-redaction-lint` 全绿。

---

## 4. Phase 3 — 控制面接线（`migrate` / `control['pg_kernel']` / `doctor` / `kernel emit`）

### 交付项

- **`crates/schema/src/kernel/install.rs`**：
  - `install_pg_kernel(conn, &KernelEmitConfig) -> Result<KernelInstallReport, FsError>`：单事务执行 `kernel_sql` 并 upsert `holtfs.control['pg_kernel']`（载荷见 0024 §7：`kernel_contract_version` / `kernel_version` / `layout_mode` / `revision_chain` / `layout_fingerprint` / `kernel_sql_sha256` / `function_count`）；
  - `verify_pg_kernel(conn, &KernelEmitConfig) -> Result<KernelVerifyReport, FsError>`（只读）：比对 `holtfs.control['pg_kernel']` 与 `capabilities()`，并查 `pg_proc` 验证全部函数 `prosecdef = false`、`proconfig` 含 `search_path=""`、函数集完备、规范化定义 checksum 无漂移。
- **`crates/cli/src/`**：
  - `migrate up`：PostgreSQL 迁移完成后默认同步安装/刷新 PG 函数内核（`--no-kernel` 可显式跳过以兼容纯旧部署）；对 `bound` 模式先 claim `layout_fingerprint` 再安装匹配该布局的函数并写 `pg_kernel` 控制行；
  - `doctor`：新增 `pg_kernel` 诊断项（报告未安装 / 版本漂移 / checksum 漂移 / `SECURITY DEFINER` 违规 / `search_path` 违规）；保持只读；
  - 新增 `holtfs kernel emit --config <holtfs.yaml> [--runtime-role <role>] --out <dir>`：导出确定性 `kernel.sql`、`grants.sql`、`control.sql`（及 `managed` 扩展包）供宿主纳入自身 DBA/CI 审阅流水线。
- **测试**：
  - `crates/cli/tests/doctor_contract.rs` 新增 sabotage 用例：篡改某个函数为 `SECURITY DEFINER`、修改函数体造成 checksum 漂移、删掉一个公开函数 → 断言 `doctor` 精准定位失败项。

### 退出判据

- `SCHEMA_VERSION` 保持 4（零新表 DDL）；
- `doctor_contract`（含新增 3 个 sabotage）与 `examples/legacy-adoption` 全绿；
- `holtfs kernel emit` 重复执行字节级确定性（diff 为空）。

---

## 5. Phase 4 — Rust `PgRpcAdapter` + 复跑既有 PG 契约矩阵 + 混部并发验证

### 交付项

- **`crates/db/src/postgres/rpc_adapter.rs`**：
  - 实现 `PgRpcAdapter`（`impl DbAdapter for PgRpcAdapter`，object-safe，`Arc<dyn DbAdapter>` 编译期断言）；
  - 全部方法单次调用 `SELECT * FROM "<schema>"."op_*"(...)`；
  - 自治模式走自身 `PgPool`；宿主事务模式（`OpCtx.tx = Some(&mut *tx)`）在调用前自动 `SAVEPOINT holtfs_op`、成功 `RELEASE`、失败 `ROLLBACK TO SAVEPOINT` 并通过 `ErrorCode::from_pg_sqlstate` + `DETAIL` JSON 无损还原 `FsError`（绝不读取 `CONTEXT`）；
  - open 期只读调用 `capabilities()` 校验 `kernel_contract_version` 与 `layout_fingerprint`。
- **复跑既有全套验证**：
  - 接入 `contract_matrix`（PG 3 臂 `managed` / `bound-full` / `bound-current_only` × `{memory, local, s3}`，有凭证含 `oss`），零断言放宽跑通全部 P1/P2/L1/INV/Savepoint/Undo/Staging/Upload/Adopt/GC 用例；
  - `layout_gates` 跑通正反全部门禁（含撤销单列必需权限后调用函数返回 `42501`）；
  - `examples/legacy-adoption` 端到端跑通。
- **专项验证（关闭 Spike 最高风险项）**：
  - **混部并发套件**（D-impl-6）：双连接并发——连接 A 用 `PostgresAdapter`，连接 B 用 `PgRpcAdapter`——同时对同一 workspace 发起：
    1. 同幂等键同载荷 `create_node` / `write_content` → 仅执行一次，两侧回放一致；
    2. 同幂等键异载荷 → 严格一成一 `idempotency_conflict`；
    3. 并发 `move_node` + `soft_delete` → 无孤儿存活子节点；
    4. 跨实现 `commit_staged`（A append、B commit 与反向）→ payload 解释完全一致。
  - **损坏树环检测测试**：手工构造 `parent_id` 环后调 `op_grep` → 断言返回 `internal`（`P0120`），不死循环；单行超大文本触发 `max_output_bytes` → 返回 `quota_exceeded`（`P0111`）。
  - **大样本计划缓存复测**：10k 节点倾斜分布 workspace 跑 `EXPLAIN ANALYZE`，确认索引命中且无大表 Seq Scan 退化。
  - **PG 15 / 16 / 17 矩阵回归**：testcontainers 跑通三代 PG 核心套件。

### 退出判据

- 既有 PG 3 臂契约矩阵经 `PgRpcAdapter` 100% 全绿；
- 混部并发套件、环检测/预算测试、PG 15/16/17 矩阵与 10k 节点计划复测全部通过并记录基线延迟；
- `make fmt-check clippy clippy-strict error-redaction-lint doc` 全绿。

---

## 6. Phase 5 — `pg_tle`（Supabase）与 Pigsty `pgext` 纯 SQL 扩展打包

### 交付项

- **`crates/schema/src/kernel/packaging.rs`**：
  - **Supabase `database.dev`（`pg_tle`）产物**：
    - `pgtle_extension.sql`（含 `managed` 表 DDL + 全部函数 + `holtfs.control['pg_kernel']` 写入，零 `CREATE EXTENSION`、零 `pg_trgm`、零 superuser 依赖）；
    - `post_install_grants.sql`（显式参数化 runtime role 创建/绑定、`USAGE`、`EXECUTE`、最小表 DML、`control` 只读；附 Supabase `service_role` / 自定义最小权限角色示例）。
  - **Pigsty `pgext` 产物**：
    - `holtfs.control`（`trusted = true`、`superuser = false`、`relocatable = false`、`schema = 'holtfs'`）+ `holtfs--<ver>.sql`；`superuser = false` 必需，否则扩展对象归 bootstrap superuser，非 superuser owner 无法执行 `post_install_grants.sql`；
    - `packaging/pgext/` 下的目录元数据与打包 recipe 草案。
- **容器实测（纳入 Makefile 目标与 CI job）**：
  - `supabase/postgres`（PG 17 + `pg_tle` 1.4.x / 1.5.x）：非 superuser `pgtle_admin` 安装 → 执行 `post_install_grants.sql` → 非 superuser runtime 角色跑通端到端读写/grep/staging/undo；
  - Vanilla PG 17：非 superuser DB owner `CREATE EXTENSION holtfs;` 实测通过。

### 退出判据

- 两种纯 SQL 扩展形态在容器化非 superuser 环境下均一键安装并跑通端到端操作；
- `holtfs doctor` 对「通过 `pg_tle` 安装」与「通过 `CREATE EXTENSION` 安装」的库均返回全 PASS。

---

## 7. Phase 6 — TypeScript 零 FFI 薄客户端标杆 + 端到端虚拟 Bash + 文档/Skill 收口

### 交付项

- **零 FFI TypeScript 薄客户端（`@holtfs/pg` 或 `@holtfs/sdk` 0.3 零 FFI 后端）**：
  - 零 napi-rs / 零原生二进制，纯 TypeScript 支持 macOS arm64、Linux x64/arm64、Windows、Node 20–24 与 Edge；
  - DB 侧：支持 `pg.Pool`（自治模式）与 `withTx(pgClient / Drizzle tx)`（自动 `SAVEPOINT holtfs_op` / `RELEASE` / `ROLLBACK TO SAVEPOINT`）；
  - 错误侧：30 行标准解包器还原 `P0101..P0120` + `DETAIL` JSON 为 `HoltFsError`（不读 `CONTEXT`，脱敏兜底）；
  - 存储侧：薄 `StorageBackend` 接口 + 官方原生适配器（`@aws-sdk/client-s3`、阿里云 OSS、`@supabase/storage-js`、内存）+ `Managed | Borrowed` locator 防线；
  - 跨语言 parity：通过 `sdk-contract/fixture-v1.json` 共享行为套件 + 真实 PG 17（`managed`、`bound-full`、`bound-current_only`）同事务提交/回滚/savepoint 恢复测试。
- **端到端 Agent Bash Harness（回到仓库初心）**：
  - 补齐 L2 虚拟 Bash 高频能力：`edit`（直调单 RTT `op_edit_text`）、`diff`、`savepoint`、`undo --to`、以及 **`readonly` | `staging` | `direct` 写模式**；
  - 开放 **`registerCommand(name, handler)`** 允许宿主注册自定义业务命令参与 Unix 管道；
  - 提供开箱即用 **`createHoltfsBashTool()`**（Vercel AI SDK / 标准 JSON Schema Tool 工厂，自动内嵌精炼版 `skills/holtfs/` 提示词 + 输出字符/Token 预算控制）；
  - 同步修复既有 [sdk-node/src/just-bash-fs.ts](../../sdk-node/src/just-bash-fs.ts#L84-L96) 在 `current_only` 下 `appendFile` 误报 `conflict` 的 bug，并在 `current-only.test.js` 补测 `HoltFsFileSystem`（D-impl-7）。
- **文档与 Skill 同步收口（AGENTS.md 同 PR 义务）**：
  - 更新 `docs/errors.md`、`skills/holtfs/errors.md`（补充 `SQLSTATE P01xx` 对应关系与 `op_edit_text`）；
  - 更新 `skills/holtfs/commands.md`、`skills/holtfs/recipes.md`、`skills/holtfs/SKILL.md`（补 `edit`/`diff`/`savepoint`/`staging` 写模式与零 FFI 同事务配方）；
  - 更新 `README.md`、`docs/sdk.md`、`CHANGELOG.md`（并同步补齐 P5/P7/P8 既有文档滞后）；
  - `0024` 与本 spec 状态翻转 `Implemented`，同步 `specs/README.md` 与 `docs/index.md`。

### 退出判据

- 零 FFI TS 客户端在 macOS arm64 与 Linux x64 零原生编译安装通过；
- 端到端场景测试通过：真实 PG 17 上用 `withTx` 同事务写业务表 + 文件，用 `createHoltfsBashTool`（含自定义业务命令 + `edit` + `staging` 模式审批提交）跑通完整 Agent 任务链；
- 全部文档/skill 一致性测试、`git diff --check`、CI 门禁全绿。

---

## 8. Follow-up（后续独立项）

- **纯 Go（`CGO_ENABLED=0`，直连 `pgx.Tx`）与纯 Python（纯 wheel，直连 `asyncpg`/`psycopg` + LangGraph/DeepAgents 适配）零 FFI 薄客户端**：复用 Phase 1–5 内核与 Phase 6 契约；
- **Rust CLI `holtfs mcp` 子命令**：将受限虚拟 Bash + `diff`/`undo`/`staging` 直接暴露为本地/远程 MCP Server；
- **FFI 桥接 crates 退场评估**（ADR-0013 §Decision 7）：在 Go/Node/Python 零 FFI 薄客户端全部通过 parity 与真实生产验证后另立 ADR 决定是否归档 `sdk-ffi` / `sdk-node` / `sdk-python` 原生桥。

---

## 9. Cross-references

- ← [ADR-0013](../../docs/adr/0013-pg-static-function-kernel.md)（架构决策）
- ← [0024-pg-kernel-emitter-design](./0024-pg-kernel-emitter-design.md)（设计 SSOT）
- ← [`docs/research/spike-pg-kernel-emitter.md`](../../docs/research/spike-pg-kernel-emitter.md)（Step 1 取证与 15 项修订清单）
- ← [0018-p6-db-layout-impl-plan](./0018-p6-db-layout-impl-plan.md)、[0022-p7-current-only-impl-plan](./0022-p7-current-only-impl-plan.md)、[0023-p8-native-oss-impl-plan](./0023-p8-native-oss-impl-plan.md)（实施计划结构与退出判据先例）
