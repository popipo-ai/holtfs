# ADR-0004: L2 shell 层的复用策略——Rust 取 `brush-parser`，Node 实现 just-bash `IFileSystem`

**Status:** Accepted
**Date:** 2026-08-15

> 本 ADR 于 2026-08-15 由 `Proposed` 转 `Accepted`：两个前置 spike 均给出肯定结论（brush-parser 拒绝面为 37 个 AST 变体的浅模式匹配、walker ~150 行；just-bash IFileSystem 移植契约测试通过），证据见下方 Amendments 链接的两篇 memo。

## Context

anchor spec §8 原计划自研 shell 解析器（词法/引号/管道/重定向，约 1k 行）。三个新事实改变了这笔账的算法：

1. **shell 层不再是护城河。** [`survey-agent-workspace-landscape-2026-08`](../research/survey-agent-workspace-landscape-2026-08.md) 的结论是「给 agent 文件系统而非 bespoke tools」已成行业共识；护城河是同事务域、行级多租户、库型形态三条。在非护城河项目上自研，投入产出比需要重新评估。
2. **`@cloudflare/computer` 直接复用了 just-bash**，而 just-bash 正是我们引为参考的项目。同一层能力，别人用现成实现解决了。
3. **Rust 生态已有可用的成熟解析器**：`brush-parser` 0.4.0（MIT）提供 tokenizer 与 AST，背靠 brush shell 的大规模 bash 兼容测试。

不决策的后果：按原计划自研，把最容易出 bug 的词法层（引号嵌套、转义、here-doc）从零写一遍，且在一个明确不是差异化的地方消耗 P3 的全部预算。

## Decision

**Rust 侧取 `brush-parser` 只做解析、自研受限执行器；Node 侧以 just-bash `IFileSystem` 为主要 shell 集成面，并另提供跨 SDK 对齐用的 Rust L2 `exec`。**

### Rust 侧

- 依赖 `brush-parser`（MIT，精确锁定次版本）获得 tokenizer 与 AST。
- **只取 parser，不引入 `brush-core`。** 执行器自研：遍历 AST，对受支持的节点类型分发到 `CommandRegistry`，对其余节点类型**显式拒绝**并产出结构化 JSON 错误 + hint。
- 拒绝策略是 L2 的核心资产——§8 的差异化正是「错误可被 agent 机器解析并自纠正」。

### Node 侧（双表面）

1. **主要集成面（ADR 初衷）**：`sdk-node` 实现 just-bash 的 async `IFileSystem`，经 `createRestrictedBash` 把 shell 外包给 just-bash（禁用 python/js/network）。站位是「成为 just-bash 缺失的持久化后端」。
2. **对齐表面（P4 定案）**：同一 `Client` 另暴露 `exec()`，经 napi → facade 调用 **Rust `holtfs-shell`**。目的是让 Node/Python/Go 共享同一套 vertical-gate fixture（`sdk-contract/fixture-v1.json`），而不是让 Node 独自走 just-bash 语义。
3. **路径边界**：适配层与 core 一致——对 `..` / NUL / 越根路径 **拒绝**（`invalid_path`），不做 clamp。AGENTS.md「reject, don't sanitize」优先于上游 just-bash InMemoryFs 的 clamp 契约；适配层不得把越界请求规整后悄悄交给 core。

两套 shell 的行为允许漂移；v1 不要求 golden 对齐。共同命令子集的 cross-shell golden fixture 与兼容性表 defer 到附录 A / v1.1（见 Consequences）。

### 待验证（已验证，2026-08-15）

- [`spike-brush-parser-ast-rejection`](../research/spike-brush-parser-ast-rejection.md)：**GO**
- [`spike-just-bash-ifilesystem-conformance`](../research/spike-just-bash-ifilesystem-conformance.md)：**PASS**（移植上游契约用例；上游不存在可复用的 `runIFileSystemConformanceTests` 导出）

## Consequences

### Benefits

- **省掉最易出 bug 的词法层**，继承 brush-parser 锚定的词法行为。
- **Node 获得两条可用路径**：just-bash 生态接入（AI SDK / 熟悉的 bash UX）+ 与其他 SDK 对齐的 Rust L2 `exec`。
- **路径边界安全测试由本仓库钉住**：移植 null-byte / 路径穿越等用例进 `sdk-node` CI（不依赖上游未导出的 runner）。
- **接口契合度高**：`IFileSystem` 全 async，与 adapter 全异步红线一致。
- **战略互补**：just-bash 有 shell 无持久化，HoltFS 有持久化；组合不绑平台。

### Costs / Risks

- **L2 在不同语言 / 不同 Node 表面是不同实现，行为会漂移。** v1 接受该漂移；Rust↔just-bash golden 对比与兼容性表 defer 到附录 A（v1.1）。parity fixture 只覆盖 Rust L2 `exec`。
- **Python / Go 无 just-bash 等价物**：它们只走跨 FFI 的 Rust L2。
- **引入上游依赖风险**：`brush-parser` AST 可能演进。缓解：精确锁定版本，拒绝逻辑集中在一个模块。
- **just-bash 能力超出后端**：`createRestrictedBash` 必须禁用 python/js/network；文档须说明 `Client.exec()` 与 `createRestrictedBash().exec()` 不是同一实现。

## Alternatives Considered

- **`yash-syntax`**——GPL-3.0-or-later，与 MIT/Apache-2.0 双许可不兼容。拒绝。
- **`brush-core`**——执行外部进程，撞异步/安全红线与受限写语义。拒绝。
- **在 Rust 中嵌 JS 运行时跑 just-bash**——依赖体积与攻击面不可接受。拒绝。
- **完全自研词法**——作为 spike 失败时的 fallback；现已不需要。
- **Node 只暴露 just-bash、绝不暴露 Rust L2**——牺牲跨语言 parity fixture；P4 选择双表面。拒绝「只 just-bash」。
- **适配层对越根路径 clamp**——与 AGENTS.md「reject, don't sanitize」冲突，且会掩盖 agent 的路径错误。拒绝；两层统一拒绝。

## Amendments

- **2026-08-15**：两个前置 spike 完成并给出肯定结论；上游不存在 `runIFileSystemConformanceTests`，改为移植契约用例进 sdk-node CI。转 `Accepted`。
- **2026-08-21**：对齐已发布的 P4 行为——(1) Node 双表面：`IFileSystem` + Rust L2 `exec`；(2) 路径越界在适配层改为 **拒绝**（不再追随 spike 中的 clamp）；(3) Benefits 删除「官方导出 conformance runner」过时表述；(4) L2 golden / 兼容性表明确 defer 到附录 A v1.1。
