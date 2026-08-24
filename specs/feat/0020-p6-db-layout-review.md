# 0020 评审记录 —— bound DbLayout 实现（P6）

Status: Implemented · Reviewed: 2026-08-23 · Subject: PR #9 `feat/p6-db-layout`
Reviews: [`0014`](./0014-db-layout-design.md)（design）、[`0018`](./0018-p6-db-layout-impl-plan.md)（impl-plan）、[`schema/0004`](../schema/0004-layout-control-contract.md)（契约 v4）
Related: [ADR-0010](../../docs/adr/0010-logical-contract-physical-layout.md)、[ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)、AGENTS.md 红线 7

## 0. 范围与方法

对 `bound` 模式实现（62 文件，+8421/−1309）做安全与正确性评审。重点是 AGENTS.md 红线 7（表所有权字段级边界）与 ADR-0011 的 fail-closed 门禁——因为这个特性的全部价值就是一条安全边界，其正确性不能只靠声明。

评审时该分支**零次 CI 运行**（`ci.yml` 有无过滤的 `pull_request:` 触发器，本地与远端 commit 一致，`gh run list --branch` 为空），故所有验证在本地重跑取证，结论以实测为准而非以 PR 描述为准。根因见 §5。

## 1. 结论

架构与安全模型成立，方向正确。最容易做错且后果最隐蔽的一环做对了（见 §2 第一条）。

11 项发现：R2 是流程要求（§5），其余 9 项已在本次修复并补上测试，R10 的 exactness 部分与 R11 经论证登记延后（→ [9000](./9000-deferred-findings-review.md)）。另否掉 1 项曾被误判为阻断的结论（§4）。没有发现红线 7 的实际违反。

## 2. 已验证成立的部分

记录在案，便于后续变更时知道哪些性质是被测过的。

- **行解码不依赖列序**：bound 投影是 `"phys" AS canonical`，解码走 `try_get("canonical")` 按名读取，全程无位置下标（`crates/db/src/postgres/row.rs`、`plan.rs`）。宿主表的额外列与不同物理列序都无法把值解错到错误字段。**这是本 PR 风险最高的一环**——显式投影配合按位置解码会产生静默数据错位，且测试极难发现。
- **`SELECT *` / `RETURNING *` 在 PG plan 中清零**，由 `no_statement_uses_select_star` 守。SQLite adapter 仍用 `SELECT *`，这是安全的：bound 在 layout 校验期即拒绝 SQLite，故 SQLite 只读 HoltFS 自有规范表。
- **无 JOIN/CTE 触达业务表**：全部关系闭合在 nodes/revisions/revision_metadata 与协调表之间。
- **identifier 边界正确**：严格 ASCII 白名单 + 63 字节上限 + 保留字拒绝，输出恒经 `quote_pg_ident` 双引号转义；`has-dash`/`has space`/`1starts_digit`/`has;semi`/`has"quote` 均有测试。宿主标识符进 SQL 这条最危险的路径守住了。
- **用 `pg_attribute` 而非 `information_schema` 探测列**（`bound.rs` 有注释说明理由）。这是个易错细节：最小授权角色在 `information_schema` 里看不见未授权列，用它会让「未映射列权限必须为零」这道门形同虚设。
- **未映射列的四类权限逐一查零**（SELECT/INSERT/UPDATE/REFERENCES），业务数据不可达这条承诺成立。
- **managed 语义零变迁**：golden 快照 10/10。
- **write probe 真回滚**：经 `ScopedFs` 在宿主事务内开 savepoint，外层 `rollback()` 撤销全部写入。
- **13 个负例是真覆盖**：真实 PG 17 上逐一 sabotage，每例断言 `layout_contract_violation` 且 message 定位到具体 table/column。
- 评审时的本地取证：`cargo test --workspace` 180 passed、九组合矩阵 ✅、`layout_gates` ✅、`doctor_contract` ✅、`clippy-strict` 零告警、`error-redaction-lint` 通过（修复后的复跑见 §7）。

## 3. 发现与处置

