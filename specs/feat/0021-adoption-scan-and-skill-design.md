# 0021 — LLM 辅助 bound 接管：adopt scan/verify 命令与 adoption skill（设计）

> 状态：Implemented
> 最近修订：2026-10-08（T1–T5 落地：scan/verify 命令、`skills/holtfs-adoption/`、legacy-adoption 双场景 dogfood）
> 上游：[0014-db-layout-design](./0014-db-layout-design.md)（bound 布局 SSOT）、[0019-bound-capability-profiles-design](./0019-bound-capability-profiles-design.md)（`current_only` 档位）
> 决策依据：[ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)（fail-closed 门禁）、[ADR-0012](../../docs/adr/0012-capability-profiles-not-migration-tools.md)（能力档位、无迁移工具）、2026-09-29 路线评审（宿主集成驱动；推荐策略 current_only-first；扫描面用新命令族而非 doctor 扩展）
> 证据底稿：[study-legacy-workspace-native-oss-integration](../../docs/research/study-legacy-workspace-native-oss-integration.md)、[examples/legacy-adoption](../../examples/legacy-adoption/README.md)（手工流程的现有形态）

## 0. TL;DR

- bound 接入（0014/0018）已把「接管既有 PG 文件表」的**验证侧**做完（open 三门禁 + doctor 全量检查），但**分析侧**仍是手工活：读决策树、手写 layout YAML、手写 additive conformance SQL 与 GRANT。宿主表形状任意，这一步是知识密集但机械的工作——正是 LLM 的主场。
- 新增 `holtfs adopt scan` / `holtfs adopt verify` 命令族：**scan 只输出白名单内的结构化 catalog 事实**（标识符、类型族、约束/索引/触发器形态，永不读数据行，不导出原始定义或字面量），**verify 对提议的 layout 做 dry-run 门禁**。代码只做确定性检测；映射提议与档位推荐归 LLM。
- **propose/dispose 分离**：LLM 产出 layout YAML + additive SQL + GRANT 草案，人审阅后由宿主应用，open 三门禁与 doctor write probes 做最终裁决。LLM 输出永不直接执行。
- 推荐空间收敛为四结局：`{managed, bound-full, bound-current_only, 诚实拒绝}`；默认 **current_only-first**（接管面尽量小，full 仅在宿主明确要历史时推荐补表）。零 DDL 仅适用于已满足完整 profile 契约的既有表；缺列或约束时须经宿主审阅的 additive conformance，否则拒绝。
- 首次接入先以 managed 配置 provision 协调表且不 claim，再应用宿主 conformance 与两侧角色授权；verify 通过后以 bound 配置 claim，最后用 runtime 配置执行 doctor/open。
- skill 独立成 `skills/holtfs-adoption/`（operator 集成受众，与 runtime agent 的 `skills/holtfs/` 分开）。

## 1. 背景与问题

0018 交付后，bound 接入仍依赖人工读 0014 §2.1 决策树、对照 catalog 写 layout YAML、写 additive conformance SQL 与 per-column GRANT。0021 之前的 `examples/legacy-adoption/` 先运行 migrate 创建 managed 表并 claim，再做 conformance/授权与 doctor 验收；本 spec 将 provision 与 claim 分成两个显式阶段，让提议先经过 verify，再 claim（示例已重构为该顺序）。其中「对着任意形状的既有 schema 判断能不能绑、缺哪些列、补什么约束」是接入摩擦的主要来源（0017 §4 估算的 4–8 engineer-weeks 不含这一层宿主侧工程）。

两个事实使这一步可以被产品化：

1. **分析的输入是结构事实**——表/列/类型/约束/索引形态，不需要读任何业务数据行；catalog 中的 DEFAULT、CHECK、索引表达式和 trigger 参数也可能含秘密，原始定义不能直接作为 LLM 输入；
2. **裁决基建已经存在且 fail-closed**——open 三门禁（fingerprint/catalog/privilege）与 doctor（含 write probes）对任何提议给出客观的逐项判定。LLM 说错不会让错误配置溜进去，只会让 verify 报告 FAIL。

