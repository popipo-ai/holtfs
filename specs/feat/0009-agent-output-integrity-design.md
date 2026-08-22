# 0009-agent-output-integrity-design —— agent 结论可信性契约

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-08-22
Depends on: [`0001-holtfs-design`](./0001-holtfs-design.md) §8、[`0005-p3-shell-impl-plan`](./0005-p3-shell-impl-plan.md) §1、[`schema/0001-contract`](../schema/0001-contract.md) §4
Amends: anchor spec §8（L2 输出契约新增「有界结果必须显式失败」一条）、anchor spec 附录 A（把「文件名注入防护」从 v1.1 备选清单提前到本 spec，理由见 D6）

## 1. Purpose

本 spec 拥有一条横切三层 API 的契约：**agent 永远不能从一次成功的 HoltFS 响应里得出错误结论。**

它不拥有：错误脱敏（已由 anchor spec §8 与 `fc7f59d` 落地）、flag 注入防护（已由 [`0005`](./0005-p3-shell-impl-plan.md) §3 的统一 `--` 终止符落地）、ReDoS 防护（子串匹配语义天然无正则，见 anchor spec §7）。这三项同属附录 A 的「安全策略体系」，但都已闭合，不在本 spec 范围内。

**为什么单独成 spec**：anchor spec §8 把「stderr 单行 JSON 结构化错误、agent 可机器解析自纠正」列为对 TigerFS 的差异化要点。一个机器可解析的通道，其价值完全建立在「解析结果为真」之上。当前实现有三处让 agent 得出假结论的路径（§2），它们不是三个独立 bug，而是同一条契约的三个缺口，必须一次性定义清楚并同时钉死。

## 2. Failure model —— 三种假结论

信任边界的实质：**agent 是 HoltFS 输出的消费者，而 HoltFS 的输入（文件名、文件内容、host 传入的 actor）部分来自不可信来源。** 输出通道必须保证不可信输入无法伪造出 agent 会误信的结构。

| # | agent 得出的假结论 | 触发路径 | 当前证据 |
|---|---|---|---|
| F1 | 「这个目录里有一个叫 `X` 的文件，大小 0 字节」——实际该条目由另一个文件的名字伪造 | 节点名含 `\n` / `\t`，被渲染进 `ls -l` / `stat` / `find` / `log` 的行/TSV 输出 | `WorkspacePath::new` 只拒 NUL；`nodes.name` CHECK 只管长度/`/`/`.`/`..`；实测 `\n`、`\t`、`\r`、`\x7f`、`\x1b[31m` 全部被接受 |
| F2 | 「全 workspace 只有这 N 个匹配」——实际匹配数超过 `max_*_results`，其余被丢弃 | `find`/`grep` 把上限作为 SQL `LIMIT` 下推，返回截断结果且 status 为 0 | `crates/facade/tests/shell.rs` 现有断言把该行为固化：`max_grep_results(1)` 下两个命中只返回一个且 `status == 0` |
| F3 | 「这个 pattern 匹配了全部内容」/「这个文件是空的」——实际是退化参数被静默接受 | 空 grep pattern 匹配一切；`head -n 0` / `tail -n 0` 返回空输出且 status 0 | `bytes_contain` 对空 needle 返回 `true`；`ops::grep` 与两个 adapter 均不校验 pattern 非空；`parse_u64` 允许 0 |

**F1 的严重性来自它伪造的是元数据而非内容**：agent 会把 `ls -l` 的一行当作「存在这样一个节点」的事实，并据此决定下一步操作（读它、删它、覆写它）。内容伪造只能骗到一次读取，元数据伪造能骗到一次写操作。

## 3. 数据通道 vs 元数据通道（本 spec 的核心区分）

```text
                    ┌──────────── 不可信输入 ────────────┐
                    │  文件名     文件内容     host actor │
                    └────┬───────────┬────────────┬──────┘
                         │           │            │
        ┌────────────────▼───────────▼────────────▼─────────────────┐
        │                    HoltFS 边界校验                        │
        │  ┌──────────────────────┐   ┌──────────────────────────┐  │
        │  │ 元数据：必须无控制字符 │   │ 内容：逐字节透传，不校验  │  │
        │  │  WorkspacePath / Actor│   │  Bytes（cat/head/tail…） │  │
        │  │  ← 本 spec 的 INV-1   │   │  ← 设计如此，见 D3       │  │
        │  └───────────┬──────────┘   └────────────┬─────────────┘  │
        └──────────────┼───────────────────────────┼────────────────┘
                       │                           │
        ┌──────────────▼───────────────────────────▼────────────────┐
        │                     L2 shell 渲染                         │
        │                                                           │
        │  stdout ──┬─ 元数据行：ls -l / stat / find / tree / log   │
        │           │   ⇒ 行与字段边界由 INV-1 保证不可伪造          │
        │           └─ 内容字节：cat / head / tail / wc              │
        │               ⇒ 原样透传，agent 必须视为不可信数据         │
        │                                                           │
        │  stderr ──── 零或一行 FsError JSON（失败时）               │
        └───────────────────────────────────────────────────────────┘
```

