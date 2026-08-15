# Survey: agent workspace 存储的竞争格局（2026-08 重校准）

Status: Done · Owner: holtfs 团队 · Date: 2026-08-15 · Sources: 各产品官方公告/文档/仓库，均于 2026-08-15 读取（survey 会快速过期，重读时请更新本行日期与 star 数）

## Why this survey

设计文档 `specs/feat/0001-holtfs-design.md` §1 断言「固定 schema 的 workspace 文件树 + 对象存储 + 分层 API + op 监管」这个组合**无直接竞品**，依据是 `study-tigerfs-just-bash-agentfs`（只覆盖三个开源项目）。该论断在写下时就已经不成立：平台厂商在 2026 年 4 月至 8 月间集体进入了这一层。本 memo 重新校准格局，作为 §1 差异化论证的证据底稿。

结论一句话：**「给 agent 文件系统而不是 bespoke tools」已经从差异化变成行业共识；HoltFS 剩下的结构性独占是「workspace 文件树是你自己业务数据库里的一等公民」，不是 shell 接口本身。**

## 时间线

| 日期 | 事件 |
|---|---|
| 2026-03-18 | TigerFS 公开（Timescale，Go，FUSE/NFS + PG） |
| 2026-04-07 | **Amazon S3 Files GA**，34 个商业 region，官方文案直接点名 agentic AI |
| 2026-08-03 | **`@cloudflare/computer` preview**（MIT，TypeScript，SQLite-in-Durable-Object 虚拟 FS） |
| 2026-08 时点 | Vercel Sandbox 持久化 beta（自动快照）+ Drives（可挂载持久存储，私有 beta） |
| 2026-08-15 | 本 memo；`cloudflare/computer` 8,151 star（公开 12 天） |

## 架构分野：真相源在哪里

竞争的实质不是"有没有文件语义"，而是**权威状态（source of truth）落在谁的存储里、以及它与业务数据之间有没有事务边界**。

```text
┌─ Amazon S3 Files ─────────────────────────────────────────────┐
│  agent ──NFS v4.1+──▶ EFS 高性能层 ══分钟级异步导出══▶ S3 对象  │
│                                        ▲ 真相源                │
│  你的业务库 ── 无任何事务关系 ──────────┘                       │
└───────────────────────────────────────────────────────────────┘

┌─ @cloudflare/computer ────────────────────────────────────────┐
│  agent ──▶ Workspace.fs ──▶ DO 私有 SQLite  ◀── 真相源         │
│                │                  │ 10GB/DO 上限              │
│                └─FUSE/capnweb─▶ Container VFS                 │
│  你的业务库（D1/外部 PG）── 无事务关系、跨 DO 需 fan-out ──┘    │
└───────────────────────────────────────────────────────────────┘

┌─ Vercel Sandbox + Drives ─────────────────────────────────────┐
│  agent ──▶ sandbox 文件系统 ──快照/挂载──▶ Drive（单读单写）    │
│                                    ▲ 真相源                    │
│  你的业务库 ── 无事务关系 ─────────┘                            │
└───────────────────────────────────────────────────────────────┘

┌─ HoltFS ──────────────────────────────────────────────────────┐
│  agent ──▶ L1/L2 API（进程内库，无沙箱）                       │
│              │                                                 │
│              ▼   ┌──────────── 同一个事务 ────────────┐        │
│         你的 PG  │ nodes / revisions / op_log         │        │
│              ▲   │ + orders / users / …（你的业务表）  │        │
│              │   └───────────────────────────────────┘        │
│              └─ 大字节 external ──▶ S3/R2/MinIO（presigned）   │
└───────────────────────────────────────────────────────────────┘
```

## 两种形态：挂载型 vs 库型

真相源的位置只是表象，底下是一个更本质的分野：**挂载型把文件系统绑在 compute 上，库型把它绑在数据上。** 用包含关系描述更直观——挂载型是 `agent in sandbox`（agent 被放进一个先存在的环境里），库型是 `sandbox in agent`（受限的文件操作被嵌进 agent 所在的进程里）。

