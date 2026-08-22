# 0010 实施计划 —— agent 结论可信性契约落地

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-08-22

## 0. Readiness and fixed decisions

P0–P4 已关闭。本计划不新增功能表面，只把 [`0009`](./0009-agent-output-integrity-design.md) 定义的三条不变量（INV-1 元数据完整性、INV-2 有界结果诚实性、INV-3 退化参数拒绝）落到已实现的三层 API 上。契约定义与全部决策依据以 [`0009`](./0009-agent-output-integrity-design.md) 为 SSOT，本文件不重复论证，只给顺序、任务与退出判据。

固定决策（来自 [`0009`](./0009-agent-output-integrity-design.md) §7，实现期不再讨论）：

- 超限返回 `quota_exceeded` 结构化错误，**不返回部分结果**，`ShellExecution` 不新增字段（D1）。
- 溢出探测在 `ops` 层用 `limit + 1` 实现，`DbAdapter` / `StorageAdapter` trait 签名零变更（D4）。
- DB 层 CHECK 只加在 PostgreSQL；SQLite 由应用边界保证，方言不对称已论证（[`schema/0003`](../schema/0003-name-integrity-contract.md) D3-2）。
- `Actor` 改为验证型 newtype，接受 breaking 签名变更；窗口理由见 D5。

**排序原则**：先 core 边界（无 DB 依赖、可独立验证），再检索语义（触发 adapter 全矩阵），再 schema 契约（唯一需要迁移的一步），最后 SDK/文档收口。每个 phase 结束时仓库处于可发布状态。

```text
Phase 9.0  core 校验边界        ── 无 DB 变更，无迁移
    │      WorkspacePath / Actor / 退化参数
    ▼
Phase 9.1  有界检索诚实性        ── 触发 adapter 六组合矩阵
    │      ops::find / ops::grep / Limits::validate
    ▼
Phase 9.2  L2 shell 表面收口     ── 依赖 9.0 + 9.1
    │      grep/head/tail 参数、grep -r 语义、输出守恒断言
    ▼
Phase 9.3  schema 契约 v3        ── 唯一含迁移的 phase；依赖 9.0 已拒绝新违规名
    │      PG CHECK + verify() + doctor 前置检查
    ▼
Phase 9.4  SDK 与文档收口        ── 依赖全部；四语言错误映射与 threat 文档
```

## 1. Phase 9.0 —— core 校验边界

无 DB 依赖，可单独提交与回滚。

| # | 任务 | 落点 | 判据 |
|---|---|---|---|
| 1 | `WorkspacePath::new` / `join` 拒绝 `char::is_control()` | `crates/core/src/path.rs` | 新增 `invalid_path` 分支，hint 指明「控制字符被拒绝而非转义」；扩展既有 proptest 覆盖任意位置注入的控制字符 |
| 2 | `Actor` 改为验证型 newtype | `crates/core/src/types.rs` | `agent`/`user` 返回 `Result<Self, FsError>`；`system()` 保持中缀（常量不可能非法）；happy/error path 单测 + proptest |
| 3 | 修正 `Actor` 全部调用点 | core/db/shell/cli/facade/sdk-* 与全部测试 | `cargo build --workspace --all-targets` 通过；无 `unwrap()`/`expect()` 出现在生产路径的新代码里 |
| 4 | grep pattern 校验：非空且无控制字符 | `crates/core/src/ops.rs::grep` | `invalid_input` + `constraint: "grep_pattern"`；置于 `resolve_path` 之前（校验先于任何 DB 往返） |
| 5 | `validate_name_glob` 增加控制字符拒绝 | `crates/core/src/path.rs` | 与 grep pattern 对齐，同款 constraint 风格 |

**退出判据**：`cargo test -p holtfs-core` 全绿；proptest 证明任意含 `Cc` 字符的路径段与 actor 均被拒；`cargo clippy --workspace --all-targets -- -D warnings` 零告警。

## 2. Phase 9.1 —— 有界检索诚实性

改动 `ops` 层语义，`DbAdapter` 签名不动，但**行为变更覆盖两个方言**，按 AGENTS.md 规则 5 必须跑全矩阵。

| # | 任务 | 落点 | 判据 |
|---|---|---|---|
| 1 | `Limits::validate` 拒绝 `max_find_results` / `max_grep_results == i64::MAX` | `crates/core/src/config.rs` | 探测查询 `limit + 1` 恒落在 DB `LIMIT` 合法范围；新增边界单测 |
| 2 | `ops::find` 请求 `limit + 1`，超限返回 `quota_exceeded` | `crates/core/src/ops.rs` | 携带 `constraint: "max_find_results"` 与收窄 hint；返回 `Err` 而非部分 `Vec` |
| 3 | `ops::grep` 同上 | `crates/core/src/ops.rs` | `constraint: "max_grep_results"` |
| 4 | 改写既有矩阵断言 | `crates/facade/tests/contract_matrix/l1_limits.rs::l1_search_limits` | 当前断言 `len() == 1`（固化了截断行为），改为断言 `quota_exceeded` + constraint；两方言一致 |
| 5 | 改写既有 shell 断言 | `crates/facade/tests/shell.rs` | 当前断言 `status == 0` 且只输出一个命中，改为断言非零 status 与 stderr 的 `quota_exceeded` JSON |

