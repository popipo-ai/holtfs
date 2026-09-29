# 0017-db-layout-review —— `DbLayout` 设计与市场前景复审

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-09-29（F1–F7 已全部被 ADR-0011、0014 修订与 0018 吸收；实施后评审见 0020）
Reviews: [0014-db-layout-design](./0014-db-layout-design.md)
Depends on: [ADR-0010](../../docs/adr/0010-logical-contract-physical-layout.md)、[schema/0001-contract](../schema/0001-contract.md)、[schema/0002-staging-contract](../schema/0002-staging-contract.md)

## 1. 结论

`DbLayout` 的方向值得继续投入，但 [0014](./0014-db-layout-design.md) **尚未达到实施就绪状态**。它最有价值的定位不是通用 BYO-schema，而是一个窄而严格的 **contract-bound PostgreSQL adoption mode**：既有表必须先经 additive 变更收敛到 HoltFS 逻辑契约，然后才能在不复制行、不更换主键和不破坏宿主业务 FK 的前提下切换 single writer。

项目整体有前景，但可防守的定位应从泛化的「Agent filesystem」收紧为：

> Versioned and auditable workspace state in your own database, with no-copy adoption for compatible PostgreSQL schemas.

「进程内 Agent VFS」「PostgreSQL 文件表」「行级多租户」和「受限 bash 工具」本身已经出现直接开源竞品，不再构成独占能力。当前检索中仍未发现另一个项目同时提供以下组合：固定 revision/CAS/audit 契约、数据库与对象存储分层、同库事务域、无挂载/无代码执行、identifier-only legacy binding、列级权限隔离以及 layout doctor。

本 review 的判定：

| 维度 | 判断 |
|---|---|
| 技术可行性 | 高，但必须先修订拓扑和安全边界 |
| 通用 Agent VFS 差异化 | 中低，正在商品化 |
| `bound` 企业接入差异化 | 高 |
| 市场宽度 | 中等偏窄，主要适合既有 PostgreSQL 多租户 SaaS |
| 实施风险 | 高，集中在 SQL 重构、权限证明与 legacy schema 兼容 |
| 0014 当前实施就绪度 | 不通过；关闭 §3 的 blocker 后重审 |

## 2. 市场与开源项目对照

### 2.1 直接竞品

