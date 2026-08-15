# Study: agent workspace 文件系统的三个参考项目（TigerFS / just-bash / AgentFS）

Status: Done · Owner: holtfs 团队 · Date: 2026-08-15 · Sources: 各项目 GitHub 仓库 @ 2026-08-14 读取的 main 分支（TigerFS v0.7.0、just-bash 最新、AgentFS 最新）+ 各项目官方文档站

## Why this study

HoltFS（`specs/feat/0001-holtfs-design.md`）的架构决策需要回答：(1) 「agent 的 workspace 文件系统」这个需求是否成立；(2) 市面上已有项目各自做到了哪一步、空白在哪；(3) 哪些具体设计应采纳、哪些应回避。本 memo 是设计文档 §1 与附录 A/B 的证据底稿。

## 结论速览（headline takeaway）

需求成立（shell/FS 是 LLM 训练分布密度最高的操作范式，且 post-training 持续向 bash 环境收敛）；三个参考项目各覆盖一部分象限但**没有任何一个把「固定 schema 的 workspace 文件树 + 对象存储字节 + 分层 API + op 监管」组合起来**——这正是 HoltFS 的位置。

## 市场格局（2026-08 时点）

| 项目 | 定位 | 覆盖象限 | 不做什么 |
|---|---|---|---|
| TigerFS (timescale/tigerfs, MIT, v0.7.0) | 把 PostgreSQL 挂载为 FS（FUSE/NFS） | 通用 DB-as-FS + undo | 对象存储、op 监管、业务 workspace 语义 |
| just-bash (vercel-labs/just-bash, Apache-2.0) | 纯 TS bash 解释器 + 可插拔虚拟 FS | shell 层 + FS 接口抽象 | 持久化/DB（FS 后端要自己写） |
| AgentFS (tursodatabase/agentfs) | agent 自身状态（文件/KV/审计）进单 SQLite | agent 运行时状态管理 | 业务 workspace 数据 |
| E2B / Daytona / Modal | agent 沙箱运行时 | 执行隔离 | 数据抽象（正交、可组合） |

## TigerFS：验证了 DB-as-FS，但我们不跟的三件事

证据：仓库 19 篇 ADR（`docs/adr/`）、4541 行 `docs/spec.md`、CHANGELOG（v0.1–v0.7）、核心源码（`internal/tigerfs/{fs,db,fuse}`）。

**值得借鉴（已采纳进设计文档正文或附录 A）：**
1. **dot-path 查询下推**（ADR-007）：`.by/.filter/.order/.first/.last/.export` 链式组合编译为**单条 SQL**，无 N+1；能力矩阵明确哪些组合合法。→ 影响我们的 find/grep 下推设计。
2. **parent_id 邻接表**（ADR-017）：他们从 path 字符串迁移到 parent-pointer，动机排序——单行 undo 模型要求每 op 是单行变更（path 模型下目录 rename 是 N 行批量更新，undo 怎么记都有洞）；ReadDir 从 O（全表） 变 O（子节点数）；消除 LIKE 前缀碰撞。→ 直接确立我们的树模型。
3. **op log + per-user undo**（ADR-016/v0.7）：`.log/`（含 before/after diff 链接）、savepoint、`.undo/.by/user_id`（agent 只回滚自己的改动）；undo 单事务 + `SET CONSTRAINTS ALL DEFERRED` + 递归 CTE 子节点优先。→ op log 设计的直接参照。
4. **安全默认**：`ls` 超 1000 行 EIO 并提示索引路径；分页目录在 ls 中显示为空以**防递归扫描（find/rm -rf/agent 探测）爆炸**——明确把 agent 行为列为设计约束。
5. **skill 文件模块化**（`skills/tigerfs/`）：SKILL.md 入口 + recipes.md 决策表 + 显式 do/don't（「任务状态用目录间 mv 表达，禁止 status frontmatter」）。→ 附录 A 留档，v1.1 做。

**不跟的三件事：**
1. **通用表挂载**（任意 PG 库 → FS）——抽象过重，超出 workspace 固定 schema 的需求；
2. **TimescaleDB 依赖**——history/undo 全部要求 TimescaleDB hypertable；我们用 **revision 链**（不可变内容版本）实现同样语义，undo = 追加指向旧内容的新 revision，零扩展依赖；
3. **FUSE 形态**——内核 mount 对云端沙箱（K8s 特权 pod）是部署障碍；且项目为单作者（mfreed 572/583 commits）、`internal/` 不可库化、无插件接口，fork 成本高于借鉴。

## just-bash：shell 层与 FS 接口的工业标准