因此本 spec 的分工是：**LLM 做提议（propose），既有门禁做裁决（dispose）**。HoltFS 新增的只是一个稳定的元数据出口（scan）和一个离线裁决入口（verify），外加把流程教给 agent 的 skill。

## 2. 设计

### 2.1 总体流程

```text
holtfs adopt scan --operator-db <operator-dsn> --host-schema legacy --managed-schema holtfs
        │  结构化 catalog JSON（不含原始定义/字面量，版本化契约）
        ▼
LLM（adoption skill 引导）：候选表识别 → 映射表 → 四结局决策
        │  产出：layout YAML 草案 + additive_conformance.sql 草案 + GRANT 草案
        ▼
人审阅（check 点；LLM 输出永不直接执行）
        ▼
operator: holtfs migrate up --config <managed-provision.yaml>
        │  layout.mode = managed；先创建 managed 协调表，不 claim
        ▼
宿主应用 additive SQL + managed 与 bound 的 runtime 角色授权
        │  宿主自己的 migration 体系；bound 表 DDL 归宿主
        ▼
holtfs adopt verify --operator-db <operator-dsn> --layout <layout.yaml>
                   --runtime-role <role> --managed-schema holtfs
        │  失败则带结构化报告回 LLM 迭代；未 claim 为 PENDING
        ▼
operator: holtfs migrate up --config <bound-claim.yaml>
        │  与已验证提议相同的 bound layout；claim fingerprint
        ▼
holtfs doctor --config <runtime.yaml>（全量证据）→ open
```

三份配置必须指向同一数据库与 managed schema；`bound-claim.yaml` 与 `runtime.yaml` 的 layout 必须等于 verify 的提议。两份 migrate 配置使用 operator 凭证，`runtime.yaml` 使用被 `--runtime-role` 检查的最小权限角色。managed provision 不写入或覆盖 layout fingerprint；claim 仍只由携带 bound layout 的 `migrate up` 执行（schema/0004）。

授权发生在 managed 对象存在之后：managed 协调表遵循既有最小权限模板（包括 control 只读），bound 表只授予 profile manifest 要求的列权限。不能在首次 migrate 前对尚不存在的 schema/table 执行 GRANT，也不能只授 bound 权限而遗漏 managed 侧。doctor 必须使用 runtime 配置通过后才能 open；宿主切换写入方仍须遵守映射字段独占 mutation authority。

### 2.2 `holtfs adopt scan`

新 `crates/cli/src/adopt.rs`（与 `doctor.rs` 平级），`Command::Adopt { Scan | Verify }` 子命令族。

