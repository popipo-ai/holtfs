# 0026-pg-kernel-followup-impl-plan —— Python/Go 零 FFI 薄客户端与 `holtfs mcp` 实施计划

Status: Implemented · Owner: holtfs 团队 · Created: 2026-12-10
Depends on: [0024-pg-kernel-emitter-design](./0024-pg-kernel-emitter-design.md)（Implemented）、[0025-pg-kernel-emitter-impl-plan](./0025-pg-kernel-emitter-impl-plan.md)（Implemented）、[ADR-0013](../../docs/adr/0013-pg-static-function-kernel.md)

---

## 1. 目标与范围

本计划承接 [0025](./0025-pg-kernel-emitter-impl-plan.md) §8 Follow-up，在已落地的 PostgreSQL 静态函数内核与 TypeScript `@holtfs/pg` 标杆之上，补齐多语言零 FFI 生态与标准 MCP 接入面：

1. **Phase 1 — 纯 Python 零 FFI 薄客户端（`sdk-py-pg/` · `holtfs-pg`）**：纯 `py3-none-any` wheel，零 Rust/C 编译，直连 `psycopg` 3 / `asyncpg`，提供 `with_tx` 自动 `SAVEPOINT`、原生存储适配器、可编程虚拟 Bash 与 LangGraph / OpenAI / Anthropic Tool 工厂；
2. **Phase 2 — 纯 Go 零 FFI 薄客户端（`sdk-go-pg/` · `github.com/popipo-ai/holtfs/sdk-go-pg`）**：`CGO_ENABLED=0` 跨平台编译，直连 `pgx/v5`（`pgxpool.Pool` / `pgx.Tx`）与 `database/sql`，提供 `WithTx` 自动 `SAVEPOINT`、原生存储适配、可编程虚拟 Bash 与标准 JSON-Schema Tool；
3. **Phase 3 — Rust CLI `holtfs mcp` 子命令（`crates/cli/src/mcp.rs`）**：标准 MCP `stdio` JSON-RPC 2.0 Server（newline-delimited），零新增重依赖，将受限虚拟 Bash、`edit`/`diff`、`savepoint`/`undo_to` 与 `direct | staging | readonly` 写模式直接暴露给 Claude Code / Cursor / Codex 等任意 MCP 宿主。

**明确不在本计划范围内**：
- 既有 FFI 桥接包（`sdk-ffi` / `sdk-node` / `sdk-python` / `sdk-golang`）的退场评估——保持原样并存，待零 FFI 三语言客户端在真实生产验证后再另立 ADR（ADR-0013 §Decision 7）；
- HTTP/SSE 远程 MCP 传输与鉴权网关——先做标准本地 `stdio` MCP Server，避免重开 HTTP Server 定位争议（见 `spike-http-server-evaluation`）。

---

## 2. 跨阶段共享不变量

1. **红线 1（独立发布）**：零宿主项目代号，仓库 URL 仅用 `https://github.com/popipo-ai/holtfs`。
2. **红线 4（runtime 零 DDL）**：Python / Go 薄客户端与 `holtfs mcp` 永不执行 DDL；open 期只读调用 `capabilities()` 校验 `kernel_contract_version == 1`。
3. **红线 7（列级隔离与 `SECURITY INVOKER`）**：三臂（`managed` / `bound-full` / `bound-current-only`）全部通过最小权限非 superuser 角色验收；所有按 id 寻址的只读内核函数结果均校验 `workspace_id` 归属。
4. **红线 9（能力沙箱）**：`HoltFsBash` 与 `holtfs mcp` 永不执行宿主机外部进程、永不挂载 FUSE/NFS、写路径恒为受限操作集。
5. **错误脱敏与 `SAVEPOINT` 契约（0024 §5）**：
   - `SQLSTATE P0101..P0120` 仅从 `DETAIL` 固定 6 键 JSON 还原错误，**严禁读取 `CONTEXT` / `where`**；
   - `57014` → 可重试 `timeout`；其余原生 PG 错误 → 脱敏可重试 `backend`；
   - 宿主事务内（`with_tx` / `WithTx`）**全部读与写内核 RPC** 自动包裹 `SAVEPOINT holtfs_op_<n>` → 成功 `RELEASE` / 失败 `ROLLBACK TO SAVEPOINT` + `RELEASE`，保证内核报错绝不毒死外层业务事务。

