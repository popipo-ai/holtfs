# 0014-db-layout-design —— 逻辑契约与物理布局：`DbLayout`

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-08-23
Depends on: [0001-holtfs-design](./0001-holtfs-design.md)（§2 硬约束 6、§5、§6）、[ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)、[schema/0001-contract](../schema/0001-contract.md)、[schema/0002-staging-contract](../schema/0002-staging-contract.md)、[schema/0003-name-integrity-contract](../schema/0003-name-integrity-contract.md)、[schema/0004-layout-control-contract](../schema/0004-layout-control-contract.md)
Evidence: [study-legacy-workspace-native-oss-integration](../../docs/research/study-legacy-workspace-native-oss-integration.md)
Reviewed by: [0017-db-layout-review](./0017-db-layout-review.md)（F1–F7 已按本版修订关闭）
Revised: 2026-08-23 —— 移除 bulk-import 退路，语义对不齐走能力档位（[ADR-0012](../../docs/adr/0012-capability-profiles-not-migration-tools.md) + [0019](./0019-bound-capability-profiles-design.md)）；§2.1/§11 已同步

## 1. Purpose

既有 workspace 产品已经拥有自己的文件表、revision 链和业务外键。让它们接入 HoltFS 时复制行到规范表会制造第二真相源（违反 ADR-0002 精神）；让它们 rename 表或套 view 则脆弱且仍越边界。ADR-0010 已决策：HoltFS 固定**逻辑契约**，物理命名由 `DbLayout` 声明；ADR-0011 按 0017 复审把绑定收紧为 `file_graph` 关系闭包并把语义/权限门禁改为 fail-closed。本 spec 定义 `DbLayout` 的配置模型、校验规则、adapter 改造、open 门禁、doctor 义务与测试矩阵。

设计约束（不可谈判）：

- **名字可变，含义不能变**：类型、nullability、同级唯一、revision 不可变、CAS、软删除、ownership、幂等语义由逻辑契约固定，与物理命名无关；
- **identifier-only binding**：不接受任意 SQL 表达式、read/write expression 或宿主回调；
- **fail-closed**：trigger/越权/附加约束/RLS/relkind 异常一律 open hard failure，不存在「warning 但能用」的灰色带（ADR-0011 §Decision 2/3）；
- **权限系统强制**：bound 表边界由 per-column manifest 的列级 GRANT 钉死，不退化为信任调用方（ADR-0011 §Decision 4）；
- **默认零变迁**：不配 layout 的现有用户得到与今天完全一致的 canonical managed 行为。

## 2. 术语与模式

```text
managed layout（默认，现状）
  HoltFS 以规范名称创建、迁移和验证自己的表（holtfs.nodes … / holtfs_nodes …）
  DDL 与迁移记账：holtfs-schema crate

bound layout（仅 PostgreSQL）
  宿主管理物理 DDL 与迁移记账
  HoltFS 把 file_graph 逻辑表/列绑定到宿主既有合约兼容标识符
  runtime open：layout contract_version + catalog/权限/fingerprint 三门硬校验
```

命名说明：宿主口语中的「接管模式」（HoltFS 直接接管既有业务表的必要字段）即 `bound`。`managed` 一词在仓库中已承载「归 HoltFS 所有/管理」的含义（managed prefix、managed 表），不复用于指代接管宿主表，避免自相矛盾（D1）。

**绑定单位是关系闭包**（ADR-0011 §Decision 1）：`file_graph = nodes + revisions + revision_metadata`，三表**整体** bound 或整体 managed——`revision_metadata.revision_id → revisions.id` 等单元内 FK 使任何子集绑定都无法自洽（runtime 改 FK 违反红线 4，为宿主表生成 FK 侵犯宿主 DDL 所有权）。v1 中它是**唯一**可绑单元：`op_log` / `workspaces` / `staging_sessions` / `staged_ops` / `upload_requests` / `object_leases` 恒 managed。未来新增可绑单元的前提：schema 契约证明其与既有单元之间不存在跨单元 FK。单次 operation 涉及的表必须处于同一数据库事务域（同一连接可及）——这是 bound 的唯一拓扑限制。

