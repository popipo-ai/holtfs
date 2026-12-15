# HoltFS

[English](README.md) | 简体中文

**面向 AI Agent 的文件系统与 Shell API —— 仅靠一个 PostgreSQL 数据库即可运行，无需 VM 沙箱。**

> ⚠️ **Alpha 阶段。** PostgreSQL 静态函数内核（`managed`、`bound-full`、`bound-current-only`）、纯 SQL 扩展包（`pg_tle` / `pgext`）、零 FFI TypeScript / Python / Go 薄客户端、`holtfs mcp`、Rust facade/CLI 以及旧版原生 FFI SDK 均已实现，并已在真实 PostgreSQL 15–17 与 MinIO/S3 上完成验证。上线生产前请针对你的目标数据库与对象存储做好实测验证。

---

## 不是 Agent Computer，而是基于单 PostgreSQL 的 Filesystem & Shell API

大多数业务型 Agent 产品并不需要为每个用户启动一台 Linux 虚拟机。如果你的 Agent 只是写报告、改文档、检索知识库、起草客服回复或产出业务制品，而不需要执行 `gcc`、`pytest` 或 `git clone`，那么为每个会话拉起一个容器沙箱只会带来冷启动延迟、复杂的生命周期编排，并在 Agent 文件与业务数据库之间筑起一道难以同步的墙。

HoltFS 选择了相反的路径：**将纯 SQL 静态函数内核直接安装进你现有的 PostgreSQL 数据库**，在 TypeScript、Python、Go、Rust 或 MCP 中，直接为 Agent 提供受限的、以数据库为权威状态源的**文件系统与 Shell API**（`ls`、`cat`、`grep`、`find`、`edit`、`diff`、`mv`、`rm`、`restore`、`savepoint`、`undo`、`|`）。

| 维度 | Agent Computer / 执行沙箱<br>*(E2B、Daytona、Modal、Cloudflare Computer、microVM)* | **HoltFS：单 PG 文件系统与 Shell API**<br>*(PG 纯 SQL 内核 + 零 FFI 客户端 / MCP)* |
|---|---|---|
| **适用场景** | 运行不可信代码与任意二进制（`pytest`、`gcc`、`git`） | 读、检索、编辑、发布工作区文件的业务型 Agent |
| **新增基础设施** | 按会话启停 microVM/容器、镜像构建、卷同步 | **零新增** —— 直接运行在现有 PostgreSQL 内（`CREATE EXTENSION` / `pg_tle` / `migrate up`） |
| **与业务数据一致性** | 独立磁盘，需靠 webhook 或异步任务回写 | **同库同事务（`withTx`）** —— 订单记录与回执文件原子提交或一起回滚 |
| **多租户模型** | 每个工作区一个容器或磁盘卷 | **行级多租户** —— 10 万个工作区就是一张表里的行，直接用标准 SQL 查询 |
| **安全模型** | 执行沙箱（隔离任意代码执行） | **能力沙箱**（不执行任何用户代码；受限命令集 + PG `SECURITY INVOKER` 与列级 `GRANT`） |
| **审核与恢复** | 容器快照或自研草稿同步链路 | 内置 `staging` 审批会话、`savepoint` / `undo`、单 RTT `edit`、结构化 JSON 错误 |

**开箱即用的单 PostgreSQL 方案：** 文本及中小文件直接内联存储在 PostgreSQL 中，无需任何外部对象存储。当你需要承载大体积二进制文件或浏览器直传时，再按需接入 S3、阿里云 OSS 或 Supabase Storage 作为字节卸载层 —— PostgreSQL 始终保持事务权威。

---

## 30 秒快速上手

### 1. 将纯 SQL 内核安装进 PostgreSQL

按你的 PostgreSQL 运维方式任选其一：