```text
挂载型（agent in sandbox）              库型（sandbox in agent）
┌─ 执行环境（VM / 容器 / Pod）──┐      ┌─ 你的应用进程 ──────────────┐
│  ┌─ agent 进程 ─┐             │      │  ┌─ request handler ─────┐ │
│  │ 任意二进制    │             │      │  │ LLM 循环 + tool 分发   │ │
│  │ git/npm/vim  │             │      │  │        │              │ │
│  └──────┬───────┘             │      │  │  ┌─────▼─────────┐    │ │
│         │ syscall             │      │  │  │ HoltFS（库）   │    │ │
│  ┌──────▼──────┐              │      │  │  │ 受限 API 表面  │    │ │
│  │ FUSE / NFS  │              │      │  │  └─────┬─────────┘    │ │
│  └──────┬──────┘              │      │  └────────┼──────────────┘ │
└─────────┼─────────────────────┘      └───────────┼────────────────┘
          ▼                                        ▼
       后端存储                              你的 PG + 对象存储
   身份止于 UID                        actor = session/turn 全程保留
```

**关键限定（不可省略）**：库型里的 "sandbox" 是**能力沙箱**（capability sandbox），不是**执行沙箱**（execution sandbox）。HoltFS 不 fork、不跑用户代码、没有 seccomp——它的安全性来自「根本不执行」，而不是「隔离执行」。若把 `sandbox in agent` 读成「可以拿它安全地跑任意代码」，是会出事的误解。准确的对照是：**挂载型隔离一个能干任何事的 agent；库型给 agent 一套只能干指定事的 API。** 由此边界从「环境被配置成什么样」变成「接口暴露了什么」，可以被类型系统与数据库权限系统强制（见 anchor spec §10 的最小权限 DB 角色），比配置正确性可验证得多。

形态类比：这与 SQLite 之于 PostgreSQL 同构——不在存储引擎意义上，而在**部署形态**意义上。SQLite 让你不必 provision 一个数据库服务器；HoltFS 让你不必 provision 一个可挂载的执行环境。「嵌入式 workspace 文件系统」是比「库型」更易懂的说法。

### 六条实际使用中的分野

1. **生命周期非对称**。挂载型隐含假设执行环境足够长寿，值得为它 provision 挂载点——而挂载有固定成本（S3 Files 要 VPC + mount target + 同 AZ + `amazon-efs-utils`；JuiceFS 要客户端与元数据引擎连接；FUSE 要 fuse device 或特权）。若环境只活 200ms（一次 HTTP 请求），成本远超收益。库型押的是反向非对称：**workspace 活几年，处理它的进程活几百毫秒**，所以 serverless、短命容器、按请求扩缩的 worker 都能直接用。
2. **agent 有没有「身体」**。挂载型的 agent 是进程，能 `git clone`、`npm install`、跑编译器，能力上限极高，代价是必须隔离。库型的 agent 只能调用注册进 `CommandRegistry` 的命令，能力有上限但隔离免费。两种安全模型：**限制环境 vs 限制能力**。
3. **租户密度**。挂载型一个挂载点服务一个环境；10 万用户要么 10 万挂载点（不现实），要么共用挂载点靠目录 + UID/GID + IAM 隔离（一次路径穿越就跨租户）。库型隔离写在查询条件里，密度只受数据库限制。**挂载型适合少量长寿环境，库型适合海量短命请求。**
4. **故障与运维面**。挂载型故障是系统级的：挂载点一断（网络分区、守护进程崩溃、NFS stale handle），环境内所有文件操作以 `EIO`/`ESTALE` 一起失败，而多数程序并不正确处理这类错误；恢复要重挂载甚至重启环境，还新增一套监控（挂载健康、FUSE 守护进程、连接数）。库型故障是请求级的：一次调用返回结构化 `Result`，复用你已有的连接池超时/重试/熔断。**引入库型不增加运维面，引入挂载型增加一个**——对「要不要在架构里加组件」这个决策，这条往往比功能对比更有分量。
5. **审计身份在内核边界丢失**（最本质的一条）。挂载型的路径是 syscall → FUSE/NFS → 后端，而 agent 的身份（哪个 session、哪一轮）在进入内核时就已丢失，内核只知道 UID；「谁改了这个文件」只能靠后端日志反推，粒度最多到数据库用户（TigerFS 有 op log，actor 也止于 DB user）。库型的 actor 是 API 参数，`OpCtx` 携带 session/turn 直达 `op_log`。**actor 级审计不是别人没做，而是结构上做不到。**
6. **本地开发与 CI**。挂载型在 macOS 上要 macFUSE 或走 NFS，CI 常需特权容器，还要起元数据引擎。库型是 sqlite + memory storage，`cargo test` 零依赖——这是 `holtfs demo` 存在的意义。

