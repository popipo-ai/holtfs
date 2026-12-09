# ADR-0013: PostgreSQL 静态函数内核与零 FFI 薄客户端架构

**Status:** Accepted
**Date:** 2026-12-09

承接 [ADR-0001](0001-library-not-mount.md)、[ADR-0007](0007-db-authority-external-bytes.md)、[ADR-0008](0008-schema-contract-migration-ownership.md)、[ADR-0011](0011-file-graph-closure-and-fail-closed-gates.md) 与 [ADR-0012](0012-capability-profiles-not-migration-tools.md)。技术取证见 [`docs/research/spike-pg-kernel-emitter.md`](../research/spike-pg-kernel-emitter.md)（PG 17.12 + Supabase `pg_tle 1.4.0` 实测 `GO-with-amendments`）；详细设计见 [`specs/feat/0024-pg-kernel-emitter-design.md`](../../specs/feat/0024-pg-kernel-emitter-design.md)。

## Context

当前 HoltFS 以「Rust FFI 厚运行时（自持 `sqlx` 连接池）+ 三语言原生绑定」交付，随着 P0–P8 落地，四组结构性张力同时暴露：

1. **核心护城河与主流目标语言错位**：HoltFS 第一护城河是「workspace 文件树变更与宿主业务表在同一个数据库事务中提交」（[ADR-0001](0001-library-not-mount.md) / [`spike-external-transaction-handle`](../research/spike-external-transaction-handle.md)）。但因为 Go/Node/Python SDK 经 FFI 持有独立的 Rust `sqlx` 连接池，跨不过 PostgreSQL 的单连接事务边界，**同事务能力仅对 Rust `sqlx` 进程内宿主成立**；而绝大多数 AI SaaS 后端使用 TypeScript、Python 或 Go。
2. **原生二进制分发成本高且覆盖面窄**：当前 CI 为维护 `uniffi-bindgen-go` / `zigbuild` / `maturin` / `manylinux` / `musllinux` 仅覆盖 Linux x86-64，缺少 macOS Apple Silicon（主力本地开发机）与 Linux arm64（主流云端），Go 强依赖 `CGO_ENABLED=1`，且无法进入 Edge / Serverless 运行时；单次打包流水线耗时 90–120 分钟。
3. **生态分发渠道受限**：Supabase（`database.dev` / `pg_tle`）、Neon、RDS 等托管 PostgreSQL 禁止用户加载第三方 `.so`（`pgrx` 无法上架），仅接受纯 SQL / 受信任语言扩展；而 Pigsty（`pgext.cloud`）同时支持纯 SQL 扩展一键安装。
4. **`managed` + `bound`（`full` / `current_only`）不可在多语言手写复制**：手写四份等价的并发事务状态机（树锁、幂等指纹、CAS、staging、两态回执、安全门禁）必然产生语义与安全边界漂移。

另一方面，[`crates/db/src/postgres/plan.rs`](../../crates/db/src/postgres/plan.rs) 已经具备从 `ContractDescriptor` + `ValidatedLayout` 确定性编译全部静态 SQL 的能力。Step 1 Spike 证实：将这些静态 SQL 进一步编译为安装在 `holtfs` managed schema 内的 PL/pgSQL 函数，不仅在真实 PG 17.12 上将单次 `write_content` P50 延迟从 `2.860 ms` 降至 `0.598 ms`（约 **4.8×** 提速，单 RTT），而且 `SECURITY INVOKER` + 列级 `GRANT`、`pg_tle 1.4.0` 非 superuser 安装、Python `psycopg` 零 FFI 同事务提交全部成立。

不决策的后果：项目将继续在沉重的跨平台 FFI 矩阵上消耗工程带宽，却始终无法向 TypeScript / Python / Go 用户交付「同事务提交」与零门槛安装体验，也无法承接端到端 Agent Bash 工具生态的轻量化演进。

## Decision

1. **引入 PostgreSQL 静态函数内核作为多语言与扩展形态的权威 DB 执行面**：
   - Rust 控制面（`PgKernelEmitter`，基于既有 `ContractDescriptor` + `ValidatedLayout`）将 `managed`、`bound-full`、`bound-current_only` 三种布局臂确定性编译为安装在可配 managed schema（默认 `holtfs`）内的静态 PL/pgSQL 函数集（`holtfs.op_*` + `holtfs.capabilities()`）。
   - 函数体必须 100% 静态 SQL：**禁止任何 `EXECUTE`、禁止 `format()` 拼 SQL、禁止 `SELECT *` / `RETURNING *`**，所有表名、列名、schema 名与函数自调用在编译期经 `quote_pg_ident` 全限定并由静态扫描门禁强制检查。

