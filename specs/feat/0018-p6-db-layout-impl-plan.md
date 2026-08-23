# 0018-p6-db-layout-impl-plan —— `DbLayout` 实施计划

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-08-23
Depends on: [0014-db-layout-design](./0014-db-layout-design.md)（设计 SSOT）、[0017-db-layout-review](./0017-db-layout-review.md)（F1–F7 与进入门槛）、[ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)、[schema/0004-layout-control-contract](../schema/0004-layout-control-contract.md)

## 1. 范围与顺序

按 0017 §6 推荐顺序落地 P6 的 Rust + CLI 部分。每 Phase 有独立退出判据，按序执行；Phase 0 已完成（ADR-0011、0014 修订、schema/0004、本 impl-plan）。

**本轮不做**：FFI/Go/Node/Python parity（下轮）、verification-plan spec、bulk import manifest、0015/0016 后续设计。

**计划级决策记录**：

- **D-impl-1 · 门禁实现在 `holtfs-schema`（新 `src/bound.rs`），不在 db crate**。三门（catalog/privilege/fingerprint）是只读契约 conformance，与既有 `verify()` 同族（information_schema/pg_catalog over `AnyConnection`）；descriptor 知识与契约 SSOT 同处；facade open 本已调用 schema crate。红线 4 只禁 DDL，只读 catalog 探测合规（红线条文已预期「layout contract version + catalog 校验」）。db crate 保持纯执行器：layout 进入它时必已 validated（「值进入领域即合法」）。
- **D-impl-2 · adapter 构造器 additive 扩张**：新增 `connect_with_layout` / `from_pool_with_layout`；既有 `connect`/`connect_with_pool_size`/`from_pool` 以 `DbLayout::default()` 委托，签名不变。facade 切到 layout 变体（单一代码路径）；测试与其他调用点零 churn。
- **D-impl-3 · SQLite SQL 不动**（0014 D11）：SQLite 恒 managed，字面表名即 canonical；本轮「消灭 `SELECT *`/compiled plan」限 PG（adapter.rs 62 点 + locks.rs 5 点 + 2 处内联 CTE + 3 处 `RETURNING *`）。契约矩阵钉死 SQLite 回归。
- **D-impl-4 · fixture 由 descriptor 发射，不手写**：bound fixture DDL 由 `holtfs-schema` 的 `#[doc(hidden)] pub mod fixture` 从 descriptor 生成（renamed 标识符 + 约束按定义复刻 + extra 业务列），并同时产出匹配的 `DbLayout` 与 manifest GRANT SQL——fixture/layout/grant 三者永不分叉。生产 bound DDL 归宿主，此模块仅服务测试与 examples。
- **D-impl-5 · CLI env 用文件路径**：`HOLTFS_DATABASE_LAYOUT` = layout YAML 文件路径（嵌套文档不进 inline env；进程表泄漏面；AGENTS.md 要求 YAML）。CLI 需修复 config.rs 对 serde 错误的吞没（layout 反序列化错误要带字段路径，不能落到笼统「configuration is incomplete or invalid」）。
- **D-impl-6 · 错误 message 教学性是一等交付物**：role owner 会触发表级权限拒绝（F4 有意语义）；越权类 `layout_contract_violation` 的 message/hint 必须给出 manifest 的 column-GRANT 形态指引，否则接入摩擦压垮采用。

## 2. Phase 1 — contract descriptor（`holtfs-core`）

新 `crates/core/src/contract.rs`：强类型、版本化的逻辑契约 descriptor（0017 F2 的 SSOT）。

- 数据模型：`LogicalTable { name, bindability: FileGraph|ManagedOnly, columns: &[LogicalColumn] }`；`LogicalColumn { name, pg_types: &[&str], sqlite_type, nullable, usage: ColumnUse }`；`ColumnUse { select, insert, update }`（const）。全 9 表 + v4 的 `control` 表。`LAYOUT_CONTRACT_VERSION = 1`。
- privilege manifest v1 参考值（须与 Phase 3 编译语句机械核对，以编译产物为准）：`nodes` SELECT 全列 / INSERT `{id, workspace_id, parent_id, name, kind}` / UPDATE `{parent_id, name, modified_at, deleted_at, current_revision_id}`；`revisions` SELECT 全列 / INSERT 除 `created_at` 全列 / 无 UPDATE；`revision_metadata` SELECT+INSERT（无 UPDATE）；`op_log` SELECT+INSERT。
- FK 关系登记（单元内 FK：`nodes.parent_id→nodes`、`nodes.current_revision_id→revisions`、`revisions.node_id→nodes`、`revision_metadata.revision_id→revisions`）；**闭包静态断言**：descriptor 中跨表 FK 不出 `file_graph` 单元（compile-fail/test）。
- `crates/schema`：`EXPECTED_COLUMNS`/`V2_EXPECTED_COLUMNS`（lib.rs:387-883）收敛为 descriptor 取数，`verify()` 行为不变（drift 消息文本保持稳定）；`control` 表纳入 shape 期望（schema/0004 §5）。
- 一致性测试：descriptor 列定义（名/类型族/nullability）vs `migrations/**` 文本逐表逐列核对；与 specs/schema 文档的同步由红线 4 的评审义务 + 本测试的 artifact 核对共同承担。

