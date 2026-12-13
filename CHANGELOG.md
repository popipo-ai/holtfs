# Changelog

All notable changes to this project will be documented in this file. See [conventional commits](https://www.conventionalcommits.org/) for commit guidelines.

---
## [Unreleased]

### Breaking Changes

- [**breaking**] Core port 两态化：`read_current` 返回 `CurrentContent`、`write_revision` 更名 `write_content` 并返回 `ContentWriteResult`、`UploadCommit.revision_id` 改 `Option<Uuid>`、`commit_upload` 返回 `StoredUploadResult`、`WorkspaceFs::new` 新增 `Capabilities` 参数
- [**breaking**] `DbLayout` 两态化：`revision_chain` 档位（`full` 缺省 / `current_only` 单表 + 显式 `contract_version: 2`），full 的 fingerprint 字节不变
- [**breaking**] 公开 DTO nullability：current_only 档位的 `Node.current_revision_id` / `NodeStat.current_revision_id` / `StagedOpResult.revision_id` 为 null；SDK 四端同步
- [**breaking**] sdk-node ABI：`operation_id` u32→i64、`remove()` 返回 i64（D-004），TS `#allocateOperationId` 放宽至 `Number.MAX_SAFE_INTEGER` 内回绕
- [**breaking**] `StorageAdapter` port 改收 typed `ObjectLocator`（`Managed{logical_key} | Borrowed{object_key}`，0015 D1）：`put/get/head/get_stream/copy/presign_get/presign_put/delete` 七方法签名；`list`/`list_stream` 保持逻辑前缀 `&str`；三既有 adapter、测试 double 与全部调用方同 PR 收敛，§2.4 防线（Borrowed 写类操作、`presign_put` 非 staging 拒绝）在四 adapter 入口各自复检
- [**breaking**] `FfiConfig` 平铺新增 `oss_*` 九字段（`serde(default)` 兼容旧 payload；Go typed Record 绑定同 PR 再生成）

### Features

- PG 静态函数内核（0024/0025）：`ErrorCode` ↔ SQLSTATE `P0101..P0120` SSOT、`PgKernelEmitter` 三臂（`managed` / `bound-full` / `bound-current-only`）全量函数生成、`migrate up` 安装与 `holtfs.control['pg_kernel']` 记账、`doctor` 漂移/`SECURITY DEFINER`/`search_path` 校验、`holtfs kernel emit|package` 确定性产物
- `PgRpcAdapter`：每个 `DbAdapter` 方法单 RTT 转为 `SELECT "<schema>"."op_*"(…)`，宿主事务内自动 `SAVEPOINT`，复跑既有 PG 三臂契约矩阵、混部并发、`layout_gates` 与 PG 15/16/17 回归
- `pg_tle`（Supabase `database.dev`）与 Pigsty `pgext` 纯 SQL 扩展打包：非 superuser 安装、`post_install_grants.sql` 与运行时最小权限实测
- 零 FFI TypeScript 薄客户端 `@holtfs/pg`：纯 TypeScript、零原生编译；`pg.Pool` / `withTx(pg | Drizzle)` 自动 `SAVEPOINT`；原生 S3 / OSS / Supabase / memory storage 适配器与 `Managed | Borrowed` locator 防线；`HoltFsBash`（同 18 内建 + `edit`/`diff`/`savepoint`/`undo --to`、`readonly|staging|direct` 写模式、`registerCommand`）与 `createHoltfsBashTool`（Vercel AI SDK / JSON-Schema + 提示词 + 输出预算）
- 零 FFI Python 薄客户端 `holtfs-pg`：纯 `py3-none-any` wheel、零 Rust/C 编译；`psycopg` 3 与 `asyncpg` 双驱动、`with_tx` 自动 `SAVEPOINT`、四 storage 后端、虚拟 Bash 与 OpenAI/Anthropic/LangGraph tool 工厂（0026 Phase 1）
- 零 FFI Go 薄客户端 `sdk-go-pg`：`CGO_ENABLED=0` 跨平台纯 Go、仅依赖 `pgx/v5`；`pgxpool` / `pgx.Tx` / `database/sql` 四种 executor、`WithTx` 自动 `SAVEPOINT`、标准 JSON-Schema Bash tool（0026 Phase 2）
- `holtfs mcp`：标准 stdio（newline-delimited JSON-RPC 2.0）MCP Server，版本协商 `2025-11-25` / `2025-03-26` / `2024-11-05`；6 个受限工具（`holtfs_bash` / `holtfs_edit` / `holtfs_diff` / `holtfs_savepoint` / `holtfs_undo_to` / `holtfs_staging`）、`direct|staging|readonly` 写模式、会话内 staging shadow（同路径 append/edit 顺序组合且提交前完全不可见）、默认关闭的 staging commit 人工审批闸门、有界传输帧与 UTF-8 字符级 bash/diff 输出预算（0026 Phase 3）
- P5 `savepoint` / `undo_to` 会话级回滚进入 PG 函数内核（`abort` 策略单事务原子）
- 能力发现 `capabilities()`：core → facade → FFI → Go/Node/Python 四端
- bound `current_only` 能力档位：门禁收窄、fixture、12 组合契约矩阵、doctor 分支、真实 PG 的 SDK 契约验收
- 原生 OSS adapter（OpenDAL `services-oss`，pin `=0.58.2`）：`kind: "oss"` 配置贯穿 facade/CLI YAML/FFI/Go/Node/Python + 四端 parity fixture、双 endpoint presign（internal/public）与 STS、RAM policy 文档（managed 全动词 / borrowed 只读）
- 契约矩阵 storage 维加 `oss` → 16 组合（db 四臂 × storage 四后端）；`HOLTFS_TEST_OSS_*` 凭证 env 驱动、无凭证显式跳过、`HOLTFS_REQUIRE_OSS=1` fail-closed；CI secrets 接线与真实凭证 smoke 清单成文
- `examples/single-pg-agent/`：可一键验收的单 PostgreSQL 参考示例（业务表 + HoltFS 同库、双池/双角色最小权限、`withTx` 同事务提交/回滚与 savepoint 恢复、可编程 Virtual Bash + 宿主业务命令 + staging 审批、`holtfs mcp` stdio 冒烟），`make example-single-pg-agent` 全自动 provision/断言/teardown，并接入 CI
- `benchmarks/single-pg-vs-sandbox/`：可复现的五 workload 基准（会话冷启动、核心文件操作、同事务业务写、1,000 租户密度、并发会话），对比 `@holtfs/pg`、冷/热 Docker `alpine:3.21` 与裸本地磁盘；`make benchmark-single-pg[-smoke]` 全自动 provision/授权/doctor/预拉取/清理，产出 `results/latest.json` 与中英双语报告 [`docs/benchmarks.md`](docs/benchmarks.md)
- v0.2.0 多平台与零 FFI 发布流水线：跨平台 CLI 归档（`linux-amd64-glibc` / `linux-arm64-glibc` / `darwin-arm64` / `windows-amd64` zip）、干净临时 staging 的零 FFI `@holtfs/pg` 与 `holtfs-pg` 打包（`THREAT_MODEL.md` 入包）、纯 SQL 内核 bundle（`pgext` + `pg_tle` + `manifest.json`）、Go 子模块 tag `sdk-go-pg/v<ver>`、可选 npm/PyPI Trusted Publishing，以及统一 `ARTIFACTS.tsv` / `SHA256SUMS` / SBOM / attestation 的多 job release workflow 与 macOS+Linux 原生 CI 覆盖

### Bug Fixes

- `sdk-node` `just-bash-fs.ts`：`HoltFsFileSystem.appendFile` 在 `current_only` 档位按 `capabilities().revision_chain` 分流，读当前内容后整体覆写且不携带 CAS base，不再因 `current_revision_id == null` 误报 `conflict`（D-impl-7）
- PG 内核 `_try_resolve_path`：多段路径解析返回真实 `parent_id`（此前把遍历游标写回节点自身，导致 `resolve_path` 的父指针错误）
- S3 adapter 对 borrowed key 也叠加配置 prefix：borrowed adopt + 非空 prefix 的读取必然错位（§2.5 修复——随 typed `ObjectLocator` 落地，`Managed` 叠 prefix / `Borrowed` 永不叠加；此前唯一 workaround 是 S3 prefix 置空，升级后非空 prefix 配置可直接使用）

---

## [0.1.0] - 2026-08-22

### Bug Fixes

- Align ADR/spec with shipped P4 and harden public error edges (a81c021)
- **(ci)** Authenticate generator asset download in package jobs (cc6b73f)
- **(ci)** Bound uniffi-bindgen-go install memory (9696fbb)
- Close P2 runtime verification gaps (734c81c)
- **(ci)** Declare maturin in python dev dependencies (4aa5fc2)
- **(ci)** Drop ripgrep dependency from Makefile gates (883ee15)
- **(ci)** Fetch cargo git dependencies with the git CLI (4850dea)
- **(ci)** Fetch pinned uniffi-bindgen-go as a prebuilt release asset (fb5e0b7)
- **(ci)** Free runner disk before building release packages (7fa500a)
- **(ci)** Install uniffi-bindgen-go as a debug build (26ff58b)
- **(ci)** Map C/C++ source paths out of unstripped static archives (415b2f8)
- **(sdk-go)** Order system libraries after the static archive (17c3ebc)
- **(release)** Pin consolidated tag name for cargo-release (10f1ca3)
- **(ci)** Raise sdk-packages timeout to 90 minutes (71df0de)
- **(release)** Repair git-cliff changelog generation (7263c56)
- Resolve dependency policy failures (4aa1a8d)
- **(storage)** Stop leaking host paths and backend topology in errors (fc7f59d)
- **(ci)** Strip debuginfo from the debug bindgen install (1942a35)

### CI

- Cache pinned uniffi-bindgen-go and raise sdk-go timeout (78f2c08)
- Name the offending artifact and string in sdk-artifact-audit (f35ee14)
- Run sdk-go generated/race gates inside a Dockerized toolchain (5765954)

### Documentation

- ADR-0004 转 Accepted，产出 P1 实施计划 (eca843a)
- P0 实质产出 —— schema 契约 v1 + 四个 spike 全部通过 (47673bc)
- README 对齐新定位，修补文档一致性缺口 (3835510)
- Add Go SDK feasibility to P4 design (20bbb08)
- Add P3 shell implementation plans (6f3b68e)
- Align anchor spec data-model sketch with schema contract v1 (7df2b29)
- Declare grep -i Unicode folding and line-bound pattern semantics (2084675)
- Define P2 staging and CLI plan (c611703)
- Warn about Docker socket access (951783e)
- 消化 impl-plan review 意见，闭合依赖方向与写一致性 (8e7228b)
- 重校准竞品格局与项目定位，产出首批 ADR (aedd5b5)

### Features

- Add P2 lifecycle domain types (e19874f)
- Add P3 shell contracts and limits (e73c84f)
- Add bounded storage streams (f1dc17b)
- Add migration doctor and demo CLI (7fcd89a)
- Complete P3 shell CLI (8fe1871)
- Complete P4 SDK release (b821a1b)
- Complete p1 core implementation (a6ca6c6)
- Enforce P2 runtime limits and facade open (0bd86a0)
- [**breaking**] Enforce the agent output integrity contract (INV-1/2/3) (872fecf)
> enforce the agent output integrity contract (INV-1/2/3)
- Implement P2 lifecycle APIs (1072062)
- Implement P3 shell registry and commands (4f5a8e8)
- Implement database staging state machines (5859c83)
- Implement restricted shell parser (d3ebf5d)
- Implement schema v2 staging contract (049b86c)
- Persist revision provenance metadata (fe9f011)

### Miscellaneous

- Close P0 and P1 audit gaps (619b510)
- Initial repository scaffolding (37bdcf3)
- **(sdk-ffi)** Mark private bridge as publish = false (8a64534)

### Other

- Phase 1.0 review: 修复独立 review 的 P0/P1/P2 全部发现 + phase 1.2 SQLite adapter (f1011b6)
- Phase 1.0: 公共类型、port trait 与错误体系（holtfs-core） (1141233)
- Phase 1.1: holtfs-schema 迁移落地（双方言 DDL + migrate/status/verify） (6699916)
- Phase 1.3: holtfs-db PostgreSQL adapter (7266cab)
- Phase 1.4: holtfs-storage 三后端 adapter（memory / local-fs / s3） (143e77a)
- Phase 1.5: L0 ops + L1 WorkspaceFs + op log + with_tx 完整实现 (8e31b8e)

### Refactoring

- **(db)** Centralize SchemaTables and recursive CTE templates (5240df1)
- **(db)** Extract cross-dialect fingerprint and terminal helpers (9de0d32)
- **(db)** Route op_log table naming through the schema helper (3cb9e52)
- **(test)** Split contract_matrix into navigable modules (ae4621e)
- **(db)** Split postgres and sqlite adapters into modules (93bca90)

### Styling

- Apply nightly rustfmt to split contract matrix modules (f4a0051)

### Testing

- **(sdk)** Cover empty-buffer round trip and Go mid-flight cancellation (23229dd)
- **(db)** Pin raw-SQL CHECK constraints and empty reference batch (35667ba)
- **(cli)** Prove doctor detects content corruption at real endpoints (36533c1)
<!-- generated by git-cliff -->