2. **安全红线零降级（红线 4 / 7 / 9 不变）**：
   - 每个内核函数必须声明 `SECURITY INVOKER` 与 `SET search_path = ''`，**严禁使用 `SECURITY DEFINER`**。
   - 函数安装、升级与版本记账属于 `holtfs migrate up`（operator/migration 角色）；runtime 角色仅持有 `EXECUTE ON FUNCTION`、协调表最小 DML、`holtfs.control` 只读权限以及 bound 表的**列级 `GRANT` manifest**，永不执行 DDL。
   - bound 表未映射业务列零授权与 `check_bound_open_gates` fail-closed 门禁（[ADR-0011](0011-file-graph-closure-and-fail-closed-gates.md)）全部保留；`holtfs.control` 追加记录 `kernel_version` 与 `kernel_sql_sha256`，runtime open 只读核对，`holtfs doctor` 校验函数漂移。

3. **DB 内外职责严格分层（承接 ADR-0007）**：
   - PG 函数内核**只承载纯数据库内状态机**（树读写、revision/CAS、幂等、`op_log`、staging、upload 元数据状态机、object lease、GC 引用扫描、`find`/`grep`、savepoint/undo、`capabilities`），**永不发起外部网络请求**，也不把对象字节拉入 DB 事务。
   - 外部对象存储（S3 / 阿里云 OSS / Supabase Storage）、`Managed | Borrowed` locator 防线、L2 虚拟 Bash（含宿主自定义命令扩展）以及主流 Agent 框架 Tool 封装留在宿主应用进程侧。

4. **多语言 SDK 演进为零 FFI 纯原生薄客户端，释放全语言同事务能力**：
   - Go / TypeScript / Python 侧以无 FFI、无 CGO 的纯语言薄客户端调用 `holtfs.op_*`，直接接受宿主自有的原生 PG 连接或事务句柄（`pgx.Tx` / `*sql.Tx` / `pg.PoolClient` / `Drizzle` / `asyncpg.Connection` 等），使「业务表与文件树同事务提交」覆盖全部主流语言。
   - 内核通过稳定自定义 `SQLSTATE`（`P0xxx`）+ 脱敏 6 字段 `FsError` JSON `DETAIL` 抛出错误；薄客户端在单次调用外包裹 `SAVEPOINT` / `ROLLBACK TO SAVEPOINT` 保护外层宿主业务事务不被单次拒绝错误毒死（详细协议见 `0024` §5）。

5. **混部单一事实源（SSOT）**：
   - Rust `PostgresAdapter` 与 PG 函数内核共存或混部期间，必须共享完全一致的：advisory lock key 与作用域（`tree:{workspace_id}` 与 workspace 级 `{workspace_id}:{idempotency_key}`）、canonical JSON 请求语义指纹、staging 内层幂等键（`staging:{session}:{op}`）、`ErrorCode → SQLSTATE` 映射表、UUIDv7 / 时间戳约定与路径/名称校验规则。上述规则由 Rust 侧单一事实源生成并由并发与契约一致性测试钉死。

6. **双渠道纯 SQL 扩展分发与显式 SQLite 边界**：
   - `managed` 内核不依赖任何 C 扩展与可选 `pg_trgm`（`grep` 使用内置 `strpos` + `LOWER()`），同时产出面向 **Supabase `database.dev`（`pg_tle`）** 与 **Pigsty `pgext`**（`trusted = true` 纯 SQL 扩展）的安装包；`pg_tle` 包必须附带最小权限 runtime 角色与 GRANT 的 post-install 模板。
   - SQLite 不支持 PL/pgSQL，不在本函数内核覆盖范围内。既有 Rust `SqliteAdapter` 继续服务于 `holtfs demo`、零依赖单元/核心契约测试与 CLI 本地模式；PG 函数内核与零 FFI 薄客户端明确声明为 **PostgreSQL-first**。