### 2.1 如何选择：managed 还是 bound

**默认规则：拿不准就 managed。** 它是逻辑契约的参考实现，零额外运维面，双方言可用，升级由 `holtfs migrate` 承载。bound 只为一个场景存在：**既有 PostgreSQL 系统里已有承载活数据与业务外键的文件表，要求不复制行地让 HoltFS 成为文件真相源**。

决策树：

```text
SQLite？
  └─ 是 → managed（唯一选项，D2）
全新系统 / 没有既有文件表？
  └─ 是 → managed
既有 PG 文件表 + 活数据 + 业务 FK？
  ├─ 满足下方前置清单 → bound（full 档）
  ├─ 表语义无法原地收敛（无 revision 概念等）
  │    → bound + `revision_chain: current_only` 降档（[0019](./0019-bound-capability-profiles-design.md)）
  └─ 文件在另一个数据库 → 本仓库不提供迁移工具（ADR-0012 §Decision 1）
```

bound 前置清单（**全部**满足才选）：

1. PostgreSQL，且文件表与 HoltFS 运行在同一数据库（同一事务域）；
2. 既有表可经 **additive** 变更收敛到逻辑契约（nullable/default/generated 列、约束可按定义补齐，主键原样保留）；
3. 表上**没有** trigger/rule/RLS/契约外约束（或有信心在下线后不再回来——bound v1 fail-closed，ADR-0011 §Decision 2）；
4. 能接受 single writer：legacy 写映射字段的 RPC/任务可 fence、可下线；
5. 能落实 per-column manifest 的列级 GRANT；表位于 exposed schema 时能自行管理 RLS 之外的 Data API 暴露；
6. 宿主有自己的 migration 体系承接 bound 表的 DDL 与记账（`holtfs migrate` 不管 bound 表的 DDL，但 fingerprint claim 挂在它上面，见 §8）。

不要选 bound 的情况：

- 只是想换个 schema 名 → managed 的 `DbConfig.schema` 就够，不需要 bound；
- 想让 HoltFS 读取业务列 → 永远不成立，bound 不是业务数据后门（红线 7）；
- 表语义无法收敛（revision 可变、软删除概念补不上、幂等语义对不齐）→ `current_only` 降档（0019）；
- 文件表在另一个数据库 → 本仓库不提供迁移工具（ADR-0012）。

**先用 doctor 投票**：拿不准既有表是否合约兼容时，写一份指向它的 bound layout 配置，跑 `holtfs doctor`——catalog/约束/extra-column/权限/存量行检查会把每一处不兼容精确报告到 table/column，这就是选择 bound 与否的客观依据。

**可逆性**：managed → bound 轻（canonical 表本身就是合约兼容的绑定目标，本质是 DDL 记账权移交 + 一份 layout 配置 + 一次 migrate claim，移交后 `holtfs migrate` 不再管理这些表的 DDL）；bound → managed 重（通常意味着把表迁回 HoltFS 拥有的形态）——把 bound 当作深思熟虑的单向门，不为「以后可能用到」预选。

## 3. `DbLayout` 配置模型

版本化、强类型、serde 可序列化；Rust core 定义单一事实源，facade/CLI YAML/FFI/四语言 SDK 只做映射，不各自重写校验。v1 只有一个可选绑定单元：