退出判据：`cargo test -p holtfs-core -p holtfs-schema` 绿；descriptor 增删字段同时触发编译错误与一致性测试失败。

## 3. Phase 2 — `DbLayout` 配置模型（`holtfs-core`）

新 `crates/core/src/layout.rs`：

- `DbLayout { mode: Managed|Bound, contract_version: u32, file_graph: Option<FileGraphBinding> }`；`FileGraphBinding { nodes, revisions, revision_metadata }`（三表全必填 = 闭包在类型层完备）；`TableBinding<C> { table: String, columns: C }`；列 struct（`NodeColumns`/`RevisionColumns`/`MetadataColumns`）字段全必填 + `#[serde(deny_unknown_fields)]`——完备性与 typo 拒绝在反序列化期强制。
- `DbLayout::validate(dialect) -> Result<ValidatedLayout, FsError>`：`schema.table` 恰好一段；identifier 文法 `^[A-Za-z_][A-Za-z0-9_$]*$`、≤63、PG 保留字；同表内物理列不重复；managed ⇒ 无绑定；bound ⇒ 完整闭包；sqlite+bound 拒；`contract_version == LAYOUT_CONTRACT_VERSION`。`quote_pg_ident`（双引号转义）。`ValidatedLayout::fingerprint()`（排序 JSON → sha256 hex，schema/0004 §3）。
- `crates/core/src/config.rs`：`DbConfig` 增 `layout: DbLayout`（`#[builder(default)] #[serde(default)]`）；`FsConfig::validate()` 在 dialect 嗅探后调用 layout validate（错误 `constraint` 带路径如 `database.layout.file_graph.nodes.columns.parent_id`）；`DbConfig` 手写 `Debug` 增补 layout mode + fingerprint（不打全量映射）。
- `crates/core/src/error.rs`：`ErrorCode::LayoutInvalid` + `ErrorCode::LayoutContractViolation`（`as_str`/`default_hint`/`ALL_CODES` 18→20）；同 PR 登记 `docs/errors.md` 与 `skills/holtfs/errors.md`（error.rs:365 一致性测试强制）。

退出判据：core 单测覆盖——serde 正反例（逐字段删除/未知键/重复物理列/非法 identifier/保留字/64 字节名/内嵌引号）、sqlite+bound、managed+绑定、fingerprint 稳定性（同 layout 同 hex，字段序无关）。

## 4. Phase 3 — compiled SQL plan + PG adapter 重构（`holtfs-db`）

新 `crates/db/src/postgres/plan.rs`：`PgSqlPlan::compile(&ValidatedLayout, managed_schema, &ContractDescriptor) -> Self`，open 期一次性物化全部 SQL 文本；热路径只取预编译字符串 + bind。

- 渲染原语：`TableSql::{Managed{qualified}, Bound{schema,table}}`（managed 输出今日确切字符串 `holtfs.nodes`；bound 输出 `"public"."workspace_files"`）；per-table typed 字段 enum（`NodeField`/`RevisionField`/`MetadataField` → canonical label + physical quoted name）——跨表引用编译期拒绝。
- 覆盖全部点位：`adapter.rs` 62 个 `sqlx::query*`（含 27 `SELECT *`）、`locks.rs` 5 点（**注意**：`pg_ws_of`/`validate_postgres_parent`/`enforce_postgres_node_limit`/`validate_postgres_move_target` 引用 nodes 列而不只表名——签名从 `nodes: &str` 改为 `&PgSqlPlan`）、`sql_fragments.rs` 3 个 PG CTE 模板 + 2 处内联 CTE（find-under :1567、grep-under :1620）、动态拼接（`query_ops` :1684 filter 片段、`grep` :1611 的 `r.content_text, n.*` → 显式 alias 投影、`referenced_object_keys` QueryBuilder :1492 的静态尾板）、3 处 `RETURNING *` → 显式投影。ORDER BY 物理名（`resolve_path_any` 的 `deleted_at NULLS FIRST, modified_at DESC`、grep 的 `n.id`）一并从 plan 取。
- managed-only 表的 canonical 投影由同一 descriptor 路径生成（managed 与 bound 共用一条投影代码路径）；row decoder（`postgres/row.rs`）零改动。
- **privilege manifest 机械核对**：plan 渲染器记录每条语句在 SELECT/INSERT/UPDATE 语境触达的逻辑列，`#[cfg(test)]` 断言与 descriptor `ColumnUse` 逐表逐列相等——新增语句触达新列即红，经评审扩 manifest（F5 的机械性保证）。
- **golden managed-SQL 测试**：`compile(managed_layout, "holtfs")` 的全部输出字符串与重构时一次性审定的快照逐字段比对——「默认零变迁」可机器检查；后续漂移即红。
- `SchemaTables::postgres()` 删除（sqlite 变体保留）；adapter 字段 `tables: SchemaTables` → `sql: PgSqlPlan`；构造器按 D-impl-2。