| # | 严重度 | 位置 | 问题 | 处置 |
|---|---|---|---|---|
| R1 | 阻断 | `facade/src/lib.rs`、`sdk-ffi/src/lib.rs` | `fmt-check` 失败 | 已修 |
| R2 | 阻断 | 流程 | 8421 行安全边界改动零 CI 记录 | 见 §5（非代码） |
| R3 | 高 | `cli/src/doctor.rs` | catalog/fingerprint 失败吞掉 table/column 定位 | 已修 + 测试 |
| R4 | 高 | `cli/src/doctor.rs` | CHECK 探针硬编码 fixture 物理列名 | 已修 + 测试 |
| R5 | 中 | `core/src/config.rs` | `DbConfig::Debug` 打全量 layout 映射 | 已修 + 测试 |
| R6 | 中 | `schema/src/bound.rs` | 生产路径 `unreachable!` | 已修 |
| R7 | 中 | `schema/src/bound.rs`、`cli/src/config.rs`、`Makefile` | 两处纵深防御不一致；redaction lint 有漏网正则 | 已修 + 测试 |
| R8 | 低 | `db/src/postgres/plan.rs` | `ORDER BY` 用裸 canonical 名（可用但不一致） | 已修 |
| R9 | 中 | `sdk-golang/layout.go` | 校验薄于 Node/Python；无 `contract_version` | 已修 + 测试 |
| R10 | 低 | `cli/src/doctor.rs` | privilege pass 文案强于门禁实际强度 | 措辞已修；exactness 延后（[9000](./9000-deferred-findings-review.md) D-006） |
| R11 | 低 | `db/src/postgres/plan.rs` | `TableSql::col()` 缺映射时静默回退 canonical | 延后（[9000](./9000-deferred-findings-review.md) D-007） |

### R3 · doctor 吞掉 catalog 门的定位信息

`failure()` 只输出 `"{stage} failed ({code}, {constraint})"`，丢弃 `error.message`——而 `bound.rs` 恰把 `bound table X.Y 缺列/类型不符` 放在 message 里。`layout_fingerprint` 与 `layout_catalog` 都走它，`layout_privileges` 却手工构造并保留了 message。

后果：运维在遗留库上跑 doctor 只看到 `bound layout failed (layout_contract_violation)`，不知是哪一列——而 [`docs/errors.md`](../../docs/errors.md) 明文承诺「跑 doctor 定位到 table/column」。这落在 legacy adoption 这个主工作流上。

修法：新增 `layout_failure` 在 `failure` 之上追加 `error.message`，两处门禁改用它。这些 message 由 HoltFS 自己用宿主已配置的 identifier 构造，属允许暴露面；`layout_privileges` 已是此做法。

测试：`doctor_contract` 新增两个 sabotage——丢一个映射列断言 `layout_catalog` 的 message 同时含 table 与 column；删掉控制行断言 `layout_fingerprint` 的 message 说明未 claim。原有断言只看 status，故这条定位承诺此前完全无覆盖。

### R4 · doctor 的 CHECK 探针硬编码 fixture 列名

`check_expectations` 写死 `length(basename)`、`node_kind`、`size`、`commit_status`、`content IS NOT NULL`——这些是 fixture 的物理列名。任何不用 fixture 命名的 bound layout 都会在 `layout_constraints` 上误报 FAIL，与「按定义不按名」的设计说法相反。

同一函数内紧邻的 sibling 唯一索引检查是 layout 驱动的（用 `graph.nodes().columns().name` 等），只有 `deleted_at` 一个 token 写死——即同一处存在两种做法。

之所以现有测试全绿：fixture 的 rename 映射恰好就产出这些名字（`basename`/`node_kind`/`size`/`commit_status`/`content`），而仓库只有一份 fixture，测试无从区分「按 layout」与「按 fixture」。

修法：抽出纯函数 `contract_check_tokens(&ValidatedFileGraph)` 由列映射生成全部 token，sibling 检查的 `deleted_at` 也改为映射列。另外 `check_tokens_present` 在比对前剥掉 identifier 引号——token 由未加引号的物理名构造，而 PG 会把需转义的名字渲染成 `"col"`，否则 `length("base-name")` 匹配不到。

测试：`contract_check_tokens_follow_the_layout_mapping` 用一份与 fixture 完全不同名的 layout（`tree_entry`/`label`/`inline_body`…）断言 token 跟随映射，并断言 fixture 专有名字不出现——写死实现在此必然失败。

### R5 · Debug 打全量 layout

`0018` §39 明确要求「`DbConfig` 手写 `Debug` 增补 layout mode + fingerprint（**不打全量映射**）」，实现却是 `.field("layout", &self.layout)`，而 `DbLayout` 是 derive 的 `Debug`。这是实现与自身 impl-plan 的漂移（红线 6），后果是宿主表/列映射进日志。

