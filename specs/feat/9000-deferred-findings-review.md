# 9000 Deferred findings backlog

Status: Living document · Last updated: 2026-12-10

本文件登记**已确认为真、但有意不在当前范围内修复**的发现。每条必须写明：证据、不做的理由、以及触发重新评估的条件。

不属于本文件的：已修复的问题（进 CHANGELOG）、未经核实的猜测（先核实）、风格偏好（不登记）。

## D-001 · SQLite `migrate()` 缺少单迁移原子性

**来源**：[`schema/0003`](../schema/0003-name-integrity-contract.md) D3-2 的「未做而记录在案」。

**事实**：`holtfs_schema::migrate()` 对每个版本的 SQL **逐条语句执行**，不包裹事务。单条迁移中途失败会留下半应用状态。

**当前影响有限的原因**：v1/v2/v3 的 SQLite 迁移都由「建表 / 建索引 / `INSERT OR IGNORE` 记账」构成，全部幂等，重跑即收敛（`sqlite_v2_migration_resumes_after_version_row_is_lost` 已钉死该恢复路径）。

**不做的理由**：改造本身有风险，而当前没有非幂等的 SQLite 迁移需要它。

**重新评估的触发条件**：要给 SQLite 补 `nodes.name` 的 CHECK（需整表重建，非幂等），或引入任何非幂等 SQLite 迁移。届时**必须先**让 `migrate()` 具备单迁移原子性——否则中途失败会破坏 `holtfs_nodes`，而 `holtfs_revisions.node_id` 与自引用 `parent_id` 都指向它。

## D-002 · 节点配额统计包含软删除节点

**事实**：`max_nodes_per_workspace` 的计数查询是 `SELECT COUNT(*) FROM …nodes WHERE workspace_id=?`，不带 `deleted_at IS NULL`（`db/src/sqlite/adapter.rs`、`db/src/postgres/locks.rs`）。软删除的节点仍占配额。

**双方言一致**，因此不是分歧问题，而是一个未言明的产品语义选择。

**不做的理由**：当前行为可辩护——软删除的节点仍占存储与 revision 链，把它计入配额可以防止「反复 create/rm 绕过配额」。改为只计 live 节点需要先定义清楚「软删除节点何时真正释放配额」（与 GC 的关系），属于产品决策而非缺陷修复。

**重新评估的触发条件**：出现「rm 之后仍报 `quota_exceeded`」的实际使用反馈，或引入 hard-delete / 保留期策略时一并定义。

## D-003 · 子树递归 CTE 无深度上限

**事实**：`find` / `grep` 的子树 CTE 与 `build_path` 的父链遍历都没有深度上限。极深的树会产生长时间查询。

**现有缓解**：`build_path` 有 `HashSet` 环检测；`find`/`grep` 有 `operation_timeout` / `grep_timeout` 兜底并返回结构化 `timeout`；路径段数受 `max_nodes_per_workspace` 间接约束。两方言行为一致。

**不做的理由**：超时已提供有界失败语义，深度上限只是把同一个失败提前并使消息更精确，收益小于新增双方言 SQL 表达式的分歧风险。

**重新评估的触发条件**：出现深树导致的超时被误判为后端故障，或需要在超时之前给出「树太深」的可操作提示。

## D-004 · sdk-node 的 `operation_id` 与 `remove()` 返回类型与其余三端不一致

**事实**：
- `operation_id` 在 napi 层是 `u32`（`sdk-node/src/lib.rs`），而 FFI / Python / Go 侧是 `u64`；
- `remove()` 在 napi 层返回十进制字符串，TS 侧经 `Number(...)` 转换，超过 2^53 会丢精度。

**当前无实际 bug 的原因**：Node client 自管 ID 空间且限制在 `1..=0xffff_ffff`；`remove()` 的返回值是单次软删除影响的节点数，达到 2^53 需要单次删除九千万亿个节点。

**不做的理由**：修复需要改 napi ABI（改用 `BigInt` 或 `i64`），会波及 Node SDK 的公开类型，收益是消除一个当前不可达的边界情况。

**重新评估的触发条件**：Node SDK 的下一次 breaking 变更窗口（与其他 ABI 调整合并落地），或 `operation_id` 改为由 native 侧分配。

**2026-09-30 已处置**（0022 Phase 7 / D-impl-7）：napi `operation_id` u32→i64（约 35 处，负值结构化拒绝）、`remove()` 返回 `i64`（TS 保持 `number` + `isSafeInteger` 校验）、`#allocateOperationId` 在 `Number.MAX_SAFE_INTEGER` 内回绕，随 SDK 0.2.0 发布。证据：`test-sdk-node` 容器门禁、`test-sdk-node-contract` 与 `test-sdk-go-contract`（含 current_only 场景）全绿、`sdk-version-check` 绿。

## D-005 · 取消语义不以 `FsError` 形态暴露