```yaml
database:
  layout:
    mode: bound                 # managed（默认）| bound
    contract_version: 1         # layout 契约版本，独立于 SCHEMA_VERSION
    file_graph:                 # 关系闭包：三表整体给出或整体缺省（ADR-0011）
      nodes:
        table: public.workspace_files
        columns:
          id: id
          workspace_id: workspace_id
          parent_id: parent_file_id
          name: basename
          kind: node_kind
          current_revision_id: current_revision_id
          deleted_at: deleted_at
          created_at: created_at
          modified_at: updated_at
      revisions:
        table: public.workspace_revisions
        columns:
          id: id
          node_id: file_id
          base_revision_id: base_revision_id
          storage: storage
          content_text: content
          content_key: object_key
          content_hash: content_hash
          size_bytes: size
          mime_type: mime
          status: commit_status
          actor: actor
          created_at: created_at
      revision_metadata:
        table: public.workspace_revision_provenance
        columns:
          revision_id: revision_id
          integrity_status: integrity_status
          content_ownership: content_ownership
          created_at: created_at
```

规则：

1. **canonical 默认**：`mode: managed` 或缺省 layout 时，映射等于现行规范名（PG `{schema}.nodes/…`、SQLite `holtfs_nodes/…`），行为与今天逐比特一致；
2. **闭包完备性**：`file_graph` 给出时三表必须全部给出，且每表给出 descriptor 枚举的**全部**逻辑字段映射（typed struct 全必填 + `deny_unknown_fields`，反序列化期强制）；缺一即 `layout_invalid`；
3. **加载一次**：layout 在 client open 时解析、校验并缓存为不可变值；热路径只取 open 期编译的 SQL 文本，不重复查 catalog、不解释配置；
4. **fingerprint**：规范化表示（mode + contract_version + file_graph 映射）序列化为键排序、无空白 JSON，取 sha256 hex。持久化与 claim/mismatch 语义见 [schema/0004](../schema/0004-layout-control-contract.md)；日志与 doctor 只记录 fingerprint，不回显连接串与凭证；
5. **object safety 不动**：`DbLayout` 只经 adapter 构造参数进入，不进 `DbAdapter` trait 方法签名——红线 8 的 `Arc<dyn DbAdapter>` 不变量不受影响。

## 4. identifier 校验与 quote

所有物理 identifier（schema/table/column）在 open 时校验，拒绝即结构化 `layout_invalid`，不进连接池：

- PostgreSQL：^[A-Za-z_][A-Za-z0-9_$]*$，长度 ≤ 63；生成 SQL 时一律双引号 quote 并转义内嵌引号——配置值永不字符串拼接进 SQL 而不经 quote；
- `table` 必须是恰好一段 `schema.table`（qualified）；拒绝保留字冲突（按方言保留字表）与跨方言歧义字符；
- 同一物理对象不得被两个逻辑角色同时映射（如逻辑 `id` 与 `node_id` 映射到同一列）——写路径无法自洽，open 时拒绝；
- SQLite 收到 `mode: bound` → `layout_invalid`（`hint` 指明 bound 仅 PostgreSQL，ADR-0010/ADR-0011）。

这些校验是边界验证（AGENTS.md「Validate at the boundary」）：layout 一旦进入 adapter，所有 identifier 必已合法。

## 5. 逻辑契约角色表与 contract descriptor

**逻辑字段的唯一代码侧事实源是 `holtfs-core` 的 contract descriptor**（0017 F2：字段知识不得再在 spec 文本、SQL builder、doctor、FFI DTO 与四语言 SDK 中各自手工复制）。descriptor 是强类型、版本化的逻辑契约表示，驱动：canonical managed 列定义、binding 必需字段集、canonical SELECT 投影/alias、row decoder label、catalog/type/nullability/约束 doctor 期望、per-column privilege manifest。一致性测试证明它与 `specs/schema/` 契约文档及 migration artifacts 同步（0018 Phase 1）。

下表是 descriptor 内容的文档锚点（实施时若与 schema 契约文档有出入，先改契约文档）：