- **标准 PostgreSQL / Pigsty `pgext`**（非 superuser 的数据库 owner 即可安装，`trusted = true`、`superuser = false` —— 详见 [packaging/pgext](packaging/pgext/README.md)）：
  ```sql
  CREATE EXTENSION holtfs;
  -- 随后执行 post_install_grants.sql，为最小权限运行时角色绑定权限
  ```
- **Supabase `pg_tle` / `database.dev`**（非 superuser 的 `pgtle_admin`）：依次执行 `holtfs kernel package` 产出的 `pgtle_extension.sql`、`CREATE EXTENSION holtfs;` 与 `post_install_grants.sql`。
- **CLI / DBA 迁移流水线**（同时支持全新 `managed` 表与原地绑定现有宿主表的 `bound` 布局）：
  ```sh
  holtfs migrate up --config holtfs.yaml
  # 或离线导出确定性 SQL 交由 DBA 审核：
  holtfs kernel emit --config holtfs.yaml --runtime-role holtfs_runtime --out ./migrations/
  ```

运行时客户端永不执行 DDL；连接打开时仅通过只读 `capabilities()` 握手校验已安装的内核契约。

### 2. 为 Agent 接入可编程 Shell Tool 与同事务写入

#### TypeScript（`@holtfs/pg` —— 零 FFI，无需原生编译）

```ts
import pg from "pg";
import { HoltFsPgClient, HoltFsBash, createHoltfsBashTool, poolExecutor } from "@holtfs/pg";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
const fs = await HoltFsPgClient.open({
  executor: poolExecutor(pool),
  workspaceId: "0198c511-4328-7a41-8ea2-cb554956d245",
  actor: "agent:support/42",
});

// 1) 业务表写入与文件写入同事务原子提交（每次内核调用自动包裹 SAVEPOINT）
const tx = await pool.connect();
try {
  await tx.query("BEGIN");
  await tx.query("INSERT INTO orders (id, status) VALUES ($1, 'open')", [orderId]);
  await fs.withTx(tx).write(`/receipts/${orderId}.md`, Buffer.from("# Receipt\n"), {
    mimeType: "text/markdown",
  });
  await tx.query("COMMIT");
} finally {
  tx.release();
}

// 2) 可编程 Virtual Bash：staging 审批隔离 + 宿主自定义业务命令管道
const bash = new HoltFsBash({ client: fs, writeMode: "staging" });
bash.registerCommand("orders", {
  description: "list open orders from the host database",
  execute: async () => {
    const { rows } = await pool.query("SELECT id, status FROM orders WHERE status = 'open'");
    return rows.map((r) => `${r.id}\t${r.status}`).join("\n") + "\n";
  },
});

const tool = createHoltfsBashTool(bash, { maxOutputChars: 16_000 });
await tool.execute({ command: "orders | grep open" });
await tool.execute({ command: "mkdir -p -- /reports && echo '# Daily' > /reports/daily.md" });
await tool.execute({ command: "edit -- /reports/daily.md '# Daily' '# Daily v2'" });
await tool.execute({ command: "diff -- /reports/daily.md" });

// 宿主审批提交前，外部读者完全不可见：
await bash.commitStaging();
```

#### Python（`holtfs-pg` —— 纯 `py3-none-any` wheel，支持 `psycopg` 3 或 `asyncpg`）

```python
async with pool.acquire() as conn:
    async with conn.transaction():
        scoped = client.with_tx(conn)  # 每次内核调用自动包裹 SAVEPOINT
        await conn.execute("INSERT INTO orders (id) VALUES ($1)", order_id)
        await scoped.write(f"/receipts/{order_id}.md", b"# Receipt\n", mime_type="text/markdown")
```

完整快速上手（含 OpenAI / Anthropic / LangGraph 工具工厂）：[sdk-py-pg/README.md](sdk-py-pg/README.md)。

#### Go（`sdk-go-pg` —— `CGO_ENABLED=0`，支持 `pgx/v5` 或 `database/sql`）

