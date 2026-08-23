# ADR-0011: `file_graph` 关系闭包与 fail-closed bound 门禁

**Status:** Accepted
**Date:** 2026-08-23

Supersedes [ADR-0010](0010-logical-contract-physical-layout.md)（其结论凡未被本决策修订的，由 §Decision 6 承接）。复审证据见 [`specs/feat/0017-db-layout-review.md`](../../specs/feat/0017-db-layout-review.md)（F1–F7）。

## Context

ADR-0010 在发布当天经 0017 复审检验，四组力量暴露了其未决之处：

1. **F1 · 任意逐表绑定与既有 FK 不相容**：schema 契约 v2 固定 `revision_metadata.revision_id REFERENCES holtfs.revisions(id)`。`revisions` bound 而 `revision_metadata` 保持 managed sidecar 时，managed 表的 FK 仍指向 canonical `holtfs.revisions`，provenance 插入必败。让 runtime 按 layout 改 FK 违反红线 4（runtime 永不 DDL）；让 `holtfs-schema` 为宿主表生成 FK 又侵犯 bound 表的宿主 DDL 所有权。两条「解法」都越界。
2. **F3/F4/F6 · warning 与「权限系统强制」自相矛盾**：0014 把 bound 表上的宿主 trigger、越权 role、表级授权、契约外附加约束按 warning 处理。但 ADR-0010 的安全论证是「边界由数据库权限系统钉死，不退化为信任」——把已知不可证明安全的部署标为 warning，等于宣告这条论证只在没有坏消息时成立。
3. **F5 · blanket GRANT 削弱核心不变量**：对全部映射列统一授予 SELECT/INSERT/UPDATE，意味着 `op_log` 在 DB 层就可被 UPDATE——审计不可改写性从权限系统保证退化为 HoltFS 自觉。
4. **F7 · fingerprint 仅入日志无法阻止 split-brain**：两个进程以不同 layout 打开同一 workspace，会把同一逻辑文件树写进不同物理表；日志只能事后目击，不能事前阻止。

不决策的后果：bound 在「能跑通」与「可证明安全」之间留下灰色带，而消灭这类灰色带正是 ADR-0003 以来整个安全模型的存在理由。

## Decision

1. **绑定单位是关系闭包**：`file_graph = nodes + revisions + revision_metadata`，整体 bound 或整体 managed；v1 中它是**唯一**可绑单元，`op_log` / `workspaces` / `staging_sessions` / `staged_ops` / `upload_requests` / `object_leases` 恒 managed。未来新增可绑单元的前提：schema 契约证明新单元与既有单元之间不存在跨单元 FK。
2. **fail-closed 语义门禁**：bound 表存在任何非 PostgreSQL internal 的 trigger/rule、relkind 非 ordinary table（view/foreign table/partitioned/inherited）、契约 allowlist 之外的约束（额外 CHECK/EXCLUDE/outgoing FK）、或启用 RLS → **open hard failure**（`layout_contract_violation`），不得降级为 warning。extra column 只能以 nullable/default/generated 满足 insertability；宿主 trigger 填充机制整体拒绝——v1 不做 trigger allowlist 评估，真实案例确有需求时另立 ADR（评估函数 owner、安全属性与 definition fingerprint），不做 speculative generality。
3. **越权 open 硬门禁**：runtime role 是 superuser 或 bound 表 owner、经直接授权/角色继承/PUBLIC 获得表级 `SELECT/INSERT/UPDATE`、或对任何未映射列持有效 `SELECT/INSERT/UPDATE/REFERENCES` 权限 → open 拒绝；映射列权限不满足 manifest → 拒绝。`holtfs doctor` 输出完整 privilege provenance（每列每权限的授权来源路径），但已知越权状态不得以 warning 呈现。
4. **privilege manifest 由操作生成**：每表每列的权限清单从 compiled SQL plan 的语句注册表机械聚合，不手工编写——`revisions` / `revision_metadata` / `op_log` 仅 `SELECT+INSERT`；`nodes` 的 `id` / `workspace_id` / `created_at` 无 `UPDATE`。契约 fixture 以恰为 manifest 的最小授权角色运行全行为套件：实现新增语句未显式扩充 manifest 时，fixture 必须先红，再经评审扩充。
5. **layout fingerprint 持久化**：canonical serialization（字段排序 JSON → sha256 hex）存入 managed 侧 `holtfs.control`（schema 契约 v4，见 [`specs/schema/0004-layout-control-contract.md`](../../specs/schema/0004-layout-control-contract.md)）。bound open 时 fingerprint 不一致即 `layout_contract_violation`；claim 与轮换统一挂在 `holtfs migrate up`（携带目标 layout 配置时 upsert 控制行），open 与 doctor 保持只读。managed-only open 不读不写控制表。
6. **对 ADR-0010 的承接与修订**：承接——逻辑契约/物理布局分离、column-level GRANT 的权限系统强制、bound 仅 PostgreSQL、identifier-only binding、宿主业务表 API 禁令、bound 表 DDL/迁移记账归宿主。修订——ADR-0010 §Decision 1 的「允许逐表绑定」收紧为本条 1 的关系闭包；0014 中以 warning 表述的 trigger/越权/附加约束检查按本条 2/3 升级为 hard failure。

## Consequences

### Benefits

- 绑定拓扑在编译期可枚举（恰好一个单元），FK 闭包有静态断言兜底，F1 的失败模式在类型层不可表达。
- 「能 open 的 bound 部署」与「可证明安全的 bound 部署」重合——灰色带消失，安全论证恢复为全称命题。
- manifest 使审计不可改写性重新由 DB 权限系统保证；新增写路径的权限成本显式化（先红后扩）。
- split-brain 从事后目击变为事前阻止。

### Costs / Risks

- 真实 legacy 表携带 trigger/RLS 的比例不低，v1 将直接拒收——这是有意的取舍：兼容率不兑换安全承诺（0017 §7）。
- schema v4（control 表）是一次 managed 迁移，既有用户的升级路径由 `holtfs migrate` 承载，属 additive。
- open 增加每 bound 表常量次的 catalog 探测；0014 D6 的「open 廉价子集、doctor 全量」原则仍然成立（catalog/privilege/fingerprint 三门均为点查，存量行全量扫描留在 doctor）。

## Alternatives Considered

- **逐表绑定 + runtime 动态调整 FK**——违反红线 4（runtime 永不 DDL）与 bound 表宿主 DDL 所有权；拒绝（F1）。
- **trigger/越权/附加约束保留 warning**——与「权限系统强制」自相矛盾，安全论证退化为「没有坏消息时成立」；拒绝（F3/F4/F6）。
- **blanket GRANT 简化文档**——`op_log` 可 UPDATE 即审计失效；拒绝（F5）。
- **fingerprint 只入日志/metrics**——无法阻止 split-brain，只能事后观测；拒绝（F7）。
- **fingerprint 塞入 `schema_migrations`**——污染迁移记账语义，且与版本行生命周期不一致；拒绝，新建 control 契约（schema/0004）。
- **v1 即提供 trigger allowlist**——需要评估函数 owner、SECURITY DEFINER 与 definition fingerprint 的完整框架；无真实案例前不做 speculative generality，留 ADR 通道。

## Amendments

（无）