---

## 3. Phase 1 — 纯 Python 零 FFI 薄客户端（`sdk-py-pg/` · `holtfs-pg`）

### 交付项

- **包布局与构建**：
  - `sdk-py-pg/pyproject.toml`：`name = "holtfs-pg"`、`version = "0.2.0"`、`requires-python = ">=3.10"`、`hatchling` 纯 Python 构建后端（产出 `py3-none-any.whl`，零 Rust/C 编译）；
  - 可选 extras：`[psycopg]`（`psycopg>=3.2`）、`[asyncpg]`（`asyncpg>=0.30`）、`[s3]`（`boto3`）、`[oss]`、`[supabase]`；dev 组含 `pytest`、`pytest-asyncio`、`pyright`、`psycopg[binary]`、`asyncpg`、`build`；
  - `pyright` `typeCheckingMode = "strict"` 全绿，带 `py.typed` 标记。
- **核心模块（`sdk-py-pg/holtfs_pg/`）**：
  - `errors.py`：`FsErrorFields`、`HoltFsError`、`PG_SQLSTATE_TO_CODE`（全 20 码 bijection）、`map_pg_error`、`map_kernel_probe_error`（同时兼容 `psycopg` 的 `sqlstate`/`diag.message_detail` 与 `asyncpg` 的 `sqlstate`/`detail` 属性，严禁读 `context`/`where`）；
  - `validate.py`：路径、actor、schema、UUID、glob、grep 与 `ObjectLocator` 边界校验（与 `sdk-contract/fixture-v1.json` 一致）；
  - `executor.py`：`PgExecutor` 协议 + `PsycopgExecutor`（适配 `psycopg.AsyncConnection` / `AsyncConnectionPool`，自动将 `$1..$N` 转为 `%s` 或兼容参数绑定）+ `AsyncpgExecutor`（适配 `asyncpg.Connection` / `asyncpg.Pool`）+ `run_in_savepoint`；
  - `storage.py`：`ObjectLocator`（`Managed` / `Borrowed`）、`StorageBackend`、`guard_storage_backend`、`MemoryStorage`、`S3Storage`、`OssStorage`、`SupabaseStorage`；
  - `client.py`：`HoltFsPgClient.open(...)`、`with_tx(tx_conn)`、完整 L1 异步 API（`capabilities`/`stat`/`list`/`read`/`write`/`edit`/`mkdir`/`move`/`remove`/`restore`/`find`/`grep`/`log`/`undo`/`savepoint`/`undo_to`/`stage`/`request_upload`/`finalize_upload`/`read_url`/`adopt`/`gc_orphans`）；
  - `bash.py`：`HoltFsBash`（18 核心命令 + `edit`/`diff`/`savepoint`/`undo --to`、`write_mode: "direct" | "staging" | "readonly"`、`register_command()`、输出预算）；
  - `tool.py`：`create_holtfs_bash_tool(bash, ...)`（导出标准 JSON Schema Tool 对象、`to_openai_tool()`、`to_anthropic_tool()`、`to_langchain_tool()` 零强依赖工厂 + 精炼版 `skills/holtfs/` 提示词 + 输出字符/Token 预算截断）。
- **验证与 CI**：
  - 离线单测（`tests/test_unit.py`、`tests/test_bash.py`）：20 码映射、双驱动异常形态、fixture 非法路径、4 后端 `ObjectLocator` 防线、虚拟 Bash 与 Tool 工厂；
  - 真实 PG 17 三臂 E2E（`tests/test_pg_e2e.py`）：同时覆盖 **`psycopg` 3 与 `asyncpg` 两个真实驱动**，验证 `fixture-v1.json` parity、三臂 `with_tx` 业务表同事务 COMMIT/ROLLBACK 与自动 `SAVEPOINT` 恢复、跨 workspace 归属门禁、`create_holtfs_bash_tool` 端到端任务链；
  - 纯 wheel 构建与干净 venv 零编译安装烟雾测试；
  - 接入 `Makefile`（`test-sdk-py-pg`、`test-sdk-py-pg-contract`）与 `.github/workflows/ci.yml`。