```go
tx, _ := pool.Begin(ctx)
defer tx.Rollback(ctx)
scoped := client.WithTx(holtfspg.PgxTxExecutor(tx)) // 每次内核调用自动包裹 SAVEPOINT
_, _ = tx.Exec(ctx, "INSERT INTO orders (id) VALUES ($1)", orderID)
_, _ = scoped.Write(ctx, "/receipts/"+orderID+".md", []byte("# Receipt\n"), holtfspg.WriteOptions{MimeType: "text/markdown"})
_ = tx.Commit(ctx)
```

完整快速上手（`CGO_ENABLED=0` 零依赖交叉编译 Linux / macOS / Windows）：[sdk-go-pg/README.md](sdk-go-pg/README.md)。

#### MCP（`holtfs mcp` —— 适用于 Claude Code、Cursor、Codex 等任意 stdio MCP 宿主）

```json
{
  "mcpServers": {
    "holtfs": {
      "command": "holtfs",
      "args": [
        "mcp", "--workspace", "0198c511-4328-7a41-8ea2-cb554956d245",
        "--database-url", "postgres://holtfs_runtime@127.0.0.1/app",
        "--write-mode", "staging"
      ]
    }
  }
}
```

通过 stdio 换行分隔的 JSON-RPC 2.0 暴露 6 个受限工具（`holtfs_bash`、`holtfs_edit`、`holtfs_diff`、`holtfs_savepoint`、`holtfs_undo_to`、`holtfs_staging`）。默认拒绝 Agent 自行提交 staging 变更，除非宿主显式传入 `--allow-staging-commit`。

> 运行完整参考示例：`make example-single-pg-agent`（见 [`examples/single-pg-agent/README.md`](examples/single-pg-agent/README.md)）。

---

## 为什么不自己建一张 `files` 表？

如果一张简单的 `files(id, path, content_key)` 表就能满足你的业务需求，直接自建即可。HoltFS 解决的是当 Agent 开始并发读写文件后，自建最费时、也最容易写错的那一层工程复杂度：

| 能力 | 自建 `files` 表 | HoltFS |
|---|---|---|
| 内容版本链与回滚 | 通常退化为 `version int` 或直接覆盖 | 不可变 revision 链、`base_revision_id` CAS、会话级 `savepoint` / `undo_to` |
| Actor 级审计与重放 | 通常只有一个 `updated_at` | 带 actor（会话/轮次）的 `op_log` + 工作区级幂等键 |
| 多 Agent 并发编辑 | 默认 last-write-wins 互相覆盖 | 每次写入乐观 CAS 校验 + 单 RTT `op_edit_text` |
| 软删除、恢复与孤儿 GC | 长期最容易出现对象存储泄漏 | 软删除、批量 `restore`、带租约与宽限期保护的孤儿 GC |
| 人工审核与草稿隔离 | 需要自研草稿表与合并逻辑 | 事务级 `staging` 审批会话 + `readonly` / `staging` / `direct` 三档写模式 |
| 面向 Agent 的交互面 | 每个接口单独包一个零散 tool | 受限 Virtual Bash（`ls/cat/grep/edit/diff/mv/rm`…）+ 自定义命令管道 |

如果你在 PostgreSQL 里**已经有一张** `files` 或 `documents` 业务表，也无需搬迁数据或双写：**`bound` 布局**可直接把静态函数内核编译绑定到你现有的表名与列名上（支持三表闭包 `full` 或单表 `current_only`），业务扩展列完全不受影响，且对 HoltFS 数据库角色零授权。运行 `holtfs adopt scan` 与 `holtfs doctor` 即可逐列校验绑定前提 —— 详见 [examples/legacy-adoption](examples/legacy-adoption/README.md)。

---

## 受限 Shell API 与输出完整性

每条命令都只经由封闭注册表分发 —— HoltFS 永不查找宿主机 `PATH`、永不派生子进程、永不求值宿主机 shell 语法。

