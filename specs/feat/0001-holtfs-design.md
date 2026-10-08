# HoltFS — 设计文档

> 状态：Implemented（P0–P4 于 2026-08-21 完成并通过各阶段验证矩阵；P5 savepoint/会话 undo（0013）、P6 `DbLayout` managed/bound（0018 实施、0020 评审）已实现；能力档位 `revision_chain: full | current_only`（0019 设计 + 0022 实施）已实现——契约矩阵 12 组合、四语言 SDK parity 与 current_only 跨语言验收全绿；宿主接管工具链（0021）已实现；原生 OSS adapter 与 typed `ObjectLocator`（0015 设计 + 0023 实施）已实现——`kind: "oss"` 配置贯穿四端、契约矩阵 16 组合；0016 integration APIs 未启动，P5 回访项进行中，见 §12）
> 仓库：git@github.com:popipo-ai/holtfs.git
> 命名：holt（古英语「小树林」）+ fs —— 每个 workspace 是一片小树林。

## 0. TL;DR

HoltFS 是一个独立开源的 **agent workspace 文件系统层**：固定**逻辑契约**的文件树存 DB（物理布局二选一——`managed` 自建规范表，或 `bound` 绑定宿主既有的合约兼容表，仅 PostgreSQL）、文件字节存对象存储、操作走分层 API（op → 语义接口 → shell）、全程 op log 可审计。主体 Rust，SDK 覆盖 Node/Python/Go，`open({ db, storage })` 之后任何 agent/应用就拥有一个带版本、可审计、shell 可操作的 workspace 文件系统。

## 1. 背景与论证（为什么成立）

- **模型侧（前提，非差异化）**：shell/FS 是 LLM 训练分布中密度最高的操作范式，各家 agent 的 post-training 都在向 bash 环境收敛；给 agent bespoke JSON tools 是逆分布作战。但截至 2026-08 这已是**行业共识而非我们的差异点**——AWS S3 Files 给的是真 POSIX，`@cloudflare/computer` 给的是 just-bash + 现成 AI SDK tools，Vercel 给的是持久化沙箱。此条是项目的必要前提，不是卖点，不得作为立项理由或 README 首屏主张。
- **工程侧**：web 项目的 agent 困在工具膨胀（N 个 bespoke tool、不可组合、选择准确率低）。FS 抽象把工具收敛成一套动词（ls/cat/grep/find/mv）× 一个命名空间，组合性来自管道。
- **历史教训**：FS-on-DB 的坟场（WinFS/mysqlfs）死于追求完整 POSIX 写语义。本项目的收敛：**写路径为受限 op 集（整体覆写/追加/软删除/移动），对象存储经 DB 索引入树，不追求通用**。
- **市场对照（2026-08 重校准）**：平台厂商已全面进入这一层——S3 Files（2026-04 GA）、`@cloudflare/computer`（2026-08 preview，12 天 8.2k star，SQLite-in-DO 虚拟 FS + just-bash + 操作审计，与本项目思路近乎同构）、Vercel Sandbox 持久化 + Drives。竞争实质不是"有没有文件语义"，而是**权威状态落在谁的存储里、以及它与业务数据之间有没有事务边界**：三家的真相源分别是 S3 对象（分钟级异步导出）、DO 私有 SQLite（10GB/实例、跨实例需 fan-out）、Drive 块存储（单读单写），**没有任何一家能与你的业务表在同一个事务里提交**。JuiceFS 与它们同属挂载型（架构同构但定位正交：它把 DB 当私有实现基础设施，我们把 DB 当公开集成界面）。**但真正的基线对手不是它们，而是「团队自己写一张 `files` 表 + 直传 S3」**——零新依赖、一天写完，且天然拥有同事务域与跨 workspace 查询这两条。README 的对照对象必须是它：我们的价值只落在自己写要写很久且容易写错的部分（revision 链、`op_log` + 幂等键、CAS、软删除与孤儿字节回收、staging 两阶段提交、L2 动词集），这需要论证而非假设。**P6 的 `bound` 物理布局改变了这场对照的性质**：基线对手唯一真正的结构性优势是「数据已经在那张表里」，而 bound 让形状满足逻辑契约的既有 `files` 表经一份 identifier mapping 直接成为 HoltFS 的物理载体——不迁移、不复制、不双写，宿主的扩展列继续由宿主拥有（`holtfs doctor` 逐表逐列校验是否可绑）。于是取舍从「换掉你的表」降级为「声明一份映射 + 列级 GRANT」，对照关系从二选一变成叠加。证据底稿与完整能力矩阵见 [`docs/research/survey-agent-workspace-landscape-2026-08.md`](../../docs/research/survey-agent-workspace-landscape-2026-08.md)，参考项目致谢见附录 B。

**差异化（结构性三条，其余一律不算）**：能防守的差异化只有竞品结构性做不到的部分。这三条互相支撑，共同指向一句话——**workspace 文件树是你自己业务数据库里的一等公民**：

1. **同事务域** —— "写入订单行 + 生成收据文件"是一个 DB 事务，要么都成要么都不成。竞品的文件状态与业务数据之间不存在事务边界。**`bound` 布局把这条推到尽头——不只是同一个事务，而是同一张表**（ADR-0011）。此条顺带令审计闭环成为独占：`op_log` 与业务表同库，**宿主**可自行 `JOIN`，"哪个用户的哪一轮对话改了哪个文件、当时订单是什么状态"是一条 SQL；平台侧的 CloudTrail / audit 永远进不了应用的数据模型。注意方向性——join 由宿主发起，HoltFS 自身永不读写业务表（§2 硬约束 6）。**为什么竞品做不到 actor 级审计**：挂载型的访问路径是 syscall → FUSE/NFS → 后端，agent 的身份（session/turn）在进入内核时即已丢失，内核只知道 UID，「谁改了这个文件」只能靠后端日志反推、粒度最多到数据库用户。这不是别人没做，而是**身份信息过不了内核边界**——只有库型能把 actor 作为 API 参数一路带进 `op_log`。**适用范围**：完整形态限 in-process Rust 宿主（经 §7 `OpCtx.tx` 加入宿主事务）；Node/Python/Go SDK 可得单 op 与多 op 原子性，跨业务表的原子性走 staging 可补偿两步提交（§7）。
2. **行级多租户（tenant-per-row）** —— 10 万用户的 workspace 是 `nodes` 表里的 `workspace_id`，后台报表、跨 workspace 检索、批量运维、按租户配额全是普通 SQL。竞品一律 tenant-per-instance（一 workspace 一 DO / 一挂载点 / 一 drive）。
3. **库型而非挂载型（`sandbox in agent`，不是 `agent in sandbox`）** —— **所有替代方案都要求你先有一个可挂载的执行环境**：S3 Files、JuiceFS、TigerFS、tarbox、以及 `@cloudflare/computer` 的 container 后端，无一例外。但大量真实架构中 agent 只是应用服务进程里的一个 LLM 调用循环，没有沙箱也不想要沙箱（成本、冷启动、VPC 运维）。库型把受限的文件操作嵌进宿主进程，状态落在已有的 PG 里——形态上等价于 SQLite 之于 PostgreSQL，让你不必 provision 一个服务器。**关键限定**：这里的 sandbox 是**能力沙箱**（限制 API 表面）而非**执行沙箱**（隔离代码执行）——HoltFS 不 fork、不跑用户代码，安全性来自「根本不执行」，不得被理解为可安全运行任意代码。由此安全边界可被类型系统与数据库权限系统强制（§10），而非依赖沙箱配置的正确性。完整分野与场景归属见 [ADR-0001](../../docs/adr/0001-library-not-mount.md)。**推论：L2 shell 的价值命题是「不需要一个能跑 bash 的环境」，不是「比真 bash 更像 bash」——后者必输，不得在该方向投入。**

必要前提（非独占能力）：**平台无关**——Supabase + R2、自建 PG + MinIO、本地 SQLite + memory 后端都能跑，`holtfs demo` 零依赖。服务不在超大云上、或有数据主权/私有化部署要求的团队，这是硬需求。

**目标业务场景**：workspace == 用户的项目空间；文件需要稳定身份 + 内容版本链（revision）；文本可变、媒体不可变且字节在对象存储；写操作需要 actor（session/turn 级溯源）、乐观并发冲突检测、软删除、staging 两阶段提交（sandbox writeback / review 场景）。**目标用户画像**：做多租户 SaaS、后端不在 AWS/Cloudflare 平台上（或不愿绑定）、宿主进程是 Rust/Node/Python/Go、需要 agent 产出物与业务数据同库同事务且可审计的团队。**主动劝退**（写进 README，不要试图覆盖）：需要跑任意二进制或完整 POSIX 的场景、已全在 AWS 且数据已在 S3 的场景、纯单租户本地 agent 场景。参考项目见附录 B。

## 2. 硬约束（已拍板）