- **连接与权限**：`--operator-db`（operator DSN，flag/env `HOLTFS_ADOPT_DB`，与 runtime 配置分离；不从 runtime 配置隐式取连接）。命名说明：`--db`/`--schema` 与全局 flag 别名冲突，scan/verify 的 operator 前缀 flag（`--operator-db`/`--host-schema`）同时强化 D21-7 的凭证分离语义。scan 使用具备目标 catalog 可见性的只读 operator 角色，不要求业务表行数据的 SELECT 权限。不能把 `information_schema` 因权限过滤后的残缺结果当成完整 catalog；权限或可见性不足时结构化失败，不静默省略表/列。
- **范围**：`--host-schema <name>` 必填，可重复；`--managed-schema <name>` 默认 `holtfs`，自定义部署须显式传入实际值。不默认扫全库；拒绝扫描 `pg_catalog`/`information_schema` 及指定的 managed schema。
- **仅 PostgreSQL**：SQLite DSN → 结构化 `unsupported`（bound 仅 PG，0014 D2；SQLite 无接管场景）。
- **metadata-only（硬纪律，R1 延伸）**：查询限定为描述 schema/表/列/类型/约束/索引/trigger/rule/继承关系的 catalog 字段；**永不 `SELECT` 任何业务表的行**，不读取统计样本、最常见值、直方图、注释、函数体或凭证 catalog。行数只给 `pg_class.reltuples` 估计值，不 `COUNT(*)`。
- **结构化输出白名单**：只输出标识符、类型族、布尔事实、列关系、已知规则编号与三态判定；DEFAULT/生成表达式仅输出是否存在，trigger/rule 仅输出数量等结构事实。原始 DEFAULT/CHECK/index/trigger/rule 定义及其字面量、enum 标签一律不进入 JSON、human 渲染、日志或错误。v1 不提供原始定义输出模式。
- **表达式只在内部判定**：必要的约束/索引表达式可由 catalog 读入确定性判定器，与已知契约规则比较，但不得执行或回显。结论为 `conforms` / `violates` / `unknown`；无法解析或无法证明时是 `unknown`，不是“不符合”或“没有该特征”。不以正则替换秘密后继续输出原文。
- **输出版本化**：`scan_contract_version: 1` 顶层字段；JSON 是唯一机器契约（human 渲染从其派生），字段增删必须升版并同步 skill——scan 输出是 LLM 的输入面，与 `ErrorCode` 同级看待。