7. **渐进替换与 FFI 退场门禁**：
   - 既有 Rust `PostgresAdapter` 与 FFI SDK（`sdk-ffi` / `sdk-node` / `sdk-python` / cgo `sdk-golang`）在过渡期保持完整可用与向后兼容。
   - 仅当：(a) 基于 PG 函数内核的 Rust `PgRpcAdapter` 通过既有全部 PG 三臂契约矩阵、双连接并发测试与 `layout_gates`；(b) 零 FFI 纯语言薄 SDK 完成跨语言 parity 与端到端验证后，才另行决策是否归档退役 FFI 桥接 crate。

## Consequences

### Benefits

- **核心护城河全语言兑现**：Go、TypeScript、Python 宿主均可零改造复用自有 DB 连接与事务句柄实现业务表 + 文件树原子提交，不再受限于 Rust `sqlx`。
- **显著的延迟收益**：一次写操作从 6–8 次网络 RTT 收敛为 1 次函数调用（本地 PG 17 实测 P50 0.598 ms vs 2.860 ms，跨 AZ/云端收益更显著）。
- **彻底解耦平台与分发阻力**：薄 SDK 纯源码分发，天然覆盖 macOS arm64、Linux arm64/x64、Windows、Go `CGO_ENABLED=0` 与 Edge/Serverless；同时打开 Supabase `database.dev` 与 Pigsty `pgext` 两大 PostgreSQL 分发渠道。
- **对象存储接入更轻量**：宿主可直接注入本语言成熟官方 S3/OSS/Supabase Storage 客户端与 STS/OIDC 刷新链，不再被 FFI 配置扁平化束缚。
- **安全模型完整延续**：`managed` 与 `bound` 继续同源编译，列级 `GRANT`、`SECURITY INVOKER`、错误脱敏与 fail-closed 门禁一毫米不退让。

### Costs / Risks

- **生成器与模板复杂度上升**：完整 ~20 个 op 生成的 PL/pgSQL 预计 150–250 KB，必须做模块化分层、函数级 golden 快照与静态安全扫描，避免演变成不可评审的巨型字符串模板。
- **混部一致性风险**：过渡期若 advisory lock key、语义指纹或 `staged_ops` payload 解释在 Rust adapter 与 PG 内核间存在任何分歧，混部部署会出现并发穿透或重复执行，必须以跨实现混部测试兜底。
- **薄客户端逻辑多语言复制**：路径前置校验、对象存储薄适配、错误解包与 L2 虚拟 Bash 需在各目标语言维护（每语言约 1,000 行级），需靠共享 parity fixture 防止漂移。
- **SQLite 非对称**：零 FFI 薄客户端无法直接复用 SQLite 作为本地替代，本地开发需依赖轻量 PostgreSQL 容器或显式标注的内存测试替身。
- **`pg_tle` 运维步骤**：因坚持 `SECURITY INVOKER`，`pg_tle` 安装后必须执行 post-install 授权脚本，无法做到无角色配置的单句开箱即用。

## Alternatives Considered

- **FFI `QueryExecutor` 反向回调**：在 Rust FFI 边界回调宿主原生 PG 驱动执行每条 SQL。可保留单一 Rust 运行时，但仍背负跨平台原生二进制/CGO/zigbuild 分发包袱、每条 op 产生 6–8 次跨 FFI 异步往返，且与 Prisma 等重封装 ORM 兼容性极差；拒绝作为主路线。
- **Rust `pgrx` 原生 PostgreSQL 扩展**：将 `holtfs-core` 直接编译为 PG `.so` 插件。但 Supabase Cloud / Neon / RDS 全部禁止第三方 `.so`（失去最大云 PG 市场），且 `pgrx` 必须引入 `unsafe` 并维护 PG 15–19 × OS 的原生构建矩阵；拒绝。
- **各语言原生重写完整内核**：用纯 Go/TS/Python 各自维护完整 DB 状态机与 `bound` SQL 编译。维护成本随语言数线性放大，几乎必然导致并发与安全边界漂移；拒绝（沿用 anchor spec §4.1 否决结论）。
- **使用 `SECURITY DEFINER` 简化授权**：允许函数以安装者权限运行，免去 runtime 角色授权步骤。会直接击穿 bound 表列级 `GRANT` 隔离与最小权限防线，违背红线 7；拒绝。
- **函数内使用动态 SQL（`EXECUTE format(...)`）**：省去按 layout 静态编译的步骤。引入注入风险面、破坏静态计划缓存且难以做编译期列使用量审计；拒绝。

## Amendments

（无）