1. 主体 **Rust**；SDK 做语言支持（Rust crate + Node/TS napi-rs + Python PyO3 + Go UniFFI/cgo）
2. DB 与对象存储均为**多后端 adapter**
3. **分层 API**：op 原语层 → 语义化接口（read/write/move…）→ shell 封装；「抽象命令层」= shell 层
4. **独立开源项目**，独立发布与演进；任何 agent 宿主都是平等 consumer，不绑架设计
5. 文件树用 **parent_id 邻接表**
6. **表所有权边界（字段级）**：fs 逻辑契约（`nodes` / `revisions` / `op_log` / `workspaces` 及协调表）的**映射字段**由 HoltFS 独占 mutation authority；宿主永不直接写映射字段。**HoltFS 永不读写未映射的宿主字段，也永不提供访问业务表的 API。** 物理命名由 `DbLayout` 声明：`managed`（默认，规范表位于可配 schema）或 `bound`（仅 PostgreSQL，绑定宿主既有合约兼容表，仅 identifier mapping，列级 GRANT 保持最小特权的权限系统强制）。通用 DB 表挂载（TigerFS 领域）与「让宿主业务 SQL 经 HoltFS 执行」的逃生舱均由此条排除。推论见 §7（事务共享 ≠ 表交集）与 §10（最小权限 DB 角色）；决策见 [ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)（现行；承接并收紧 [ADR-0010](../../docs/adr/0010-logical-contract-physical-layout.md)，后者 supersede [ADR-0003](../../docs/adr/0003-table-ownership-boundary.md)）

## 3. 定位与边界

**定位陈述**：HoltFS 是 **for agent 的嵌入式 workspace 文件系统**，在产品中**排他地接管 workspace 命名空间内文件的存储与操作层**：

- **接管**：文件树结构与稳定身份、内容版本链（revision）、字节的存放与生命周期（inline / external、对象 key、孤儿回收）、操作审计（`op_log`）、并发冲突检测（CAS）。凡是 workspace 里 agent 要操作的文件，HoltFS 是唯一真相源——不接受与外部系统同步双写，理由见 [ADR-0002](../../docs/adr/0002-direct-use-not-sync.md)。
- **不接管 · 业务数据**：见 §2 硬约束 6。
- **不接管 · 授权判定**：core API 只认 `workspace_id`（`holtfs.workspaces` 是便利表），「谁能访问哪个 workspace」完全由宿主判定。HoltFS 拿到 id 即执行，不做鉴权、不查用户表。
- **不接管 · 业务语义**：只知道 `mime_type`，不知道「这是一份合同」。业务字段（审核状态、分类标签）由宿主表持有，经 `node_id` 逻辑引用（§6）。
- **不接管 · 代码执行**：能力沙箱而非执行沙箱（§1 差异化第 3 条）。

**边界按命名空间划，而非按「是不是文件」划**：产品里大量文件是业务实体的附属物（用户头像、订单附件、系统报表），生命周期绑在业务实体上、不属于任何 workspace，agent 也不需要 `ls` 到它们——这些留在宿主自己的 bucket，与 HoltFS 无关。硬约束 6 划的是字段级数据所有权的边界，本条划的是文件的边界，两者是同一原则的两面。

**排他性承诺等于完备性责任**：一旦产品的 workspace fs 全靠 HoltFS，就没有 fallback，我们缺的每个能力都直接变成产品缺口（无部分写、shell 只是子集）。因此早期版本的 README 与文档措辞必须克制，主动劝退清单（§1）与「什么时候不要用 HoltFS」章节是发布物的一部分，不是可选项。

**v1 边界**：
- IN：文件树 + revision 版本链、DB/存储多后端 adapter、三层 API（op/语义/shell，shell 含命令注册表）、op log + 幂等键 + CAS + 软删除 + staging 提交、单节点 undo、schema 契约与迁移分层、迁移 CLI、doctor、人用交互 shell、Rust/Node/Python/Go 四 SDK
- OUT：通用 DB 表挂载（TigerFS 领域）、FUSE、MCP server、多 agent 框架适配（首个宿主先行）、HTTP server（留 v2 评估）、审批 webhook/独立事件接口（审批流由宿主经 staging + 轮询自实现）、savepoint/会话级 undo（v1.1）、SKILL.md（v1.1，见附录 A）、安全策略体系（v1.1，见附录 A）、绑定宿主既有表的 `bound` 物理布局（v1.2，见 [ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)）

**写保护双模式（repo 级立场）**：HoltFS 并立支持两种写保护模式，地位相等、实现完整、互不排他——**staging（事前评审）**：改动提交前不可见，适用于评审流与沙箱回写；**undo（事后回滚）**：已生效改动可补偿倒回（v1 单节点、v1.1 起会话级 savepoint），适用于直写流与 shell 直通。宿主按产品形态单用、混用或叠加，HoltFS 不设偏好。

## 4. 总体架构与 crate 布局

```
┌─ Consumers ──────────────────────────────────────────┐
│  Rust (in-proc)  Node/TS (napi)  Python  Go (cgo)    │
├─ L2 shell: holtfs-shell ─────────────────────────────┤
│  shell 字符串 → 解析 → L1 调用序列；Unix 对齐的输出    │
├─ L1 语义接口: holtfs-core ───────────────────────────┤
│  read/write/edit/mkdir/move/remove/restore/list/     │
│  find/grep/stat/url/log/undo —— 幂等键/CAS/审计      │
├─ L0 op 原语: holtfs-core::ops ───────────────────────┤
│  resolve/create_node/write_content/move_node/        │
│  soft_delete/staging_upload/finalize + 原子审计      │
├─ Adapters ────────────────────┬──────────────────────┤
│  holtfs-db: postgres|sqlite   │ holtfs-storage:      │
│  (sqlx, 语义操作级 trait)      │ s3|local|memory      │
│  holtfs-schema: 契约+迁移      │ (object_store 底座)  │
└───────────────────────────────┴──────────────────────┘
```

```
Cargo.toml (workspace)
crates/
  core/        # holtfs-core：树模型、路径解析、port trait（DbAdapter/StorageAdapter 定义在此）、L0 ops、L1 语义接口、op log、FsError、配置
  db/          # holtfs-db：DbAdapter 的 postgres/sqlite 实现（依赖 core 的 port 与领域类型；不含迁移逻辑）
  schema/      # holtfs-schema：双方言规范 DDL + SCHEMA_VERSION + migrate()/status()/verify() API
  storage/     # holtfs-storage：StorageAdapter 的 s3/local/memory 实现（object_store 包装）+ staging/GC
  shell/       # holtfs-shell：shell 解析器、命令注册表、命令集、输出格式
  cli/         # holtfs-cli：二进制 holtfs（migrate / doctor / sh / demo；migrate/doctor 接线 holtfs-schema）
  sdk-node/    # napi-rs 绑定 → npm @holtfs/sdk
  sdk-python/  # PyO3 绑定（maturin）→ PyPI holtfs
  sdk-ffi/     # UniFFI 私有桥：DTO/runtime/取消/错误映射；不承载领域语义
  facade/      # Rust 统一入口 crate `holtfs`，re-export 三层 API + adapters；feature `migrate`（默认开）
sdk-golang/    # Go module：公开惯用 API + internal 生成绑定 + 分平台 native assets
```

### 4.1 Go SDK（P4 可行性结论：GO WITH GATES）

完整证据与 smoke 记录见 [`docs/research/spike-go-sdk-ffi.md`](../../docs/research/spike-go-sdk-ffi.md)。已验证的交付链为：`#![forbid(unsafe_code)]` 的 Rust UniFFI bridge → 生成 Go binding → cgo 链接 musl `staticlib` → 单个静态 ELF → `scratch` 运行。该路径复用同一 Rust core，且不需要增加 HTTP/sidecar。

采用以下边界：

1. **生成绑定只是私有机制**：`sdk-golang` 暴露独立、惯用且遵循 semver 的 Go API；生成代码放在 `internal/`，不得让 UniFFI 类型进入公共签名。P4 精确锁定当前最新兼容对 `uniffi = 0.31.0` + `uniffi-bindgen-go v0.7.1+v0.31.0`，并固定 generator revision `0b7fb4c`；上游 UniFFI `0.32.0` 尚无对应 Go generator release，禁止混搭。升级必须单独评审并通过生成 diff。
2. **无手写 unsafe**：Rust 2024 的手写导出符号需要 unsafe attribute，与仓库安全约束冲突；`sdk-ffi` 只使用外部宏生成 scaffolding，crate 继续 `#![forbid(unsafe_code)]`。若生成路线无法满足真实 API，后备的手写 C ABI 必须先提交新 ADR，不得在实现中静默放宽 lint。
3. **异步由 Rust runtime 承载**：`sdk-ffi` 持有受管理的 Tokio runtime，把 facade future spawn 到该 runtime；adapter 继续全异步且不得 `block_on`。Go 公开 I/O 方法一律接收 `context.Context`，通过显式 `CancellationToken` 把取消传回 Rust，并在返回前回收 goroutine/future/opaque handle。
4. **错误与生命周期是公开契约**：Go 暴露可由 `errors.As` 识别的 `*FsError`，无损保留 `code/message/hint/path/constraint/retryable`；跨 FFI 字节立即复制，Rust 不保留 Go pointer；`Close()` 幂等并拒绝新调用，panic 必须在 scaffolding 边界转成结构化 `internal` 错误。
5. **首发平台显式收窄**：P4 release-blocking matrix 为 Linux x86-64 的 glibc 与 musl；musl 必须通过 Alpine builder → 静态 ELF → `scratch` 运行。构建要求 `CGO_ENABLED=1` 与目标 C toolchain，其他 `GOOS/GOARCH` 在编译期明确报 `unsupported`，不得误链 native asset。
6. **事务能力不扩张**：cgo 无法把宿主 `pgx.Tx` 与 Rust sqlx 连接合并；Go 与 Node/Python 同属 §7 的 FFI SDK 边界，第三层原子性仍使用 staging/saga，不为此开放裸连接或裸 SQL。
7. **consumer adapter 不跨语言复用**：`sdk-golang` 不能接收 Go `pgxpool.Pool`、HTTP 数据 client 或原生对象存储 client；Rust adapters 使用自己的最小权限 PostgreSQL URL 与 S3-compatible 配置。目标 endpoint 必须以真实凭证跑契约代表流程，不能把“协议兼容”当成验证完成。