修法：改打 `layout_mode` / `layout_contract_version` / `layout_fingerprint`。fingerprint 按 PostgreSQL 校验取值——bound 只在 PG 合法，故这就是运行时那份 fingerprint，与控制行、doctor 输出同值，日志因此仍可关联；校验失败时打 `invalid`。

测试：`db_config_debug_does_not_leak_bound_layout_mappings` 用全 `host_` 前缀的物理标识符构造 bound layout，断言 Debug 输出不含 `host_` 且 fingerprint 是 64 位 hex。

### R6 · 生产路径 `unreachable!`

AGENTS.md 把 `unreachable!()` 与 `unwrap()` 并列点名禁止。可达性极低（逻辑标签是编译期常量，且有一致性测试钉死），但同文件上方处理同类不变量时选择了返回 `Internal` 并注明「缺失即编译期违约，报 internal 而非 panic」——自己的原则在相邻两处不一致。改为返回 `Internal`。

### R7 · 两处纵深防御不一致

- `bound.rs` 的 `check_fingerprint` / `claim_layout_fingerprint` 是 `pub fn`、接受裸 `&str`、把 `managed_schema` 直接 `format!` 插值且不 quote、不自校验。同仓库同类位置（`schema/src/lib.rs:182`、`postgres/adapter.rs:79/106`）都在函数入口 `validate_schema_name`。当前不可利用（正常路径经 `FsConfig::validate`），但公开函数缺了一道。两处补上自校验。
- `cli/src/config.rs` 的 `load_layout_file` 把反序列化错误原文 `{error}` 插值进 agent 可见消息，而同文件主配置路径刻意不插值并写明了 redaction 理由。改为只给文件路径 + 应检查的字段名。

第二条能溜过去的原因本身是个缺陷：`error-redaction-lint` 的正则要求 `format!("` 与占位符同行，而 rustfmt 常把它们拆成两行。已改为先 `tr '\n' ' '` 折成单行再匹配；实测该正则对修复前的代码形态命中、对修复后不命中，全仓库跑通无新增违规。

测试：`layout_file_deserialization_error_does_not_echo_the_document` 用一份不完整的 layout 文件断言错误只含路径，且不含表名/列名与 `missing field` 字样。

### R9 · Go SDK 校验薄于其他两端

Go 的 `validate()` 只查 mode 与 `FileGraph` 非 nil，不查 table/列非空；Node/Python 在编码期强制每个逻辑列为非空字符串。Go 调用方可构造字段全为 `""` 的 layout，直到 Rust `open` 才失败。最终仍 fail-closed 成 `layout_invalid`，故是错误暴露时机的 DX 分歧而非安全问题。另外 Go 无 `contract_version` 字段（硬编码 1），与 Rust/Node/Python 不对等。

修法：`FileGraphBinding.document()` 成为唯一的渲染点，`validate()` 遍历同一份渲染做表名/列非空校验——列集因此不可能在校验与序列化两处漂移。三个结构相同的 document 类型合并为 `tableDocument`。新增 `ContractVersion int`（零值 = 本 SDK 编译时的版本），不支持的版本在 Go 侧即拒。列名标签用 serde key（三端与 spec 共用的线上名）。map 遍历按键排序，否则同一份错误配置会报出不同的列名。

测试：`TestLayoutValidateRejectsIncompleteColumns`（缺列/空白列/缺表各一例，断言错误定位到具体字段）与 `TestLayoutContractVersion`（显式 1 通过并回写、2 被拒）。

### R10 · privilege 门的 pass 文案强于门禁实际强度

doctor 的 `layout_privileges` 通过时输出 `runtime role holds exactly the per-column manifest privileges`，PR 描述也用了「恰为 manifest」。但门禁只查两件事：manifest 要求的权限**齐全**、未映射列权限**为零**；映射列上的**多余**权限不构成失败。

文案已改为陈述实际强度（manifest 权限齐全 + 未映射列零权限）。exactness 检查本身有意不做——它不关闭任何攻击面（映射列上的多余权限没有任何代码路径去行使），却会显著推高「绑定宿主既有表」这一核心场景的适配摩擦。理由与重新评估条件记在 [9000 D-006](./9000-deferred-findings-review.md)。

## 4. 否掉的结论：`ORDER BY` 裸 canonical 名不是缺陷

