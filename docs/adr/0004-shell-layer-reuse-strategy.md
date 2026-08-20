# ADR-0004: L2 shell 层的复用策略——Rust 取 `brush-parser`，Node 实现 just-bash `IFileSystem`

**Status:** Accepted
**Date:** 2026-08-15

> 本 ADR 于 2026-08-15 由 `Proposed` 转 `Accepted`：两个前置 spike 均给出肯定结论（brush-parser 拒绝面为 37 个 AST 变体的浅模式匹配、walker ~150 行；just-bash IFileSystem 移植契约测试 10/10 + 端到端 9/9），证据见下方 Amendments 链接的两篇 memo。

## Context

anchor spec §8 原计划自研 shell 解析器（词法/引号/管道/重定向，约 1k 行）。三个新事实改变了这笔账的算法：

1. **shell 层不再是护城河。** [`survey-agent-workspace-landscape-2026-08`](../research/survey-agent-workspace-landscape-2026-08.md) 的结论是「给 agent 文件系统而非 bespoke tools」已成行业共识；护城河是同事务域、行级多租户、无沙箱库形态三条。在非护城河项目上自研，投入产出比需要重新评估。
2. **`@cloudflare/computer` 直接复用了 just-bash**，而 just-bash 正是我们引为参考的项目。同一层能力，别人用现成实现解决了。
3. **Rust 生态已有可用的成熟解析器**（2024 年调研时尚不明朗）：`brush-parser` 0.4.0（2026-05）MIT 许可，近期下载约 30 万，23 个依赖者，背靠 brush shell 的约 1700 项 bash 兼容性测试。

不决策的后果：按原计划自研，把最容易出 bug 的词法层（引号嵌套、转义、here-doc）从零写一遍，且在一个明确不是差异化的地方消耗 P3 的全部预算。

## Decision

**Rust 侧取 `brush-parser` 只做解析、自研受限执行器；Node 侧实现 just-bash 的 `IFileSystem`，把 shell 整体外包。**

### Rust 侧

- 依赖 `brush-parser`（MIT）获得 tokenizer 与 AST，覆盖引号、转义、here-doc、管道、重定向的词法边界。
- **只取 parser，不引入 `brush-core`。** 执行器自研：遍历 AST，对受支持的节点类型分发到 `CommandRegistry`，对其余节点类型**显式拒绝**并产出结构化 JSON 错误 + hint。
- 拒绝策略是 L2 的核心资产而非负担——§8 的差异化正是「错误可被 agent 机器解析并自纠正」，错误消息的质量必须掌握在我们手里。

### Node 侧

- `sdk-node` 实现 just-bash 的 `IFileSystem`（`readFile` / `readFileBytes` / `writeFile` / `exists` / `stat` / `mkdir` / `readdir` / `rm`），把 shell 交给 just-bash，不跨 FFI 暴露 Rust 的 L2。
- 站位由此从「与 just-bash 所在生态竞争」转为「成为它缺失的持久化后端」：just-bash 的四个内置实现（`InMemoryFs` / `OverlayFs` / `ReadWriteFs` / `MountableFs`）全部是本地或内存，没有数据库后端。

### 待验证（已验证，2026-08-15）

- [`spike-brush-parser-ast-rejection`](../research/spike-brush-parser-ast-rejection.md)：**GO** —— 拒绝面为 37 个 AST 变体的浅模式匹配（walker ~150 行），31 条语料 0 解析失败、支持子集零误伤。
- [`spike-just-bash-ifilesystem-conformance`](../research/spike-just-bash-ifilesystem-conformance.md)：**PASS** —— HoltFS SQLite 后端通过移植的上游契约测试 10/10（含 null byte 拒绝、根上越界 clamp）+ 端到端 9/9。一处事实修订：上游不存在可复用的 `runIFileSystemConformanceTests` 导出，落地改为「移植上游全部契约用例进 sdk-node CI」。

## Consequences

### Benefits