| 单元 | 逻辑表 | 逻辑字段（canonical label） | v1 可 bound |
|---|---|---|---|
| `file_graph` | `nodes` | id, workspace_id, parent_id, name, kind, current_revision_id, deleted_at, created_at, modified_at | ✅（仅整体） |
| `file_graph` | `revisions` | id, node_id, base_revision_id, storage, content_text, content_key, content_hash, size_bytes, mime_type, status, actor, created_at | ✅（仅整体） |
| `file_graph` | `revision_metadata` | revision_id, integrity_status, content_ownership, created_at | ✅（仅整体） |
| — | `op_log` | log_id, workspace_id, node_id, op, actor, idempotency_key, from_revision_id, to_revision_id, detail, created_at | ❌ managed-only（v1） |
| — | `workspaces` | id, owner_id, name, metadata, created_at | ❌ managed-only（v1） |
| — | `staging_sessions` / `staged_ops` / `upload_requests` / `object_leases` | 各自契约字段 | ❌ managed-only（协调表是 HoltFS 内部状态机） |

`op_log` 的 `from_revision_id` / `to_revision_id` 与 `workspaces` 的 `owner_id` / `name` / `metadata` 是 descriptor 的正式成员——v1 虽不可 bound，字段集必须完整进 descriptor，否则 descriptor 无法驱动 canonical 投影、doctor 期望与 verify（0017 F2 的漂移即源于此类遗漏）。

schema 契约文档的「逻辑契约层 + canonical managed DDL 层」分层段落随 0018 同批落到 specs/schema/0001–0003；契约文档仍是逻辑语义的唯一事实源（红线 4），descriptor 是其代码侧表示，一致性测试钉死两者。

## 6. adapter 改造（PostgreSQL）

1. **消灭 `SELECT *`**：所有 SELECT 显式列出 canonical 投影并 alias——managed 下 `SELECT id, workspace_id, … FROM {schema}.nodes`，bound 下 `SELECT "file_id" AS id, "basename" AS name, … FROM "public"."workspace_revisions"`。INSERT/UPDATE/DELETE 使用物理列名，不设 alias；`RETURNING *` 同样显式化；
2. **row decoder 只认 canonical label**：core、CAS、staging、SDK 看到的行形状与物理命名无关（现行 `row_to_*` 解码器已按 label 读取，零改动）；
3. **compiled SQL plan**：全部 SQL 文本在 open 期由 `ValidatedLayout` + descriptor 一次性编译物化（含 qualified quoted 表名、投影、物理写列、递归 CTE、动态 filter 片段与 ORDER BY 物理名）；热路径只取预编译字符串 + bind。每条编译语句登记其触达的 `(table, columns, privilege)`，聚合成 privilege manifest（§9）；
4. **SQLite 路径不变**：SQLite 永远 managed-only（D2），其字面表名 SQL 即 canonical 形态，本轮不做收口改动；契约矩阵钉死回归；
5. **类型映射**：bound 列的 PG 类型必须落在 descriptor 的兼容类型族内（如 `parent_id` → `uuid`、`size_bytes` → `bigint`、`deleted_at` → `timestamptz`）；doctor 按 catalog 核对（§7），adapter 不做运行时类型自适应。

## 7. open 门禁与 doctor 义务

bound 模式的校验分两层：**open 做 fail-closed 硬门禁**（廉价点查，ADR-0011 §Decision 2/3/5），**doctor 做全量证据输出**（含全量扫描与写探测）。两层共用同一套 catalog 探测代码。

### 7.1 open 硬门禁（任一不过即 `layout_contract_violation`）