**事实**：FFI 层的取消产生 `FfiError::cancelled()`（`code=timeout`、`constraint=operation_cancelled`），但四个语言 SDK 都在包装层把它替换为各自生态的取消语义：Go 返回 `context.Cause(ctx)`、Node 抛 `AbortError`、Python 抛 `asyncio.CancelledError`。结构化错误在此处**有意**不透传。

**不做的理由**：这是正确的生态适配。调用方用 `context`/`AbortSignal`/`asyncio.CancelledError` 判断取消是各语言的惯例，强行要求他们改用 `FsError.code == "timeout"` 反而更差。

**登记的原因**：它是「结构化错误跨边界无损保留」这条通则的**已知例外**，需要在文档中写明，避免被当成回归。

**重新评估的触发条件**：出现「需要区分『调用方主动取消』与『服务端超时』」的实际需求。

## D-006 · bound privilege 门不校验映射列的 exactness

**来源**：[`0020`](./0020-p6-db-layout-review.md) R10。

**已处置（2026-09-30，[0022](./0022-p7-current-only-impl-plan.md) Phase 3+5 / D-impl-9）**：
触发条件已至并已收口（0019 引入 `revision_chain` 档位，manifest 随档位分形）——

- manifest 按档位从 compiled plan 机械聚合：`grant_manifest` 接收 profile，
  current_only 不编译也不访问 revisions/revision_metadata 的语句，nodes 内未映射列
  零权限门继续生效；`crates/db/src/postgres/plan.rs` 的
  `statement_usage_matches_descriptor_manifest` 对 managed/bound-full/bound-current-only
  三种计划做两态机械核对（含内容 INSERT/UPDATE、回执读写与 tombstone 引用扫描的
  列权限）。
- 最小授权的运行时证明（同 0018 的方法论）：契约矩阵第四臂
  `PostgresBoundCurrentOnly` 以「恰为 current_only manifest 的角色」跑全部生命周期
  套件（`make test-contract` 12 组合）；`layout_gates.rs` 的
  `current_only_layout_gates_accept_and_reject` 覆盖少授一列必需权限
  （REVOKE UPDATE content_hash → open 拒绝）与未映射列授权（→ 拒绝）；
  多授一个未映射列由 doctor provenance 检出（`doctor_contract.rs` 的
  `doctor_reports_current_only_layout_privileges`：layout_privileges FAIL 且
  provenance 列出该列）。

D-006 原论证按 D-impl-9 收敛：映射列权限 exactness 仍不强制（bound 绑定宿主既有表，
历史授权天然存在，且 HoltFS 编译期只发射 manifest 内语句），不伪称 exactness；边界
保持在「未映射列零授权 + manifest 按档位齐备」。该论证不声称门禁会遍历全库所有
未绑定表。

~~**事实**~~（处置前状态，存档）：`bound_privileges_status` 对**未映射列**逐一查零
（SELECT/INSERT/UPDATE/REFERENCES），但对**映射列**只查 manifest 要求的权限是否
**齐全**，不查是否**多余**。宿主给某个映射列多授一个 UPDATE，门禁放行。原措辞
「运行时角色恰持有 per-column manifest 权限」强于实现；doctor pass 文案已按实际
强度陈述（manifest 权限齐全 + 未映射列零权限），provenance 输出实际生效的授权全集。

## D-007 · `TableSql::col()` 缺映射时静默回退 canonical 名

**来源**：[`0020`](./0020-p6-db-layout-review.md) R11。

**已处置（2026-09-30，[0022](./0022-p7-current-only-impl-plan.md) Phase 2 / D-impl-4）**：
`TableSql::col` / `pcol` / `projection` / `partial_projection` / `insert_columns` 与 usage
注册（`record`）全链改返 `Result` 并在 `compile()` 传播——managed/bound 都先验证逻辑名
属于当前 descriptor 列集，bound 再要求实际映射存在；未知列或缺映射在任何 SQL 成形前
返回结构化 `internal`，canonical 名静默回退已移除，无 panic/unwrap。既有
`golden_managed_sql_matches_reviewed_literals` / `bound_rendering_quotes_and_aliases` /
`statement_usage_matches_descriptor_manifest` 原样通过，证明 full 输出逐字节不变。

证据测试（`crates/db/src/postgres/plan.rs`）：

- 缺映射：`column_lookup_fails_fast_on_missing_bound_mapping`（含 projection 同路径）；
- 映射完整但请求 descriptor 之外列：`column_lookup_fails_fast_on_unknown_logical_column`
  （managed + bound；col/pcol/partial_projection/insert_columns/record 全入口）；
- current_only 的 nodes 误用 full revisions 逻辑名：
  `current_only_nodes_reject_full_revision_column_names`（`storage`/`status` 拒绝，
  内容列正常解析）。

~~**事实**~~（处置前状态，存档）：`TableSql::col()` 在物理映射表里查不到逻辑列时回退
canonical 名；当时靠「映射完备性由 `DbLayout` 校验保证」论证不可达。0022 引入
current_only 档位后映射形状随档位分形，2026-09-29 复审裁定构造点检查不足以关闭本条，
按上述方案落地。