**注意**：任务 4/5 是**修改既有断言**，不是新增。这两处断言当前把「静默截断」钉成了正确行为——不改它们，新语义无法落地。改动理由须写入 commit message（AGENTS.md 规则 6：不允许静默漂移）。

**已知行为变更**：`tree` 与 `ls -R` 经 `find(path, "*")` 实现，超大子树从「静默截断」变为「显式失败 + 收窄提示」（[`0009`](./0009-agent-output-integrity-design.md) D1 已记录为预期后果）。README 的 shell 章节须同步说明。

**退出判据**：`make test` 零依赖套件全绿；`make test-contract` 六组合矩阵全绿（PG 17 + MinIO）；两方言的超限错误码、constraint 与 message 形状逐字一致。

## 3. Phase 9.2 —— L2 shell 表面收口

| # | 任务 | 落点 | 判据 |
|---|---|---|---|
| 1 | `GrepOptions::parse` 拒绝空 pattern | `crates/shell/src/commands/read.rs` | `invalid_input`；与 Phase 9.0 任务 4 的 core 校验形成双层（shell 早失败、core 兜底） |
| 2 | `bytes_contain` 移除空 needle 的 `true` 短路 | `crates/shell/src/commands/read.rs` | 空 needle 在 parse 阶段已不可达；该短路是 F3 的直接成因，删除而非保留（AGENTS.md：不留死代码） |
| 3 | `LineOptions::parse` 拒绝 `-n 0` | `crates/shell/src/commands/read.rs` | `invalid_input` + `constraint: "line_count"`；与 `log --last 0` 的既有处置对齐 |
| 4 | 修正 `grep -r` 语义 | `crates/shell/src/commands/read.rs` | 见下方「-r 语义」小节 |
| 5 | 输出守恒断言 | `crates/shell/tests` 或 golden fixture | 对 `ls -l` / `stat` / `find` / `tree` / `log`：渲染行数 == 条目数 |

### `grep -r` 语义

当前 `-r` 只切换输出格式（有 `-r` 加路径前缀，无 `-r` 输出裸行），而 `context.fs.grep()` 恒按子树检索。后果：`grep pat /dir` 不带 `-r` 时递归搜索却输出无归属的裸行，多文件命中不可区分（review findings §6）。

修正方向（二者取一，实现前在本 spec 定稿）：

- **方案 A（选定）**：目标为**目录**时，路径前缀恒定输出，`-r` 成为该场景下的 no-op 但仍被接受（GNU 兼容性）；目标为**单文件**时输出裸行。判据：输出是否带路径由「结果可能来自多个文件」决定，而非由 flag 决定——这与 GNU grep 的实际行为一致（多文件参数自动加前缀）。
- 方案 B（备选，未选）：`-r` 缺失时把检索限制为单文件。否决理由：core 的 `grep` port 以子树为单位，退化为单文件需要在 shell 层做结果过滤，等于把 SQL 已下推的工作搬回内存，且与 [`0005`](./0005-p3-shell-impl-plan.md) §3「无 pipeline 时下推 grep」的既定契约冲突。

方案 A 使 `grep -n` 的 `path:line:text` 与无 `-n` 的 `path:text` 在目录场景下统一带路径，`0005` §3 的命令表描述须同步修订。

**退出判据**：18 个内建命令的 happy/error path 全绿；golden fixture 更新并在 commit message 说明每处输出变更的原因；`make test-contract` 的 shell 行为套件六组合全绿。

## 4. Phase 9.3 —— schema 契约 v3

唯一含迁移的 phase。契约文本以 [`schema/0003`](../schema/0003-name-integrity-contract.md) 为 SSOT。