1. **版本与 fingerprint**：`layout.contract_version` 受支持；`holtfs.control` 的 `layout_fingerprint` 与当前 layout 一致（缺失/不一致 → 拒绝并指向「携带目标配置执行 `holtfs migrate up`」，见 [schema/0004](../schema/0004-layout-control-contract.md)）；
2. **catalog**：bound 表存在；映射列存在且类型落在 descriptor 兼容族内；descriptor 非空列在物理表上 NOT NULL；
3. **relkind 与 RLS**：仅 ordinary table（拒 view/foreign/partitioned/inherited）；未启用 RLS（`relrowsecurity`/`relforcerowsecurity`）；
4. **trigger/rule 禁令**：任何非 PostgreSQL internal 的 trigger 或 rule → 拒绝（ADR-0011 §Decision 2；宿主 trigger 填充机制整体不接受）；
5. **约束 allowlist**：`pg_constraint` 类型 ⊆ {primary key, unique, foreign key, check}；其余（如 EXCLUDE）fail closed；
6. **extra-column insertability**：未映射列若 `NOT NULL` 且无 default/generated → 拒绝，精确到 table/column（不允许第一次 create 才在运行期炸）；
7. **越权硬门禁**：current role 非 superuser、非 bound 表 owner；无表级 `SELECT/INSERT/UPDATE`（含角色继承与 PUBLIC）；任何未映射列无 `SELECT/INSERT/UPDATE/REFERENCES`；映射列满足 §9 的 privilege manifest（缺 → 拒绝）。

错误 message 必须可教学：越权类失败附 manifest 的 GRANT 形态指引（role owner 也会触发表级权限拒绝——这是 F4 的有意语义，message 必须解释 column-GRANT 形状，否则接入摩擦会压垮采用）。

### 7.2 doctor 全量检查（bound 分支）

1. **layout_catalog / layout_constraints**：§7.1 的全量版 + 约束按定义核对（PK、sibling 唯一 `(workspace_id, parent_id, name)` 含软删除语义、单元内 FK、契约 CHECK——按 `pg_index`/`pg_constraint` 定义检索，不按名字）；
2. **layout_privileges**：完整 privilege provenance——每列每权限的授权来源路径（直接/继承/PUBLIC/owner），解释 open 门禁的判定依据；
3. **layout_data_invariants**（只读扫描，报告计数与样例 id，不回显内容）：sibling collision（active 同名）、断裂 revision 链（`base_revision_id` 悬空）、current pointer 悬空或指向非 committed、缺失 provenance 行；
4. **layout_write_probes**：事务内执行 representative create/write/move/delete/restore 最小集合，结尾 ROLLBACK——证明「HoltFS 合法写入」不被 catalog 看不见的机制（契约外 CHECK 的边界形态等）拒绝（0017 F6）；
5. **layout 感知复用**：`node_name_integrity` 在 bound 时指向物理 name 列；`postgres_trgm` 在 bound 时按物理 content 列评估或明确跳过；`database_permissions` 按列粒度重述；
6. **managed 部分照旧**：恒 managed 的表继续走 schema version + checksum + conformance；fingerprint match/mismatch 只报告不写（claim 归 migrate，见 §8）。

## 8. 迁移与版本

- managed 表：`SCHEMA_VERSION` + `schema_migrations` 不变，继续由 holtfs-schema 拥有；v4 增加 `holtfs.control`（[schema/0004](../schema/0004-layout-control-contract.md)）；
- bound 表：DDL 与记账由宿主 migration 体系拥有；`holtfs migrate` 的 DDL 范围 layout-blind（永远 provision 全量 canonical managed 表，bound 对应的 canonical 副本闲置）；
- **fingerprint claim 挂在 migrate**：`holtfs migrate up` 在配置携带 bound layout 时 upsert `layout_fingerprint` 控制行（首次 claim 与轮换同一路径）；open 与 doctor 只读（[schema/0004](../schema/0004-layout-control-contract.md) D4-3）；
- open 不执行 DDL 的红线不变（红线 4），bound 只是让「契约满足」的判定从版本行扩展为 layout 版本 + 三门校验；
- 契约演进：逻辑契约 additive 变更（新增逻辑字段）时，`contract_version` 升版；managed 走规范 migration，bound 由宿主 additive DDL + layout 映射增补跟随——两者在契约文档同批记录。