P4 全量实现前先做真实 facade 竖切：SQLite + memory 的 `open → mkdir → write bytes → read → structured error → shell exec → close`，同时覆盖超时取消；通过 `go test -race`、无 goroutine/handle 泄漏、真实 PG + 目标 S3-compatible endpoint 代表流程、glibc/musl 双构建和生成可复现检查后，才扩展到完整 L0/L1/L2 surface。原生 Go 重写因复制领域语义被拒绝；HTTP/sidecar 仍留后续版本评估。

### 4.2 P4 SDK 共同边界

P4 的规定性任务分解与验证矩阵分别见 [`0007-p4-sdk-release-impl-plan`](./0007-p4-sdk-release-impl-plan.md) 和 [`0008-p4-sdk-release-verification-plan`](./0008-p4-sdk-release-verification-plan.md)。Go/Node/Python 共用 `open → mkdir → write/read → structured error → close` parity contract，扩全后覆盖完整 L1；生成 DTO、native handle 与 bridge 类型永不进入公开 API。

Node 使用 napi-rs 的异步 facade，并提供**双 shell 表面**：(1) just-bash `3.4.1` `IFileSystem` adapter（主要集成面）；(2) `Client.exec()` 经 FFI 调用 Rust L2，供跨 SDK parity fixture 对齐（见 [ADR-0004](../../docs/adr/0004-shell-layer-reuse-strategy.md)）。根据 [`spike-platformatic-vfs-provider`](../../docs/research/spike-platformatic-vfs-provider.md)，v1 不实现 `@platformatic/vfs` provider：其 sync/fd/随机写契约与 adapter 全异步、受限写语义冲突。Python 使用 PyO3 + asyncio bridge，只发布 async client，不用隐藏 `block_on` 提供同步 convenience API。各语言都必须映射 `FsError` 六字段（backend/internal 的 `message` 可脱敏，但稳定公开 `constraint` 白名单须保留）、支持显式取消与幂等 close，并在释放 native handle 前等待 active future 收敛。

## 5. Schema 契约与迁移分层

**核心原则：runtime（core + adapters）只依赖「schema 契约」，不依赖任何 provision 机制；migration 只是满足契约的一种方式。** 依赖方向不可反转——DbAdapter 的 op 层方法（`resolve_path`/`create_node`/…）只关心「存在符合契约形状的表」，不关心表是谁建的。

### 5.1 契约是规定性的、版本化的制品

- 契约的唯一事实源是 `specs/schema/0001-contract.md`（P0 产出），DDL 文件与之对应评审
- 契约是**规定性**的：列类型、约束、索引都对查询生成有承载作用——例如 `UNIQUE (workspace_id, parent_id, name)` 是 `create_node` 幂等语义的安全网，缺了不是「慢一点」而是「语义错」。「符合契约的任意 DB」指形状精确匹配，不是宽松兼容
- 契约版本为整数递增；runtime 要求最低版本 N。 additive 变更（如新增可空列）也升版本，但 runtime 只检查 `>= N`，天然向后兼容

### 5.2 一张表服务两侧

`holtfs.schema_migrations(version INT PRIMARY KEY, applied_at TIMESTAMPTZ, checksum TEXT)` 同时用于：迁移工具记账（哪些版本已应用、漂移校验）；runtime 只读检查（`SELECT max(version)`，单表即可，不引入第二张元表）。

### 5.3 runtime 的契约检查

`open(config, workspace, actor)` 要求契约版本 ≥ N，不满足则返回结构化错误并提示两条路：「跑 `holtfs migrate up`」或「按契约 vN 自行建表」。检查不可关闭且是**只读**的——runtime 永远不执行 DDL；BYO-schema 也必须写入对应版本行，避免把未知形状误当成兼容契约。bound layout 的物理表例外：其 DDL 与迁移记账由宿主拥有，runtime 对它们改验 layout contract version + catalog/语义校验（表/列存在、类型与约束符合逻辑契约），不要求宿主伪造 `schema_migrations` 行（ADR-0011 §Decision 6 承接 ADR-0010 §Decision 5）。

### 5.4 迁移是上层独立功能

- `holtfs-schema` crate（见 §4）：内嵌双方言规范 DDL（`migrations/postgres/`、`migrations/sqlite/`）+ `SCHEMA_VERSION` 常量 + `migrate()/status()/verify()` API
- `holtfs-db`（postgres/sqlite adapter）**不含迁移逻辑**，假设契约已满足；其契约测试以 dev-dependency 方式用 holtfs-schema provisioning 测试库——测试消费的 DDL 与用户得到的完全一致
- facade crate 提供 feature `migrate`（默认开）：`open_with_migration(config, workspace, actor)` = `migrate()` + `ensure_schema()` + adapter 装配；`open(config, workspace, actor)` 只做 `ensure_schema()` + adapter 装配。组合放在 facade，不纠缠进 core——从零用户 DX 不退化，存量用户零侵入
- schema 命名空间可配（`DbConfig.schema`，默认 `"holtfs"`），成本极低（adapter 拼标识符时用配置值），让「跑在别人的 DB 上」真实可行。表名/列名映射以 `DbLayout` 的 **identifier binding** 支持（`managed`/`bound` 两模式，bound 仅 PostgreSQL，决策与边界见 [ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)，设计见 [`0014-db-layout-design`](./0014-db-layout-design.md)）；**明确不做**的收窄为 ORM 式任意 SQL 表达式、read/write expression 与宿主回调映射——那会成为不可静态验证的宿主 SQL DSL
- 最小权限部署可由管理员预建并转交 schema ownership；迁移角色不需要数据库级 `CREATE`。迁移仍尝试幂等建 schema，但权限不足时只在后续限定表 DDL 确认目标 schema 确实存在且可写

### 5.5 doctor 让契约分层闭环

`holtfs doctor` 固定执行 schema version、checksum 与结构 conformance 检查：对迁移用户是 drift 检测（表是否被外人动过、checksum 是否对得上）；BYO-schema 用户按 §5.4 写入对应版本行后，同样接受逐列/约束/索引核对。检查不可关闭，避免部署把未知结构误报为健康。

## 6. 数据模型（Schema 契约 v1 逻辑模型；物理布局 managed/bound 见 ADR-0011）

**关键决策：file/revision 两表**（而非单表内联内容）。理由：
- revision 链天然就是 history/undo 的 before-state，undo = 追加指向旧内容的新 revision——**无需触发器抄表、无需 TimescaleDB**；
- `status = staging|committed|abandoned` 保留单 revision 生命周期语义；**完整的多 op staging 不能只靠该列**——新路径与 mkdir/move/delete 在 commit 前没有合法 revision 可挂。P2 由 schema v2 的 `staging_sessions + staged_ops` 持久化透明 op 表示，只有一次 DB commit 才写入正式 node/revision/op_log；
- 乐观并发用 `base_revision_id`（写时声明基于哪个版本，冲突即 CAS 失败），比 int version 表达能力更强。

以下为 PG 方言示意（已省略部分注释）；DDL 的精确形状——含全部 CHECK、索引谓词与 SQLite 方言——以 [`specs/schema/0001-contract.md`](../schema/0001-contract.md) 为唯一事实源（§5.1），本图与之保持一致，修改契约时须同步本节。

```sql
CREATE SCHEMA holtfs;

CREATE TABLE holtfs.workspaces (           -- 便利表；core API 只依赖 workspace_id
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    owner_id TEXT, name TEXT, metadata JSONB DEFAULT '{}',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE holtfs.nodes (                -- 稳定身份 + 树结构
    id            UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id  UUID NOT NULL,
    parent_id     UUID REFERENCES holtfs.nodes(id) ON DELETE RESTRICT,
    name          TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 255
                                       AND name NOT LIKE '%/%'
                                       AND name <> '.' AND name <> '..'),
    kind          TEXT NOT NULL CHECK (kind IN ('file','directory')),
    current_revision_id UUID,
    deleted_at    TIMESTAMPTZ,                          -- 软删除
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    modified_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- 同级唯一性：带谓词的唯一索引（表级 UNIQUE 无法携带谓词）。
-- NULLS NOT DISTINCT 使根级条目（parent_id IS NULL）也参与去重（PG15+，doctor 检测）；
-- WHERE deleted_at IS NULL 使软删除行不占位——rm 后可在原位重建同名文件。
CREATE UNIQUE INDEX nodes_uniq_idx ON holtfs.nodes (workspace_id, parent_id, name)
    NULLS NOT DISTINCT WHERE deleted_at IS NULL;
CREATE INDEX ON holtfs.nodes (workspace_id, parent_id) WHERE deleted_at IS NULL;

CREATE TABLE holtfs.revisions (            -- 不可变内容版本链
    id            UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    node_id       UUID NOT NULL REFERENCES holtfs.nodes(id),
    base_revision_id UUID,                              -- 乐观并发边界
    storage       TEXT NOT NULL CHECK (storage IN ('inline','external')),
    content_text  TEXT,                                 -- inline 正文（≤ inline_threshold）
    content_key   TEXT,                                 -- 对象存储 key（非 URL）
    content_hash  TEXT NOT NULL,                        -- sha256：去重/校验
    size_bytes    BIGINT NOT NULL CHECK (size_bytes >= 0),
    mime_type     TEXT NOT NULL,
    status        TEXT NOT NULL DEFAULT 'committed'
                  CHECK (status IN ('committed','staging','abandoned')),
    actor         TEXT,                                 -- 如 "agent:<session>/<turn>"
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (storage = 'inline'   AND content_text IS NOT NULL AND content_key IS NULL
        OR storage = 'external' AND content_key  IS NOT NULL)
);
CREATE INDEX ON holtfs.revisions (node_id, created_at DESC);
-- pg_trgm 可选索引（inline grep 下推），缺失时降级 ILIKE

CREATE TABLE holtfs.op_log (               -- 审计 + 幂等
    log_id          UUID PRIMARY KEY,                   -- UUIDv7 时间有序
    workspace_id    UUID NOT NULL,
    node_id         UUID,
    op              TEXT NOT NULL CHECK (op IN
                    ('create','write','mkdir','move','delete','restore','commit','undo')),
    actor           TEXT,
    idempotency_key TEXT,                               -- 重复提交返回首次结果
    from_revision_id UUID, to_revision_id UUID,
    detail          JSONB DEFAULT '{}',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- at-most-once 的物理保证：workspace 内幂等键唯一，NULL 不参与
CREATE UNIQUE INDEX op_log_idem_idx ON holtfs.op_log (workspace_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
```

