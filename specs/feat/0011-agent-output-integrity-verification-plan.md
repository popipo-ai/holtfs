# 0011 验证计划 —— agent 结论可信性契约

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-08-22
Depends on: [`0009`](./0009-agent-output-integrity-design.md)（契约 SSOT）、[`0010`](./0010-agent-output-integrity-impl-plan.md)（实施顺序）、[`schema/0003`](../schema/0003-name-integrity-contract.md)

## 0. 范围与判据

本文件回答一个问题：**[`0009`](./0009-agent-output-integrity-design.md) §6 的每条不变量，凭什么说它成立？**

判据统一为「自动化证据」——每条不变量至少对应一个会因回归而失败的测试。人工核对不计入证据。

不在本文件范围：契约本身的论证（属 [`0009`](./0009-agent-output-integrity-design.md)）、任务顺序（属 [`0010`](./0010-agent-output-integrity-impl-plan.md)）。

## 1. 不变量 → 证据映射

| ID | 不变量 | 证据 | 层级 |
|---|---|---|---|
| INV-1a | `WorkspacePath` 的任何段不含 `Cc` 字符 | `core::path::tests::rejects_control_characters`、`join_rejects_control_characters`；proptest `control_characters_always_rejected`（C0 全范围 × 任意位置）、`join_and_new_agree_on_control_characters`（DEL+C1 范围，两条构造路径一致） | 单元 + property |
| INV-1b | `Actor` 文本不含 `Cc` 字符 | `core::types::tests::actor_rejects_control_characters_and_empty`、`actor_deserialization_validates`（反序列化是第二条构造路径，必须同样严格） | 单元 |
| INV-1c | `nodes.name` 在 DB 层不可写入 C0/DEL | **PG**：`contract_matrix::support::verify_postgres_name_integrity_constraint` —— raw-SQL 直写 `\n`/`\t`/DEL/ESC 被 DB 拒绝，普通名仍可写入。**SQLite**：`schema::tests::sqlite_v3_leaves_name_check_to_the_application_boundary` —— 直写**成功**，把 D3-2 的方言不对称钉成「已知且有意」 | 契约矩阵（真实 PG 17）+ 单元 |
| INV-1d | 六个渲染元数据的命令输出行数 == 条目数 | `facade::shell::metadata_output_is_line_conserving_and_grep_prefixes_by_target_kind` —— `ls -l` / `find` / `tree` / `log` 逐条断言行数守恒 | 验收 |
| INV-2a | `find`/`grep` 超限即 `quota_exceeded` 且携带 constraint | `contract_matrix::l1_limits::l1_search_limits`（两方言逐字一致的 code + constraint）；`facade::shell::output_and_append_limits_fail_without_partial_file_writes`（L2 stderr JSON） | 契约矩阵 + 验收 |
| INV-2b | 超限时不返回任何部分结果 | 同上——断言返回 `Err` 且 `stdout` 为空，调用方拿不到 `Vec` | 契约矩阵 + 验收 |
| INV-2c | 恰好等于上限仍是成功路径 | 同上的 at-limit 断言（`limit + 1` 探测不得把边界值误判为超限） | 契约矩阵 + 验收 |
| INV-3a | 空/控制字符 grep pattern 被拒 | `facade::shell::every_builtin_has_a_structured_error_path`（`grep ''` 两条路径：下推与 pipeline stdin）；`facade::sdk_parity`（code + constraint + retryable 三元组） | 验收 + parity |
| INV-3b | `head`/`tail` 的 `-n 0` 被拒 | `facade::shell::every_builtin_has_a_structured_error_path` | 验收 |
| INV-4 | 迁移到契约 v3 时存量违规行导致结构化前置失败而非中途崩溃 | `schema::tests::sqlite_control_character_names_are_locatable_for_migration_precheck` 钉死 doctor 前置检查所用谓词能定位违规行；`cli::doctor::check_name_integrity` 报数量与 `node_id` 而**不回显 name** | 单元 + 契约 |