评审过程中曾把 `plan.rs` 的 `ORDER BY name` / `ORDER BY name,id` 判为阻断项，理由是 bound 下 `name→basename` 会运行时报错，或在宿主存在未映射同名列时按该列排序、违反红线 7。**两条都不成立**，记录在此以免后人「修」错方向：

投影恒发射 `"basename" AS name`，而 PostgreSQL 对裸名 `ORDER BY` **优先绑定输出别名**，即使同时存在同名输入列。PG 17.6 实测：造一张同时有 `basename` 与 `name` 两列的表，`SELECT basename AS name FROM t ORDER BY name` 按 `basename` 排序。九组合矩阵在 renamed fixture 上为绿也印证了这一点。

仍作为 R8 整理，原因只是一致性：紧邻语句用的是 `ORDER BY {deleted} NULLS FIRST, {modified} DESC`，同一函数两种写法并存，且正确性依赖一条不显眼的 SQL 别名解析规则。

## 5. R2 · CI 缺失

这不是代码缺陷，但是本次评审最重要的过程结论：一条 8421 行、其全部价值在于安全边界的改动，合并前只有作者本地的一句声明作为证据。本次评审已在本地补齐取证（§2 末、§7），但这**不能替代 CI**——整条三层 stack（#9 → #8 `spec/p5-savepoint-approval` → `docs/skill-framework`）都没跑过。

**根因：GitHub Actions 在仓库级被禁用**——`GET /repos/{owner}/{repo}/actions/permissions` 返回 `{"enabled": false}`。不是 workflow 触发条件的问题（`ci.yml` 的 `pull_request:` 无分支过滤，本该对每个 PR 生效）。旁证是 `gh run list` 里最后一批运行停在 2026-08-22 且状态**全为 `cancelled`**，这正是禁用 Actions 时对在跑与排队任务的处理方式；此后所有 push 都不再产生 run。

要求：合并前重新启用 Actions（`PUT /repos/{owner}/{repo}/actions/permissions`，`enabled=true`），让 CI 在该分支实际运行并全绿，而不是以本地绿替代。禁用期间合并的提交同样从未经 CI 验证，重新启用后应关注它们是否引入了本地未覆盖的失败（例如仅在 CI 的 musl / 多平台 job 上暴露的问题）。

## 6. 附带观察（非缺陷）

- **保留字拒绝比必要的严格**。输出恒 quote，PostgreSQL 完全允许 `"user"` 这类引用；而本特性的卖点是适配宿主**既有**表，宿主真有个叫 `user` 或 `order` 的列就绑不上。[`0014`](./0014-db-layout-design.md) §4 有明文规定故不算违规，但对以 legacy adoption 为目标的功能是可重新权衡的摩擦点。
- **示例本身过度授权**：`examples/legacy-adoption/sql/additive_conformance.sql` 授予了 `revision_metadata.created_at` 的 SELECT，而 descriptor 标注该列为任何语句不读不写。无害，但与「最小授权」叙述略有出入，也正是 R10 延后理由的现实依据。
- **列探测冗余**：open 路径下每表被探测 2–3 次。不影响正确性。

## 7. 修复后的验证

全部在本地实跑，R2 的 CI 要求不因此免除。

| 检查 | 结果 |
|---|---|
| `make fmt-check` | 通过 |
| `make clippy` / `make clippy-strict` | 零告警 |
| `make error-redaction-lint`（已强化正则） | 通过 |
| `cargo test --workspace` | 183 passed（评审前 180，新增 3） |
| `make test-contract`（matrix / layout_gates / doctor_contract） | 全绿；doctor_contract 由 4 个 sabotage 增至 6 |
| `make test-sdk-go`（含 `go vet`、`-race`） | 全绿；`sdk-go-check-generated` 无漂移 |
| `make example-legacy-adoption` | 全绿，`layout_*` 六项 PASS |

## Cross-references

- ← [`0014-db-layout-design`](./0014-db-layout-design.md)、[`0018-p6-db-layout-impl-plan`](./0018-p6-db-layout-impl-plan.md)
- ← [`schema/0004-layout-control-contract`](../schema/0004-layout-control-contract.md)
- → [`9000-deferred-findings-review`](./9000-deferred-findings-review.md)（R10/R11 的登记处）
- ↔ AGENTS.md 红线 7（表所有权字段级边界）、红线 6（不允许静默漂移）、§ Rust Safety（禁 `unreachable!`）
