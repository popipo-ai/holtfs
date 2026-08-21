# Spike: 以 HoltFS 为后端跑 just-bash `IFileSystem` 契约测试

Status: Done · Owner: holtfs 团队 · Date: 2026-08-15 · Outcome: **PASS**

## Question

[ADR-0004](../../docs/adr/0004-shell-layer-reuse-strategy.md)（Proposed）的 Node 侧方案：`sdk-node` 实现 just-bash 的 `IFileSystem`（以 HoltFS 为后端），把 shell 整体外包给 just-bash。待验证两点：(1) HoltFS 的语义模型（parent_id 树、软删除、受限写）能否完整实现 `IFileSystem` 接口；(2) 能否通过 just-bash 自带的契约测试，重点是**路径穿越**与 **null byte** 用例（AGENTS.md 两个零容忍项）。

若无解：ADR-0004 的 Node 侧退化为跨 FFI 复用 Rust L2（性能与部署复杂度上升）。

## Method

项目 `/tmp/holtfs-spikes/just-bash-ifilesystem/`：
- `holtfs-sqlite-fs.mjs` — `IFileSystem` 的实现，后端是 better-sqlite3 + 契约 v1 简版 `nodes` 表（parent_id 邻接表 + 两个部分唯一索引 + 软删除；`kind` 增加 `'symlink'` 仅供接口兼容）。**这不是 SDK 的实现，是语义可行性验证**。
- `contract.test.mjs` — 移植 just-bash `packages/just-bash/src/fs/interface.contract.test.ts` 的全部 6 个用例（读改写/追加/stat/列目录/删除、cp/mv 内容不变、**null byte 拒绝**、**根上越界 clamp**、相对路径解析、symlink 虚拟化），外加 4 个 HoltFS 特有硬化用例（中段 `..`、rm 后重建、同目录重复 mkdir 拒绝、递归软删除）。
- `e2e.mjs` — 端到端：just-bash 的 `Bash` 解释器直接挂 HoltFS 后端跑 9 组真实 shell 命令。
- just-bash 版本：vercel-labs/just-bash @ main（2026-08-15 clone），`pnpm build` 后以 file: 依赖引用。

**注意**：ADR-0004 设想的官方 `runIFileSystemConformanceTests` 导出**不存在**——契约测试是硬编码针对 `InMemoryFs` 的 vitest 文件，不可复用，只能移植。此发现本身影响 ADR 的措辞（「跑通官方套件」应改为「移植官方套件全部用例」）。

## Findings

1. ✅ **契约测试 10/10 PASS**（6 个移植自上游 + 4 个 HoltFS 硬化）：

   ```text
   ✓ reads, writes, appends, stats, lists, and removes files
   ✓ copies and moves files without changing file contents
   ✓ rejects null-byte paths for mutating and read operations      ← null byte 零容忍
   ✓ clamps traversal above the virtual root                       ← 路径穿越
   ✓ resolves relative paths consistently
   ✓ creates symlinks and keeps absolute symlink targets virtual
   ✓ rejects mid-path traversal that escapes via symlink-free paths
   ✓ recreate after rm works (soft-delete does not hold the name slot)
   ✓ duplicate create in same dir rejected at DB level
   ✓ rm -rf equivalent: recursive soft delete of subtree
   ```

2. ✅ **端到端 9/9 PASS**：`Bash({ fs: holtfsBackend })` 直接执行 `mkdir -p`、`echo > / >>`、`cat`、`ls`、`grep`、`cat | wc -l`、`find -name`、`mv`、`grep -r`、`rm`——输出与 coreutils 语义一致。

3. ✅ **接口契合度证实**：`IFileSystem` 全 async（注释明写 "Sync method are not supported and must not be added"），与 adapter 全异步红线一致；`resolvePath` 由实现方自定义语义——我们的 clamp 策略（越根即截断）满足上游契约用例。
4. ⚠️ **语义差异点（需在 SDK 文档声明）**：
   - **null byte**：上游在 `readFile/writeFile/mkdir/rm` 等每个入口逐个检查；我们的实现集中在 `assertNoNullByte`，行为等价。
   - **根上越界**：上游契约是 clamp（`/../../x` → `/x`），不是拒绝。注意这**不违反** AGENTS.md「路径穿越零容忍」——该红线指 DB 层不得因 `..` 访问到树外数据；clamp 在接口层把越界请求规整到根，DB 层永远只见规范化后的路径。两层各管各的。
   - **symlink**：契约 v1 无 symlink，但 `IFileSystem` 要求 `symlink/readlink/lstat`。spike 以 `kind='symlink'` 最小实现通过——v1.1 若要支持需加进契约；v1 可对 symlink 方法直接返回结构化 `ENOSYS`（just-bash 容许命令失败，不影响其余命令）。
5. ⚠️ **复用边界确认**：just-bash 的 `Bash` 构造器接受任意 `fs: IFileSystem`——不需要 fork、不需要补丁。`OverlayFs`/`MountableFs` 可叠加在我们之上（如把 HoltFS 挂 `/workspace`、内存盘挂 `/tmp`）。

## Decision

**PASS。** ADR-0004 Node 侧前提成立：HoltFS 语义模型可以完整支撑 just-bash 的 `IFileSystem`，shell 外包可行。落地规则：

1. `sdk-node` 暴露 `HoltFsFileSystem implements IFileSystem`，文档给出 `new Bash({ fs })` 的接线示例。
2. **unsupported 命令必须明确禁用或声明**：just-bash 内置 `python3`、`sqlite3`、`js-exec` 等 WASM 命令在 HoltFS 后端上无意义（字节不在本地盘上），SDK 文档给出禁用清单（ADR-0004 已列此风险）。
3. symlink 三方法（`symlink/readlink/lstat`）v1 返回结构化 `ENOSYS` 错误；是否在契约加 symlink kind 留待 v1.1 评估。
4. 本 spike 的 10 个契约用例 + 9 个 e2e 用例固化为 `sdk-node` 的 CI 测试（P4）。

**ADR-0004 两个前置 spike 至此全部 GO/PASS**：可转 `Accepted`（brush-parser 侧 GO：37 变体浅模式匹配、~150 行；just-bash 侧 PASS：契约 10/10 + e2e 9/9）。ADR 文本中「跑通官方 `runIFileSystemConformanceTests`」一句需修订为「移植官方契约套件全部用例」（该导出不存在）。

> **2026-08-21 生产定案（不改写本 spike 历史结论）**：sdk-node 适配层对越根 `..` 最终选择 **拒绝**（`invalid_path`），而非本 spike 验证过的 clamp。理由是 AGENTS.md「reject, don't sanitize」优先；详见 [ADR-0004](../adr/0004-shell-layer-reuse-strategy.md) 2026-08-21 amendment。null-byte 拒绝仍保留。

## Risks identified

1. ⚠️ just-bash 行为随版本演进（当前 3.3.0）；固化的契约测试套件是防漂移的唯一手段，P4 接入 CI 后每次升级 just-bash 依赖必跑。
2. ⚠️ spike 用 better-sqlite3 同步驱动，真实 `sdk-node` 走 napi-rs 调 Rust 核心，行为一致性靠同一套移植契约测试保障。

## 复现

```bash
cd /tmp/jb-test && pnpm install && pnpm --filter just-bash build   # 构建 just-bash
cd /tmp/holtfs-spikes/just-bash-ifilesystem && pnpm install
npx vitest run    # 契约测试 10/10
node e2e.mjs      # 端到端 9/9
```
