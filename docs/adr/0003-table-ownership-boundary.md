# ADR-0003: 表所有权边界——HoltFS 只碰 `holtfs` schema

**Status:** Superseded by [ADR-0010](0010-logical-contract-physical-layout.md)（「永不读写 `holtfs` schema 之外任何表」的绝对形式；通用表挂载排除、`tx.query` 排除、事务共享 ≠ 表交集、SDK saga 替代路径经 ADR-0010 §Decision 6 原样承接）
**Date:** 2026-08-15

## Context

HoltFS 住在宿主自己的业务库里（这正是 §1 差异化第 1 条「同事务域」的前提）。既然共处一库，就必须回答：**HoltFS 能不能读写 `holtfs` schema 之外的表？**

三股力量在拉扯：

1. **诱惑一：通用表挂载。** 把任意业务表映射成目录与文件，是 TigerFS 走的路，能力上限显然更高。
2. **诱惑二：SDK 的第三层事务能力。** [`spike-external-transaction-handle`](../research/spike-external-transaction-handle.md) 证明，Node/Python 宿主的事务活在各自 driver 的连接里，无法与 napi/PyO3 内部的 sqlx 连接合并（PG 事务边界即连接边界）。要让 SDK 用户也获得「文件写入与业务写入原子提交」，唯一等价路径是 HoltFS 持有事务并暴露 `tx.query(sql, params)`，让宿主的业务 SQL 经由 HoltFS 的连接执行。
3. **约束：安全边界。** L2 shell 直接消费 agent 产生的字符串，是 prompt injection 的天然靶子。若 HoltFS 的数据库连接拥有业务表权限，一次注入的可触及范围就是整个业务库。

不决策的后果：实现期会为了某个报表需求顺手 join 业务表，边界一旦破一次就再也回不去，且安全论证随之作废。

## Decision

**与 fs 相关的表（`nodes` / `revisions` / `op_log` / `workspaces`）全部托管给 HoltFS，位于可配的 `holtfs` schema 内；宿主业务表由宿主自行处理。二者没有交集——HoltFS 永不读写 `holtfs` schema 之外的任何表，也永不提供访问业务表的 API。**（已落地为 anchor spec §2 硬约束 6）

由此排除两条路径：通用 DB 表挂载；以及「让宿主业务 SQL 经 HoltFS 执行」的 `tx.query` 逃生舱。

**必须讲清的一条推论——事务共享不等于表交集**：`OpCtx.tx` 让 HoltFS 在宿主的连接上写**自己的**表，不因此获得任何访问业务表的能力。PG 的事务边界是**连接级**的，表所有权是**表级**的，两者正交，本决策与外部事务句柄机制并行不悖。审计闭环的 `JOIN` 方向同理：由宿主发起，HoltFS 侧永不 join 业务表。

**SDK 的替代路径**：Node/Python 用户需要「文件写入与业务写入一起成败」时，走 staging 可补偿两步提交（业务事务提交成功后 `commit_staged`，失败则 abort，残留对象交孤儿 sweeper）。这是应用层 saga，不是原子性承诺，文档必须如实措辞。

## Consequences

### Benefits

- **DB 权限最小化成为可能（最大红利）**：因为 HoltFS **承诺**只读写 `holtfs` schema，宿主可以给它一个仅授予该 schema 权限、对业务表零授权的数据库角色。这把「让 agent 碰生产库」从信任问题降级为权限问题——即便 L2 shell 被 prompt injection 攻破，可触及边界也被数据库权限系统钉死在 workspace 文件树内。安全模型文档须给出该角色的 SQL 模板。`holtfs doctor` 在 **PostgreSQL** 上检出被授予超额表权限的连接并告警；**SQLite** 无 schema/role 模型，隔离靠 DB 文件权限与进程边界（见 `docs/sdk.md`），doctor 不模拟 PG 角色探测。
- **职责边界清晰**：HoltFS 永远不需要理解宿主的数据模型，schema 契约（§5）得以保持小而稳定。
- **与 BYO-schema、schema 命名空间可配（`DbConfig.schema`）自洽**：「跑在别人的库上」成为可真实交付的承诺。

### Costs / Risks

- **SDK 用户拿不到第三层事务能力**（与业务表的原子性），只能用 saga 补偿。这是 §1 差异化第 1 条适用范围受限的直接原因，必须在 README 与 SDK 文档中如实说明，不得含糊。
- **放弃通用表挂载的能力上限**——但该能力本就超出 workspace 固定 schema 的需求，且属 TigerFS 领域。
- **实现期的持续风险**：为便利而 join 业务表是很容易发生的无意违反（例如做一个「按用户统计文件数」的报表）。建议将本约束升格为 `AGENTS.md` 的 Project Rules 红线，与「迁移只在 `holtfs-schema`」同级，并在 review 清单中列为必查项。

## Alternatives Considered

- **提供参数化 `tx.query(sql, params)` 逃生舱**——能让三种语言的能力完全一致，且参数化绑定仍满足 SQL 注入零容忍。严格说它并不违反 §7 对 `DbAdapter` 形状的约束（不经 adapter）。但它在 SDK 表面开了一个裸 SQL 通道，代价是 DB 权限最小化这条红利立即消失（角色必须能访问业务表），安全模型从「权限系统强制」退回「信任调用方」。权衡后拒绝。
- **通用 DB 表挂载**——抽象过重，超出固定 schema 的 workspace 需求，且与受限写 op 集的语义安全网冲突。拒绝（§3 亦列为 OUT）。
- **HoltFS 接管业务表读写以消除跨连接问题**——等价于让 HoltFS 变成通用 ORM，彻底偏离定位。拒绝。
- **XA / `PREPARE TRANSACTION` 两阶段提交打通 SDK 事务**——托管 PG 多数默认关闭 `max_prepared_transactions`，且引入事务协调器的运维负担。不在考虑范围。

## Amendments

- **2026-08-21**：明确 doctor 越权探测为 PostgreSQL 专用；SQLite 依赖文件级隔离，不要求等价角色扫描。
- **2026-08-23**：由 [ADR-0010](0010-logical-contract-physical-layout.md) supersede。既有 workspace 产品的接入证据（见该 ADR §Context）表明绝对形式迫使宿主在「复制行 / 套 view / hardcoded SQL」三害中选一个；边界重述为字段级（映射字段 mutation authority + 列级 GRANT），安全强制不降级为信任。本 ADR 的其余结论由 ADR-0010 §Decision 6 承接，历史正文不再改写。