### 场景归属

该选挂载型：coding agent 要 `git clone` / `npm install` / 编译；需要完整 POSIX（随机写、mmap、文件锁）；存量应用不改代码接入；大文件顺序读吞吐是瓶颈；单租户或少量长寿环境。

该选库型：agent 是产品功能而非开发工具；多租户 SaaS 且租户密度高；serverless 或短生命周期请求；需要与业务数据同事务；需要 actor 级审计（合规、可追溯）；不愿新增运维面。

### 两类不互斥

产品若既有用户 workspace、又偶尔需要跑真构建，正确解法是并用：HoltFS 持有 workspace 的权威内容，需要真工具时把相关文件导出到沙箱、跑完写回。`revisions.status = staging|committed|abandoned` 本就标注服务 "sandbox writeback" 场景——这条组合路径在设计里已预留，只是尚未当作卖点讲。

### 旁证：这条分野是真实的工程张力

`@cloudflare/computer` 的三后端架构恰好是在两种形态间切换：isolate 后端跑 just-bash，是 `sandbox in agent`；container 后端把同一份 SQLite 状态投影成 FUSE mount，是 `agent in sandbox`。Cloudflare 投入大量工程解决的正是这个切换问题，说明该分野不是叙事方便，而是客观存在的架构张力。

## 逐个产品的承重事实

### Amazon S3 Files（2026-04-07 GA）