**迁移**：规范 DDL 内嵌于 holtfs-schema crate（`migrations/postgres/`、`migrations/sqlite/`），`holtfs.schema_migrations` 单表记账 + runtime 只读检查（见 §5）；`holtfs migrate up/status` 幂等、`--dry-run`；PG 与 SQLite 双方言（SQLite 用部分唯一索引模拟 `NULLS NOT DISTINCT`）。

**schema v2（P2）**：additive 增加 `staging_sessions` / `staged_ops` / `upload_requests` / `object_leases` / `revision_metadata`，不改写 v1 表历史。它分别承担多 op 协调、浏览器直传授权、GC 在途保护，以及 adopt 的 `verified|declared` 完整性与 `managed|borrowed` 所有权标记；规范 DDL 与状态转换见 [`specs/schema/0002-staging-contract.md`](../schema/0002-staging-contract.md)。open session 的内容不进入正式文件树。

**业务集成契约（`node_id` 作为逻辑引用）**：宿主的业务表需要挂靠文件时（「这条审核记录对应哪个文件」），契约如下——

- **`nodes.id` 是稳定身份**：`move` / `rename` 只改 `parent_id` / `name`，永不改 `id`。因此业务表可以安全持有 `node_id`，而持有 path 会在一次 `mv` 后失效。这是 parent_id 邻接表模型的直接红利，应作为集成卖点写入文档。
- **不建跨 schema 物理外键**：业务表对 `holtfs.nodes(id)` 只做**逻辑引用**，不加 `REFERENCES`。物理外键会让 HoltFS 的节点删除被业务表的 `ON DELETE RESTRICT` 反向绑架，也会把宿主的 schema 迁移与 `holtfs` schema 耦合死。
- **软删除保证逻辑引用永不悬空**：`remove` 写 `deleted_at` 而非物理 `DELETE`，被引用的行始终存在，宿主侧的悬空引用问题从根上消失。物理清理只发生在显式的 GC 流程中，且必须在文档中标注为「会使外部逻辑引用失效」的破坏性操作。
- **递归恢复按删除批次收敛**：递归删除只遍历当时仍存活的后代，并为该批节点写入同一 `deleted_at` 标记；恢复目录时只恢复与根节点标记一致的后代，不能顺带复活此前已独立删除的节点。
- **方向性**：引用由宿主持有并发起 join，HoltFS 不知道也不查询谁引用了它——与 §2 硬约束 6 一致。

**依赖方向（crate 级，不可反转）**：调用方向 `shell → core → adapters`；依赖方向 `db/storage → core ← shell`——`DbAdapter`/`StorageAdapter` 作为 **port trait 与领域类型（`Node`/`Revision`/`FsError`/`OpCtx`）一起定义在 `holtfs-core`**，adapter 实现 crate 依赖 core，core 不依赖任何 adapter crate，装配（构造具体 adapter 注入 core）在 facade crate。由此不存在 core↔adapter 依赖环。

## 7. Adapter 设计

**全异步规则（day 1 执行）**：DbAdapter 与 StorageAdapter 一律 `async_trait`，**禁止同步阻塞方法，任何实现不得 `block_on`**——host 可能在 Tokio 等运行时内调用，同步阻塞会卡死整个 executor。此规则写入两个 trait 的文档注释与 crate README。

### DbAdapter（语义操作级 port trait，**定义在 `holtfs-core`**；实现在 `holtfs-db`。不暴露裸 SQL；不含迁移逻辑——契约由 holtfs-schema 满足，见 §5；各方言自行实现 recursive CTE 与 `NULLS NOT DISTINCT` 差异）

```rust
#[async_trait]
pub trait DbAdapter: Send + Sync {
    // 解析与读
    // DbReadCtx::autonomous() 读已提交状态；in_host_tx(&mut *tx) 读同一事务内状态。
    async fn resolve_path(&self, ws: Uuid, path: &WorkspacePath, read: DbReadCtx<'_>) -> Result<Node, FsError>;
    async fn resolve_path_any(&self, ws: Uuid, path: &WorkspacePath, read: DbReadCtx<'_>) -> Result<Node, FsError>;
    async fn get_node(&self, ws: Uuid, id: Uuid, read: DbReadCtx<'_>) -> Result<Node, FsError>;
    async fn list_children(&self, ws: Uuid, parent: Option<Uuid>, read: DbReadCtx<'_>) -> Result<Vec<NodeEntry>, FsError>;
    // 0019/0022 起为两态（见下方注）：full 档返回 Revision，current_only 档返回
    // 无版本身份的内容快照；read_revision 在 current_only 档不可用（unsupported）
    async fn read_current(&self, node: Uuid, read: DbReadCtx<'_>) -> Result<CurrentContent, FsError>;
    async fn read_revision(&self, revision: Uuid, read: DbReadCtx<'_>) -> Result<Revision, FsError>;
    // 写（单 op = 单事务）
    async fn create_node(&self, ws: Uuid, parent: Option<Uuid>, name: &str,
                         kind: NodeKind, rev: Option<NewRevision>, ctx: OpCtx<'_>) -> Result<Node, FsError>;
    // 0022 起 write_revision 更名 write_content 并两态返回：full 档返回新
    // revision（rev.base_revision_id 做 CAS）；current_only 档返回首次写入的节点快照
    async fn write_content(&self, node: Uuid, rev: NewRevision,
                           ctx: OpCtx<'_>) -> Result<ContentWriteResult, FsError>;
    async fn move_node(&self, node: Uuid, new_parent: Option<Uuid>, new_name: &str,
                       ctx: OpCtx<'_>) -> Result<Node, FsError>;
    async fn soft_delete(&self, node: Uuid, recursive: bool, ctx: OpCtx<'_>) -> Result<u64, FsError>;
    async fn restore(&self, node: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError>;
    // staging 提交
    async fn begin_staging(&self, ws: Uuid, ttl: Duration,
                           ctx: OpCtx<'_>) -> Result<StagingSessionInfo, FsError>;
    async fn get_staging(&self, session: Uuid,
                         read: DbReadCtx<'_>) -> Result<StagingSessionInfo, FsError>;
    async fn append_staged(&self, session: Uuid, op_id: Uuid, op: StagedOp,
                           ctx: OpCtx<'_>) -> Result<StagedOpRecord, FsError>;
    async fn commit_staged(&self, session: Uuid, ctx: OpCtx<'_>) -> Result<StagedCommit, FsError>;
    async fn abort_staged(&self, session: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError>;
    async fn expire_staging(&self, session: Uuid, now: DateTime<Utc>,
                            ctx: OpCtx<'_>) -> Result<(), FsError>;
    // 浏览器直传、对象 lease 与 GC 引用检查均为具体领域类型，保持 object-safe
    async fn create_upload(&self, upload: NewUpload, ctx: OpCtx<'_>) -> Result<UploadRequest, FsError>;
    async fn get_upload(&self, upload: Uuid,
                        read: DbReadCtx<'_>) -> Result<UploadRequest, FsError>;
    // 0022 起返回 StoredUploadResult（公开 commit + current_only 档的持久回执
    // envelope；公开 UploadCommit.revision_id 为 Option）
    async fn commit_upload(&self, upload: Uuid, rev: NewRevision,
                           ctx: OpCtx<'_>) -> Result<StoredUploadResult, FsError>;
    async fn abort_upload(&self, upload: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError>;
    async fn expire_upload(&self, upload: Uuid, now: DateTime<Utc>,
                           ctx: OpCtx<'_>) -> Result<(), FsError>;
    async fn acquire_object_lease(&self, lease: ObjectLease, ctx: OpCtx<'_>) -> Result<(), FsError>;
    async fn release_object_lease(&self, lease: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError>;
    async fn referenced_object_keys(&self, keys: &[String], now: DateTime<Utc>,
                                    read: DbReadCtx<'_>) -> Result<Vec<String>, FsError>;
    // 检索
    async fn find(&self, ws: Uuid, under: Option<Uuid>, glob: &str,
                  limit: NonZeroU64, read: DbReadCtx<'_>) -> Result<Vec<NodeEntry>, FsError>;
    async fn grep(&self, ws: Uuid, under: Option<Uuid>, pattern: &str, ignore_case: bool,
                  limit: NonZeroU64, read: DbReadCtx<'_>) -> Result<Vec<GrepHit>, FsError>;
    // 审计
    async fn query_ops(&self, ws: Uuid, filter: OpFilter,
                       read: DbReadCtx<'_>) -> Result<Vec<OpEntry>, FsError>;
}
```