## 2. 跨方言一致性

[`0009`](./0009-agent-output-integrity-design.md) D4 把溢出判定放在 `ops` 层而非 adapter，正是为了让「双方言分歧」在结构上不可能发生。验证方式相应地分两层：

- **行为层**：`l1_search_limits` 在 db{sqlite, pg} × storage{memory, local, s3} 六组合下参数化执行，断言两方言返回**逐字相同**的 code、constraint 与消息形状（AGENTS.md 规则 5）。
- **表达式层**：DB CHECK 的方言不对称是**有意**的，故不做「两侧行为相同」的断言，而是分别钉死各自的真实行为（INV-1c 的两条证据）。这样将来任何一侧变化都会有测试失败，而不是悄悄收敛或发散。

## 3. 回归防护：被改写的旧断言

三处断言曾把**错误行为**固化为正确行为。它们是本次变更的主要回归风险点，故单列：

| 位置 | 旧断言 | 新断言 | 为什么必须改 |
|---|---|---|---|
| `facade/tests/shell.rs` | `max_grep_results(1)` 下两个命中返回一个且 `status == 0` | 非零 status + stderr `quota_exceeded` + stdout 为空 | 旧断言正是 [`0009`](./0009-agent-output-integrity-design.md) F2 的成因证据 |
| `contract_matrix/l1_limits.rs` | `find(...).len() == 1`、`grep(...).len() == 1` | `expect_err` + code/constraint 断言 | 同上，L1 层 |
| `facade/tests/open.rs` | 删 `version=2` 行模拟 v1 | 删 `version>1` 行 | 版本门禁按 `max(version)` 判定；只删一行会在新增契约版本时静默退化成「已是最新」，使该测试失去意义 |

## 4. 执行方式

| 命令 | 覆盖 | 依赖 |
|---|---|---|
| `make test` | INV-1a/1b/1d/2a/2b/2c（sqlite 侧）/3a/3b/4 | 零外部依赖 |
| `make test-contract` | INV-1c（PG）、INV-2 全矩阵、doctor 真实端点 | Docker（PG 17.6 + MinIO） |
| `make test-sdk` | 四语言错误映射一致性 | Go/Node/Python 工具链 |
| `make clippy-strict` | 无新增告警 | — |

四语言 parity 的具体载体是 `sdk-contract/fixture-v1.json` 的 `invalid_paths`：新增的控制字符用例被 Go/Node/Python 三端的契约测试**按数组迭代**消费，无硬编码计数，因此新增用例自动生效于四端。

## 5. 已知不验证的部分

- **内容字节的转义**：不做，且不应做（[`0009`](./0009-agent-output-integrity-design.md) D3）。`cat` 输出二进制是明确支持的能力；契约把责任划给调用方，并在 [`docs/agent-trust-boundary.md`](../../docs/agent-trust-boundary.md) 写明。
- **人类终端渲染**：`grep` 行内容里的 `\r` 可视觉覆写，不在信任边界内（同 D3）。机器解析的行边界不受影响，因为该行构造上不含 `\n`。
- **C1 字符的 DB 层拦截**：应用边界已全量拦下；DB CHECK 只覆盖单字节控制区，理由见 [`0009`](./0009-agent-output-integrity-design.md) D2。故不存在「DB 层 C1 用例」。

## Cross-references

- ← [`0009-agent-output-integrity-design`](./0009-agent-output-integrity-design.md) §6（不变量表）
- ← [`0010-agent-output-integrity-impl-plan`](./0010-agent-output-integrity-impl-plan.md)（各 phase 退出判据）
- ← [`schema/0003-name-integrity-contract`](../schema/0003-name-integrity-contract.md) D3-2、D3-3
- → [`docs/agent-trust-boundary.md`](../../docs/agent-trust-boundary.md)（面向调用方的契约表述）