退出判据：`cargo build && cargo test && cargo clippy -- -D warnings && cargo +nightly fmt` 全绿；`make test-contract` 六组合**零断言修改**通过；`grep -rn "SELECT \*" crates/db/src/postgres` 为 0；manifest 核对测试与 golden 快照在。

## 5. Phase 4 — bound open 门禁 + facade/CLI 接线

新 `crates/schema/src/bound.rs`（D-impl-1）：`check_bound_open_gates(conn, &ValidatedLayout, manifest) -> Result<(), FsError>`，只读点查（批量 IN 查询，每 bound 表常数次 round trip）：

1. fingerprint：`holtfs.control` 控制行比对（缺失/mismatch → `layout_contract_violation`，hint 指向 migrate claim）；
2. catalog：表存在（relkind='r'）、映射列存在且 `data_type` ∈ descriptor 兼容族、descriptor 非空列 `is_nullable='NO'`；
3. RLS：`relrowsecurity`/`relforcerowsecurity` 均 false；
4. trigger/rule：`pg_trigger NOT tgisinternal` 为零、`pg_rewrite` 非 internal rule 为零；
5. 约束 allowlist：`pg_constraint.contype ⊆ {p,u,f,c}`；
6. extra-column insertability：未映射列 `NOT NULL` 且无 default/generated → 拒（精确到 table/column）；映射的 NOT NULL 无 default 列 ∈ descriptor INSERT 集；
7. privilege：`pg_roles.rolsuper` false；每 bound 表 `has_table_privilege(...,'SELECT'|'INSERT'|'UPDATE'|'DELETE')` 全 false（owner/继承/PUBLIC 一并覆盖）；映射列 `has_column_privilege` 满足 manifest；未映射列四类权限全 false。

facade `open_inner`（facade/src/lib.rs:78-108）：`ensure_schema` 照旧（协调表恒 managed + control 表 v4）；layout bound → 跑门禁（复用既有 `AnyConnection`）；`assemble` 走 `connect_with_layout`（D-impl-2）。

CLI（crates/cli/src/config.rs）：YAML `database.layout` 经 config crate 原生嵌套合并；`HOLTFS_DATABASE_LAYOUT` = layout 文件路径（D-impl-5）；layout 反序列化错误带字段路径（修复笼统 map_err）。`crates/cli/src/migration.rs`：`migrate up` 携带 bound layout 时 upsert fingerprint 控制行（schema/0004 §3；打印「bound file_graph 表归宿主，DDL 跳过；fingerprint 已 claim」）。

集成测试（新 `crates/facade/tests/layout_gates.rs`，testcontainers PG）：正例（renamed fixture + 最小授权）open 成功；逐一注入负例——缺列/错类型/缺 NOT NULL/extra NOT NULL 无 default/trigger/rule/RLS/非 ordinary relkind/EXCLUDE 约束/superuser/owner/表级授权（直接·继承·PUBLIC 三路径）/未映射列授权/映射列权限缺口/fingerprint 缺失/mismatch——全部 `layout_contract_violation` 且 message 含定位。

退出判据：`cargo test` 全绿；layout_gates 集成测试全过；`make error-redaction-lint` 过（门禁错误不泄配置值）。

## 6. Phase 5 — contract matrix bound fixture

- `crates/schema/src/fixture.rs`（D-impl-4）：`emit_file_graph_fixture(host_schema, FixtureOpts) -> BoundFixture { ddl, layout, grant_sql }`；`FixtureOpts` 覆盖 renamed 标识符、extra nullable 列、extra NOT NULL DEFAULT 列、extra generated 列、负例开关（trigger/额外 CHECK）。
- `crates/facade/tests/contract_matrix/`：`DbKind::PostgresBound` + `open_db` arm——canonical schema 由受限角色 migrate（协调表 + control）+ 宿主 schema 由 superuser 连接建 renamed file_graph + descriptor 派生列级 GRANT + fingerprint claim + `connect_with_layout`；`DbHandle` 带 `layout`。
- `main.rs` 循环变 `[Sqlite, Postgres, PostgresBound]` 九组合；`db_p1.rs`（4 处 DbKind match，含 `db_check_constraints_contract`）与 `host_tx.rs`（2 处）加 layout 感知臂（物理名取自 `handle.layout`；fixture DDL 含契约 CHECK，套件零断言修改通过）。
- **最小授权证明**：bound 组合全程以恰为 manifest 的角色运行（多授一列 → doctor provenance 检出；少授一列 → 套件红）。