`grep` 是唯一同时输出两类的命令（`path:line_number:line`，其中 `line` 是内容）。它的安全性由两条共同保证：前两个字段受 INV-1 约束；`line` 因按 `\n` 切分而**构造上不含换行**，故内容无法制造额外的输出行。残余风险与不做的理由见 D3。

## 4. 契约定义

### 4.1 INV-1 元数据完整性

> HoltFS 渲染到任何输出通道的**元数据字段**，构造上不含 Unicode `Cc` 类字符（C0 `U+0000–U+001F`、DEL `U+007F`、C1 `U+0080–U+009F`）。

强制点（纵深防御，两层独立）：

1. **应用边界**：`WorkspacePath::new` / `WorkspacePath::join` / `Actor` 构造器拒绝全部 `char::is_control()` 字符，返回 `invalid_path` / `invalid_input` 结构化错误。遵循 AGENTS.md § Input Validation 的「reject, don't sanitize」——不做转义、不做替换。
2. **DB 契约**：`nodes.name` 的 CHECK 扩展到单字节控制区（C0 + DEL）。契约版本升到 3，规范 DDL 与双方言差异见 [`schema/0003-name-integrity-contract`](../schema/0003-name-integrity-contract.md)。

两层的分工与不对称是有意的，见 D2。

### 4.2 INV-2 有界结果诚实性

> 任何带结果上限的检索，一旦实际结果数超过上限，**返回结构化失败**，绝不返回截断结果。

`find` / `grep` 超过 `max_find_results` / `max_grep_results` 时返回：

```json
{"code":"quota_exceeded","message":"find matched more than 10000 entries","hint":"narrow the search: pass a more specific path or -name pattern","constraint":"max_find_results","retryable":false}
```

此选择与仓库既有的有界 API 行为一致，而非新发明——`StorageAdapter::list` 超限已返回 `quota_exceeded` + `constraint: "storage_list_limit"`，`max_output_bytes` 与 `max_file_size` 同理。决策与被否方案见 D1。

### 4.3 INV-3 退化参数拒绝

> 语法合法但语义退化的参数在边界拒绝，不静默接受。

| 参数 | 处置 | 既有同类先例 |
|---|---|---|
| 空 grep pattern | `invalid_input` + `constraint: "grep_pattern"` | `validate_name_glob` 拒绝空 glob |
| `head -n 0` / `tail -n 0` | `invalid_input` + `constraint: "line_count"` | `log --last 0`、`url --ttl 0` 已拒绝 |
| grep pattern 含控制字符 | `invalid_input` | 行导向匹配下含 `\n` 的 pattern 永不可能命中，接受它等于承诺一个不存在的语义 |

## 5. Interface deltas

```rust
// crates/core/src/path.rs —— 校验收紧，签名不变
impl WorkspacePath {
    pub fn new(input: &str) -> Result<Self, FsError>;   // 新增拒绝 char::is_control()
    pub fn join(&self, segment: &str) -> Result<Self, FsError>;  // 同上
}

// crates/core/src/types.rs —— Actor 从「无条件构造」改为「验证型 newtype」
// 与 WorkspacePath 同构（既有仓库先例），breaking：三处构造器返回 Result。
impl Actor {
    pub fn agent(session: &str, turn: &str) -> Result<Self, FsError>;
    pub fn user(id: &str) -> Result<Self, FsError>;
    pub fn system() -> Self;              // 常量，不可能非法，保持中缀
}

// crates/core/src/ops.rs —— 有界检索改为超限即失败；port trait 签名不变（见 D4）
pub async fn find(
    db: &dyn DbAdapter, ws: Uuid, path: &WorkspacePath, glob: &str,
    limit: NonZeroU64, read_ctx: DbReadCtx<'_>,
) -> Result<Vec<NodeEntry>, FsError>;    // 实际结果 > limit ⇒ Err(quota_exceeded)

pub async fn grep(
    db: &dyn DbAdapter, ws: Uuid, path: &WorkspacePath, pattern: &str,
    ignore_case: bool, limit: NonZeroU64, read_ctx: DbReadCtx<'_>,
) -> Result<Vec<GrepHit>, FsError>;      // 同上；且 pattern 为空 ⇒ Err(invalid_input)

// crates/core/src/config.rs —— 上限必须留出探测位（见 D4）
impl Limits {
    pub fn validate(&self) -> Result<(), FsError>;
    // 新增：max_find_results / max_grep_results 必须 < i64::MAX，
    // 使 limit + 1 的探测查询仍落在 DB LIMIT 的合法范围内。
}
```