## 9. 安全模型与宿主义务（成文于 docs/sdk.md）

1. **per-column privilege manifest**（PostgreSQL）：GRANT 模板不由手工编写，从 compiled SQL plan 的语句注册表**机械聚合**（0017 F5）。v1 形态：

```sql
-- 伪 SQL：实际表/列名由宿主 DbLayout 决定；角色名为示例。
-- 注意 PG 语法：列清单按 privilege 逐个给出，不能共享一个列清单。
CREATE ROLE holtfs_app NOLOGIN;

-- nodes：id/workspace_id/created_at/kind 无 UPDATE（身份与创建事实不可改写）
GRANT SELECT (id, workspace_id, parent_file_id, basename, node_kind,
              current_revision_id, deleted_at, created_at, updated_at),
      INSERT (id, workspace_id, parent_file_id, basename, node_kind),
      UPDATE (parent_file_id, basename, updated_at, deleted_at, current_revision_id)
  ON public.workspace_files TO holtfs_app;

-- revisions：immutable——只 SELECT + INSERT，DB 层即无 UPDATE/DELETE 可能
GRANT SELECT (id, file_id, base_revision_id, storage, content, object_key,
              content_hash, size, mime, commit_status, actor, created_at),
      INSERT (id, file_id, base_revision_id, storage, content, object_key,
              content_hash, size, mime, commit_status, actor)
  ON public.workspace_revisions TO holtfs_app;

-- revision_metadata：append-only provenance——只 SELECT + INSERT
GRANT SELECT (revision_id, integrity_status, content_ownership, created_at),
      INSERT (revision_id, integrity_status, content_ownership)
  ON public.workspace_revision_provenance TO holtfs_app;
-- 未映射业务列：零授权。REVOKE/不授即可，无需显式 DENY。
```

   manifest 的机械性由测试钉死：新增 SQL 语句触达新列时，契约 fixture（最小授权角色）先红，经评审显式扩充 manifest。`docs/sdk.md` 的模板由同一来源生成并有一致性测试（0018 Phase 7）。

2. **single writer**：flip 后宿主侧写映射字段的 RPC/任务必须下线；迁移窗口的 transition projector 只能是短期、可删除的，禁止演变为长期双写（ADR-0002 精神）；
3. **trigger 禁令**：bound v1 不接受 bound 表上任何非 internal trigger/rule（ADR-0011 §Decision 2）——包括「只填充业务列」的形态；确有真实案例时另立 ADR 评估 allowlist，不在 v1 做 speculative generality；
4. **RLS 与 Data API**：bound 表启用 RLS 即 open 拒绝；表位于 exposed schema 时，宿主以 RLS 之外的机制（GRANT 回收、schema exposure 配置）管理 Data API 面——layout 配置本身不改变任何权限；
5. **FK 方向**：宿主业务表可以对 bound 的 node/revision 物理表建 FK（含 `(workspace_id, id)` 复合 FK，需宿主在 bound 表上加可引用的唯一键）；HoltFS 不感知这些 FK，也不依赖它们做授权。

## 10. SDK / CLI parity

- `FsConfig.database.layout` 贯穿 facade builder、CLI YAML（`HOLTFS_DATABASE_LAYOUT` 指向 layout YAML 文件——嵌套文档不走超长 inline env）、FFI DTO、四语言 SDK 配置类型；默认 canonical，bound 由宿主显式提供；
- 普通请求**不能**自选 layout/schema/表/列——layout 是 open 期配置，不是 per-call 参数（防注入面）；
- CLI：`holtfs doctor` 自动感知 layout mode 并执行 §7.2；`holtfs migrate` 的 DDL 不管 bound 表（打印「宿主拥有，跳过」），但携带 bound 配置时执行 fingerprint claim（§8）；
- 错误码增量（登记 `docs/errors.md` 与 `skills/holtfs/errors.md`，同一事实源）：`layout_invalid`（配置/identifier/模式非法）、`layout_contract_violation`（catalog/约束/权限/fingerprint/存量行不符合契约）。~~`privilege_excess`~~ 不单独设码——越权在 open 即 `layout_contract_violation`（fail-closed），doctor 以检查名呈现 provenance。

