# 9000 Deferred findings backlog

Status: Living document · Last updated: 2026-08-22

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

## D-005 · 取消语义不以 `FsError` 形态暴露

**事实**：FFI 层的取消产生 `FfiError::cancelled()`（`code=timeout`、`constraint=operation_cancelled`），但四个语言 SDK 都在包装层把它替换为各自生态的取消语义：Go 返回 `context.Cause(ctx)`、Node 抛 `AbortError`、Python 抛 `asyncio.CancelledError`。结构化错误在此处**有意**不透传。

**不做的理由**：这是正确的生态适配。调用方用 `context`/`AbortSignal`/`asyncio.CancelledError` 判断取消是各语言的惯例，强行要求他们改用 `FsError.code == "timeout"` 反而更差。

**登记的原因**：它是「结构化错误跨边界无损保留」这条通则的**已知例外**，需要在文档中写明，避免被当成回归。

**重新评估的触发条件**：出现「需要区分『调用方主动取消』与『服务端超时』」的实际需求。

## Cross-references

- ← [`schema/0003-name-integrity-contract`](../schema/0003-name-integrity-contract.md) D3-2（D-001 的来源）
- ← [`0009-agent-output-integrity-design`](./0009-agent-output-integrity-design.md)（同批 review 中已修复的部分）