来源：[whats-new 公告](https://aws.amazon.com/about-aws/whats-new/2026/04/amazon-s3-files/)、[AWS News Blog](https://aws.amazon.com/blogs/aws/launching-s3-files-making-s3-buckets-accessible-as-file-systems/)

1. ✅ 真 NFS v4.1+ 全部操作、EFS 撑底、活跃数据 ~1ms、聚合读吞吐可达多 TB/s、thousands of compute 并发挂载。**在"跑真实工具链"这一维度上 HoltFS 结构性输，不应竞争。**
2. ⚠️ **同步是最终一致且延迟在分钟级**：文件系统的写"within minutes"导出为 S3 对象；反向 S3 侧改动"visible in the file system within a few seconds but can sometimes take a minute or longer"。→ 没有事务边界，无法与业务数据原子提交。
3. ⚠️ 一致性只到 **NFS close-to-open**，无 CAS / 无乐观并发声明。两个 agent 并发写同一文件是 lost update，只能靠 S3 对象版本事后追查。
4. ⚠️ 权限是 **POSIX UID/GID（存在对象 metadata 里）+ IAM**。多租户 SaaS 要把应用用户映射到 UID/GID，笨拙且没有行级隔离表达。
5. ⚠️ 部署前提硬：mount target 是 VPC 内网络端点，需同 AZ、NFS 2049 端口、`amazon-efs-utils`，且只能从 EC2/ECS/EKS/Fargate/Batch/Lambda 挂载。→ **不在 AWS 上就用不了；在应用进程内（无沙箱）也用不了。**
6. ⚠️ 审计是 CloudTrail 管理事件 + CloudWatch 指标，不是 actor（session/turn）级的文件操作溯源，且不进你的数据模型（无法与业务表 join）。
7. ⚠️ 计费维度：文件系统上驻留的数据 + 小文件读与**所有写操作** + 同步产生的 S3 请求。agent 反复改小文本文件正好落在最贵的模式上。

### @cloudflare/computer（2026-08-03 preview）—— 最贴近的竞品

来源：[仓库](https://github.com/cloudflare/computer)、[Cloudflare Blog](https://blog.cloudflare.com/cloudflare-computer/)、[changelog](https://developers.cloudflare.com/changelog/post/2026-08-03-cloudflare-computer/)、[npm](https://www.npmjs.com/package/@cloudflare/computer)

这个项目与 HoltFS 的**设计思路几乎同构**，必须逐条对照而不是笼统带过：

1. 🔴 权威状态是 **Durable Object 里的 SQLite**，即"文件树在数据库里、数据库是真相源"——与 HoltFS 的核心思路相同。
2. 🔴 `workspace.fs` 是 `node:fs/promises` 风格的 async API，含 `readFile/writeFile/mkdir/readdir/rm/**grep**`——与 HoltFS L1 语义接口高度重叠。
3. 🔴 shell 层直接复用 **just-bash**（在 isolate/Dynamic Worker 里把 shell 翻成 JS）——即 HoltFS 打算自研 ~1k 行解析器的那件事，Cloudflare 用现成的成熟实现解决了。
4. 🔴 "All operations are **gated, audited and observed**…a clear paper trail showing what the agent did"——对应 HoltFS 的 op log 卖点。
5. 🔴 开箱即用的 AI SDK tools（`read/ls/find/grep/write/edit/delete/exec`）+ git client——即 HoltFS 的"宿主集成参考形态"，它已经打包好了。
6. 🔴 三后端一套文件：isolate / Dynamic Worker / Container（FUSE + capnweb 同步）。既有轻量执行也有完整 Linux。
7. ⚠️ 但绑定 **Workers/DO 平台 + TypeScript**。宿主是 Rust/Python 服务时不可用。
8. ⚠️ **每个 DO 的 SQLite 上限 10GB**（超限写入 `SQLITE_FULL`，读删仍可用），且 DO 的 SQLite 是该 DO 私有的：跨 workspace 查询要 fan-out（[社区实践明确列为限制](https://boristane.com/blog/durable-objects-database-per-user/)：cross-user 查询与后台分析需要额外工作），与业务表无共同事务域。
9. ⚠️ R2 挂载是**只读**（"R2-backed read-only mounts"），不是可写的字节分层，也没有 presigned URL 交付路径。
10. ⚠️ preview 状态、API 不稳定、不接受未经邀约的 PR。
11. 🔴 **12 天 8,151 star**：品类 mindshare 已被拿走。`@cloudflare/dofs` 还单独发布了 VFS 抽象与 `@platformatic/vfs` provider，说明 VFS 接口正在朝标准化走。

### Vercel Sandbox 持久化 + Drives

来源：[persistent-sandboxes](https://vercel.com/docs/sandbox/concepts/persistent-sandboxes)、[drives](https://vercel.com/docs/sandbox/concepts/drives)

沙箱默认持久（停止即自动快照、恢复即重建 session）；Drives 是生命周期独立于沙箱的可挂载存储，文档明确把"agent workspace 跨 run 累积上下文"列为用例，单 drive 最多 1 TiB、一次最多挂 4 个。⚠️ 但 **drives 目前单读单写**（多读者"coming soon"），官方建议 beta 期只用于缓存等非关键用途；同样绑平台、同样无事务域、同样需要沙箱 compute。

### JuiceFS —— 架构同构、定位正交

来源：[仓库](https://github.com/juicedata/juicefs)、[Internals 文档](https://juicefs.com/docs/community/internals/)、`pkg/meta/sql.go`

存储分层与 HoltFS 完全同构（元数据在 DB、字节在对象存储），这也是它长期被列在 anchor spec 附录 B「思想渊源」的原因：它用生产规模证明了这套分层可行。但定位正交，一句话概括——**JuiceFS 把数据库当私有实现基础设施，HoltFS 把数据库当公开集成界面**。四条可验证的体现：

1. **谁执行 DDL**：JuiceFS 用 XORM 的 `syncAllTables()` 自动建表与同步结构——它默认那个库是它的。HoltFS §5 的第一原则是 runtime 永不执行 DDL、迁移是 `holtfs-schema` 的独立上层功能。这是「数据库属于谁」的根本分歧：JuiceFS 要你给它一个库，HoltFS 要住进你已有的库。
2. **schema 是不是契约**：`jfs_node` / `jfs_edge` / `jfs_chunk_ref` 是内部实现，官方不承诺稳定、不支持直连操作。HoltFS 的 `specs/schema/0001-contract.md` 是规定性的版本化公开契约，宿主可拿 `op_log` join 业务表。
3. **DB 里有没有内容**：JuiceFS 的库里只有元数据与 chunk 引用，内容全在对象存储的 block 里，因此 **grep 无法下推**，必须把字节拉过 FUSE。HoltFS 文本 inline 进 `revisions.content_text`，grep 可编译为一条 SQL——对 agent 检索场景是实质差异。
4. **数据模型取舍方向相反**：JuiceFS 是 inode + edge 分离的标准 POSIX 模型（支持硬链接、随机写、mmap、文件锁）；HoltFS 是单表 `nodes` + revision 链，明确放弃部分写，换取版本链与 CAS。一个追求 POSIX 完整性，一个追求可审计性。

**归类：挂载型**，与 S3 Files 同一类。若有人要给 agent 做 workspace，完全可以挂一个 JuiceFS 再让 agent 跑真 bash——替代模式与 S3 Files 相同：需要一个挂载点和一份 compute。

### 开源小项目（补进附录 B 的致谢/区分清单）

- [tarbox](https://github.com/VikingMew/tarbox)（Rust，PG-backed FUSE FS for AI agents，分层存储 + BLAKE3 内容寻址 + 审计日志 + 多租户 + K8s CSI）：**架构重叠面很大**，但 14 star / 0 fork，且走 FUSE/POSIX 完整路线。是必须在文档里区分的邻居，不是市场威胁。
- [cryptopatrick/agentfs](https://github.com/cryptopatrick/agentfs)（Rust，SQLite/PG/MySQL 多后端，POSIX-like **库** 形态，tool-call 审计）：**形态上最接近 HoltFS**（库 + 多后端 + 审计），1 star，几乎无活动。附带一个现实问题：它与 Turso 的 AgentFS 同名，"AgentFS"已是被污染的名字，我们引用时必须带 org 前缀。

### 自建 `files` 表 + 直传 S3 —— 真正的基线对手

一旦定位从「agent 的工具层」移到「产品的 workspace 存储层」（见 anchor spec §3），最难打的对手就不再是平台厂商，而是**团队自己写一张 `files` 表加直传 S3**。它是每个团队的默认选项：零新依赖、完全可控、一天写完、没有任何学习成本，而且天然满足我们最硬的两条护城河——它本来就在你的业务库里，所以同事务域与跨 workspace 查询都是免费的。

HoltFS 相对它的价值只能落在「自己写要写很久且容易写错」的部分，这需要论证而不是假设：

- **revision 链**：不可变版本 + `base_revision_id` 语义，自己写通常演化成 `version int` 或干脆覆盖，undo 无从谈起；
- **`op_log` + 幂等键**：actor 级溯源与重复提交去重，自建方案往往只有 `updated_at`；
- **CAS 冲突检测**：多 agent 并发写同一文件时的 lost update，自建方案默认是后写覆盖；
- **软删除 + 恢复 + 孤儿字节回收**：删除语义与对象生命周期的一致性，是自建方案最常见的长期泄漏源；
- **staging 两阶段提交**：多文件原子提交；
- **L2 shell**：agent 直接可用的动词集，自建方案要为每个操作写一个 bespoke tool（这正是 §1 工程侧论证针对的工具膨胀）。

**推论**：README 的对照对象应该是这一列，而不是 S3 Files 或 CF computer——绝大多数潜在用户此刻正在用的就是自建方案。

## 能力矩阵

| 能力 | S3 Files | CF computer | Vercel Drives | JuiceFS | 自建 `files` 表 | HoltFS（设计） |
|---|---|---|---|---|---|---|
| 真相源 | S3 对象（EFS 缓存） | DO 私有 SQLite | Drive 块存储 | 私有元数据引擎 + 对象存储 | 你的业务库 + 对象存储 | **你自己的 PG/SQLite** |
| 与业务数据同事务提交 | ✗（分钟级异步） | ✗（跨库无事务） | ✗ | ✗（元数据库是它私有的） | **✓（本就同库）** | **✓** |
| 跨 workspace 查询 / join 业务表 | ✗ | ✗（需 fan-out） | ✗ | ✗ | **✓** | **✓（行级 workspace_id）** |
| 乐观并发 / CAS 冲突检测 | ✗（close-to-open） | DO 串行化 | ✗（单写者） | POSIX 锁，无版本级 CAS | 要自己写 | ✓（`base_revision_id`） |
| 内容版本链 / undo | ✗（仅 S3 对象版本） | ✗ | ✗ | ✗（有 trash） | 要自己写 | ✓（revision 链） |
| actor 级审计（session/turn + 幂等键）且可 SQL 查询 | ✗（CloudTrail 管理事件） | 平台侧 audited | ✗ | ✗ | 要自己写 | **✓（`op_log` 同库）** |
| 可写对象存储字节 + presigned URL 交付 | ✓（本体就是 S3） | ✗（R2 只读挂载） | ✗ | ✓（不暴露 presign） | ✓（自己实现） | ✓（external + presign） |
| agent 可用的 shell 动词集 | 真 bash | just-bash | 真 bash | 真 bash | ✗（需写 bespoke tools） | 受限子集 |
| 需要沙箱 / 可挂载 compute | ✓ 必须 | ✓ 必须 | ✓ 必须 | ✓ 必须 | ✗ | **✗（进程内库）** |
| 宿主语言 | 任意（挂载后） | TypeScript | TS/Python | 任意 | 任意 | Rust / Node / Python |
| 平台绑定 | AWS + VPC | Cloudflare | Vercel | 无 | 无 | **无（自带 PG + S3 兼容）** |
| 单 workspace 容量 | S3 级 | 10 GB/DO | 1 TiB/drive | PB 级 | 无限 | PG + 对象存储级 |
| 完整 POSIX / 跑真二进制 | ✓ | ✓（container） | ✓ | ✓ | ✗ | ✗（明确 OUT） |
| 成熟度（2026-08-15） | GA / 34 region | preview / 8.2k star | beta | 生产级 | — | 仅骨架 |

## 结论：HoltFS 结构性独占的三条能力

矩阵里凡是三家都是 ✗ 而 HoltFS 是 ✓ 的格子，才是可防守的差异化。只有三条，且它们互相支撑、共同指向同一句话——**workspace 文件树是你业务数据库里的一等公民**：

1. **同事务域（transactional co-location）** —— 唯一真正的护城河。"写入订单行 + 生成收据文件"在 HoltFS 是一个 DB 事务，要么都成要么都不成。三家结构性做不到：S3 Files 的导出是分钟级异步；computer 的文件在 DO 私有 SQLite 而业务表在别处；Drive 是块存储无事务概念。这条能力顺带把审计闭环也变成独占——`op_log` 与业务表同库可 join，"哪个用户的哪一轮对话改了哪个文件、当时订单是什么状态"是一条 SQL；平台侧的 CloudTrail / audit 永远进不了你的数据模型。

2. **行级多租户（tenant-per-row，而非 tenant-per-instance）** —— 10 万用户的 workspace 是 `nodes` 表里的 `workspace_id`，后台报表、跨 workspace 检索、批量运维、按租户配额全是普通 SQL。三家都是 tenant-per-instance：10 万个 DO（各 10GB 上限、跨用户查询要 fan-out）、靠目录 + UID/GID + IAM 切分的挂载点、单读单写的 drive。

3. **不需要 compute 沙箱的文件语义（library, not runtime）** —— 三家的共同前提是"agent 跑在一个可挂载或可执行的环境里"。但大量真实架构里 agent 只是应用服务进程里的一个 LLM 调用循环，没有沙箱也不想要沙箱（成本、冷启动、VPC 运维）。这种架构需要的是一个**库**，把 `ls/cat/grep/write` 的语义在进程内实现、状态落在已有的 PG 里。

补充前提（不是独占能力，但是上述三条的必要条件）：**平台无关**。Supabase + R2、自建 PG + MinIO、本地 SQLite + 内存后端都能跑；`holtfs demo` 零依赖。对不在超大云上、或有数据主权/私有化部署要求的团队，这是硬需求。

## 必须放弃的论证（诚实清单）

1. **"给 agent shell/FS 而不是 bespoke JSON tools"不再是差异化**，它已是行业共识：S3 Files 给真 POSIX，computer 给 just-bash + 现成 AI SDK tools，Vercel 给持久沙箱。这条论证降级为**必要条件**，不能再作为 README 第一行的卖点。
2. **不在"完整 POSIX / 跑真二进制 / 大文件吞吐"上竞争**——结构性劣势，设计文档已列 OUT，保持。
3. **自研 shell 解析器的战略价值下调**。Rust 生态确实没有 just-bash 的等价物（这是局部独特性），但它不是护城河；优先级应排在护城河（同事务域 / 多租户 / 审计）之后。shell 层的价值命题要改写为**"不需要一个能跑 bash 的环境"**，而不是"比真 bash 更像 bash"——后者必输。

## 目标用户收窄

从"任何 agent 宿主"收窄到一个具体画像：**做多租户 SaaS、后端不在 AWS/Cloudflare 平台上（或不愿绑定）、宿主进程是 Rust/Node/Python、需要 agent 产出物与业务数据同库同事务且可审计的团队。** 典型部署形态是 Supabase 或自建 PG + R2/S3/MinIO，agent 在应用进程内运行。

不适用（应主动劝退，写进 README）：需要跑任意二进制/完整 POSIX 的场景、已经全在 AWS 且数据在 S3 的场景、纯单租户本地 agent 场景。

## Open questions

- ✅ 已解决：外部事务句柄的 API 形态 → [`spike-external-transaction-handle.md`](./spike-external-transaction-handle.md)（`OpCtx.tx` 可在保住 `Arc<dyn DbAdapter>` 的前提下让宿主事务贯穿回滚；已落地 anchor spec §7）。
- Node 侧 VFS 接口正在标准化（`@cloudflare/dofs` 的 `@platformatic/vfs` provider、just-bash 的 `IFileSystem`）。HoltFS 的 Node SDK 应实现哪一个、还是两个都实现，把生态站位从"竞争"改为"实现"？→ 已在 [ADR-0004](../adr/0004-shell-layer-reuse-strategy.md)（Proposed）中提出以 just-bash `IFileSystem` 为首选目标，待 spike 验证。
- 跟踪信号（触发重评估）：Cloudflare 是否让 computer 的 VFS 支持外部 PG 后端；AWS 是否给 S3 Files 加事务或行级租户语义。任一发生则本 memo 的结论 1/2 需要重写。