R5 的依据：PostgreSQL 的 [catalog 信息函数](https://www.postgresql.org/docs/17/functions-info.html#FUNCTIONS-INFO-CATALOG-TABLE) 会还原 DEFAULT、约束、索引及 trigger 定义，[trigger 参数](https://www.postgresql.org/docs/17/sql-createtrigger.html) 可以是字面字符串。因此结构输出白名单同时约束成功响应、错误与日志，不能仅靠不读业务行保证输出最小化。

### 2.3 scan 输出契约（v1）

```jsonc
{
  "scan_contract_version": 1,
  "schemas": ["legacy"],
  "tables": [
    {
      "name": "legacy.files",
      "relkind": "r",
      "estimated_rows": 12345,
      "rls": false, "triggers": 0, "rules": 0, "has_inheritance": false,
      "columns": [
        { "name": "id", "type_family": "uuid", "nullable": false, "has_default": false, "generated": false },
        { "name": "node_kind", "type_family": "text", "nullable": false, "has_default": true, "generated": false }
      ],
      "constraints": [
        { "kind": "primary_key", "columns": ["id"] },
        { "kind": "check", "columns": ["node_kind"], "checks": [
          { "rule": "kind_values", "result": "conforms" }
        ] }
      ],
      "indexes": [
        { "unique": true, "key_columns": ["id"], "has_expressions": false,
          "has_predicate": false, "nulls_not_distinct": false }
      ],
      "signals": { "has_name_like": "present", "has_kind_like": "present" }
    }
  ]
}
```

示例展示结构，完整字段集由 v1 契约固定。FK 用引用表/列标识符和动作枚举表达；表达式索引的 `key_columns` 仅列出直接引用列，`has_expressions` 为 true 时不得把这份列清单解释为完整索引键。检查规则编号来自契约 descriptor，不接受 catalog 文本充当规则编号或解释文本。scan 的规则判定只说明候选结构是否匹配某种契约形态，完整 layout 合规性由 verify 裁决。

`signals` 是**代码侧的确定性特征**，每项为 `present` / `absent` / `unknown`，不含行内容或基数量级判断。只有 catalog 证据完整且足以判定时才能输出前两者；表达式无法判定时保留 `unknown`，LLM 不得据此断言不存在可绑候选或省略门禁。供 LLM 组合的规则如下：

| signal | 定义（示例） |
|---|---|
| `has_name_like` | 存在 text/varchar 列 |
| `has_parent_link` | 存在指向本表的自引用 FK；仅有 uuid 列不足以证明父子关系 |
| `has_kind_like` | 存在内部判定符合已知 kind 值域规则的列；未支持的 CHECK/enum 形态为 unknown，不读取数据基数或导出值域字面量 |
| `has_soft_delete` | 存在 `deleted_at` 形态的 nullable timestamptz |
| `has_workspace_scope` | 存在 uuid 列且有索引 |
| `has_inline_content` / `has_external_key` / `has_hash` / `has_size` | 存在 descriptor 相应逻辑字段兼容类型族的候选列；只表示结构兼容，不宣称其业务语义 |
| `version_chain_like` | 存在 FK 指向扫描范围内另一张具有 hash/size 兼容列的表；引用目标不在范围内则 unknown，不越界扩扫 |
| `sibling_unique_like` | 存在 scope/parent/name 兼容类型列的唯一索引，且内部判定满足 NULL 与软删除谓词规则；无法判定表达式时 unknown |

代码**不**输出「这张表是不是文件表」的结论——结论归 LLM；信号错了是 bug，判断错了是 verify 的输入。

### 2.4 `holtfs adopt verify`

对一份**提议的** layout YAML（含 `revision_chain` 档位）做 dry-run 门禁。`--operator-db`、`--layout`、`--runtime-role`、`--managed-schema` 为显式输入；`--layout` 是 DbLayout YAML，角色与 managed schema 不从该文件或 operator 当前角色推断。连接前校验 layout/schema/角色标识符，权限查询绑定参数，生成 GRANT 时 quote 标识符。

- 复用 `holtfs-schema` 的 catalog/privilege 探测（`bound_catalog_status` / `bound_privileges_status` 族），按提议 profile 的完整列集和约束输出 doctor 风格逐项 PASS/FAIL 报告。每 FAIL 只输出检查编号、相关标识符、预期结构和固定模板修复指引（缺哪列、类型族不符、哪条 GRANT 缺失），不附实际表达式、字面量或底层数据库错误原文；JSON/human/日志遵守同一白名单。
- **未知不是反例，也不是通过**：内部结论 `unknown` 在报告中保留原因类别（例如不支持的表达式形态），对应门禁 FAIL，错误使用 `layout_contract_violation`，说明“尚不能证明满足契约”，不得声称已证明违反某条约束。operator 在本地检查或应用经审阅的规范约束后重跑；只把结构化报告交回 LLM。
- **角色参数化**：verify 以 operator 连接检查 `--runtime-role`：superuser/owner、表级授权、未映射列权限、manifest 缺口的所有探测均针对该角色（包括 `has_table_privilege` / `has_column_privilege` 的 role 实参），不能混用 operator 的 `current_role`。同时检查该角色对目标 schemas 与已 provision 的 managed 协调表具有所需权限，且 control 只有 runtime 所需的只读权限；operator 能访问不代表 runtime 能访问。
- **fingerprint 特殊语义**：managed schema/control 表已存在但控制行尚未 claim 是正常态——报告为 PENDING（“携带已验证的 bound 配置执行 migrate up”），不作为 FAIL；fingerprint mismatch（已 claim 但不同）为 FAIL。managed schema/control 缺失则报告 provision 前置步骤未完成，指向 §2.1，不把缺对象与正常未 claim 混同。
- **附赠产物**：按提议 layout 输出 bound manifest GRANT 草案（从 descriptor 机械聚合，与 0014 §9 同源）；managed 授权缺口按既有最小权限模板给出修复指引。所有文本只能由已验证标识符、契约权限枚举与固定模板生成，不能夹带 catalog 原始定义；verify 不只说「缺什么」，直接给出可审阅的授权文本；
- verify 自身**零写入**：不 claim、不改任何行、不执行提议的 additive SQL。

### 2.5 推荐策略（skill 的决策顺序）

LLM 在 skill 引导下按序决策，空间收敛为四结局（0017：bound 不做隐藏 SQL DSL）：

1. **managed**：没有可绑候选表 / 宿主无既有文件表 → 不绑，`holtfs migrate` 全量 provision；
2. **bound-full**：既有表**已经**满足三表闭包形状（或宿主主动声明要历史且接受 additive 补表）→ full 档；
3. **bound-current_only（默认候选）**：单表挂内容、无版本链 → 优先评估 current_only。如实降级（无 CAS/undo/history，0019 降级矩阵）之外，必须满足该 profile 的完整列集、类型/nullability、约束、权限及其他安全门禁；全部已符合时才是零 DDL。缺列/约束时列出经宿主审阅的 additive conformance 草案，宿主接受并完成后重跑 verify；宿主不接受或无法合约化则拒绝；
4. **诚实拒绝**：语义不可收敛（revision 可变且宿主不接受覆写语义、跨库、relkind/约束不可能合规）→ 输出拒绝理由清单，不产出映射。

**current_only-first**（2026-09-29 拍板）：先评估能否以单表满足 current_only 完整契约，不等于任何单表均可零 DDL 接管。例如缺少 `current_revision_id` 保留列、`integrity_status` / `content_ownership` 或 sibling 唯一约束时仍须合约化；这些缺口不能靠降档豁免。只有宿主明确要历史/CAS/undo 时，才推荐 additive 补出 revisions/revision_metadata 走 full。天然满足 full 三表闭包完整契约的表直接 full。scan 的 unknown 先交 verify 或 operator 本地核查，不直接推导“不可绑”或选择 managed。

有既有行且需要字段回填时，由宿主自己的 migration 体系明确提供并审阅回填方案，HoltFS 不生成或执行通用 backfill；未完成回填不能把仅新增 nullable 列当作满足非空/内容/ownership 契约。该宿主前置条件不能满足时诚实拒绝，不产出可直接 open 的承诺。

### 2.6 skill 落点与契约

新增 **`skills/holtfs-adoption/`**（独立 skill，与 `skills/holtfs/` 并列）：

- 理由：`skills/holtfs/` 的 frontmatter 触发面是「agent 读写 workspace」，受众是 runtime agent；adoption 是**集成方 operator 的一次性流程**，受众是宿主侧的工程 agent。触发描述、硬规则、错误手册完全不同，混在一个 skill 里会互相稀释触发精度。
- 结构：`SKILL.md`（触发面 + 流程图 + 硬规则）+ `reference.md`（scan 输出字段表 / layout YAML 参考 / 信号术语表 / verify 报告的读法）。
- 硬规则（写进 SKILL.md 头部）：LLM 永不直接执行 SQL（只产出草案）；additive SQL 只允许 `ADD COLUMN`/nullable/default/新约束/新索引/新表——禁止删除对象、禁止改既有列类型、禁止动主键与业务 FK；先 managed provision，再 managed/bound 授权与 verify，最后 bound claim；零 DDL 必须以完整 profile 契约满足为前提；scan unknown 不能当作 absent，verify FAIL 必须按其结构化指引修订后重跑；不得请求将原始 catalog 定义或数据库错误粘贴给 LLM，不得绕过门禁；四结局之外无输出。
- 同步义务：scan 输出契约 / verify 行为变化 → 同 PR 更新 `skills/holtfs-adoption/`；`ErrorCode` 变动 → `errors.md` 双登记照旧；一致性测试把 skill 引用的命令面与 CLI 真实命令钉在一起（沿用 commands.md 的 registry 一致性测试模式）。

### 2.7 安全边界

- scan/verify 不经过 HoltFS runtime 角色，不改变红线 7 的任何东西：runtime 连接依旧只碰映射列；scan 只采集本 spec 白名单中的 catalog 事实，verify 另读 managed control 的 fingerprint，不读业务数据行，也不把“来自 catalog”当作“可以外发”的依据。
- scan 与 verify 的输出会交给 LLM（可能是外部 API）：含宿主 schema 的**标识符及结构事实**。文档明示标识符自身也可能敏感，外发前由 operator 判断；DEFAULT/CHECK/index/trigger/rule 的原始定义与字面量不导出，错误与修复指引同样受限。LLM 只接收结构化证据，宿主原始定义留在 operator 本地。
- LLM 提议的 additive SQL 经人审 + verify + open 门禁三道闸；fail-closed 门禁没有为 adoption 增加任何豁免路径（ADR-0011 不变）。

## 3. 验证要点

- scan：对 `examples/legacy-adoption` baseline fixture 的结构化 golden JSON 快照；SQLite DSN → `unsupported`；schema 范围越界（`pg_catalog`、`information_schema`、默认/自定义 managed schema）→ 拒绝；catalog 不完整不能静默成功。
- 外发金丝雀：分别在行数据、DEFAULT、CHECK 字面量、索引表达式/谓词、trigger 参数、rule 定义中埋不同 canary；增加零行表，证明“没有业务行”也不应导出定义中的秘密。断言 scan/verify 的 JSON、human、stdout/stderr、日志和错误/修复指引均无 canary 与原始定义；输出仍保留必要的 `has_default`、列关系、规则编号等事实。
- 三态判定：已支持且符合、可证明不符合、未支持表达式三组 fixture 分别得到 `conforms` / `violates` / `unknown`；未知 signal 不变成 absent，不触发自动拒绝候选，verify 中需要证明的 unknown 门禁不得 PASS。
- verify：复用 `layout_gates` 负例——baseline 上逐项 FAIL、conformance/授权后全 PASS；空 control 表 = PENDING、mismatch = FAIL、缺 schema/control = provision 前置失败。按 runtime-role 测 superuser/owner/表级/未映射列/manifest、managed 权限缺口，证明结果不随 operator 权限增大而误报 PASS；缺 runtime-role/managed-schema 或非法标识符直接拒绝。
- scan 输出契约：字段集与 `scan_contract_version` 的一致性测试（改字段不改版本即红）。
- skill 一致性：skill 引用的命令/flag 与 CLI 定义对齐的机械测试。
- 首次接入 dogfood：从只有真实 legacy baseline、没有 managed schema/角色授权的数据库起步，经 scan/提议 → managed 模式 migrate → 宿主 conformance + managed/bound GRANT → verify → bound 模式 migrate claim → runtime doctor/open。断言首次 migrate 后 control 表存在但无 fingerprint；GRANT 不引用未创建对象；verify 时所有非 fingerprint 项通过；claim 后 runtime 的代表读写流程通过。`make example-legacy-adoption` 扩覆盖，不能用预先 provision/授权的 fixture 掩盖顺序错误。
- current_only dogfood：在相同流程下新增两种单表场景——完整 profile 契约已满足时零 bound DDL；缺保留列/ownership 列/必要约束时先 FAIL，接受宿主 additive conformance 后通过，拒绝变更则明确不可接管。仅增加列但存量数据未符合契约的场景不得冒充成功。

## 4. 决策记录

- **D21-1 · 新命令族 `adopt`，不进 doctor**：doctor 是「对已定配置的健康检查」（验证侧），scan/verify 是「提议侧的输入与离线裁决」；混在一起会让 doctor 的输出契约同时服务人和 LLM 两个受众。
- **D21-2 · metadata-only 加结构化输出白名单**：LLM 分析只需要形态；业务行与 catalog 定义中的字面量都可能泄露秘密。行数给估计值（`reltuples`），不 `COUNT(*)`；表达式只内部判定，原文不导出，unknown 不冒充否定事实。
- **D21-3 · 代码只出确定性信号，判断归 LLM**：信号是可单测的事实（有没有自引用 FK），判断是概率性的（这张表是不是文件表）——前者进代码，后者进 prompt，不互换。
- **D21-4 · 推荐空间四结局收敛 + current_only-first**：接管面尽量小（2026-09-29）；零 DDL 以完整 profile 合规为前提，否则由宿主审阅 additive conformance 或拒绝；自由生成映射 = 隐藏 SQL DSL（0017 否决）。
- **D21-5 · skill 独立目录**：runtime agent 与 operator agent 是两个受众；触发面分开。
- **D21-6 · verify 复用既有门禁、自身零写入**：claim 归 migrate（schema/0004 D4-3）不变；verify 是门禁的离线入口，不是第二条验证实现。
- **D21-7 · operator 凭证与 runtime 配置分离**：scan 使用具有完整 catalog 可见性的只读 operator 配置；verify 必须显式指定 runtime-role 与 managed-schema，每项权限检查都针对该 runtime 角色；doctor/open 仍使用 runtime 配置。
- **D21-8 · provision 先于授权，claim 晚于 verify**：第一次 managed 模式 migrate 仅 provision；宿主随后完成 conformance 与两侧授权；verify 通过后第二次 bound 模式 migrate claim。两次调用复用既有 migrate 语义，不为 adopt 引入新写入口。

### 4.1 本次评审发现与闭环

下表记录 Draft 方案修订与实施验收要求，不表示命令或修复已经实现；编号与 0022 的本轮评审表一致。

| 评审项 | 发现 | 解决方案 | 验收 |
|---|---|---|---|
| R5 | 原样导出 catalog 定义会把 DEFAULT/CHECK/index/trigger 字面量交给 LLM，行数据金丝雀无法覆盖 | §2.2–2.4 白名单结构事实、内部三态判定、所有输出通道禁原始定义 | 零行秘密定义 fixture；scan/verify 所有输出无 canary；unknown 不当作不存在或 PASS |
| R7 | 首次 migrate 晚于 GRANT，managed schema/table 不存在或新建后漏授 runtime 权限 | §2.1 先 managed provision，再 conformance/两侧授权/verify，最后 bound claim；角色与 schema 显式传入 | 从无 managed schema 的 legacy baseline 完整走通；首次 provision 无 claim；runtime doctor/读写成功 |
| R8 | 将单表无版本链直接等同于零 DDL，忽略 current_only 必需列与约束 | §2.5 以完整 profile 合规为零 DDL 前提，缺口走宿主受审 additive conformance 或拒绝 | 已合规单表零 bound DDL；缺列/约束先失败、合约化后通过；拒绝变更则不可接管 |

## 5. Non-goals

- 自动应用任何 SQL（LLM、scan、verify 都不执行 additive/GRANT；应用是宿主经自己 migration 体系的动作）；
- 数据迁移 / backfill / 跨库搬运（ADR-0012 已移除迁移工具路线）；
- SQLite 的 scan/verify（bound 仅 PG）；
- 基于行内容的语义猜测（永不读行数据）；
- 0019 `current_only` 的实现本身（属 0022 impl-plan）；verify 的 current_only 分支随 0019 落地后可用，命令面本 spec 一次定义；
- 0016 integration APIs（需求信号驱动，不在本线）。

## 6. Cross-references

- ← [0014-db-layout-design](./0014-db-layout-design.md) §2.1（决策树，本 spec 把它产品化）、§7（门禁，verify 复用）、§9（manifest GRANT，verify 产物同源）
- ← [0019-bound-capability-profiles-design](./0019-bound-capability-profiles-design.md)（current_only 档位的语义 SSOT）
- ← [ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md) / [ADR-0012](../../docs/adr/0012-capability-profiles-not-migration-tools.md)
- ← [schema/0004-layout-control-contract](../schema/0004-layout-control-contract.md)（fingerprint claim 归 migrate，verify 只读）
- ← [schema/0005-current-only-layout-contract](../schema/0005-current-only-layout-contract.md)（current_only 必需形状与显式 layout v2；full 仍为 v1）
- → [examples/legacy-adoption](../../examples/legacy-adoption/README.md)（已重构并扩展为 §2.1 全流程的 full + current_only 双场景 dogfood）
- → `skills/holtfs-adoption/`（本 spec 落地时新建）
- 后续：0022（0019 impl-plan）、0023（0015 OSS impl-plan）
