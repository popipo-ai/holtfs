# ADR-0001: 交付为进程内库，而非可挂载文件系统

**Status:** Accepted
**Date:** 2026-08-15

## Context

2026 年 4 至 8 月，平台厂商集体进入 agent workspace 存储这一层：Amazon S3 Files（2026-04 GA）、`@cloudflare/computer`（2026-08 preview，12 天 8.2k star）、Vercel Sandbox 持久化 + Drives。加上既有的 TigerFS、JuiceFS、tarbox，「给 agent 一个文件系统而不是一堆 bespoke JSON tools」已从差异化沦为行业共识。

竞争的实质因此不在「有没有文件语义」，而在**交付形态**。所有上述方案有一个共同前提：**你必须先有一个可挂载的执行环境**——VM、容器、Pod，外加挂载点的 provision 成本（S3 Files 要 VPC + mount target + 同 AZ + `amazon-efs-utils`；JuiceFS 要客户端与元数据引擎连接；FUSE 要 fuse device 或特权）。

不做这个决策的后果是形态摇摆，而形态直接决定 API 的可行域：挂载型必须提供完整 POSIX（随机写、mmap、文件锁），库型才可以把写路径收敛为受限 op 集。两者无法同时满足，摇摆意味着数据模型（§6）与写一致性（§7）都无法冻结，也无法回答用户的第一个问题「这和 S3 Files 有什么区别」。

完整格局、能力矩阵与六条场景分野的证据底稿见 [`survey-agent-workspace-landscape-2026-08.md`](../research/survey-agent-workspace-landscape-2026-08.md)。

## Decision

**HoltFS 交付为进程内库，永不提供 FUSE / NFS / CSI 挂载形态。**

1. 形态表述采用 **`sandbox in agent`**（受限的文件操作被嵌入 agent 所在进程），对立于挂载型的 **`agent in sandbox`**（agent 被放进先存在的环境）。形态类比：SQLite 之于 PostgreSQL——不在存储引擎意义上，而在「不必 provision 一个服务器」的部署意义上。
2. 其中的 sandbox 指**能力沙箱**（限制 API 表面），**不是执行沙箱**（隔离代码执行）。HoltFS 不 fork、不执行用户代码、无 seccomp；安全性来自「根本不执行」。文档不得暗示它可安全运行任意代码。
3. 由此安全边界可被**类型系统与数据库权限系统**强制（见 anchor spec §10 最小权限 DB 角色），而非依赖沙箱配置的正确性。
4. 场景归属写入发布物，主动劝退不是可选项：需要 `git clone` / `npm install` / 编译、需要完整 POSIX、存量应用零改造接入、大文件顺序吞吐为瓶颈的场景，一律推荐挂载型方案。
5. 两类形态不互斥：产品若偶尔需要真构建，走「HoltFS 持有权威内容 + 导出到沙箱跑完写回」的组合路径，由 `revisions.status = staging|committed|abandoned` 支撑（sandbox writeback 场景）。

## Consequences

### Benefits

- **无需 provision 执行环境**：serverless、短生命周期容器、按请求扩缩的 worker 可直接使用。押注的非对称是 workspace 活几年、处理它的进程活几百毫秒。
- **租户密度只受数据库限制**：`workspace_id` 行级隔离，对比挂载型的一环境一挂载点（10 万租户不可能开 10 万挂载点）。
- **不增加运维面**：故障是请求级的结构化 `Result`，复用既有连接池的超时/重试/熔断；挂载型的故障是系统级 `EIO`/`ESTALE`，且新增挂载健康、FUSE 守护进程、连接数三类监控。
- **actor 级审计成为可能**：挂载型的 syscall → FUSE/NFS 路径上，session/turn 身份在进入内核时即丢失（内核只知 UID）；库型可将 actor 作为 API 参数直达 `op_log`。这是结构性优势，不是别人没做。
- **本地开发与 CI 零依赖**：sqlite + memory storage，`cargo test` 无需特权容器或 macFUSE。

### Costs / Risks

- **放弃完整 POSIX、任意二进制执行、大文件顺序吞吐**——在这些维度结构性劣势，不竞争。
- **排他性承诺等于完备性责任**：产品的 workspace fs 全靠 HoltFS 时没有 fallback，我们缺的每个能力都是产品缺口。早期版本文档措辞必须克制。
- **L2 shell 只能是受限子集**，与真 bash 存在边缘差异；缓解手段是结构化 JSON 错误 + hint 让 agent 自纠正（v1.1 补 SKILL.md）。
- **需要宿主改造代码**才能接入，不像挂载型可零改造接管既有应用；缓解手段是存量对象 adopt 路径（§14 开放问题）。

## Alternatives Considered

- **FUSE 自建挂载形态**——内核挂载对云沙箱（K8s 特权 pod）是部署障碍，macOS 需 macFUSE，CI 需特权容器；且一旦提供 POSIX 接口就必须支撑随机写与文件锁，直接摧毁受限写 op 集这个语义安全网。拒绝。
- **构建在 Amazon S3 Files 之上**——绑定 AWS 与 VPC，文件↔对象同步为分钟级最终一致（无事务边界），一致性只到 NFS close-to-open（无 CAS），权限只到 POSIX UID/GID + IAM（无行级多租户）。三条护城河全部落空。拒绝。
- **构建在 JuiceFS 之上或效仿其形态**——存储分层与我们同构且已被生产验证，但它把数据库当**私有实现基础设施**（XORM `syncAllTables()` 自执行 DDL、`jfs_node`/`jfs_edge` 不承诺稳定、不支持直连），无法充当集成界面；且其 DB 内只有元数据与 chunk 引用，grep 无法下推。定位正交，拒绝。
- **构建在 `@cloudflare/computer` 之上**——思路最接近（SQLite 为真相源 + just-bash + 操作审计），但绑定 Workers/DO 平台与 TypeScript，DO SQLite 私有且上限 10GB、跨实例需 fan-out，R2 挂载只读。拒绝，但持续跟踪。
- **同时提供库型与挂载型双形态**——两套语义（受限写 vs 完整 POSIX）无法共存于同一套 schema 契约，且会使受限写的安全论证失效。v1 明确拒绝；`agent in sandbox` 的需求由上述组合路径（staging + sandbox writeback）覆盖。

## Amendments

（后补，逐条带日期）