- **18 条核心命令**（Rust `holtfs-shell` + 全部零 FFI Virtual Bash 客户端）：
  - 浏览与检索：`ls`、`tree`、`stat`、`find`、`grep`
  - 读取与统计：`cat`、`head`、`tail`、`wc`、`url`
  - 变更（仅限整文件写 / 软删除 / 移动）：`echo`（`>` / `>>`）、`mkdir`、`mv`、`cp`、`rm`、`restore`
  - 历史与回滚：`log`、`undo`
- **可编程 Virtual Bash 扩展**（`@holtfs/pg`、`holtfs-pg`、`sdk-go-pg`）与 **MCP 工具**（`holtfs mcp`）：
  - `edit`（单 RTT `op_edit_text` 唯一匹配替换）、`diff`（对比两个文件或两个版本）、`savepoint`、`undo --to <savepoint>`
  - 三档写模式：`direct`、`staging`（宿主提交前对外不可见）、`readonly`（请求到达 DB 前直接拒绝）
  - `registerCommand()`（零 FFI 客户端）：把宿主业务命令直接接入 `;`、`&&`、`||` 与 `|` 管道
  - 内置工具工厂，自带精简 skill 说明与 UTF-8 安全的输出字符/Token 预算控制

语法支持引号、转义、`;`、`&&`、`||`、`|`，以及仅限 `echo` 的 `>`/`>>`。命令替换 `$(...)`、反引号、`$VAR` 变量展开、后台任务 `&`、任意重定向、循环语句与外部命令都会被结构化错误 `unsupported_syntax` 明确拒绝，并附带可执行的修正提示。

### Agent 输出完整性

三条结构性保证让 Agent 可以安全解析 Shell 输出 —— 详见 [docs/agent-trust-boundary.md](docs/agent-trust-boundary.md)：

- **元数据不含控制字符。** 路径段与 actor 标识在解析边界（以及 PostgreSQL `CHECK` 约束）即拒绝所有 Unicode `Cc` 控制字符，防止恶意文件名伪造额外的 `ls -l` 行或 TSV 字段；文件内容字节始终按不可信数据处理。
- **有界检索超限报错，绝不静默截断。** `find` / `grep` 超过配额上限时返回 `quota_exceeded` 与缩小范围的提示，而不是悄悄返回一个不完整的列表。
- **退化参数直接拒绝。** 空 `grep` 模式以及 `head -n 0` / `tail -n 0` 会返回 `invalid_input`，保证空输出恒等于“未命中”。

---

## 安全模型

HoltFS 是**能力沙箱（Capability Sandbox）**，不是执行沙箱（Execution Sandbox）：

- **零任意代码执行** —— 无 FUSE 挂载、无宿主机 shell 回退、不执行任何用户代码。
- **数据库强制最小权限** —— 每个生成的 PG 内核函数均为 `SECURITY INVOKER` + `SET search_path = ''`，零 `EXECUTE`/`format()` 动态拼接，零 `SELECT *`。`managed` 布局下运行时角色仅可访问 `holtfs` schema（且 `control` 与 `schema_migrations` 为只读）；`bound` 布局下由 PostgreSQL **列级 `GRANT`** 硬性钉死边界，即使 Agent 遭遇 prompt injection，未映射的业务列也保持零权限。
- **结构化脱敏错误** —— 所有错误均为 6 字段 JSON 对象（`code`、`message`、`hint`、`path`、`constraint`、`retryable`），经由 PostgreSQL 自定义 `SQLSTATE P0101..P0120` + `DETAIL` 传输。客户端绝不向模型暴露 `CONTEXT`、物理表名、凭证或原始 SQL。详见 [docs/errors.md](docs/errors.md) 与 [THREAT_MODEL.md](THREAT_MODEL.md)。

---

## 什么时候*不要*使用 HoltFS

我们宁愿在这里劝退，也不愿你在生产环境踩坑：