`DbAdapter` / `StorageAdapter` 的 trait 方法签名**零变更**——INV-2 完全在 `ops` 层用「查 `limit + 1`、发现溢出即失败」实现。这保住了 AGENTS.md 规则 8 的 object-safety 不变量，也避免让每个 adapter 各自实现截断语义（那会立刻产生双方言分歧）。

L2 shell 与四个 SDK 的公开签名同样零变更：INV-2 复用既有的 `stderr` FsError 通道与非零 status，`ShellExecution` 不新增字段。

## 6. Invariants 与强制机制

| ID | 不变量 | 强制机制 |
|---|---|---|
| INV-1a | `WorkspacePath` 的任何段不含 `Cc` 字符 | `path.rs` proptest：任意含控制字符的输入必被拒（扩展既有 `dot_segments_always_rejected` 同款 proptest） |
| INV-1b | `Actor` 文本不含 `Cc` 字符 | `types.rs` 单测 happy/error path + proptest |
| INV-1c | `nodes.name` 在 DB 层不可写入 C0/DEL | 双方言 raw-SQL CHECK 测试（沿用 `35667ba` 建立的 `test(db): pin raw-SQL CHECK constraints` 模式） |
| INV-1d | 六个渲染元数据的命令输出行数 == 条目数 | shell golden 测试：构造含控制字符的写入尝试→被拒；再断言合法名下行数守恒 |
| INV-2a | `find`/`grep` 超限即 `quota_exceeded` 且携带 constraint | 契约矩阵 `l1_search_limits` 改为断言错误码与 constraint（当前断言 `len() == 1`，须改） |
| INV-2b | 超限时不返回任何部分结果 | 同上：断言返回值为 `Err`，调用方拿不到 `Vec` |
| INV-3a | 空/控制字符 grep pattern 被拒 | `read.rs` 单测 + 契约矩阵 |
| INV-3b | `head`/`tail` 的 `-n 0` 被拒 | `read.rs` 单测 |
| INV-4 | 迁移到契约 v3 时，存量违规行导致**结构化前置失败**而非中途崩溃 | `holtfs doctor` 前置检查 + v2→v3 升级测试（含违规行 fixture） |

## 7. 决策记录

- **D1（2026-08-21）· 超限返回错误，不返回「部分结果 + truncated 标记」**
  选定：`quota_exceeded` 结构化错误。
  备选一「返回部分结果 + `ShellExecution.truncated: bool` 新字段」被否：它把「容易被忽略的字段」当作「静默截断」的解药，而 F2 的本质就是「agent 没注意到结果不完整」——一个必须主动检查的布尔量并未消除该失败模式，只是把它前移了一格；且要在四个 SDK 同步新增表面。
  备选二「stdout 尾部输出哨兵行」被否：直接违反 §3 的通道分离，把控制信息塞进数据通道，正是 F1 要消灭的形态。
  备选三「非零 status」被否：与 grep 的 `0=命中/1=未命中/2=错误` 惯例冲突，且会破坏 `&&` 串联语义。
  支撑理由：`StorageAdapter::list` 对同形问题（有界列举超限）已经返回 `quota_exceeded`，选定方案是与仓库既有契约对齐而非新增范式。默认上限 10 000（`Limits` 默认值）下，触发即意味着 agent 确实需要收窄检索。
  **已知后果**：`tree` 与 `ls -R` 经 `find(path, "*")` 实现，超大子树将由「静默截断」变为「显式失败 + 收窄提示」。这是 INV-2 的预期结果而非回归。