## 11. Out of scope（宿主侧，不进本仓库）

- 宿主迁移 runbook：inventory → additive conformance/backfill → shadow read → write fence → final validate → flip（study §12 的宿主执行面）；
- 业务表 FK 建设、Data API 暴露策略值、Asset/Canvas 等宿主模型的任何语义；
- 同名文件 suffix 策略等业务命名策略（HoltFS 只提供 sibling 唯一冲突的结构化错误）；
- 迁移工具（bulk import manifest）——路线已移除（ADR-0012 §Decision 1）；语义对不齐走 [0019](./0019-bound-capability-profiles-design.md) 的 `current_only` 降档；
- `workspaces` 便利表是否默认启用（anchor spec §14 既有开放问题，不随本 spec 改变）；
- trigger allowlist 评估框架（真实案例驱动，另立 ADR，ADR-0011 §Alternatives）。

## 12. 验证要点（verification-plan 另出）

- **双 fixture 行为矩阵**：现有契约行为套件（create/read/write/list/move/delete/restore/staging/upload/adopt/GC/op-log）在 canonical managed fixture 与 bound fixture（renamed schema/table/column + 额外业务列）上逐断言一致——矩阵扩展的是 DB fixture 维度，不是后端数量；
- open 硬门禁用例（逐一注入，全部结构化拒绝且 message 含 table/column 定位）：缺列、错类型、缺 NOT NULL、extra NOT NULL 无 default/generated、trigger、rule、RLS、view/foreign/partitioned relkind、契约外约束（EXCLUDE）、superuser、表 owner、表级授权（直接/继承/PUBLIC）、未映射列授权、映射列权限不满足 manifest、fingerprint 缺失/mismatch、同一物理列被两个逻辑角色映射、SQLite + bound；
- **最小授权 fixture**：契约矩阵的 bound 组合以恰为 manifest 的角色跑全套件——多授一列（doctor provenance 检出）与少授一列（行为套件红）都被钉死；
- 混合布局（file_graph bound + 协调表 managed）下 staging commit、upload finalize 跨 bound/managed 表的单事务原子性；
- doctor：存量行不变量扫描检出人为注入的 sibling collision / 断裂链 / 悬空 current；write probes 检出 catalog 看不见的拒绝机制（契约外 CHECK）且事务确实回滚；
- SDK parity（下轮）：四语言以 bound 配置 open + 代表流程一致通过；
- 回归钉死：managed 默认配置的既有测试套件零修改通过（默认零变迁承诺）。

## 13. 决策记录