- **省掉最易出 bug 的词法层**，且继承 brush 的约 1700 项 bash 兼容测试所锚定的行为。
- **Node 侧免做 shell 绑定**，直接获得成熟 bash 实现与 AI SDK 生态的接入点。
- **免费获得路径边界安全测试**：just-bash 导出 `runIFileSystemConformanceTests`，含路径穿越与 null byte 注入用例；先例是一个「backed by cloud object storage」的第三方实现。
- **接口契合度高**：`IFileSystem` 明确规定全 async（"Sync method are not supported and must not be added"），与 adapter 全异步红线一致；`VirtualFs` 专为 DB/API 驱动的按需加载设计，正是附录 A 记录的 lazy 内容场景；`MountableFs` 可将 HoltFS 挂在 `/workspace` 而其余挂别处。
- **战略互补**：just-bash 有 shell 无持久化，HoltFS 有持久化无 shell。该组合等价于 CF computer 的架构（just-bash + SQLite），但不绑定任何平台——任意 PG/SQLite 加任意 S3 兼容存储。
- **v1 范围缩小**：Rust 省词法层，Node 免做 shell 绑定，与「尽早发布可用版本」的方向一致。

### Costs / Risks

- **L2 在不同语言是不同实现，行为会漂移。** §8 原本假设三个 SDK 暴露同一个 shell 层，该假设被打破。约束手段是附录 A 已记录的 golden 对比测试：对共同命令子集录一套 fixture，两侧实现都必须通过；差异必须显式登记在文档的兼容性表中。
- **Python 侧无对等方案**：既无 just-bash 等价物，也不宜为它单独造轮子。只能暴露 L1，或跨 FFI 复用 Rust 的 L2。需在 §12 排期时明确取舍。
- **引入上游依赖风险**：`brush-parser` 的 AST 是其公开 API，但仍可能随版本演进而变化（0.4.0 已在为 winnow 重写做脚手架，当前生产路径仍是 PEG parser）。缓解：锁定次版本，拒绝逻辑集中在一个模块以便适配。
- **just-bash 的能力超出 HoltFS 后端可支撑的范围**（例如它内置 `python3`、`sqlite3`、`js-exec`）。Node 侧必须明确禁用或声明不支持这些命令，否则用户会遇到「shell 支持但后端不支持」的割裂。

## Alternatives Considered

- **`yash-syntax`（POSIX shell 解析器，活跃维护至 2026-07）**——**因许可硬性排除**：GPL-3.0-or-later 会传染到 HoltFS 的 MIT/Apache-2.0 双许可上。技术层面未进一步评估。
- **`brush-core`（可嵌入的完整 shell，0.4.0 新增 `ShellExtensions` 供 embedder 注册自定义 builtin）**——形式上极其契合 §8 的命令注册表需求，但它执行外部进程：既撞 `clippy.toml` 禁 `std::process::Command` 的互保，也撞项目根本前提（后端是数据库，不存在进程空间）。更关键的是，完整 bash 语法会让 agent 尝试 `sed -i`、`dd`、进程替换等后端无法支撑的操作，摧毁受限写 op 集这个语义安全网。拒绝。
- **在 Rust 中嵌 JS 运行时跑 just-bash**——为一个 shell 解析器引入 QuickJS 或 V8，依赖体积与攻击面均不可接受。拒绝。
- **完全自研（原 §8 方案）**——保留全部控制权，但把预算花在非差异化项上，且词法边界情况的正确性需要自己从零建立信心。作为 fallback 保留：若两个 spike 任一给出 NO-GO，退回此方案。
- **跨 FFI 统一暴露 Rust 的 L2 给 Node/Python**——可保证三语言行为完全一致，但 Node 用户会得到一个比 just-bash 弱的 shell，且放弃了成为 just-bash 后端的生态位。作为 Python 侧的候选保留。

## Amendments

- **2026-08-15**：两个前置 spike 均已完成并给出肯定结论——[`spike-brush-parser-ast-rejection`](../research/spike-brush-parser-ast-rejection.md)（GO：拒绝面为 37 个 AST 变体的浅模式匹配，walker ~150 行）与 [`spike-just-bash-ifilesystem-conformance`](../research/spike-just-bash-ifilesystem-conformance.md)（PASS：HoltFS SQLite 后端通过移植的上游契约测试 10/10 + 端到端 9/9）。一处事实修订：上游**不存在**可复用的 `runIFileSystemConformanceTests` 导出（契约测试硬编码于 `InMemoryFs`），落地时改为「移植上游全部契约用例进 sdk-node CI」。**转 `Accepted` 的前置条件已满足，状态变更留待维护者确认。**

