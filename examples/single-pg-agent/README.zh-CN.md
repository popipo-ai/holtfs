# Single-PG Agent —— 参考示例

[English](README.md) | 简体中文

一个 PostgreSQL 数据库同时承载**业务表**与 HoltFS 文件系统内核。本示例创建
`app.orders`、`holtfs` schema、两个最小权限角色与两个连接池，然后用一段确定性脚本
端到端断言 Single-PG 的全部卖点：同事务写入、staging 审批、带宿主业务命令的可编程
Virtual Bash，以及 `holtfs mcp` stdio Server。

不需要 LLM API key 或任何云服务（首次运行仅需拉取 `postgres:17.6-alpine` 与本地
`npm` 依赖）。

> **仅用于示例的凭证。** 本目录所有角色/密码都刻意写成显眼的
> `example-only-...`，且只作用于 `docker compose` 在 `55433` 端口上的临时数据库。
> 切勿在其他任何地方复用。

## 60 秒快速开始

```sh
make example-single-pg-agent
```

在 macOS 上使用 Colima 且没有默认 Docker socket 时，先导出
`DOCKER_HOST=unix://$HOME/.colima/default/docker.sock`。

该 target 会：

1. 启动 `127.0.0.1:55433` 上的 `postgres:17.6-alpine` 并加载 `sql/*.sql`；
2. 构建 CLI，并以 `app_owner` 执行 `holtfs migrate up`；
3. 用 `holtfs kernel package` 生成最小权限授权（`post_install_grants.sql`），
   并以 `app_owner` 应用（不手写内核授权）；
4. 以 `holtfs_runtime` 运行 `holtfs doctor`（必须退出 `0`）；
5. 安装/构建 `sdk-pg`，再运行 `node src/demo.mjs` 与
   `node src/mcp-smoke.mjs`；
6. 无论成功失败都执行 teardown（`docker compose down -v`）。

预期结尾输出：

```text
PASS 9/9
single-PG agent example: OK
PASS 6/6
holtfs mcp stdio smoke: OK
example-single-pg-agent: OK
```

随时可用 `make example-single-pg-agent-down` 手动拆除。

### 手动步骤

```sh
# 1. 启动 PostgreSQL、角色与种子数据
docker compose -f examples/single-pg-agent/compose.yaml up -d --wait

# 2. 以 DDL 角色 provision
cargo build -q -p holtfs-cli --locked
target/debug/holtfs migrate up --config examples/single-pg-agent/holtfs.provision.yaml

# 3. 生成并应用授权（不要手写内核授权）
tmp=$(mktemp -d)
target/debug/holtfs kernel package --config examples/single-pg-agent/holtfs.provision.yaml \
  --runtime-role holtfs_runtime --out "$tmp/package"
docker compose -f examples/single-pg-agent/compose.yaml exec -T pg \
  psql "postgres://app_owner:example-only-owner@127.0.0.1:5432/postgres" \
  -v ON_ERROR_STOP=1 -f - < "$tmp/package/pgext/post_install_grants.sql"

# 4. 以 agent 面角色做运行时体检
target/debug/holtfs doctor --config examples/single-pg-agent/holtfs.runtime.yaml

# 5. SDK、demo 与 MCP 冒烟
( cd sdk-pg && npm ci && npm run build )
( cd examples/single-pg-agent && npm install --no-package-lock )
HOLTFS_CLI_BIN="$PWD/target/debug/holtfs" node examples/single-pg-agent/src/demo.mjs
HOLTFS_CLI_BIN="$PWD/target/debug/holtfs" node examples/single-pg-agent/src/mcp-smoke.mjs

# 6. 拆除
docker compose -f examples/single-pg-agent/compose.yaml down -v
```

## 架构：一个数据库、两个连接池、两个角色

```text
                    ┌────────────────────── PostgreSQL :55433 ──────────────────────┐
                    │                                                               │
  app_runtime ──────┤  app.orders            (业务 DML)                             │
  (宿主应用池)      │      +                holtfs.*  (内核表)                      │
        │           │   继承 holtfs_runtime                                         │
        │           │      └─ withTx(宿主事务) → 订单行 + 收据文件原子提交            │
        │           │                                                               │
  holtfs_runtime ───┤  内核 EXECUTE + managed 表 DML，对 app.* 零权限                  │
  (agent/MCP 池)    │                                                               │
                    └───────────────────────────────────────────────────────────────┘
```

