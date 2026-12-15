# HoltFS Docs Index

项目文档索引。spec（设计契约）在 [`../specs`](../specs/README.md)；本目录放 ADR、调研 memo 与其他文档。

P7 已落地： [0019 能力档位](../specs/feat/0019-bound-capability-profiles-design.md)（Implemented）、[0021 接管流程](../specs/feat/0021-adoption-scan-and-skill-design.md)（Implemented；operator 侧 skill 见 [`../skills/holtfs-adoption/`](../skills/holtfs-adoption/SKILL.md)）、[0022 实施计划与 R1–R10 验收](../specs/feat/0022-p7-current-only-impl-plan.md)；逻辑字段与结果载荷以 [current_only layout v2 契约](../specs/schema/0005-current-only-layout-contract.md) 为准。

P8 与 PG 函数内核已落地：[0023 原生 OSS 实施计划](../specs/feat/0023-p8-native-oss-impl-plan.md)（Implemented）、[0024 PG 静态函数内核设计](../specs/feat/0024-pg-kernel-emitter-design.md)（Implemented）、[0025 六阶段实施计划](../specs/feat/0025-pg-kernel-emitter-impl-plan.md)（Implemented）、[0026 Follow-up 三阶段](../specs/feat/0026-pg-kernel-followup-impl-plan.md)（Implemented）。零 FFI 薄客户端见 [`../sdk-pg/`](../sdk-pg/README.md)（TypeScript）、[`../sdk-py-pg/`](../sdk-py-pg/README.md)（Python）、[`../sdk-go-pg/`](../sdk-go-pg/README.md)（Go）；`holtfs mcp` 标准 stdio MCP Server 的入口决策、写模式与审批闸门见 [`../skills/holtfs/SKILL.md`](../skills/holtfs/SKILL.md) 与 [`../skills/holtfs/recipes.md`](../skills/holtfs/recipes.md) §12。

## Guides

- [SDK 与发布指南](./sdk.md) — 平台兼容、安装、最小权限、事务边界、adopt/GC 与升级（含零 FFI TS/Python/Go 客户端、`withTx` 事务能力对照与 `holtfs mcp`）
- [基准测试：单 PG vs 容器沙箱](./benchmarks.md) — 可复现的 HoltFS 与冷/热 Docker、裸本地磁盘五组 workload 对比（[简体中文](./benchmarks.zh-CN.md)）；`make benchmark-single-pg` 一键复现，数字全部来自真实完整运行
- [错误码对照表](./errors.md) — 每个 code 的含义、是真故障还是策略拒绝、怎么办（0012 G5；新增 code 必须登记）
- [Agent 接入 skill（`skills/holtfs-integrate/`）](../skills/holtfs-integrate/SKILL.md) — 给编程 Agent（Claude Code / Cursor / Codex 等）直接把 HoltFS 接入业务应用或 MCP 宿主的端到端指南（PG 内核安装、最小权限角色、TS/Python/Go/Rust/MCP 模板与验收清单）
- [Agent 运行时 skill（`skills/holtfs/`）](../skills/holtfs/SKILL.md) — 运行时 agent 集成契约：入口决策表、命令参考、错误自愈手册、场景配方；同步义务见 AGENTS.md「Skill 同步」
- [Single-PG Agent 参考示例](../examples/single-pg-agent/README.md) — 一个 PostgreSQL 同时承载业务表与 HoltFS：双连接池/双角色、`withTx` 同事务、可编程 Virtual Bash + staging 审批、`holtfs mcp` stdio 冒烟；`make example-single-pg-agent` 一键验收
- [威胁模型](../THREAT_MODEL.md)（仓库根目录）— 谁能搞破坏、能干什么、在哪一步被拦住、哪条测试证明（spec 0012 产物）
- [Agent 信任边界](./agent-trust-boundary.md) — 元数据可信 / 内容不可信的通道分离、有界检索的失败语义、错误契约
- [安全政策](../SECURITY.md) — 支持版本、私下漏洞报告流程（GitHub Security Advisories）与安全架构范围
- [参与贡献](../CONTRIBUTING.md) — 架构前置阅读、工程规范、本地验证目标与 PR / 提交约定

## ADR（Architecture Decision Records）

见 [`adr/README.md`](./adr/README.md)。

| ADR | Status | Title |
|-----|--------|-------|
| [0001](./adr/0001-library-not-mount.md) | Accepted | 交付为进程内库，而非可挂载文件系统 |
| [0002](./adr/0002-direct-use-not-sync.md) | Accepted | 业务侧直接使用 HoltFS，不与外部文件系统做同步 |
| [0003](./adr/0003-table-ownership-boundary.md) | Superseded by 0010 | 表所有权边界——HoltFS 只碰 `holtfs` schema |
| [0004](./adr/0004-shell-layer-reuse-strategy.md) | Accepted | L2 shell 层的复用策略（Rust `brush-parser` + Node just-bash `IFileSystem`） |
| [0005](./adr/0005-adjacency-tree-immutable-revisions.md) | Accepted | 邻接树与不可变 revision 链作为权威数据模型 |
| [0006](./adr/0006-layered-api-restricted-writes.md) | Accepted | 三层 API 与受限写操作集 |
| [0007](./adr/0007-db-authority-external-bytes.md) | Accepted | 数据库持有权威元数据，对象存储只持有外部字节 |
| [0008](./adr/0008-schema-contract-migration-ownership.md) | Accepted | Schema 契约独立于迁移机制 |
| [0009](./adr/0009-native-binding-generated-unsafe-boundary.md) | Accepted | Native binding 的生成 unsafe 边界 |
| [0010](./adr/0010-logical-contract-physical-layout.md) | Superseded by 0011 | 逻辑契约与物理布局分离——`DbLayout` 与字段级表所有权 |
| [0011](./adr/0011-file-graph-closure-and-fail-closed-gates.md) | Accepted | `file_graph` 关系闭包与 fail-closed bound 门禁 |
| [0012](./adr/0012-capability-profiles-not-migration-tools.md) | Accepted | 能力档位——可降级的是能力，不是安全（移除迁移工具路线） |
| [0013](./adr/0013-pg-static-function-kernel.md) | Accepted | PostgreSQL 静态函数内核与零 FFI 薄客户端架构 |