### 退出判据

- `pyright` strict + 离线单测全绿；
- `uv build` 产出 `holtfs_pg-0.2.0-py3-none-any.whl` 并在干净虚拟环境零编译导入验收通过；
- 真实 PG 17 上 `psycopg` 3 与 `asyncpg` 双驱动三臂 E2E 全绿。

---

## 4. Phase 2 — 纯 Go 零 FFI 薄客户端（`sdk-go-pg/`）

### 交付项

- **模块与零 cgo 约束**：
  - `sdk-go-pg/go.mod`：`module github.com/popipo-ai/holtfs/sdk-go-pg`，`go 1.23`；
  - 仅依赖纯 Go 驱动 `github.com/jackc/pgx/v5`（最新 `v5.x`）；**零 cgo、零 Rust staticlib、零头文件**，`CGO_ENABLED=0` 交叉编译直出 `linux/amd64`、`linux/arm64`、`darwin/arm64`、`windows/amd64`。
- **核心包（`sdk-go-pg/`）**：
  - `errors.go`：`HoltFsError`（6 键 JSON）、`PgSQLStateToCode`（20 码）、`MapPgError` / `MapKernelProbeError`（兼容 `*pgconn.PgError` 与 `pq`-like 接口，严禁读 `Where`）；
  - `validate.go`：路径/actor/schema/UUID/glob/grep/locator 边界校验；
  - `executor.go`：`Executor` 接口 + `PgxPoolExecutor` / `PgxTxExecutor` / `StdSQLDBExecutor` / `StdSQLTxExecutor` + `runInSavepoint`；
  - `storage.go`：`ObjectLocator`（`Managed` / `Borrowed`）、`StorageBackend`、`GuardStorageBackend`、`MemoryStorage`、可组合 `S3Storage` / `OSSStorage` / `SupabaseStorage` 适配接口；
  - `client.go`：`Open(ctx, cfg)`、`WithTx(txExecutor)`、完整 L1 上下文感知 API（全部方法接收 `context.Context`，完整覆盖 `capabilities`/`Stat`/`List`/`Read`/`Write`/`Edit`/`Mkdir`/`Move`/`Remove`/`Restore`/`Find`/`Grep`/`Log`/`Undo`/`Savepoint`/`UndoTo`/`Stage`/`RequestUpload`/`FinalizeUpload`/`ReadURL`/`Adopt`/`GCOrphans`）；
  - `bash.go` & `tool.go`：`Bash`（18 核心命令 + `edit`/`diff`/`savepoint`/`undo --to`、`WriteModeDirect | WriteModeStaging | WriteModeReadOnly`、`RegisterCommand()`）与 `NewBashTool()`（标准 JSON Schema + 提示词 + 预算截断）。
- **验证与 CI**：
  - `CGO_ENABLED=0 go test -race ./...` 全绿；
  - 4 平台交叉编译检查（`GOOS={linux,darwin,windows} GOARCH={amd64,arm64} CGO_ENABLED=0 go build ./...`）；
  - 真实 PG 17 三臂 E2E（`pg_e2e_test.go`，构建 tag 或 env/Docker 自动运行）：覆盖 `pgx/v5`（`pgxpool.Pool` + `pgx.Tx`）与 `database/sql`（`stdlib`），验证 `fixture-v1.json` parity、三臂 `WithTx` 业务表同事务 COMMIT/ROLLBACK 与自动 `SAVEPOINT` 恢复、Agent Bash 端到端任务链；
  - 接入 `Makefile`（`test-sdk-go-pg`、`test-sdk-go-pg-contract`）与 `.github/workflows/ci.yml`。

### 退出判据

- `CGO_ENABLED=0 go vet ./...` 与 `CGO_ENABLED=0 go test -race ./...` 全绿；
- 4 目标平台 `CGO_ENABLED=0` 交叉编译通过；
- 真实 PG 17 三臂 E2E 全绿。

---

## 5. Phase 3 — Rust CLI `holtfs mcp` 子命令与文档收口

### 交付项