**档位两态与能力发现**（0019/0022）：`DbAdapter::revision_chain()` 报告适配器绑定的档位（SQLite 恒 `full`）；`current_only` 档（bound 单表 + layout contract v2，schema/0005）下 `read_current`/`write_content`/`commit_upload` 走 `Unversioned` 分支，带 CAS base 的写与 `undo`/`read_revision`/`savepoint`/`undo_to` 返回结构化 `unsupported`；`lookup_write_result`（仅 current_only）支撑 L1 的路径无关首次回执预查。facade 在 open 期把档位与 storage 能力合成 `Capabilities`（`WorkspaceFs::capabilities()`，SDK 四端透出）。

`referenced_object_keys` 每次最多接受 256 个候选 key；空批直接返回空结果，超限返回
`invalid_input`。实现必须用参数绑定构造候选 CTE，并对结果去重、排序；调用方据此做固定
小批次 GC，不得把整个 bucket 的 key 一次收集后送入数据库。

后端：**postgres**（主目标，Supabase 兼容，sqlx；要求 PG15+，doctor 检测）、**sqlite**（dev/test/嵌入式）。

**grep 的双方言一致语义**（§8 `grep` 的实现依据）：匹配语义统一定义为**大小写敏感的子串匹配**（PG 用 `position($1 in content_text) > 0`，SQLite 用 `instr(content_text, $1) > 0`）——两侧行为逐字节一致、无正则、无 ReDoS 面、无 LIKE 通配符转义问题。`grep -i`（大小写不敏感）双方言都以 `LOWER(content_text)` 对 `LOWER($1)` 实现（仅 ASCII 折叠两侧一致，Unicode 折叠差异在文档声明）。L2 的正则/glob 模式在 shell 层翻译成上述子串/大小写语义，不进 DbAdapter。pattern 一律参数化绑定。

**find 的双方言一致语义**：P1 是 `find -name` 的 basename glob，递归遍历 `under` 子树并匹配文件与目录；`*` 匹配任意数量字符、`?` 匹配单字符，其余为字面量，pattern 禁止 `/` 与 NUL且大小写敏感。SQLite 用 `GLOB`（转义 `[`），PG 用参数化 `LIKE ... ESCAPE`，契约矩阵钉死大小写与目录命中行为。

**`OpCtx` 与外部事务句柄**（§1 差异化第 1 条的兑现机制；决策依据见 [`docs/research/spike-external-transaction-handle.md`](../../docs/research/spike-external-transaction-handle.md)）：

```rust
pub struct OpCtx<'t> {
    pub actor: Actor,                          // session / turn 级溯源
    pub idempotency_key: Option<String>,
    /// None = HoltFS 自治事务（单 op 单事务）；Some = 加入宿主事务。
    /// 宿主须传解引用后的方言连接（`&mut *tx`），不是 `&mut tx`——
    /// `Transaction<'c, DB>` 带生命周期参数，不满足 `Any: 'static`。
    pub tx: Option<&'t mut (dyn std::any::Any + Send)>,
}

pub struct DbReadCtx<'t> {
    /// None = adapter 连接池；Some = 在宿主事务连接上读取，可见未提交的前序写。
    pub tx: Option<&'t mut (dyn std::any::Any + Send)>,
}
```

- **`DbAdapter` 必须保持 object-safe**，`Arc<dyn DbAdapter>` 是架构不变量。**禁止在 trait 方法上引入任何泛型参数**（含「泛型 sqlx `Executor`」这条最直觉的写法）——实测触发 `E0038: not dyn compatible`，且 sqlx 的 `Executor` 自身也非 dyn-compatible。CI 需有编译期断言测试钉死该不变量。
- adapter 将 `tx` downcast 到自己的方言连接（`PgConnection` / `SqliteConnection`）。类型擦除的代价是**方言不匹配退化为运行时错误**，必须映射为结构化 `FsError { code: "dialect_mismatch", … }`，消息中带上期望与实际方言名；adapter 在 `open()` 时即记录自身方言。
- `ScopedFs` 的读与路径解析也必须走 `DbReadCtx` 复用宿主连接，否则事务内的 `mkdir → write → read/list` 无法形成 read-your-writes。每个 adapter 写 op 在宿主外层事务内再开一层 savepoint：成功释放，失败只回滚本 op，不污染或中止宿主事务。
- **事务保护文件树与元数据，不保护对象字节**：external 内容写对象存储是网络副作用，宿主事务回滚后 staging 对象成为孤儿，由孤儿 sweeper 回收。此边界必须在用户文档中明说。
- **staging 与外部事务是两个正交机制**，不得让用户以为二选一或必须叠加：staging 面向跨请求/跨 turn 的长事务（sandbox writeback、review），外部事务句柄面向单请求内与业务写入的原子提交。
- **事务共享 ≠ 表交集**：`OpCtx.tx` 只是让 HoltFS 在宿主的连接上写**自己的**表，HoltFS 不因此获得任何访问业务表的能力——PG 的事务边界是连接级而非表级，故本机制与 §2 硬约束 6 并行不悖。

**三层事务能力与 SDK 边界**（依据 §2 硬约束 6 定案）：

| 层级 | 能力 | Rust in-process | Node / Python / Go SDK |
|---|---|---|---|
| ① | 单 op 原子性 | ✓ | ✓ |
| ② | 多个 HoltFS op 的原子性 | ✓ | ✓（Rust 内部持有事务，SDK 只见 `fs.transaction()` / staging 门面） |
| ③ | 与宿主业务表的原子性 | ✓（`OpCtx.tx`） | ✗（结构性，见下） |

第三层跨不过 FFI 的原因是 PG 事务边界即连接边界：Node/Python/Go 宿主的业务表由其自身 driver（Prisma / asyncpg / pgx…）在另一条连接上访问，napi/PyO3/cgo 内部的 sqlx 连接无法与之合并（XA / `PREPARE TRANSACTION` 不在考虑范围——托管 PG 多数默认关闭 `max_prepared_transactions`）。**SDK 用户需要第三层语义时，用 staging 做可补偿两步提交**：业务事务提交成功后 `commit_staged`，失败则 abort，残留对象交孤儿 sweeper。这是应用层 saga 模式，不是 HoltFS 的原子性承诺，文档必须如实措辞。**不为第三层开任何裸 SQL 通道**（§2 硬约束 6）。

### StorageAdapter（port trait 定义在 `holtfs-core`；`holtfs-storage` 基于 `object_store` crate 包装实现）

```rust
#[async_trait]
pub trait StorageAdapter: Send + Sync {
    /// 后端能力声明：L1 的 read_url 等仅在对应能力为真时开放，否则返回结构化 `unsupported`。
    fn capabilities(&self) -> StorageCaps;   // { presign_get, presign_put, range_read, list }
    async fn put(&self, key: &str, data: Bytes, mime: &str) -> Result<(), FsError>;
    async fn get(&self, key: &str, range: Option<Range<u64>>, max_bytes: NonZeroU64) -> Result<Bytes, FsError>;
    async fn head(&self, key: &str) -> Result<ObjectInfo, FsError>;
    async fn get_stream(&self, key: &str) -> Result<ByteStream, FsError>;
    fn list_stream(&self, prefix: &str) -> ObjectInfoStream;
    async fn copy(&self, from: &str, to: &str) -> Result<(), FsError>;
    async fn presign_get(&self, key: &str, ttl: Duration) -> Result<String, FsError>;
    async fn presign_put(&self, key: &str, ttl: Duration) -> Result<String, FsError>;
    async fn delete(&self, key: &str) -> Result<(), FsError>;
    async fn list(&self, prefix: &str, limit: NonZeroUsize) -> Result<Vec<String>, FsError>;
}
```

后端：s3（endpoint/region/path-style 可配 → AWS/R2/MinIO/Supabase Storage）、oss（阿里云原生，OpenDAL `services-oss`，0015）、local-fs、memory。厂商特殊语义超出后端能力时允许自实现 trait。**presign 是远端后端（s3/oss）独有能力**：memory/local-fs 的 `capabilities()` 返回 `presign_* = false` 且对应方法返回结构化 `unsupported`——**不得返回 `file://` 伪装的 presign URL**（会暴露宿主文件系统路径并绕过内容访问边界）。

四后端共享同一逻辑 key 契约（0015 起经 typed `ObjectLocator` 表达 Managed/Borrowed 所有权）：key 是无前导 `/` 的相对路径，拒绝空段、`.`、`..`、NUL；`list(prefix)` 返回去除后端配置前缀后的逻辑 key。local-fs 还必须拒绝沿符号链接逃出内容根目录，不得把宿主绝对路径泄露到返回值。

`ByteStream` / `ObjectInfoStream` 是 `Send + 'static` 的 owned stream；调用方不需要在消费期间借用 adapter。`get` / `list` 只是显式携带上限的 convenience 聚合 API，超过上限返回 `quota_exceeded`。孤儿 GC 必须直接消费 `list_stream` 并分批查询引用，禁止调用 `list` 收集整个 bucket。