- **你需要真正的 Agent Computer / 执行沙箱**（需要跑编译器、`pytest`、`npm install`、`git clone`、`mmap`、POSIX 文件锁或任意二进制程序）—— 请直接使用 E2B、Modal、Daytona、`@cloudflare/computer` 或真正的容器/microVM。
- **你不需要与业务数据库共享事务或行级查询**，纯 S3 或本地磁盘就已经足够。
- **你需要 POSIX 挂载目录** —— HoltFS 严格定位于 API / 库 / MCP 形态，永不提供 FUSE / NFS / CSI 挂载（见 [ADR-0001](docs/adr/0001-library-not-mount.md)）。

当前有意保持的边界：内存与本地存储不签发面向浏览器的预签名 URL（浏览器直传需要 S3 / OSS / Supabase Storage）；`bound` 布局仅支持 PostgreSQL 且只做标识符映射（不引入 SQL 表达式或数据库触发器）；旧版原生 FFI SDK（`sdk-node`、`sdk-python`、`sdk-golang`）不支持共享宿主数据库事务（需要 `withTx` 请使用零 FFI PG 内核客户端 `@holtfs/pg` / `holtfs-pg` / `sdk-go-pg`，或在 FFI 中使用 `staging`）。

---

## SDK 与集成形态

### 零 FFI PostgreSQL 内核客户端（PostgreSQL 场景推荐）

| 包名 | 运行时与构建 | 数据库驱动（`withTx` + 自动 `SAVEPOINT`） | 对象存储适配器 |
|---|---|---|---|
| [`@holtfs/pg`](sdk-pg/README.md) | TypeScript / Node 20–24，macOS / Linux / Windows，零编译 | `pg.Pool`、`pg.PoolClient`、Drizzle `tx` | Memory、S3、OSS、Supabase |
| [`holtfs-pg`](sdk-py-pg/README.md) | 纯 Python 3.10–3.14（`py3-none-any`），零编译 | `psycopg` 3、`asyncpg` | Memory、S3、OSS、Supabase |
| [`sdk-go-pg`](sdk-go-pg/README.md) | 纯 Go 1.23+（`CGO_ENABLED=0`），Linux / macOS / Windows | `pgx/v5`（`pgxpool`/`pgx.Tx`）、`database/sql` | Memory、S3、OSS、Supabase |
| `holtfs mcp` | 单体 Rust CLI 二进制，stdio JSON-RPC 2.0 | PostgreSQL 或 SQLite | Memory、LocalFs、S3、OSS |

### Rust Facade 与旧版 FFI SDK（进程内 Rust / SQLite / Linux x64 原生）

- **Rust Facade（`crates/facade`）**：进程内直接集成，支持通过 `OpCtx.tx` 共享宿主 `sqlx` 事务，支持 PostgreSQL + SQLite，以及 Memory / LocalFs / S3 / 原生阿里云 OSS。
- **旧版原生 FFI SDK**（Linux x86-64，支持 SQLite + PostgreSQL）：[Go（`sdk-golang`）](sdk-golang/README.md)、[Node.js（`sdk-node`）](sdk-node/README.md)、[Python（`sdk-python`）](sdk-python/README.md)。

完整兼容矩阵、最小权限策略、RAM 模板与升级规则见：[docs/sdk.md](docs/sdk.md)。

---

## Agent Skills（让编程 Agent 直接替你接入 HoltFS）

可在 Claude Code、Cursor、Codex 或任意支持 Agent Skills 规范的客户端中直接安装本仓库的 Skill：

```sh
npx skills add popipo-ai/holtfs
```

| Skill | 适用场景 | 入口 |
|---|---|---|
| **`holtfs-integrate`** | 让你的编程 Agent 直接把 HoltFS 接入业务项目或 MCP 宿主（场景适配判断、PG 内核安装、最小权限角色、`@holtfs/pg` / `holtfs-pg` / `sdk-go-pg` / `holtfs mcp` 代码接入与端到端验收） | [skills/holtfs-integrate/SKILL.md](skills/holtfs-integrate/SKILL.md) |
| **`holtfs`** | 运行时工作区契约，给已在 HoltFS 工作区中工作的 AI Agent 使用（命令集、错误自愈与场景配方） | [skills/holtfs/SKILL.md](skills/holtfs/SKILL.md) |
| **`holtfs-adoption`** | 原地接管存量 PostgreSQL 文件表的运维流程（`bound` 布局） | [skills/holtfs-adoption/SKILL.md](skills/holtfs-adoption/SKILL.md) |