- **`crates/cli/src/mcp.rs` & `crates/cli/src/lib.rs`**：
  - 新增 `Command::Mcp` 子命令：
    ```text
    holtfs mcp --workspace <UUID>
               [--actor <ACTOR>]
               [--write-mode direct|staging|readonly]
               [--allow-staging-commit]
               [--max-output-chars <N>]
    ```
  - 标准 MCP `stdio` JSON-RPC 2.0 引擎（newline-delimited，零新增外部 crate，严格保证 stdout 仅输出合法 JSON-RPC 响应、诊断信息只走 stderr）；
  - 完整协议握手与生命周期：`initialize`（版本协商支持 `2025-11-25` / `2025-03-26` / `2024-11-05`）、`notifications/initialized`、`ping`、`tools/list`、`tools/call`；协议层非法请求返回标准 `-32600` / `-32601` / `-32602` / `-32700`，工具业务拒绝返回 `isError: true` + 脱敏 6 键 `FsError` JSON；
  - 暴露 6 个受限工具（全受 `--write-mode` 与红线 9 约束）：
    1. `holtfs_bash` — 调用既有 `holtfs-shell` 执行受限命令（`readonly` 拦截一切写命令；`staging` 路由写操作进入会话级 `StagingSession`；输出受 `--max-output-chars` 截断）；
    2. `holtfs_edit` — 精确单处文本编辑（0 匹配 `not_found`、多匹配 `conflict`，受 `write_mode` 管控）；
    3. `holtfs_diff` — 双文件或双 revision 的行级 unified diff；
    4. `holtfs_savepoint` — 生成序列化水位 token（`current_only` 返回 `unsupported`）；
    5. `holtfs_undo_to` — 会话级前滚补偿回滚（受 `write_mode` 管控，`current_only` 返回 `unsupported`）；
    6. `holtfs_staging` — 查询当前 staging 会话状态（`action: "info"`），以及在显式开启 `--allow-staging-commit` 时允许 `commit` / `abort`（默认关闭 `commit`，保护人工审批闸门）。
- **测试（`crates/cli/tests/mcp_contract.rs`）**：
  - 协议状态机与全部工具单元测试（SQLite + Memory/LocalFs，零 Docker 依赖，纳入默认 `cargo test`）：覆盖 `initialize`、`ping`、`tools/list`、`tools/call` 全部 6 工具、`readonly` 写拒绝、`staging` 隔离与 `--allow-staging-commit` 闸门、`edit`/`diff`/`savepoint`/`undo_to`、输出预算截断、畸形 JSON / 未知方法错误码、错误脱敏；
  - 真实子进程 `holtfs mcp` stdio 端到端管道测试（验证 stdout 严格纯净、零非 JSON 泄漏）；
  - 真实 PG 17 集成用例（`#[ignore = "requires Docker"]`，纳入 `make test-contract`）。
- **文档与 Skill 同步收口（AGENTS.md 同 PR 义务）**：
  - 更新 `docs/sdk.md`（纳入 `holtfs-pg` Python 与 `sdk-go-pg` Go 零 FFI 支持矩阵与快速上手）；
  - 更新 `skills/holtfs/SKILL.md`、`skills/holtfs/recipes.md`（补充 `holtfs mcp` 接入配方及 Python/Go 零 FFI `with_tx` 配方）；
  - 更新 `README.md`、`CHANGELOG.md`、`docs/index.md`、`specs/README.md`；
  - 本 spec 状态翻转 `Implemented`。

### 退出判据

- `make fmt-check clippy clippy-strict error-redaction-lint doc` 全绿；
- `cargo test --workspace --all-features --locked` 全绿（含 `mcp_contract` 子进程 stdio 测试与全部文档/Skill 一致性测试）；
- 真实 PG 17 MCP 集成测试全绿；
- `git diff --check` 零问题。

---

## 6. Cross-references

- ← [ADR-0013](../../docs/adr/0013-pg-static-function-kernel.md)（零 FFI 薄客户端架构与 FFI 退场原则）
- ← [0024-pg-kernel-emitter-design](./0024-pg-kernel-emitter-design.md)（内核契约与薄客户端职责边界）
- ← [0025-pg-kernel-emitter-impl-plan](./0025-pg-kernel-emitter-impl-plan.md)（Phases 1–6 实现与 §8 Follow-up 源头）
- ← [`sdk-pg/`](../../sdk-pg/README.md)（TypeScript 零 FFI 薄客户端标杆）