**写一致性（external 内容，服务端路径）**：**hash 先行，直写终态 key**——先计算内容 sha256，取得有界 object lease，再把字节写入内容寻址终态 key（`content/<sha256>`，对象级原子 put，重复写幂等），然后在**单个 DB 事务**内提交 revision 行（含 content_key 指向终态 key）+ op log 行 + 幂等键占位；自治事务提交后尽力释放 lease，宿主事务中的 lease 随宿主提交并自然过期。DB 提交失败时对象成为受 lease/grace 保护的孤儿，由孤儿 sweeper（P2）回收；不存在「committed revision 指向暂态 key 被移走」的窗口。浏览器直传的 staging 流程（presign PUT 到 staging key → 客户端直传 → 回调校验并转 committed）归 P2，以显式幂等的状态转换实现（§14）。

**幂等与审计的原子性规则**：写 adapter 方法必须在**同一个 DB 事务**内完成——幂等指纹检查（同键同指纹→返回首次结果；同键不同指纹→`idempotency_conflict`）→ 数据变更（树/revision）→ op log 写入。core 不在操作完成后单独补写日志，避免「数据已改但日志缺失」的崩溃窗口。

L1 的 path-based file write/adopt 使用 core 生成且调用方不可伪造的语义指纹（workspace + path + revision request），因此首次调用走 `create_node`、重试因节点已存在改走 `write_content` 时仍视为同一请求；adapter 自身的低层指纹继续覆盖直接 port 调用。

同一 workspace 的树结构变更必须串行化：SQLite 自治写使用 `BEGIN IMMEDIATE`，PG 使用 transaction advisory lock。该锁覆盖 parent/kind/workspace 校验与 create/move/delete/restore 的实际更新，避免递归删除的 CTE 快照与并发创建交错后留下存活孤儿；revision CAS 仍可按节点并发。

`max_nodes_per_workspace` 统计该 workspace 在 `nodes` 表中的全部持久节点（包括软删除 tombstone），因此删除不会成为绕过元数据增长上限的手段。每次 create 在上述 tree lock 内、幂等重放检查之后执行 `COUNT(*)`；达到上限返回 `quota_exceeded`，staging/upload 内部创建也携带同一个上限。

**inline 阈值**默认 64KB 可配；文本优先 inline（grep 可下推），二进制一律 external。

## 8. 三层 API

### L0 op 原语（`holtfs_core::ops`）
与 DbAdapter 语义操作对应 + 组合逻辑（staging upload/finalize、孤儿 GC、op log 追加）。错误即结构化 `FsError { code, message, hint, path, constraint, retryable }`。面向需要精细控制的高级用户与自定义上层。

### L1 语义接口（`holtfs_core::fs`，主力 API）

```rust
impl WorkspaceFs {
    async fn read(&self, path: &WorkspacePath) -> Result<FileContent, FsError>;
    async fn read_url(&self, path: &WorkspacePath, ttl: Duration) -> Result<String, FsError>;
    async fn write(&self, path: &WorkspacePath, content: Bytes, opts: WriteOpts) -> Result<Node, FsError>;
    async fn edit(&self, path: &WorkspacePath, old: &str, new: &str, opts: WriteOpts) -> Result<Node, FsError>;
    async fn mkdir(&self, path: &WorkspacePath, parents: bool) -> Result<Node, FsError>;
    async fn r#move(&self, src: &WorkspacePath, dst: &WorkspacePath) -> Result<Node, FsError>;
    async fn remove(&self, path: &WorkspacePath, recursive: bool) -> Result<u64, FsError>;
    async fn restore(&self, path: &WorkspacePath) -> Result<(), FsError>;
    async fn list(&self, path: &WorkspacePath) -> Result<Vec<NodeEntry>, FsError>;
    async fn find(&self, path: &WorkspacePath, glob: &str) -> Result<Vec<NodeEntry>, FsError>;
    async fn grep(&self, path: &WorkspacePath, pattern: &str, ignore_case: bool) -> Result<Vec<GrepHit>, FsError>;
    async fn stat(&self, path: &WorkspacePath) -> Result<NodeStat, FsError>;
    async fn log(&self, path: Option<&WorkspacePath>, last: u32) -> Result<Vec<OpEntry>, FsError>;
    async fn undo(&self, path: &WorkspacePath, to_revision: Uuid) -> Result<Revision, FsError>;
    async fn stage(&self, ttl: Duration, idempotency_key: Option<&str>)
                   -> Result<StagingSession, FsError>;   // 持久多步写 → commit()/abort()
    async fn request_upload(&self, path: &WorkspacePath, sha256: &str, size: u64,
                            mime: &str, ttl: Duration, opts: WriteOpts)
                            -> Result<UploadTicket, FsError>;
    async fn finalize_upload(&self, upload: Uuid) -> Result<Node, FsError>;
    async fn adopt(&self, path: &WorkspacePath, key: &str, mode: AdoptMode,
                   opts: WriteOpts) -> Result<Node, FsError>;
    async fn gc_orphans(&self, options: GcOptions) -> Result<GcReport, FsError>;

    /// 加入宿主事务：ScopedFs 方法签名与 WorkspaceFs 一致，但所有 op 落在宿主事务里。
    /// 宿主传解引用后的方言连接（`&mut *tx`）。
    fn with_tx<'t>(&self, tx: &'t mut (dyn Any + Send)) -> ScopedFs<'t>;
}

impl StagingSession {
    async fn write(&self, path: &WorkspacePath, content: Bytes, opts: WriteOpts) -> Result<StagedOpRecord, FsError>;
    async fn edit(&self, path: &WorkspacePath, old: &str, new: &str, opts: WriteOpts) -> Result<StagedOpRecord, FsError>;
    async fn mkdir(&self, path: &WorkspacePath, parents: bool) -> Result<StagedOpRecord, FsError>;
    async fn r#move(&self, src: &WorkspacePath, dst: &WorkspacePath) -> Result<StagedOpRecord, FsError>;
    async fn remove(&self, path: &WorkspacePath, recursive: bool) -> Result<StagedOpRecord, FsError>;
    async fn restore(&self, path: &WorkspacePath) -> Result<StagedOpRecord, FsError>;
    async fn commit(&self) -> Result<StagedCommit, FsError>;
    async fn abort(&self) -> Result<(), FsError>;
}
```

`WriteOpts { base_revision_id: Option<Uuid>, mime_type: Option<String>, idempotency_key: Option<String> }`；actor 在构造 `WorkspaceFs` 时绑定。
`NodeStat` 对文件同时返回当前 revision id、size、MIME、`integrity_status` 与 `content_ownership`，使调用方能区分 adopt 的 `verified|declared` 与 `borrowed`；目录的 revision/provenance 字段为 `None`。

`ScopedFs` 是「同事务域」（§1 差异化第 1 条）在单 op API 上的门面：`dyn Any` 是 adapter 层的实现细节，**不上浮到 L1/L2 用户面**。它覆盖 read/`read_url`/write/edit/mkdir/move/remove/restore/list/find/grep/stat/log/undo（`read_url` 经 `DbReadCtx` 解析节点后向 storage 取 presign，不延长宿主写事务）；staging、浏览器上传、adopt 与 GC 是跨多个 DB/object-store 步骤的持久协调器，只由 `WorkspaceFs` 提供，不持有或跨 await 延长宿主事务。对象字节本身不在 DB 事务内（见 [ADR-0007](../../docs/adr/0007-db-authority-external-bytes.md)）。

### L2 shell（`holtfs-shell`，「抽象命令层」本体）

- **命令注册表（day 1 内建）**：所有内置命令经由统一的 `CommandRegistry` 注册与分发，不硬编码 switch——registry 抽象从第一天就是架构的一部分；`register_command(name, impl)` 自定义注册接口预留（v1.1 开放给 host，例如宿主 agent 注册领域命令映射自家工具）。
- 命令子集：`ls cat stat tree find grep echo(> >>) mv rm mkdir cp url log undo restore head tail wc`；flags 取常用子集（`ls -l/-R`、`grep -r/-n/-i`、`find -name/-type`）。
- **语义与 Unix 对齐但受限**：写只经 `>`（整体覆写）/`>>`（append，inline 限定）；无部分写；`rm` 即软删除。
- 管道：内存流式连接；**下推规则**：`grep pattern path` 单命令整条下推为 SQL；含管道的序列第一段下推、后续内存处理。
- 输出：与 coreutils 对齐（`ls -l` 列格式、`grep -n` 前缀）；**stderr 通道输出单行 JSON 结构化错误**（`{"code":"not_found","hint":"...","path":"..."}`），agent 可机器解析自纠正——TigerFS 的错误只到 errno，这是差异化要点。
- **有界结果必须显式失败**：`find` / `grep` 超过配置上限时返回 `quota_exceeded` 结构化错误，**不返回截断结果**。一个可机器解析的通道，其价值建立在「解析结果为真」之上；静默截断会让 agent 从一次成功响应里得出「匹配就这些」的假结论。契约与决策见 [`0009-agent-output-integrity-design`](./0009-agent-output-integrity-design.md)（§4.2 INV-2、D1），同族的元数据完整性（INV-1）与退化参数拒绝（INV-3）同处该 spec。
- 解析器**复用 `brush-parser`**（MIT）只做解析、自研受限执行器（对不支持的 AST 节点显式拒绝并产出结构化错误），不再自研词法——[ADR-0004](../../docs/adr/0004-shell-layer-reuse-strategy.md)（`Accepted`）。Node 侧以 just-bash `IFileSystem` 为主要集成面，并另提供 `Client.exec()` 经 FFI 调用同一套 Rust L2（跨 SDK parity）；两套 shell 行为允许漂移，golden 对齐 defer 到附录 A。
- **SKILL.md** 延后至 v1.1（见附录 A）；v1 期 agent 集成方自行编写 prompt 约定。