- **D2（2026-08-21）· DB CHECK 只覆盖单字节控制区，应用层覆盖完整 `Cc`**
  PG 侧用 `name !~ '[\x01-\x1F\x7F]'`（NUL 由 `TEXT` 类型在输入层拒绝，沿用 [`schema/0001`](../schema/0001-contract.md) D1a 的既有不对称结论）；SQLite 侧用 `instr()` 与 GLOB 字符类覆盖 C0 + DEL。
  C1（`U+0080–U+009F`）**不进 DB CHECK**：其 UTF-8 编码为双字节 `0xC2 0x80–0xC2 0x9F`，SQLite 的 GLOB 字符类按码点而非字节匹配，跨方言写出行为逐字一致且可静态验证的表达式代价过高。安全上无损——C1 字符不构成任何渲染格式的行/字段分隔符，无法伪造输出结构；它们由应用边界的 `char::is_control()` 全量拦下。此不对称的记录方式与 D1a 一致：写明原因，不装作疏漏。

- **D3（2026-08-21）· 内容字节不校验、不转义**
  `cat` 输出二进制是 [`0005`](./0005-p3-shell-impl-plan.md) §1 明确支持的能力，对内容做转义会破坏它。因此契约把责任划清：**元数据由 HoltFS 保证可信，内容由 agent 视为不可信数据。** 残余风险是 `grep` 输出行内的 `\r` 可在人类终端上视觉覆写；不处理，因为该行不可能含 `\n`，机器解析的行边界不受影响，而人类终端渲染不是本 spec 的信任边界。此条须写入面向 agent 的文档。

- **D4（2026-08-21）· 溢出探测放在 `ops` 层，不改 port trait**
  `ops::find`/`ops::grep` 向 adapter 请求 `limit + 1` 行，返回行数 > `limit` 即判定超限。理由：(a) `DbAdapter` 方法签名不变，规则 8 的 object-safety 断言与编译期不变量不受影响；(b) 截断判定只有一处实现，双方言不可能分歧——若下推给 adapter，两个实现各自判定就会重演本次 review 发现的那类分歧；(c) 代价是每次检索多取一行，可忽略。
  配套约束：`Limits::validate` 必须拒绝 `max_*_results == i64::MAX`，否则 `limit + 1` 溢出 DB `LIMIT` 的合法范围。

- **D5（2026-08-21）· `Actor` 改为验证型 newtype，接受 breaking 变更**
  `Actor::agent/user` 当前返回 `Self` 且零校验，host 传入的 session/turn 直接进入 `op_log.actor` 并被 `log` 渲染成 TSV 字段。改为返回 `Result` 与 `WorkspacePath` 同构，是仓库既有的验证型 newtype 模式，而非新范式。
  接受 breaking 的理由：四个 SDK 尚未发布到任何 public registry（anchor spec §10「公共 registry/Pages 发布必须在对应 channel 实际配置后单独启用」），此刻改签名的迁移成本为零；发布之后同一改动需要跨四语言协调 major bump。

- **D6（2026-08-21）· 从附录 A 提前，而非等 P5**
  anchor spec 附录 A 把「安全策略体系」整体列为 v1.1（§12 的 P5）。本 spec 只提前其中「文件名注入防护」一项及其同族的 INV-2/INV-3，其余（THREAT_MODEL.md、SKILL.md、安全策略体系本体）仍留 P5。
  理由：附录 A 的其余条目是**新增文档与能力**，晚做只是晚交付；而 INV-1/2/3 改变的是**已实现表面的可观测行为**（路径校验松紧、检索的成功/失败语义、`Actor` 构造签名）。这类变更在 SDK 发布前成本为零，发布后成为跨四语言的 breaking change。优先级差异完全来自这个不对称性，不来自严重程度评级。

## 8. Cross-references

- ← [`0001-holtfs-design`](./0001-holtfs-design.md) §8（三层 API 与 L2 输出契约）、附录 A（安全策略体系）
- ← [`0005-p3-shell-impl-plan`](./0005-p3-shell-impl-plan.md) §1（`ShellExecution` 形状）、§3（命令表面与 `--` 终止符）
- ← [`schema/0001-contract`](../schema/0001-contract.md) §3.2（`nodes.name` CHECK）、§4（负载约束的语义理由）、D1a（双方言 NUL 不对称先例）
- → [`schema/0003-name-integrity-contract`](../schema/0003-name-integrity-contract.md)（本 spec 的 DDL 承载）
- → [`0010-agent-output-integrity-impl-plan`](./0010-agent-output-integrity-impl-plan.md)（分阶段任务与退出判据）
- ↔ [`0011-agent-output-integrity-verification-plan`](./0011-agent-output-integrity-verification-plan.md)（验证矩阵）
- ↔ AGENTS.md § Input Validation（reject don't sanitize）、§ Error Handling（结构化错误是 API 契约）、规则 4（迁移只在 holtfs-schema）、规则 5（adapter 改动跑全矩阵）、规则 8（object-safety 不变量）