退出判据：`make test-contract` 九组合全绿。

## 7. Phase 6 — doctor layout 分支（`holtfs-cli`）

`crates/cli/src/doctor.rs`：layout bound 时的分支检查（managed 检查照旧）：`layout_catalog`（§7.1 全量版）/ `layout_constraints`（按 `pg_index` 列集 + `pg_get_expr(indpred)` 定义核对，不按名）/ `layout_constraints_extra` / `layout_extra_columns` / `layout_privileges`（完整 provenance：每列每权限的来源路径）/ `layout_relkind_rls_triggers` / `layout_data_invariants`（sibling collision、断裂 `base_revision_id`、悬空/非 committed current、缺失 provenance——计数 + ≤5 样例 id，不回显内容）/ `layout_write_probes`（事务内 representative create/write/move/delete/restore，结尾 ROLLBACK）/ `layout_trgm`（物理 content 列无 trgm 索引 → 性能 Warn）。既有 `node_name_integrity`/`postgres_trgm`/`database_permissions` 加 layout 感知。

`crates/cli/tests/doctor_contract.rs` 增补：bound fixture 全 PASS 基线 + 每门一负例（撤销一列授权/注入 sibling collision/加 trigger/加 extra NOT NULL 无 default/契约外 CHECK 使 write probe 失败）。

退出判据：`make test-contract`（含 doctor_contract）全绿；doctor 输出无秘密与业务列值。

## 8. Phase 7 — legacy-adoption 示例 + 文档收口

- `examples/legacy-adoption/`：真实感 legacy PG schema（renamed `files`/`file_versions` + 业务扩展列 + 业务 FK 表，无 trigger/RLS）+ `sql/legacy_baseline.sql` + `sql/additive_conformance.sql`（additive 补齐逻辑字段/约束，原主键原 FK 不动）+ `holtfs.yaml`（bound layout）+ `README.md` runbook（baseline → doctor 投票 → conformance → manifest 授权 → migrate claim → open → 代表流程）+ compose/CI 回归（独立 make target，不进 `make test` 快道）。
- `docs/sdk.md`：安全模型章节——manifest GRANT 模板（由 descriptor 生成并有一致性测试防第三处漂移）、single-writer 义务、trigger 禁令、RLS/Data API 姿态、fingerprint 运维（claim/轮换/mismatch 处置）。
- `specs/schema/0001-0003`：各加「逻辑契约 vs canonical managed DDL」分层段落。
- 索引：specs/README（0018、schema/0004、状态流转）、docs/index。
- `cargo build && cargo test && cargo clippy -- -D warnings && cargo +nightly fmt` + `make test-contract` + 文本检查（diff --check/typos/链接）终验。

退出判据：干净 PG 容器中按 README 逐步复现 no-copy 接管；全部质量门绿。

## 9. 全程验证与红线自查

- Rust 相关 Phase（1–7）：每 Phase `cargo build/test/clippy -D warnings/+nightly fmt`；`make test-contract` 自 Phase 3 起每阶段必跑。
- 红线：#2 分层（descriptor 在 core；schema/db/cli 消费，core 不依赖 adapter crate）；#3 全异步（门禁探测走 sqlx async）；#4 迁移只在 holtfs-schema（runtime 零 DDL；fixture emitter 属 schema crate；测试执行 DDL 有先例）；#5 契约矩阵全组合；#7 字段级所有权（门禁 fail-closed 保证）；#8 object safety（layout 只经构造器；`ports.rs` 编译期断言不动）；skill 同步（errors.md 双登记随 Phase 2；commands/recipes 若 doctor/agent 可见行为变化随 Phase 6/7 评估）。
- 语义验收对照 0017 §6：descriptor 一致性（F2）、FK 闭包断言（F1）、trigger/RLS/relkind 硬拒（F3/F6）、越权硬拒（F4）、最小授权 fixture（F5）、fingerprint mismatch（F7）、legacy-adoption 复现（gate 8）。

## 10. Follow-up（下轮）

~~FFI `FfiConfig.database_layout` + Go/Node/Python typed layout config + parity fixtures~~（已完成）；verification-plan spec；0019-bound-capability-profiles-design（能力档位，ADR-0012）；0015-native-oss-design、0016-integration-api-design。bulk import manifest 路线已移除（ADR-0012 §Decision 1）。