P0 架构决策已冻结；P1–P8、PG 函数内核、三门零 FFI 薄客户端与 `holtfs mcp` 均已实现。PostgreSQL 17 + MinIO testcontainers 16 组合契约矩阵、
四语言 parity、native package consumer matrix，以及 PG 内核三臂 + TS/Python/Go 零 FFI 真实 PG 端到端测试与 `pg_tle`/`pgext` 容器实测均已纳入 CI。

## Research

调研 memo 由 `research` skill 产出，命名 `{spike|study|survey}-<slug>.md`。

| Memo | Date | Topic |
|------|------|-------|
| [spike-pg-kernel-emitter](./research/spike-pg-kernel-emitter.md) | 2026-12-04 | GO-with-amendments：`DbLayout` 可编译为静态 PL/pgSQL 内核（managed / bound-full / bound-current-only），6 道门禁在真实 PG 17.12 通过；单 RTT 写入 P50 0.60ms vs 现有 adapter 2.86ms；pg_tle 1.4.0 与 trusted SQL 扩展均由非 superuser 安装成功；需补 pg_tle 授权打包、savepoint 客户端约定与 staged move/delete/restore |
| [spike-http-server-evaluation](./research/spike-http-server-evaluation.md) | 2026-09-29 | DECIDED/DEFER：HTTP server 形态结构性拿不到同事务域、偏离库定位、需求证据不足；GO 重新评估触发条件成文（决策补写落盘，闭合 THREAT_MODEL 与 0012 的引用） |
| [study-legacy-workspace-native-oss-integration](./research/study-legacy-workspace-native-oss-integration.md) | 2026-08-23 | 既有 workspace 产品接入 HoltFS 的完整调研：logical contract/physical `DbLayout`、原地 DB 接管、原生 OSS、Asset 文件语义与 no-copy 迁移 |
| [study-tigerfs-just-bash-agentfs](./research/2026-08-15-tigerfs-just-bash-agentfs-research.md) | 2026-08-15 | 三个参考项目的深度调研：TigerFS / just-bash / AgentFS 的设计借鉴与回避 |
| [survey-agent-workspace-landscape-2026-08](./research/survey-agent-workspace-landscape-2026-08.md) | 2026-08-15 | 竞争格局重校准：S3 Files / `@cloudflare/computer` / Vercel Drives 进场后，HoltFS 仅剩三条结构性独占能力（同事务域、行级多租户、无沙箱库形态） |
| [spike-external-transaction-handle](./research/spike-external-transaction-handle.md) | 2026-08-15 | GO-with-amendments：`OpCtx.tx: Option<&mut (dyn Any + Send)>` 可在保住 `Arc<dyn DbAdapter>` 的前提下让宿主事务贯穿回滚；泛型 executor 触发 E0038；SDK 侧拿不到同事务域 |
| [spike-brush-parser-ast-rejection](./research/spike-brush-parser-ast-rejection.md) | 2026-08-15 | GO：brush-parser 0.4.0 的拒绝面为 37 个 AST 变体的浅模式匹配（walker ~150 行），复用解析 + 自写拒绝显著优于全自研 |
| [spike-just-bash-ifilesystem-conformance](./research/spike-just-bash-ifilesystem-conformance.md) | 2026-08-15 | PASS：HoltFS SQLite 后端通过移植的 just-bash 契约测试 10/10 + 端到端 9/9；官方无可复用 conformance 导出（ADR-0004 措辞需修订） |
| [spike-object-store-presign](./research/spike-object-store-presign.md) | 2026-08-15 | PASS：object_store 0.12 presign GET/PUT 在 MinIO（7/7）与 Supabase Storage（put + presign GET/PUT）全通；R2/OSS 待凭证回归 |
| [spike-sqlite-unique-nulls](./research/spike-sqlite-unique-nulls.md) | 2026-08-15 | PASS：SQLite 两个部分唯一索引正确模拟 `NULLS NOT DISTINCT`（含软删除排除与并发竞态），契约 D1 成立 |
| [spike-go-sdk-ffi](./research/spike-go-sdk-ffi.md) | 2026-08-20 | PASS WITH GATES：UniFFI 私有桥 + cgo + Rust staticlib 可交付静态 Go consumer；P4 需补 Tokio runtime、context 取消、glibc/musl 矩阵与生成稳定性 gate |
| [spike-platformatic-vfs-provider](./research/spike-platformatic-vfs-provider.md) | 2026-08-20 | DECIDED：v1 继续实现 just-bash async `IFileSystem`，不实现同时要求 sync/fd/随机写语义的 `@platformatic/vfs` provider；保留后续 async-only 标准适配 seam |