| 项目 | 已覆盖的能力 | 与 HoltFS / 0014 的关键区别 |
|---|---|---|
| [agent-vfs](https://github.com/johannesmichalke/agent-vfs) | 进程内库、SQLite/PostgreSQL、单库多租户、常用文件工具、TypeScript/Python 与 AI SDK adapter | 自有单表 schema；没有 immutable revision、外部对象存储、ownership/GC、固定审计契约或既有列绑定 |
| [postgres-vfs](https://github.com/sumedhkhodke/postgres-vfs) | PostgreSQL、RLS、just-bash、全文/模糊/向量检索、进程内工具面 | 固定文件表和更宽的 bash 表面；不是版本化 workspace 数据内核，也不提供 no-copy legacy contract binding |
| [TigerFS](https://github.com/timescale/tigerfs) | PostgreSQL、file-first/data-first、列映射、历史、savepoint、undo | 最接近 `DbLayout` 的先例；但产品形态是 FUSE/NFS mount，并允许浏览/修改任意业务表和 DDL，能力边界与 HoltFS 的固定契约、禁止业务表 API 和不执行代码原则相反 |
| [Turso AgentFS](https://github.com/tursodatabase/agentfs) | SQLite 审计、快照、可移植状态、Rust/TypeScript/Python SDK、FUSE/NFS | 以单 SQLite 文件承载 Agent runtime state，强调执行隔离、挂载和可移植性，不进入宿主 PostgreSQL 业务事务域 |
| [Factory Vfs](https://github.com/Factory-AI/vfs) | SQLite、copy-on-write、审计、可验证快照、FUSE/NFS | 服务 coding-agent sandbox/session，而非宿主业务数据库里的 workspace 数据内核 |

[DeepAgents](https://github.com/langchain-ai/deepagents) 等 framework 已把 pluggable filesystem/state backend 变成 Agent harness 的标准组成部分。它不是存储内核的直接替代，但会控制集成入口；HoltFS 后续需要提供框架 adapter，而不应依靠自己的 shell 表面争夺全部上层工具生态。

### 2.2 机制先例不等于产品重合

物理表/列映射本身是成熟的 ORM 机制：Prisma 的 [`@map` / `@@map`](https://www.prisma.io/docs/orm/prisma-schema/data-model/database-mapping) 和 Django legacy database 的 [`managed = False`](https://docs.djangoproject.com/en/dev/howto/legacy-databases/) 都证明「逻辑模型固定、物理命名可变、DDL 可由外部拥有」在工程上可行。

因此 `DbLayout` 的价值不能表述为「支持改表名」。真正的产品价值是：在固定 workspace/revision/CAS/audit 语义和最小数据库权限下，完成一次可由 doctor 证明的 no-copy cutover。

## 3. 阻塞实施的设计发现

### F1 · Blocker：任意逐表绑定与现有 FK 不相容

[0014 §2](./0014-db-layout-design.md#2-术语与模式) 声称单次 operation 位于同一事务域是 bound 的唯一拓扑限制，并在 §3/D7 允许 `revisions` bound 而 `revision_metadata` 保持 managed sidecar。

现行 [schema/0002 §2](../schema/0002-staging-contract.md#2-规范-ddlpostgresql) 固定定义：

```sql
revision_metadata.revision_id REFERENCES holtfs.revisions(id)
```

当真实 revision 位于 bound 表时，managed sidecar 的 FK 仍指向 canonical `holtfs.revisions`；插入 provenance 会失败。让 runtime 按 layout 改 FK 会违反「runtime 不执行 DDL」，让 `holtfs-schema` 为宿主表生成 FK 又会违反 bound DDL 归宿主的所有权边界。

**最小可信修正：**

- 定义关系闭包绑定单元 `file_graph = nodes + revisions + revision_metadata`；三表整体 bound 或整体 managed；
- P6 v1 只允许绑定 `file_graph`，`staging_sessions` / `staged_ops` / `upload_requests` / `object_leases` / `op_log` / `workspaces` 保持 managed；
- 后续只有在 schema contract 明确不存在跨单元 FK 时，才增加新的独立绑定单元；
- 重新设计 managed migration/verification 的模块记账，避免用一个全局 schema version 暗示任意 partial-managed topology 都已迁移完成。

ADR-0010 §Decision 1 已接受「逐表绑定」。把它收紧为关系闭包是在推翻既有结论，必须用新 ADR supersede ADR-0010，不得直接改写 Accepted ADR 的历史决策。

### F2 · Blocker：逻辑字段锚点已与 schema SSOT 漂移

[0014 §5](./0014-db-layout-design.md#5-逻辑契约角色表) 的字段表遗漏：

- `op_log.from_revision_id`；
- `op_log.to_revision_id`；
- `workspaces.owner_id` / `name` / `metadata`，或至少没有解释这些 canonical managed 列为何不是逻辑字段。

这与「声明绑定的表必须给出全部逻辑字段」以及「schema 契约是唯一事实源」冲突。继续在 design spec、SQL builder、doctor、FFI DTO 和四语言 SDK 中手工复制字段知识，必然再次漂移。

**最小可信修正：**建立一个强类型、版本化的 logical contract descriptor，由它生成或驱动：

- canonical managed 列定义；
- bound layout 的必需字段集合与 serde schema；
- canonical SELECT projection/alias；
- row decoder label；
- catalog/type/nullability/constraint doctor 期望；
- 每表每列的 privilege manifest。

该 descriptor 是 schema 契约的代码侧表示，不得形成第二个人工维护的事实源；一致性测试必须证明它与 `specs/schema/` 和 migration artifacts 同步。

### F3 · High：允许宿主 trigger 破坏 identifier-only 与静态可验证承诺

0014 一边拒绝 SQL expression/宿主回调，一边允许 trigger 填充未映射业务列，并计划只对「会写映射列」的 trigger 告警。任意 PL/pgSQL trigger 可以包含动态 SQL、修改其他表或以 `SECURITY DEFINER` 获得额外权限，doctor 无法可靠静态证明它只写未映射列。

**P6 v1 修正：**

- bound 表出现任何非 PostgreSQL internal trigger/rule 即 open hard failure；
- extra column 只能通过 nullable/default/generated 满足 insertability；
- 若真实接入案例必须保留 trigger，再以独立 ADR 评估显式 allowlist、函数 owner、安全属性和 definition fingerprint，不在 v1 做 speculative generality。

### F4 · High：越权探测不能只是 doctor warning

0014 把表级授权和未映射列授权定义为 warning，但 ADR-0010 又把 column-level GRANT 定义为不可降级的数据库强制边界。两者矛盾。

PostgreSQL 的 [`has_column_privilege`](https://www.postgresql.org/docs/current/functions-info.html) 在用户拥有整表权限时同样返回 true；table owner 和 superuser 还拥有隐含能力。只检查目标列有权限，不能证明未映射列不可达。

**P6 v1 修正：**bound open 的廉价硬门禁至少拒绝：

- runtime role 是 superuser 或 bound table owner；
- runtime role 通过直接授权、角色继承或 PUBLIC 获得表级 SELECT/INSERT/UPDATE；
- 任意未映射列存在有效 SELECT/INSERT/UPDATE/REFERENCES 权限；
- 对映射列缺少 query plan 实际需要的权限。

doctor 继续负责输出完整 privilege provenance，但不能把已知越权状态降级为 warning。

### F5 · High：权限模型必须由操作生成，不能 blanket 授权

0014 的示例对 nodes 全部映射列统一授予 SELECT/INSERT/UPDATE，且 §7 对所有表使用同一权限集合。这违反最小权限，也削弱 immutable/append-only 不变量：

- `op_log` 只应 SELECT + INSERT；
- immutable revision 通常只需 SELECT + INSERT；
- nodes 的 `id`、`workspace_id`、`created_at` 不应因为其他字段可移动/删除而获得 UPDATE；
- `revision_metadata` 通常只需 SELECT + INSERT。

权限 manifest 应从实际 query plan 机械生成；实现新增某个 UPDATE 时，contract fixture 必须先因缺少对应列权限而失败，再显式扩充 manifest。

### F6 · High：任意额外约束不能被证明为 HoltFS 契约的语义超集

检查 extra `NOT NULL` 只能覆盖最简单的插入失败。legacy 表还可能存在额外 CHECK、EXCLUDE、outgoing FK、partition/inheritance、generated expression 或 RLS policy，它们都可能拒绝一条在 HoltFS 逻辑契约中合法的写入。

**P6 v1 修正：**

- 只接受 ordinary table；拒绝 view、foreign table、partitioned/inherited table；
- 明确允许的 extra constraint 类型形成小型 allowlist，其余 fail closed；
- doctor 除 catalog 检查外运行事务内、最终 rollback 的 representative write probes，验证 create/write/move/delete/restore 的最小行为集合；
- 文档必须将 compatibility 表述为「可验证的受限超集」，不能承诺任意 additive legacy schema 都能自动接管。

### F7 · Medium：layout fingerprint 仅记录日志不足以防止部署分叉

若不同进程以不同 layout 打开同一 workspace，双方可能把同一逻辑文件树写入不同物理表。只在日志打印 fingerprint 无法阻止这种 split-brain。

**修正：**在 managed control record 中持久化数据库级或 workspace-routing 级 layout fingerprint；open 时不一致即 `layout_contract_violation`。fingerprint 的 canonical serialization 和升级规则必须版本化。

## 4. 当前实现影响面与推荐结构

当前 `DbConfig` 只有 URL/schema/pool；facade open 总是执行完整 canonical schema validation；`SchemaTables` 只描述固定表名；PostgreSQL adapter 中约有 68 个 sqlx query 构造点和 27 个 `SELECT *`。因此 0014 不是配置层小改，而是完整的数据访问层重构。

推荐保持调用方向不变，将 PostgreSQL-specific 机制收口为：

```text
FsConfig.database.layout
        │ validate once
        ▼
ValidatedPgLayout + ContractDescriptor
        │ catalog / privilege / semantic gates
        ▼
CompiledPgSqlPlan
        │ canonical projections + physical write identifiers
        ▼
PostgresAdapter
        │ row decoder only sees canonical labels
        ▼
DbAdapter / core unchanged
```

关键约束：

- `DbLayout` 不进入 `DbAdapter` trait 方法，保持 object safety；
- physical identifier 只在 open/compile 阶段校验和 quote；
- 热路径只选择已编译 query template，不解释 YAML，不查询 catalog；
- SQLite 保持固定 managed layout，不引入无消费者的抽象；
- managed 与 bound fixture 运行同一行为套件，bound 只增加 fixture 维度，不复制测试逻辑。

以单个熟悉代码库的工程师估算，修订设计后完成 production-grade P6 约需 4–8 engineer-weeks；真实 legacy schema 的 backfill、cutover 和运行验证不包含在内。该估算是基于当前 SQL 重构面、doctor 安全面和四语言配置 parity 的工程判断，不是交付承诺。

## 5. 项目前景与产品约束

### 5.1 值得继续投入的原因

- P0–P4 已提供 Rust、Go、Node.js、Python surface、契约测试和 release provenance，不是只有 schema 设想；
- revision/CAS/staging/audit/adopt/GC 是自建 `files` 表最容易长期欠债的部分；
- bound 能把既有系统的接入成本从「迁移全部行和业务 FK」降为「additive conformance + single-writer cutover」；
- 不挂载、不执行代码、只暴露受限 op set，范围控制明确，并与 TigerFS/AgentFS 等 runtime/mount 项目形成结构性区分。

### 5.2 必须诚实表达的市场上限

- bound 只适用于同一 PostgreSQL 数据库、语义可 additive 收敛、能落实 single writer 和列级权限的系统；它不是任意 legacy database adapter；
- 多数潜在用户的真实替代品不是另一个开源 VFS，而是 `files` 表 + S3；HoltFS 必须用 revision、审计、CAS、staging、GC 和迁移证据证明维护成本差异；
- Rust in-process 可以通过 `OpCtx.tx` 加入宿主事务；Go/Node.js/Python SDK 不能跨 FFI 共享宿主 driver transaction，只能使用 staging saga。市场表述必须区分「同库」和「同 transaction」，不得把 Rust 能力泛化到四语言；
- Agent framework 正在把 filesystem backend 标准化。HoltFS 应把 framework adapter 当分发渠道，而不是继续扩大 shell/POSIX 语义。

## 6. P6 进入门槛

在创建 impl-plan 前必须完成：

1. 新 ADR supersede ADR-0010 的任意逐表绑定，冻结 `file_graph` 关系闭包；
2. 修正 0014 字段清单，并决定 logical contract descriptor 的唯一事实源与生成策略；
3. 将 trigger/rule、越权 role、table-level grant 从 warning 改为 open hard failure；
4. 定义 per-table/per-column privilege manifest；
5. 冻结 bound v1 支持的 relkind、constraint、RLS 与 extra-column 范围；
6. 定义 layout fingerprint 的持久化位置和 mismatch 行为；
7. 准备一个 renamed schema/table/column + extra business columns 的真实 PostgreSQL fixture；
8. 选择一个公开、可复现的 no-copy migration case，作为 P6 的最终验收，而不只验证 synthetic fixture。

完成以上决策后，impl-plan 推荐按以下顺序拆分：contract descriptor → compiled SQL plan → explicit projection/row decode → managed regression → bound catalog/privilege gates → bound behavior matrix → SDK/CLI parity → migration case。

## 7. 最终判断

HoltFS 作为泛化 Agent VFS 的前景一般；作为 PostgreSQL 多租户应用里的 **embedded workspace data kernel**，前景明显更好。`DbLayout` 是从「可用的 Agent 文件库」走向「有企业迁移理由的基础设施」的关键能力，但只有在它保持 contract-bound、fail-closed、可由 doctor 证明时才成立。

如果为提高兼容率而接受任意逐表组合、trigger 回调、宽权限或表达式映射，0014 会把复杂度从宿主迁移转移进 HoltFS，并同时失去安全承诺。宁可明确拒绝不兼容 schema，也不应把 bound 做成隐藏的 SQL DSL。

## Cross-references

- ← [0014-db-layout-design](./0014-db-layout-design.md)
- ← [ADR-0010](../../docs/adr/0010-logical-contract-physical-layout.md)
- ← [schema/0001-contract](../schema/0001-contract.md)
- ← [schema/0002-staging-contract](../schema/0002-staging-contract.md)
- ← [survey-agent-workspace-landscape-2026-08](../../docs/research/survey-agent-workspace-landscape-2026-08.md)
- ← [study-legacy-workspace-native-oss-integration](../../docs/research/study-legacy-workspace-native-oss-integration.md)