三层 API 在 Rust/Node/Python/Go 四个 SDK 中全部暴露（shell 以 `fs.shell.exec("ls -la /notes")` 形式；Node 侧仍按上条实现 `IFileSystem`）。

## 9. Agent 宿主集成（参考形态）

宿主集成有两种参考形态（集成代码在宿主仓库侧，不属于本项目）：
- **语义工具映射**：将 L1 命令映射为宿主 agent 的一组结构化工具（list/read/write/edit/grep…），适合对 agent 自由度收紧的场景
- **shell 直通**：注册单个 shell 工具传入 shell 字符串（`workspace_shell("ls -la /notes")`），适合追求组合表达力的场景

宿主的 actor/session/turn 身份通过 `OpCtx` 传入 op log。本项目只保证 Rust crate 的 API 稳定；agent 面向的 prompt 约定在 v1.1 以 SKILL.md 解决（附录 A）。

## 10. CLI、配置与 DX

**单二进制 `holtfs`**（cargo-dist 预编译发布）：
- `holtfs migrate up|status --db postgres://... [--dry-run]`（实现来自 holtfs-schema crate，见 §5.4）
- `holtfs doctor --db ... --storage s3 --s3-endpoint ... --s3-bucket ...`：DB 连通/PG 版本/schema conformance 与 drift/trgm/越界表权限/storage 读写复制列举删除/presign 真 HTTP/孤儿对象 dry scan（见 §5.5）
- `holtfs demo`：sqlite + memory storage 零依赖演示
- `holtfs sh --db ... --storage ... --workspace <id>`：人用交互 shell（rustyline，tab 补全），agent 视角调试；与 `CommandRegistry`/执行器一起归 P3，P2 不提供占位子命令

**配置**：统一 `FsConfig { db, storage, inline_threshold, limits }`。代码侧直接用 builder；CLI 侧按 YAML → `HOLTFS_*` env（含 `HOLTFS_DATABASE_URL`、`HOLTFS_S3_*`）→ flag 合并，后层覆盖前层。`Limits` 集中承载 max file/nodes/search/output、operation/grep timeout、staging/upload TTL、orphan grace 与 GC batch；所有值在打开 facade 前验证非零，且 `orphan_grace > operation_timeout`。Debug 与配置错误不回显 DB password / S3 secret。

facade 的稳定装配入口为 `open(config, workspace, actor) -> WorkspaceFs`；它只读检查 schema v2 后按 URL 方言与 storage kind 构造 adapter。需要便捷 provision 的调用方显式使用 migrate feature 下的 `open_with_migration(config, workspace, actor)`。

**DB 权限最小化**（§2 硬约束 6 的直接红利）：managed layout 下 HoltFS 承诺只读写自己的 schema，宿主可授予**仅该 schema 权限**的 DB 角色；bound layout 下同一条承诺以列粒度成立——角色只对 bound 表的**映射列**有 `SELECT/INSERT/UPDATE`，业务扩展列零授权（column-level GRANT，见 ADR-0011 §Decision 3 越权硬门禁与 §Decision 6 承接）。两种模式都把「让 agent 碰生产库」从信任问题降级为权限问题——即便 L2 shell 被 prompt injection 攻破，可触及的边界也止于 workspace 文件树的映射字段。安全模型文档必须给出两种模式的角色 SQL 模板；`holtfs doctor` 在 PostgreSQL 上检出超额表/列权限，SQLite 依赖文件级隔离（无等价角色探测）。

**文档**：仓库内版本化文档（quickstart、三层 API、shell 命令、安全模型、SDK/发布指南与 ADR 集）是 0.1 的发布源；静态站与公共 package registry 上线是 release-channel 运维动作，不作为代码实现完成的前提，也不得在渠道真正可用前写成已发布。

## 11. 测试与发布

- **Adapter 契约测试**：同一套行为测试套件参数化跑遍 db{sqlite, pg(testcontainers)} × storage{memory, local, s3(MinIO)} 组合
- core/shell 单测（memory 后端，零依赖 CI）
- SDK parity tests：同一组 `open → mkdir → write/read → structured error → shell exec → close` 行为用例跑 Rust/Node/Python/Go；Go 额外跑 `go test -race`、取消/并发 close/handle 泄漏测试
- 发布流水线：GitHub Actions 构建 CLI tarball、napi npm package、maturin abi3 wheels/sdist、带 native staticlib 的 Go glibc/musl archives；release 附 SHA-256、SPDX SBOM、license inventory 与 provenance。生成 Go binding 后必须零 diff。公共 registry/Pages 发布必须在对应 channel 实际配置后单独启用，0.1 不虚构可用性。

## 12. 分期实施