| # | 任务 | 落点 | 判据 |
|---|---|---|---|
| 1 | 新增 PG 迁移 `0003_name_integrity.sql` | `crates/schema/migrations/postgres/` | 与契约文档逐字一致；`ALTER TABLE … ADD CONSTRAINT … CHECK`，不用 `NOT VALID` |
| 2 | 新增 SQLite 迁移 `0003_name_integrity.sql`（仅记账行） | `crates/schema/migrations/sqlite/` | 沿用 `strftime` + `INSERT OR IGNORE` 既有写法 |
| 3 | `SCHEMA_VERSION` 升到 3 并接线 `dialect_sql` | `crates/schema/src/lib.rs` | `plan()` 产出 3 个迁移；确定性与 checksum 测试同步更新 |
| 4 | `verify()` 核对 PG 的 CHECK 存在性 | `crates/schema/src/lib.rs` | 查 `pg_constraint`；手工 `DROP CONSTRAINT` 后 `doctor` 报 drift（[`schema/0003`](../schema/0003-name-integrity-contract.md) D3-3） |
| 5 | `doctor` 迁移前置检查 | `crates/cli/src/doctor.rs` | 报违规行数与 `node_id`/`workspace_id`，**不回显 name**（含控制字符，会污染 doctor 自身输出） |
| 6 | v2→v3 升级测试（含违规行 fixture） | `crates/schema` 测试 + `cli/tests/doctor_contract.rs` | 违规行存在时迁移失败且错误结构化；doctor 在迁移前即能定位 |

**风险与缓解**：任务 1 的 `ALTER TABLE` 全表校验会因存量违规行失败。这是设计意图（[`schema/0003`](../schema/0003-name-integrity-contract.md) §3），缓解手段是任务 5 的前置检查先行报告。当前仓库处于 0.1 未发布状态，实际存量部署为零。

**退出判据**：`make test-contract` 六组合全绿；PG 侧 raw-SQL 直写控制字符名被 DB 拒绝（沿用 `35667ba` 的 `test(db): pin raw-SQL CHECK constraints` 模式）；SQLite 侧 raw-SQL 直写成功但经 HoltFS API 被拒（钉死 D3-2 的不对称是**已知且有意**，而非未被发现）。

## 5. Phase 9.4 —— SDK 与文档收口

| # | 任务 | 落点 | 判据 |
|---|---|---|---|
| 1 | 四语言 SDK 的 `Actor` 构造改为可失败 | `sdk-ffi` / `sdk-node` / `sdk-python` / `sdk-golang` | 结构化错误跨边界保留六字段；Go `errors.As` 到 `*FsError`，Node/Python 到各自 `HoltFsError` |
| 2 | 四语言 parity fixture 覆盖新错误 | `crates/facade/tests/sdk_parity.rs` + 各语言 contract test | `quota_exceeded`（超限）与 `invalid_path`（控制字符）在四端的 code/constraint/retryable 逐字一致 |
| 3 | 面向 agent 的信任边界文档 | `docs/` | 写明 §3 的通道分离：**元数据可信、内容不可信**；`grep` 行内容与 `cat` 输出必须被 agent 视为不可信数据（[`0009`](./0009-agent-output-integrity-design.md) D3） |
| 4 | README / shell 文档同步 | `README.md`、`docs/index.md` | 有界检索的失败语义、`grep -r` 的新行为、`head/tail -n 0` 的拒绝 |
| 5 | anchor spec 与 `0005` 同步修订 | `specs/feat/0001-holtfs-design.md` §8、附录 A；`specs/feat/0005-p3-shell-impl-plan.md` §3 | §8 输出契约增列 INV-2；附录 A 的「文件名 flag 注入防护」标注为已由本 spec 落地；`0005` §3 命令表更新 `grep` 与 `head/tail` 行 |

**退出判据**：`make test-sdk`（Go/Node/Python + native safety）全绿；`make test-package-sdk` 全绿；四端错误映射一致性有自动化证据而非人工核对。

## 6. Definition of Done

- INV-1/2/3 各自的强制机制（[`0009`](./0009-agent-output-integrity-design.md) §6 表）全部到位且有自动化证据；
- 无任何测试断言仍在固化旧行为（静默截断、空 pattern 全匹配、`-n 0` 静默空输出）；
- 契约 v3 在两方言可迁移、可 verify、可 doctor 前置检查，方言不对称被测试显式钉死而非隐式存在；
- 四语言 SDK 的新错误映射一致，且 `Actor` 签名变更未在任何一端退化为字符串错误；
- `make test`、`make test-contract`、`make test-sdk`、`clippy-strict`、`audit`、`deny`、`typos` 全绿；
- anchor spec、`0005`、`schema/0003` 与实现无漂移；本 spec 与 [`0011`](./0011-agent-output-integrity-verification-plan.md) 转 Implemented。

## Cross-references

- ← [`0009-agent-output-integrity-design`](./0009-agent-output-integrity-design.md)（契约与决策 SSOT）
- ← [`0001-holtfs-design`](./0001-holtfs-design.md) §8、附录 A
- ← [`0005-p3-shell-impl-plan`](./0005-p3-shell-impl-plan.md) §1、§3
- → [`schema/0003-name-integrity-contract`](../schema/0003-name-integrity-contract.md)（Phase 9.3 的契约文本）
- ↔ [`0011-agent-output-integrity-verification-plan`](./0011-agent-output-integrity-verification-plan.md)