证据：`packages/just-bash/src/fs/interface.ts`（IFileSystem）、`limits.ts`（ExecutionLimits）、`THREAT_MODEL.md`、`CLAUDE.md`、`fs/{overlay-fs,mountable-fs}`、`commands/registry.ts`。

**核心论证（官方背书本项目赖以成立的判断）**：LLM 从训练数据原生流利 Unix 命令；grep 检索比塞文件进 prompt 更精准、更省 token（Vercel 博客）。

**值得借鉴（附录 A 留档为主，少量进 Day-1）：**
1. **类型层分离文本/字节读**：`readFile()→string` 与 `readFileBytes()→ByteString`（禁止字符串方法），在类型系统消灭「二进制当文本」整个 bug 类。→ 附录 A：v1.1 `read_text`/`read_bytes`。
2. **`LazyFileEntry`**：list/stat 只回元数据，内容 read 时才取。→ 附录 A：Node 永不携带正文（external 大文件生死线）。
3. **集中式 `ExecutionLimits`**：maxSourceBytes/maxCommandCount/maxTraversalEntries/maxOutputBytes 等全收进一个结构。→ 附录 A：FsLimits。
4. **THREAT_MODEL.md 框架**：威胁行为者（不可信脚本/恶意数据/供应链）→ 信任边界图 → 攻击面清单表 → 信任假设（host 受信，防的是脚本）。含「文件名 `-rf` 注入」「错误脱敏（sanitize-error.ts）」细节。→ 附录 A：v1.1 安全策略体系。
5. **OverlayFs + CLI 默认只读**：`--allow-write` 时写入也只落内存 overlay。→ 附录 A：shell 写模式 readonly|staging|direct（映射到我们的 staging 概念）。
6. **命令注册表**（registry.ts + custom-commands.ts）：host 可注册自定义命令。→ **Day-1 采纳**：`CommandRegistry` 进 v1 架构，`register_command` 预留 v1.1。
7. **golden 对比测试**：对真 bash 录 fixture 防输出漂移。→ 附录 A：对 GNU coreutils 录 fixture。

## AgentFS（Turso）：形态参考，非竞争对手

单 SQLite 文件收编 agent 状态（dentry/inode 表 + KV + append-only tool-call 审计日志）；COW overlay 沙箱（`agentfs run claude-code`）；`agentfs diff`/`timeline` 审计 UX；FUSE/NFS 挂载 + MCP server。它管 **agent 自身运行时状态**，HoltFS 管 **业务 workspace 数据**——互补不竞争。其「审计日志用 SQL 可查」的思路与我们 op_log 一致。

## 历史先例的教训（设计文档 §1「历史教训」的证据）

- **FS-on-DB 坟场**（WinFS/mysqlfs/Oracle iFS）：死于把完整 POSIX 写语义映射到事务。→ 我们的收敛：受限写 op 集（整体覆写/追加/软删除/移动），不做部分写。
- **JuiceFS**：「元数据引擎在 DB、字节在对象存储」的生产级验证。→ 与「对象存储经 DB 索引入树」同构。
- **Mountpoint-s3**（AWS）：「fail early and explicitly」——明确拒绝后端不支持的语义。→ 受限写 op 的哲学来源。
- **osquery/Steampipe/DuckDB**：统一查询接口覆盖异构资源的价值已被证明；它们选了 SQL，我们基于 LLM 训练分布选 shell+FS。
- **Plan 9**：everything is a file——命名空间统一比操作集合统一更有杠杆。

## What we will adopt（已落地位置）

| 借鉴项 | 落地 |
|---|---|
| parent_id 邻接表 + `NULLS NOT DISTINCT` 唯一约束 | 设计文档 §6 schema |
| op log（含幂等键/actor/from-to revision） | §6 op_log 表 |
| revision 链做 undo（替代 TimescaleDB history） | §6 关键决策 |
| 查询下推（find/grep → SQL） | §7 DbAdapter、§8 L2 下推规则 |
| 命令注册表 | §8 L2（Day-1 内建） |
| 受限写 op（整体覆写/追加/软删除） | §1 历史教训、§8 写语义 |
| 其余（THREAT_MODEL/limits/lazy 内容/写模式/golden 测试/环检测/skill 文件） | 附录 A 留档，v1.1 评估 |

## What we will avoid

通用表挂载、TimescaleDB 依赖、FUSE 形态、完整 POSIX 写语义、fork TigerFS（`internal/` 不可库化 + 单作者上游漂移风险）。

## Open questions

- `object_store` presign 对 R2/OSS/Supabase Storage 的兼容性矩阵 → `spike-object-store-presign.md`（P0 技术验证项）
- SQLite 模拟 `NULLS NOT DISTINCT` 的部分唯一索引写法在并发 upsert 下的行为 → `spike-sqlite-unique-nulls.md`（P0 技术验证项）