| 期 | 内容 | 产出 |
|---|---|---|
| P0 ✅ | spec + ADR 冻结（树模型/revision 链/三层 API/错误体系/写一致性/schema 契约 `specs/schema/0001-contract.md`）；技术验证：object_store presign、sqlx 双方言、PG15 `NULLS NOT DISTINCT`、SQLite 唯一索引模拟、**brush-parser AST 拒绝量级、just-bash IFileSystem conformance（§14，阻塞 ADR-0004）**；仓库卫生：`CLAUDE.md`（构建/测试命令）、`CHANGELOG.md`（keep-a-changelog + semver）骨架 | docs/adr/* + CLAUDE.md + CHANGELOG.md |
| P1 ✅ | core + db(sqlite+pg) + storage(memory/local/最小 s3) + L0/L1 + op log + 六组合契约测试套件 | 可跑通的 Rust API |
| P2 ✅ | schema v2 + staging/finalize/孤儿 GC + **浏览器直传三步流程 + 存量对象 adopt（§14，均阻塞 ADR-0002）** + facade/config + CLI migrate/doctor/demo | 可运维的 Rust API + 单二进制基础 |
| P3 ✅ | shell L2（含命令注册表）+ 错误 JSON + `holtfs sh` + shell demo 场景 | shell 可用 |
| P4 ✅ | sdk-node + sdk-python + **sdk-golang（§4.1：先竖切 gate，再扩全 API）** + 可验证发布制品 + SDK/安全文档；实施/验证 SSOT 为 0007/0008 | OSS 首发 |
| P5 | agent 宿主参考集成（宿主仓库侧）、savepoint/会话 undo ✅（0013）、SKILL.md、安全策略体系（附录 A）、HTTP server 评估 ✅（spike 已决，见 docs/research） | v1.1 |
| P6 | `DbLayout`（managed/bound，ADR-0011 + 0014）✅、能力档位 `revision_chain: full \| current_only` ✅（ADR-0012；0019 设计 + 0022 实施）、宿主接管工具链（0021）✅、原生 OSS adapter 与 typed object locator ✅（0015 设计 + 0023 实施；真实凭证 smoke 随 CI secrets 首跑收口）、integration APIs（ID 反查/历史与递归分页/mutation receipt/结构 op CAS 前置/staging session view） | v1.2 |

## 13. 验证方式

1. `make test` 跑 SQLite + memory/local 零依赖快测
2. `make test-contract` 经 PostgreSQL 17 + MinIO testcontainers 跑六组合契约矩阵
3. `holtfs doctor` 对真实 Supabase + R2 通过
4. 端到端：`holtfs sh` 与 SDK 双通道完成「mkdir→write→grep→mv→rm→restore→undo」全流程
5. `sdk-golang` 在 Linux x86-64 glibc/musl 双矩阵通过 `go test -race`；musl 静态产物可在 `scratch` 运行，取消与并发 `Close()` 后无 goroutine/handle 泄漏
6. Node just-bash adapter 与 Python asyncio SDK 跑同一 parity fixture；取消、并发 close、owned bytes 与错误六字段在各自 runtime 下无泄漏
7. 宿主侧 demo agent 用 shell 工具完成一次真实任务（读 workspace 上下文 → 产出文件 → 可被 grep 检索）

## 14. 开放问题

- **浏览器直传上传流程（P2 已实现）**：申请时把声明 sha256/size/mime 与 `staging/<workspace>/<upload-id>` 授权写入 `upload_requests`，返回 presigned PUT；finalize 流式重算 hash/size、server-side copy 到 `content/<sha256>`，再原子提交 revision/result，最后幂等清理 staging key。pending row 与 object lease 把在途对象排除在 GC 外。
- **存量对象 adopt（P2 已实现）**：按 key 登记 borrowed external revision，不搬字节并永不由 HoltFS GC；`Verify` 流式计算 hash/size，`Declare` 用 HEAD 校验 size 且显式标记 `integrity=declared`。`content/` / `staging/` 为 managed 保留前缀，禁止 adopt，避免所有权歧义。
- SDK 的第三层事务语义在真实宿主上的体感：staging 可补偿两步提交（§7）在 P4 落地后回访，确认 saga 模式对 Node/Python/Go 用户是否够用，或需要在 SDK 侧补一层 helper（不得违反 §2 硬约束 6）
- ~~shell 层复用策略~~：两个 spike 已通过，结论已由 [ADR-0004](../../docs/adr/0004-shell-layer-reuse-strategy.md) 以 `Accepted` 状态固化（Rust 侧 `brush-parser`，Node 侧 just-bash `IFileSystem`）。
- ~~VFS 接口标准化站位~~：P4 已完成 [`spike-platformatic-vfs-provider`](../../docs/research/spike-platformatic-vfs-provider.md)。结论是 v1 实现 just-bash async `IFileSystem`，不实现要求 sync/fd/随机写的 `@platformatic/vfs` provider；保留上游出现 async-only 子契约后的重新评估 seam。
- `holtfs.workspaces` 便利表是否默认启用（或纯外部管理 workspace_id）
- GitHub org 命名空间：npm scope 用 `@holtfs`（npm 上 `holtfs` 未验证，holt 已验证可用；发布前确认）
- BYO-schema 用户的契约验证体验：`doctor` 在 P2 落地后回访，确认 conformance 报告是否足以支撑自行 provision

## 附录 A. 后续设计考虑（已记录，暂不做）

以下来自 just-bash / TigerFS 调研的可借鉴设计，v1 不实现，在此留档备查：

**安全策略体系**（just-bash THREAT_MODEL.md 模式）
- `THREAT_MODEL.md`：威胁行为者（不可信脚本/恶意数据/被攻陷的协作 agent）、信任边界图、攻击面清单——仍留 v1.1；其中 agent 侧的通道分离已由 [`docs/agent-trust-boundary.md`](../../docs/agent-trust-boundary.md) 先行交付
- ~~agent 面向错误脱敏~~（已落地：结构化错误不含连接串/bucket/SQL 原文，完整 cause 只进服务端日志）
- ~~文件名 flag 注入防护~~（已落地：shell 层对文件参数统一 `--` 分隔；文件名本身的控制字符注入由 [`0009`](./0009-agent-output-integrity-design.md) INV-1 提前到 v1 解决，理由见该 spec D6）
- ~~ReDoS 防护~~（不适用：grep 是子串匹配语义，无正则）

**skill 文件**（TigerFS skills/ 模式）
- skills/holtfs/ 模块化布局：SKILL.md（入口+决策表）/ commands.md（shell 子集参考）/ errors.md（错误 JSON schema+自纠正提示）/ recipes.md（场景食谱：存上下文、产出 artifact、staging 提交、undo）
- frontmatter（name/description）供 agent 自动发现

**L1 读 API 细化**（just-bash fs/interface.ts 模式）
- `read_text(path) -> String`（校验 UTF-8）/ `read_bytes(path) -> Bytes` 类型层分离，消灭「二进制当文本」bug 类
- Node/列表项永不携带正文（lazy 内容）：list/stat 只返回元数据，内容 read 时才取——external 大文件的生死线

**Shell-specific limits extension**（just-bash limits.ts 模式）
- P2 由单一 `Limits` 收编文件、节点、检索、输出、超时与 lifecycle 限额；P3 shell 已在同一结构补充 max_source_bytes / max_pipe_stages / max_command_count，没有平行配置体系

**shell 写模式**（just-bash OverlayFs/CLI 模式）
- readonly | staging | direct 三模式；`holtfs sh` 默认只读，`--staging` 时写入进 staging session、退出时 commit/abort——「安全试脚本」成为 staging 概念的免费副产品

**测试增强**（just-bash comparison-tests / tigerfs-stress 模式）
- golden 对比测试：对 GNU coreutils 录制支持子集的输出 fixture，防输出格式漂移
- 确定性 PRNG 压测 runner：随机 op 序列（种子可复现）+ 树不变量/undo 一致性校验 + 失败 dump

**move/copy 环检测**（just-bash fs/identity.ts 模式）
- 节点 UUID 天然稳定身份，L1 move/copy 增加祖先链环检测（目标不得位于源子树内）+ 契约测试用例

## 附录 B. 参考项目与致谢

HoltFS 的设计站在这些项目的肩膀上。列出既是致敬，也是后续设计演进的参考档案。

**直接启发**

- **[TigerFS](https://github.com/timescale/tigerfs)**（Timescale/Tiger Data，MIT）——把 PostgreSQL 挂载为文件系统的先行者，证明了「表=目录、行=文件」对 agent 的可行性。其 dot-path 查询下推（`.by/.filter/.order` 编译为单条 SQL）、savepoint/undo 的事务化实现、operation log 的审计设计、以及「给 agent 而不是给人做 DB-as-FS」的定位论证，直接影响了我们的查询下推与 op log 设计。我们没有采用其「通用表挂载」的重抽象，并以 revision 链替代其 TimescaleDB 依赖的 history 方案。
- **[just-bash](https://github.com/vercel-labs/just-bash)**（Vercel Labs，Apache-2.0）——纯 TypeScript 的 bash 解释器 + 可插拔虚拟文件系统，官方论证了「LLM 原生流利 Unix 命令」这一本项目赖以成立的判断。其 `IFileSystem` 的 `readFile`/`readFileBytes` 类型层分离、`LazyFileEntry` 惰性内容、集中式 `ExecutionLimits`、`THREAT_MODEL.md` 的威胁建模框架、OverlayFs 只读默认 + 写时 overlay、命令注册表、以及对 GNU coreutils 的 golden 对比测试，分别进入了我们的 Day-1 设计与附录 A 备选清单。
- **[AgentFS](https://github.com/tursodatabase/agentfs)**（Turso）——把 agent 的一切状态（文件、KV、tool-call 审计）收进单个 SQLite 文件，COW overlay 沙箱 + `agentfs diff`/`timeline` 的审计 UX 是标杆。它管 agent 自身状态，我们管业务 workspace，互补不竞争。

**思想渊源**

- **[JuiceFS](https://github.com/juicedata/juicefs)**——「元数据引擎在 DB、字节在对象存储」分层架构的生产级验证者；我们的「对象存储经 DB 索引入树」与其元数据/数据分离同构。
- **[Mountpoint-s3](https://github.com/awslabs/mountpoint-s3)**（AWS）——「fail early and explicitly」：明确拒绝后端支撑不了的 POSIX 语义，而不是假装支持。我们的受限写 op 集（禁部分写）遵循同一哲学。
- **[osquery](https://github.com/osquery/osquery) / [Steampipe](https://github.com/turbot/steampipe) / [DuckDB](https://github.com/duckdb/duckdb)**——证明了「一个统一查询接口覆盖异构资源」的巨大价值；它们选了 SQL 作为统一接口，我们基于 LLM 训练分布选了 shell+FS。
- **Plan 9**——「everything is a file」与 per-process 私有命名空间的源头：命名空间的统一比操作集合的统一更有杠杆。

**平台方案（竞争关系，必须持续跟踪）**——格局重校准与完整能力矩阵见 [`docs/research/survey-agent-workspace-landscape-2026-08.md`](../../docs/research/survey-agent-workspace-landscape-2026-08.md)。

- **[`@cloudflare/computer`](https://github.com/cloudflare/computer)**（Cloudflare，MIT，2026-08 preview）——**与本项目思路最接近的方案**：权威状态是 Durable Object 里的 SQLite，`workspace.fs` 提供 `readFile/writeFile/mkdir/readdir/rm/grep`，shell 层直接复用 just-bash，操作 gated/audited/observed，并打包了现成的 AI SDK tools 与 git client。它证明了「文件树在数据库里、数据库是真相源」这条路线的正确性。区别在于其 SQLite 是 DO 私有的（10GB/实例、跨实例查询需 fan-out、与业务表无共同事务域）、R2 挂载只读、绑定 Workers 平台与 TypeScript。**它拿走了本品类的 mindshare，我们不与之争 shell 层，只守三条结构性差异化（§1）。**
- **[Amazon S3 Files](https://aws.amazon.com/blogs/aws/launching-s3-files-making-s3-buckets-accessible-as-file-systems/)**（AWS，2026-04 GA）——EFS 撑底的 S3 文件视图，官方文案直接点名 agentic AI 共享 workspace。给的是真 NFS 全语义与多 TB/s 吞吐，我们在这些维度不竞争；其约束是文件↔对象同步为分钟级最终一致（无事务边界）、一致性只到 NFS close-to-open（无 CAS）、权限靠 POSIX UID/GID + IAM（无行级多租户）、必须从 VPC 内的 AWS compute 挂载。
- **[Vercel Sandbox 持久化 + Drives](https://vercel.com/docs/sandbox/concepts/drives)**——沙箱默认自动快照，Drives 是生命周期独立于沙箱的可挂载存储（官方用例明确包含 agent workspace），但目前单读单写、绑定平台、仍需沙箱 compute。

**同时代的 agent 基础设施**（跟踪用，非直接参考）
- **[tarbox](https://github.com/VikingMew/tarbox)**（Rust）——PG-backed FUSE 文件系统 for AI agents，分层存储 + BLAKE3 内容寻址 + 审计日志 + 多租户 + K8s CSI。与我们架构重叠面较大，但走 FUSE/完整 POSIX 路线；项目尚早期。
- **[cryptopatrick/agentfs](https://github.com/cryptopatrick/agentfs)**（Rust）——多后端（SQLite/PG/MySQL）的 POSIX-like 库形态 + tool-call 审计，**形态上与我们最接近**，项目尚早期。注意「AgentFS」这个名字已被它与 Turso 的同名项目共用，引用时必须带 org 前缀。
- **[E2B](https://github.com/e2b-dev/E2B) / [Daytona](https://github.com/daytonaio/daytona) / [Modal Sandbox](https://modal.com/)**——agent 沙箱运行时，与 holtfs 正交可组合。
- **[deepagents](https://github.com/langchain-ai/deepagents)**（LangChain）——虚拟 FS 做 context offloading 的验证。

*致谢：感谢上述项目的作者与维护者。开源社区的先行探索让「agent 时代的文件系统」从狂想变成可工程的命题。*