---

## 零依赖本地体验（CLI & SQLite）

无需安装 PostgreSQL 或 Docker，即可在本地快速体验：

```sh
# 运行确定性内存语义演示
cargo run -p holtfs-cli -- demo

# 初始化本地 SQLite 工作区并运行受限 Shell
touch /tmp/holtfs.db
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db migrate up
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db doctor

WORKSPACE_ID=00000000-0000-0000-0000-000000000001
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db sh --workspace "$WORKSPACE_ID" -c \
  'mkdir -p -- /notes; echo hello > /notes/hello.txt; cat -- /notes/hello.txt | grep hello'

# 或以 staging 模式启动本地 stdio MCP Server
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db mcp \
  --workspace "$WORKSPACE_ID" --write-mode staging
```

---

## 文档、ADR 与设计规范

- **文档索引**：[docs/index.md](docs/index.md) —— SDK 指南、错误码手册（[docs/errors.md](docs/errors.md)）、Agent 信任边界、威胁模型（[THREAT_MODEL.md](THREAT_MODEL.md)）
- **基准测试**：[docs/benchmarks.zh-CN.md](docs/benchmarks.zh-CN.md) —— 可复现的单 PG vs 容器沙箱实测（`make benchmark-single-pg`）；[English](docs/benchmarks.md)
- **Agent Skills**：[holtfs-integrate](skills/holtfs-integrate/SKILL.md)（编程 Agent 一键接入）、[holtfs](skills/holtfs/SKILL.md)（运行时工作区契约）、[holtfs-adoption](skills/holtfs-adoption/SKILL.md)（存量 PG 表原地接管）
- **纯 SQL PostgreSQL 扩展打包**：[packaging/pgext/README.md](packaging/pgext/README.md)（`pg_tle` + Pigsty `pgext`）
- **Single-PG Agent 参考示例**：[examples/single-pg-agent/README.md](examples/single-pg-agent/README.md)（`make example-single-pg-agent`）
- **存量业务表原地接管示例**：[examples/legacy-adoption/README.md](examples/legacy-adoption/README.md)
- **架构决策记录（ADR）**：[docs/adr/](docs/adr/README.md) —— 重点包括 [ADR-0001](docs/adr/0001-library-not-mount.md)（库形态而非挂载）、[ADR-0011](docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)（列级 `bound` 门禁）、[ADR-0012](docs/adr/0012-capability-profiles-not-migration-tools.md)（`current_only` 能力档位）以及 [ADR-0013](docs/adr/0013-pg-static-function-kernel.md)（PG 静态函数内核与零 FFI 客户端）
- **Specs 索引**：[specs/README.md](specs/README.md) —— [0001 锚点设计](specs/feat/0001-holtfs-design.md)、[0024 PG 内核设计](specs/feat/0024-pg-kernel-emitter-design.md)、[0025 内核实施计划](specs/feat/0025-pg-kernel-emitter-impl-plan.md)、[0026 Python/Go/MCP 实施计划](specs/feat/0026-pg-kernel-followup-impl-plan.md)
- **参与贡献**：[CONTRIBUTING.md](CONTRIBUTING.md) —— 本地开发、验证命令与 PR / 提交规范
- **安全政策**：[SECURITY.md](SECURITY.md) —— 支持版本、私下漏洞报告流程与安全范围

## 许可证

按你的选择，依据 [Apache License, Version 2.0](LICENSE-APACHE) 或 [MIT license](LICENSE-MIT) 任一协议开源授权。