| 角色 | 使用者 | 权限 |
|---|---|---|
| `app_owner` | `holtfs migrate up`、授权 | `holtfs` 内 DDL；不承载运行时流量 |
| `app_runtime` | 宿主应用连接池 | `app.orders` 的 `SELECT, INSERT`；**继承** `holtfs_runtime`，使 `withTx` 能在同一连接上提交业务行与文件 |
| `holtfs_runtime` | `@holtfs/pg` agent 客户端、`holtfs doctor`、`holtfs mcp` | 内核 `EXECUTE` + managed 表 DML；`control` / `schema_migrations` 只读；**对 schema `app` 无 `USAGE`** |

继承是单向的：agent 面角色不会因此拿到业务表权限，所以即使遭遇 prompt injection，
Agent 也读不到 `app.orders`（demo 步骤 9 用 PostgreSQL `42501` 证明）。

## demo 每一步证明什么

| 步骤 | 断言 |
|---|---|
| 1 | `capabilities()` 报告 `layout_mode = "managed"`、`revision_chain = "full"` |
| 2 | `BEGIN` → `INSERT app.orders` → `withTx(tx).write(...)` → `COMMIT`：订单行与文件都存在 |
| 3 | 同样流程改为 `ROLLBACK`：订单行与文件都不存在 |
| 4 | 宿主事务内的内核 `not_found` 被 savepoint 隔离；后续 INSERT + 写入仍能提交（无 `25P02`） |
| 5 | `HoltFsBash.registerCommand("orders", …)` 通过**宿主池**查询 `app.orders`，`orders --status open \| grep priority` 正常输出 |
| 6 | `staging` 模式下，外部读者在 `bash.commitStaging()` 前得到 `not_found`；提交后读到 `# Daily v2` |
| 7 | `direct` 模式的 `savepoint` → 写文件 → `undo --to` 后文件消失 |
| 8 | `echo $(whoami)` 返回结构化 `unsupported_syntax`；宿主机不执行任何东西 |
| 9 | `holtfs_runtime` 查询 `app.orders` 得到 SQLSTATE `42501`；agent 可见的错误 JSON 只有六个字段，不含 `CONTEXT`、表名或 DSN |

`src/mcp-smoke.mjs` 还会以每次运行的新 workspace UUID 拉起真实的 `holtfs mcp` 进程，
断言：`initialize`、恰好 6 个工具、`holtfs_bash` 的 staged 写入、`holtfs_staging info`、
`commit` 被拒（`unsupported` / `staging_commit_requires_host_approval`）以及 `abort` 成功。

## 把 Claude Code / Cursor 指过来

本目录的 `.mcp.json` 是可直接使用的 stdio Server 配置：

```json
{
  "mcpServers": {
    "holtfs": {
      "command": "holtfs",
      "args": [
        "mcp", "--workspace", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
        "--database-url", "postgres://holtfs_runtime:example-only-holtfs@127.0.0.1:55433/postgres",
        "--write-mode", "staging"
      ]
    }
  }
}
```

- 先把二进制放进 `PATH`：`export PATH="$PWD/target/debug:$PATH"`（或使用 release 构建）。
  配置中的 `command` 从 `PATH` 解析 `holtfs`。
- **Claude Code** 从项目根目录读取 `.mcp.json`：把本文件复制过去，或直接把本目录作为
  项目根启动。
- **Cursor** 读取 `.cursor/mcp.json`：把 `mcpServers` 对象复制进去。
- `--write-mode staging` 让 Agent 的写入在宿主批准前不可见；除非用
  `--allow-staging-commit` 重启 Server，否则 `commit` 会被拒绝。

## 本示例**不**覆盖什么

- **没有 LLM 循环。** demo 脚本代替模型，保证确定性且无需 key；接入任意 tool-calling
  SDK 时使用 `createHoltfsBashTool(...)` 或 MCP Server。
- **没有 S3 / OSS / Supabase 卸载。** 文件在 64 KiB `inline_threshold` 以下保持
  inline，存储后端为 `memory`；字节卸载见 [`docs/sdk.md`](../../docs/sdk.md)。
- **仅 `managed` 布局。** 原地接管既有 `files` / `documents` 表（PostgreSQL `bound`
  布局、列级授权）见 [`../legacy-adoption/`](../legacy-adoption/README.md)。
- **不是生产加固示例。** 容器使用 `127.0.0.1` 上的示例密码；生产部署需要密钥管理、
  TLS 与真实的备份/高可用方案。
