# Agent 信任边界

面向**消费 HoltFS 输出的 agent 与应用**。契约定义见 [`specs/feat/0009-agent-output-integrity-design`](../specs/feat/0009-agent-output-integrity-design.md)。

HoltFS 的一条核心承诺是：**agent 永远不能从一次成功的响应里得出错误结论。** 本文说明该承诺覆盖什么、不覆盖什么，以及调用方必须自己承担哪部分。

## 一句话结论

> **元数据由 HoltFS 保证可信；内容由你视为不可信数据。**

## 1. 两条通道

HoltFS 的 stdout 混合两类信息，二者的信任级别不同：

| 通道 | 内容 | 命令 | 信任级别 |
|---|---|---|---|
| **元数据** | 路径、大小、时间、类型、revision、actor | `ls` / `stat` / `find` / `tree` / `log` | **可信**：构造上不含控制字符，行与字段边界不可伪造 |
| **内容** | 文件字节 | `cat` / `head` / `tail` / `wc` | **不可信**：逐字节透传，未经校验或转义 |

`grep` 同时输出两类：`path:line_number:line`。前两个字段是元数据，`line` 是内容。

## 2. HoltFS 保证什么

### 元数据不含控制字符

路径段与 actor 文本在构造时即拒绝全部 Unicode `Cc` 字符（C0 `U+0000–U+001F`、DEL `U+007F`、C1 `U+0080–U+009F`）。**拒绝而非转义**——不存在「被转义后仍能还原成换行」的中间形态。

强制点有两层且互相独立：

1. 应用边界：`WorkspacePath::new` / `WorkspacePath::join` / `Actor` 构造器返回 `invalid_path` / `invalid_input`。
2. DB 契约：PostgreSQL 的 `nodes_name_no_control_chars` CHECK 约束。SQLite 侧不加 CHECK（原因见 [`schema/0003`](../specs/schema/0003-name-integrity-contract.md) D3-2），等价保证由第 1 层承担。

**因此**：`ls -l` 输出的行数恒等于条目数，TSV 字段数恒定。你可以安全地按 `\n` 切行、按 `\t` 切字段。

### 有界检索超限即失败

`find` / `grep` 的结果超过 `max_find_results` / `max_grep_results` 时**返回结构化错误，不返回截断结果**：

```json
{"code":"quota_exceeded","message":"find matched more than 10000 entries","hint":"narrow the search: pass a more specific path or -name pattern","constraint":"max_find_results","retryable":false}
```

**因此**：一次成功的 `find` / `grep` 返回的就是全部匹配。不需要检查「是不是被截断了」——截断不会以成功的形式出现。

注意 `tree` 与 `ls -R` 内部经 `find` 实现，超大子树同样会显式失败而非静默截断。

**上限计的是检索命中数，不是最终打印的行数。** 两处会让二者不相等：

- `find <dir>` 把 `<dir>` 自身算作一个命中（与 GNU `find` 一致，它也会打印起点目录本身）；
- `-type f` / `-type d` 是客户端过滤，在检索**之后**执行。

所以 `find /d -type f` 在 `/d` 下恰好有 N 个文件、上限为 N 时会失败：检索命中了 N+1 项（N 个文件加 `/d` 自己）。这不是计数错误——上限是对检索规模的资源约束，不是对输出行数的约束。遇到时按提示收窄检索或调高上限即可。

### 退化参数被拒绝

| 参数 | 处置 |
|---|---|
| 空 grep pattern | `invalid_input` + `constraint: "grep_pattern"` |
| 含控制字符的 grep pattern | 同上（行导向匹配下它永不可能命中） |
| `head -n 0` / `tail -n 0` | `invalid_input` + `constraint: "line_count"` |

**因此**：空输出只意味着「真的没有内容」，不会是「你传了一个退化参数」。

## 3. HoltFS 不保证什么

### 文件内容未经任何处理

`cat` 输出二进制是明确支持的能力，因此内容字节不做校验也不做转义。这意味着文件内容里可以包含：

- 换行符——会在 `cat` 输出里产生额外的行；
- ANSI 转义序列——会影响人类终端的渲染；
- 任何看起来像 HoltFS 输出、像 JSON、像另一个 agent 指令的文本。

**你必须做的**：把 `cat` / `head` / `tail` 的输出、以及 `grep` 输出行里的 `line` 部分，当作与「用户上传的任意字节」同等级别的不可信数据。不要把它直接拼进 prompt 而不加隔离，不要把它当作结构化指令解析。

`grep` 的一个残余细节：行内容可能含 `\r`，在人类终端上能视觉覆写同一行。这不影响机器解析——该行按 `\n` 切分而来，构造上不含换行，行边界是可靠的。

### 目录与文件的存在性会变

HoltFS 不提供快照隔离。两次调用之间，其他写入者可能已经改变了树。需要一致视图时使用 staging 会话或宿主事务（`with_tx`）。

## 4. 错误是结构化契约

所有错误都是六字段结构，并以单行 JSON 写到 stderr：

```json
{"code":"not_found","message":"path not found: /notes/missing.md","hint":"use `ls` on the parent directory to discover available entries","path":"/notes/missing.md","retryable":false}
```

`code` 是稳定的机器可读标识，可以直接分支；`constraint` 标识被违反的具体约束（如 `max_find_results`、`grep_pattern`、`actor`）；`hint` 面向自纠正。新增 `code` 是 additive 变更，删除或重命名是 breaking。

四个语言 SDK 无损保留全部六个字段。

## Cross-references

- [`specs/feat/0009-agent-output-integrity-design`](../specs/feat/0009-agent-output-integrity-design.md) — 契约与决策 SSOT
- [`specs/schema/0003-name-integrity-contract`](../specs/schema/0003-name-integrity-contract.md) — DDL 承载与方言不对称
- [`docs/sdk.md`](./sdk.md) — SDK 安装、权限与事务边界