## D-008 · 混合大小写 managed schema 在 `kernel emit` / `migrate` 中会指向两个 schema

**来源**：0025 Phase 5 实现时发现（`holtfs kernel package` 已在本阶段 fail-closed 关闭该路径）。

**事实**：`validate_schema_name`（`crates/core/src/config.rs`）接受任意 ASCII 字母，因此
`HoltFS` 是合法 schema 名；但 `holtfs_schema::plan()` 的 `substitute_schema`
（`crates/schema/src/lib.rs`）以**未引用**标识符文本替换 schema，PostgreSQL 会把它折叠成
`holtfs`，而 `KernelEmitConfig` / `quote_pg_ident` 生成函数与 `holtfs.control` 时保留大小写
`"HoltFS"`。结果是 managed DDL 落在 `holtfs`，函数却尝试创建在 `"HoltFS"`，安装必然失败
（`holtfs kernel emit` 导出的 SQL 与 `holtfs migrate up --database-schema HoltFS` 同样受影响）。

**本阶段的处置**：`KernelPackageConfig` 的 `managed_schema` 增加 `validate_package_schema`
（要求已是小写）并返回 `invalid_input`，纯 SQL 扩展包不会产出安装即失败的 SQL。

**不在这里修复的理由**：统一修复需要改 `substitute_schema` 的引用策略或收紧
`KernelEmitConfig`，会影响既有 `kernel emit` / `migrate` 行为与 golden 快照，超出 Phase 5
的打包范围。

**重新评估的触发条件**：出现非小写 managed schema 的实际部署需求，或下一次 `holtfs kernel
emit` / `migrate` 行为变更窗口。修复形态：让 `substitute_schema` 输出经 `quote_pg_ident` 的
schema 引用，或在 `KernelEmitConfig::from_layout` / `new` 统一拒绝非小写 schema。

## D-009 · `pgext` 未产出 `holtfs--<old>--<new>.sql` 升级脚本模板

**来源**：[`0024`](./0024-pg-kernel-emitter-design.md) §8.2 提到「升级脚本模板」；[`0025`](./0025-pg-kernel-emitter-impl-plan.md) §6 Phase 5 的交付项只要求 `.control` + `holtfs--<ver>.sql`，本阶段按 impl-plan 执行。

**事实**：`holtfs kernel package` 只发射当前版本的完整安装脚本；`ALTER EXTENSION holtfs UPDATE`
需要 `holtfs--<old>--<new>.sql`，因此跨版本升级目前只能 `DROP EXTENSION` 后重装（会删除 managed
表，破坏数据）。

**当前影响有限的原因**：包内所有 DDL 都是幂等的（`CREATE TABLE IF NOT EXISTS`、约束
`DROP ... IF EXISTS` + `ADD`、迁移行 `ON CONFLICT DO NOTHING`、函数 `CREATE OR REPLACE`、控制行
upsert），把同一份 `holtfs--<new>.sql` 作为升级脚本手工执行即可完成等价升级；缺的只是 PG 识别
的 `<old>--<new>` 文件名与自动化。

**重新评估的触发条件**：第一次需要跨版本原地升级（`ALTER EXTENSION holtfs UPDATE`）时。修复
形态：让打包器接受 `--previous-version`，发射内容相同、仅文件名不同的
`holtfs--<old>--<new>.sql`，并在 `manifest.json` 登记。

## D-010 · MCP 写命令分类与 shell registry 是两份手写列表

**来源**：0026 Phase 3 独立 review。

**事实**：`crates/cli/src/mcp.rs` 的 `is_write_command` 硬编码
`mkdir/mv/cp/rm/restore/undo`，而真实命令集由 `holtfs_shell::CommandRegistry::builtins()`
（`crates/shell/src/commands/mod.rs`）注册。当前两份列表一致，且 `commands_doc_covers_the_registry`
钉死了文档与 registry；但两者之间没有一致性测试。

**风险**：未来新增一个 mutating builtin 而忘记同步 `is_write_command` 时，`readonly` / `staging`
模式会经 `Shell::exec` 直接执行它，绕过写模式闸门。

**不在这里修复的理由**：正确形态是让 `CommandRegistry` 暴露每个 handler 的 mutating 元数据并
由 registry 派生分类；这会改动 shell 公开面与全部 handler 注册点，超出 0026 Phase 3 的
CLI/MCP 范围。

**重新评估的触发条件**：下一次新增 shell 内建命令时。修复形态：`CommandHandler` 增加
`fn is_mutating(&self) -> bool`（或 registry 注册表携带 flag），`is_write_command` 改为查询
registry，并加一个遍历 `builtins()` 的表驱动测试。

## Cross-references

- ← [`schema/0003-name-integrity-contract`](../schema/0003-name-integrity-contract.md) D3-2（D-001 的来源）
- ← [`0009-agent-output-integrity-design`](./0009-agent-output-integrity-design.md)（同批 review 中已修复的部分）
- ← [`0020-p6-db-layout-review`](./0020-p6-db-layout-review.md)（D-006 / D-007 的来源）