- **D1 · 命名 managed/bound**：`managed` 已承载「归 HoltFS 所有」（managed prefix/表）；宿主口语的「接管模式」即 `bound`，不复用 managed 指代接管宿主表。
- **D2 · bound 仅 PostgreSQL**：bound 的安全论证依赖 column-level GRANT——HoltFS 连接对 bound 表只有映射列权限，业务扩展列在 DB 层不可达（ADR-0011 §Decision 3）。SQLite 没有 role/GRANT 权限模型，也没有 schema 命名空间：连接一旦打开，整个库文件的所有表、所有列都可读写，边界会从「权限系统强制」退回「信任调用方自觉」——这正是 ADR-0003/0010/0011 要避免的降级。其次，bound 的动机是「既有系统同库原地接管」，而 SQLite 在 HoltFS 的定位是本地开发/测试/demo 与单进程边缘部署（零依赖契约矩阵），不存在「既有 SQLite 业务库等待接管」的消费者；把宿主高频业务写与 HoltFS 写放进 SQLite 的库级写锁下并发，同样是泥潭。若未来出现真实场景（如桌面/移动端宿主的既有 SQLite 库），可携带新的强制机制论证重估（例如进程内 authorizer 钩子 + 明确的降级声明），不以 speculative generality 预留能力。
- **D3 · identifier-only binding**：任意 SQL 表达式/回调使读写对称、约束与注入边界不可静态验证；拒绝（与 study 拒绝项 4 一致）。
- **D4 · 非 file_graph 表 v1 恒 managed**：协调表（staging/upload/lease）是 HoltFS 内部状态机，宿主无既有对应物；`op_log`（append-only 审计）与 `workspaces`（便利表）在 v1 同列 managed-only——未来新增可绑单元以「契约证明无跨单元 FK」为前提（ADR-0011 §Decision 1）。
- **D5 · layout 是 open 期配置**：per-call layout 会把注入面从配置边界扩大到每个请求；拒绝。
- **D6 · open 做廉价硬门禁、doctor 做全量证据**：open 的 catalog/权限/fingerprint 三门均为点查；存量行全量扫描与 write probes 留给 doctor/迁移窗口，避免大表 open 抖动。
- **D7 · 绑定单位是 `file_graph` 关系闭包**（supersede 初版逐表绑定）：`revision_metadata.revision_id → revisions.id` 等单元内 FK 使子集绑定无法自洽；三表整体 bound 或整体 managed（ADR-0011 §Decision 1，0017 F1）。
- **D8 · fail-closed，无 warning 灰色带**：trigger/rule、非 ordinary relkind、契约外约束、RLS、任何越权形态一律 open hard failure；宿主 trigger 填充机制整体拒绝，extra column 仅 nullable/default/generated（ADR-0011 §Decision 2/3，0017 F3/F4/F6）。
- **D9 · privilege manifest 由操作生成**：每表每列权限从 compiled SQL plan 语句注册表机械聚合，不手工 blanket 授权；immutable/append-only 表（revisions/revision_metadata/op_log）在 DB 层即无 UPDATE/DELETE 可能（ADR-0011 §Decision 4，0017 F5）。
- **D10 · fingerprint 持久化于 `holtfs.control`，claim 归 migrate**：open/doctor 只读；`holtfs migrate up` 携带 bound 配置时 upsert（[schema/0004](../schema/0004-layout-control-contract.md)，0017 F7）。
- **D11 · SQLite SQL 本轮不动**：SQLite 恒 managed（D2），字面表名即 canonical，无 extra-column 风险；「消灭 `SELECT *`/compiled plan」范围限 PG（§6.4），契约矩阵钉死 SQLite 回归。

## 14. Cross-references

- ← [ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)（闭包与 fail-closed 门禁；现行决策）、[ADR-0010](../../docs/adr/0010-logical-contract-physical-layout.md)（Superseded）、[ADR-0003](../../docs/adr/0003-table-ownership-boundary.md)（Superseded）
- ← [0017-db-layout-review](./0017-db-layout-review.md)（F1–F7；本版已逐条关闭）
- ← [study-legacy-workspace-native-oss-integration](../../docs/research/study-legacy-workspace-native-oss-integration.md)（证据与接入全貌）
- → [schema/0004-layout-control-contract](../schema/0004-layout-control-contract.md)（fingerprint 持久化契约）
- → [schema/0001-contract](../schema/0001-contract.md)（逻辑字段锚点；契约文档的逻辑/物理分层段落随 0018 同批）
- → `docs/sdk.md`（§9 宿主义务成文位置，0018 同步义务）
- → [0018-p6-db-layout-impl-plan](./0018-p6-db-layout-impl-plan.md)（任务分解与退出判据）
- 后续：0015-native-oss-design（typed locator 与 OSS backend）、0016-integration-api-design（receipt/precondition/session view，receipt 与 [0013](./0013-savepoint-session-undo-design.md) 的 op_log detail 增补合流）
