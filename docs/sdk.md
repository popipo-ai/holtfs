# SDK 与发布指南

HoltFS 0.1 的 Rust facade 是唯一领域语义实现。Go、Node.js 和 Python SDK 只负责惯用 API、
类型映射、取消与 native 生命周期；revision、CAS、staging、审计、adopt、GC 和 shell 语义均不在
语言 wrapper 中重写。

## 支持矩阵

| Surface | 版本/平台 | 交付物 | 运行时下载 |
|---|---|---|---|
| Rust facade / CLI | Rust 1.95.0；CLI 覆盖 Linux x86-64/arm64 glibc、macOS arm64、Windows x86-64 | Git tag 源码；平台 CLI 归档（`linux-amd64-glibc` / `linux-arm64-glibc` / `darwin-arm64` / `windows-amd64`） | 无 |
| PostgreSQL 纯 SQL 内核扩展（`holtfs-pg-kernel`） | PostgreSQL 15–17，managed layout；`pg_tle`（Supabase）与 Pigsty `pgext` 双形态 | `holtfs-pg-kernel-<ver>.tar.gz`（`pgext/` + `pgtle/` + `manifest.json` + 打包辅助文件） | 无 |
| Go | Go 1.23–1.25，Linux x86-64，`CGO_ENABLED=1` | glibc / musl tar.gz，内含 staticlib | 无 |
| Node.js | Node 20.18.1、22、24，Linux x86-64，glibc ≥ 2.30 | npm `.tgz`，内含 Node-API addon | 无 |
| Node.js 零 FFI（`@holtfs/pg`） | Node ≥ 20.18.1，macOS arm64、Linux x64/arm64、Windows；**零原生编译**（运行时只需 Node 兼容的 `pg` driver） | npm `.tgz`，纯 TypeScript | 无 |
| Python | CPython 3.10–3.14，Linux x86-64 glibc / musl | abi3 manylinux / musllinux wheel；sdist | 无 |
| Python 零 FFI（`holtfs-pg`） | CPython ≥ 3.10，任意平台（`py3-none-any`）；**零原生编译**（运行时按 extras 选择 `psycopg` 3 或 `asyncpg`） | 纯 Python wheel `holtfs_pg-0.2.0-py3-none-any.whl` | 无 |
| Go 零 FFI（`sdk-go-pg`） | Go ≥ 1.23，`CGO_ENABLED=0`，linux/darwin/windows × amd64/arm64；**零 cgo、零 Rust staticlib** | Go module（仅依赖纯 Go 的 `pgx/v5`） | 无 |

### 事务能力对照

| 形态 | 同事务机制 | 失败隔离 | 适用 |
|---|---|---|---|
| Rust（`holtfs` facade） | `OpCtx.tx: Option<&mut (dyn Any + Send)>` 注入宿主连接 | adapter 在宿主事务内自动 `SAVEPOINT`，内核错误不毒化外层事务 | 宿主本身是 Rust，直接持有 `sqlx` 事务 |
| 零 FFI `@holtfs/pg` + PG 函数内核 | `fs.withTx(tx)` 传入 `pg.PoolClient` / Drizzle tx | 每次 `op_*` 调用前自动 `SAVEPOINT holtfs_op_<seq>`，失败先 `ROLLBACK TO` 再抛出还原的 `HoltFsError` | Node/TypeScript 宿主（含提供 Node 兼容 `pg` 的 serverless 运行时） |
| 零 FFI `holtfs-pg`（Python）+ PG 函数内核 | `client.with_tx(conn)` 传入 `psycopg.AsyncConnection` / `asyncpg.Connection`（池亦可） | 每次内核调用自动 `SAVEPOINT holtfs_op_<n>`；内核错误只回滚该 savepoint，业务事务保持可用 | Python 异步宿主（FastAPI / LangGraph / 自研 agent） |
| 零 FFI `sdk-go-pg`（Go）+ PG 函数内核 | `client.WithTx(tx)` 传入 `pgx.Tx` / `database/sql` 事务 | 每次内核调用自动 `SAVEPOINT holtfs_op_<n>`；`CGO_ENABLED=0` 跨平台 | Go 宿主（pgxpool / database/sql） |
| 既有 FFI SDK（Node napi / Go cgo / Python PyO3） | 不提供宿主事务句柄；多文件原子性走 `staging` 两阶段提交 | staging commit 全有或全无；单 op 失败自身回滚 | 需要预编译原生包或非 PG 后端（SQLite）的部署 |

未列出的 OS、CPU 或 libc 不是 0.1 支持目标。Go 的非 Linux/amd64、关闭 cgo，以及错误的 libc
选择会在编译期失败；Node package metadata 也只声明实际构建过的 target。默认流水线只生成 GitHub
Release 制品（统一 `SHA256SUMS` + attestation）；公共 npm / PyPI 发布需要显式设置
`PUBLISH_NPM=true` / `PUBLISH_PYPI=true` 并配置 Trusted Publishing，Go 零 FFI 客户端则随
`sdk-go-pg/v<ver>` 子模块 tag 解析。

各语言的可运行 quickstart 与 API 约定见：

- [Go SDK](../sdk-golang/README.md)
- [Node.js SDK](../sdk-node/README.md)
- [Python SDK](../sdk-python/README.md)
- [`@holtfs/pg` 零 FFI TypeScript 客户端](../sdk-pg/README.md)
- [`holtfs-pg` 零 FFI Python 客户端](../sdk-py-pg/README.md)
- [`sdk-go-pg` 零 FFI Go 客户端](../sdk-go-pg/README.md)

## `@holtfs/pg`：零 FFI TypeScript 薄客户端

`@holtfs/pg` 不依赖 Node-API、原生二进制或编译钩子：整个包是 TypeScript，直接对
PostgreSQL 静态函数内核发 `SELECT "<schema>"."op_*"(…)`。它面向 Node 20–24 以及
macOS arm64 / Linux x64/arm64 / Windows；`npm install` 即可用（唯一运行时依赖是 Node 兼容的 `pg` driver）。

```ts
import pg from "pg";
import { HoltFsPgClient, poolExecutor } from "@holtfs/pg";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
const fs = await HoltFsPgClient.open({
  executor: poolExecutor(pool),
  workspaceId,
  actor: "agent:reports/7",
});

const tx = await pool.connect();
await tx.query("BEGIN");
await fs.withTx(tx).write("/receipts/42.md", bytes, { mimeType: "text/markdown" });
await tx.query("COMMIT"); // 业务行与文件同事务
```

要点：

- **open 只读握手**：仅调用 `capabilities()` 校验 `kernel_contract_version === 1`，
  永不执行 DDL；部署前用 `holtfs migrate up` 安装/刷新内核。
- **同事务域**：`withTx(pgClient | Drizzle tx)` 对每次内核读写自动包裹
  `SAVEPOINT holtfs_op_<seq>`；内核 `RAISE EXCEPTION` 只回滚该 savepoint，外层业务
  事务可继续提交。
- **错误契约**：只读 `SQLSTATE` + `DETAIL` 6 键 JSON；`57014` → 可重试 `timeout`；
  其余原生 PG 错误脱敏为可重试 `backend`，绝不透传 `CONTEXT`/表名/SQL。
- **存储**：`MemoryStorage`、`createS3Storage`、`createOssStorage`、
  `createSupabaseStorage` 都实现同一 `StorageBackend`；`Managed | Borrowed`
  locator 防线拒绝 borrowed 写/删/presignPut，managed 才叠 `managedPrefix`。
- **可编程虚拟 Bash**：`HoltFsBash` 提供同一 18 个内建命令 + `edit` / `diff` /
  `savepoint` / `undo --to`，`readonly | staging | direct` 三种写模式，
  `registerCommand()` 宿主业务命令，以及 `createHoltfsBashTool()` 的
  Vercel AI SDK / JSON-Schema 工具封装与输出预算。
- **parity 与真实 PG 验收**：`sdk-contract/fixture-v1.json` 三臂
  （`managed` / `bound-full` / `bound-current-only`）+ `withTx` 提交/回滚/
  savepoint 恢复 + Agent 任务链由 `sdk-pg/test/pg-e2e.test.js` 实跑。


## 零 FFI 多语言薄客户端（Python / Go）

三门零 FFI 客户端（TypeScript `@holtfs/pg`、Python `holtfs-pg`、Go `sdk-go-pg`）共享同一
PostgreSQL 函数内核与同一错误契约：open 只读校验 `kernel_contract_version`，永不执行 DDL；
宿主事务内每次内核读写自动 `SAVEPOINT holtfs_op_<n>`；只读 `SQLSTATE` + `DETAIL` 6 键 JSON，
`57014` → 可重试 `timeout`，其余原生 PG 错误脱敏为可重试 `backend`。

```python
# pip install "holtfs-pg[psycopg]"
from holtfs_pg import HoltFsPgClient, MemoryStorage, psycopg_executor

client = await HoltFsPgClient.open(
    psycopg_executor(conn), workspace_id=ws, actor="agent:reports/7",
    storage=MemoryStorage(),
)
scoped = client.with_tx(tx_conn)             # automatic SAVEPOINT per kernel call
await scoped.write("/receipts/42.md", b"...", mime_type="text/markdown")
await business_insert(tx_conn)
```

```go
// CGO_ENABLED=0 go get github.com/popipo-ai/holtfs/sdk-go-pg
client, err := holtfspg.Open(ctx, holtfspg.Config{
    Executor:    holtfspg.PgxPoolExecutor(pool),
    WorkspaceID: ws,
    Actor:       "agent:reports/7",
    Schema:      "holtfs",
    Storage:     holtfspg.NewMemoryStorage(holtfspg.MemoryStorageOptions{}),
})
scoped := client.WithTx(holtfspg.PgxTxExecutor(tx)) // automatic SAVEPOINT per kernel call
_, err = scoped.Write(ctx, "/receipts/42.md", []byte("..."),
    holtfspg.WriteOptions{MimeType: "text/markdown"})
```

两门客户端都包含同一受限虚拟 Bash（18 内建命令 + `edit`/`diff`/`savepoint`/`undo --to`、
`direct | staging | readonly` 写模式）与工具工厂（Python：OpenAI / Anthropic / LangGraph；
Go：标准 JSON Schema），并复用 `sdk-contract/fixture-v1.json` 三臂 parity 验收。

## `holtfs mcp`：标准 stdio MCP Server

Rust CLI 直接提供 newline-delimited JSON-RPC 2.0 的本地 MCP Server，任意支持 stdio MCP 的
宿主（Claude Code / Cursor / Codex 等）即插即用，无需 Node/Python 运行时：

```json
{
  "mcpServers": {
    "holtfs": {
      "command": "holtfs",
      "args": [
        "mcp", "--workspace", "0198c511-4328-7a41-8ea2-cb554956d245",
        "--database-url", "postgres://app@127.0.0.1/host",
        "--write-mode", "staging"
      ]
    }
  }
}
```

- **协议面**：`initialize`（协商 `2025-11-25` / `2025-03-26` / `2024-11-05`）、
  `notifications/initialized`、`ping`、`tools/list`、`tools/call`；stdout 只输出合法
  JSON-RPC 响应，诊断只走 stderr。协议错误使用 `-32700` / `-32600` / `-32601` / `-32602`。
  策略/校验拒绝返回 `result.isError: true` + 脱敏 6 键 `FsError` JSON；已执行但失败的 shell
  命令返回 bash 载荷（`exit_code`/`stdout`/`stderr`），其中 `stderr` 是同一个 `FsError` JSON。
- **6 个受限工具**：`holtfs_bash`、`holtfs_edit`、`holtfs_diff`、`holtfs_savepoint`、
  `holtfs_undo_to`、`holtfs_staging`。
- **三种写模式**：`direct` 立即写入；`staging` 把单条简单写命令（`mkdir`/`mv`/`rm`/
  `restore`/`echo >` / `echo >>`）与 `holtfs_edit` 路由进会话级 staging session，并在
  session 内组合同一路径的后续 append/edit，提交前对外部读者完全不可见；`readonly` 在触达
  数据库前拒绝一切写命令。
- **人工审批闸门**：默认只允许 `holtfs_staging(action="info"|"abort")`；`commit` 需宿主显式
  以 `--allow-staging-commit` 启动 server。
- **输出预算**：`--max-output-chars <N>`（默认 16000）只作用于 `holtfs_bash` / `holtfs_diff`
  的自由文本输出，按 UTF-8 字符边界安全截断并标记 `truncated: true`；其余工具返回结构化领域
  对象（`holtfs_diff` 的 revision 模式在 current_only 上返回 `unsupported`）。

## 安装发布制品

每个 tag release 都包含以下 GitHub Release 资产：

- **多平台 CLI**：`holtfs-cli-<ver>-linux-amd64-glibc.tar.gz`、
  `holtfs-cli-<ver>-linux-arm64-glibc.tar.gz`、`holtfs-cli-<ver>-darwin-arm64.tar.gz`、
  `holtfs-cli-<ver>-windows-amd64.zip`（内含 `bin/holtfs[.exe]` + license + `README.md` + `THREAT_MODEL.md`）；
- **零 FFI 客户端**：`holtfs-pg-<ver>.tgz`（`@holtfs/pg`，纯 TypeScript、零 `.node`）、
  `holtfs_pg-<ver>-py3-none-any.whl` + `holtfs_pg-<ver>.tar.gz`（纯 Python、零原生二进制）；
- **纯 SQL 内核 bundle**：`holtfs-pg-kernel-<ver>.tar.gz`（`pgext/` + `pgtle/` + 确定性 `manifest.json`）；
- **既有 FFI SDK**：Go glibc/musl archives、Node package、Python abi3/musllinux wheels 与 sdist；
- `ARTIFACTS.tsv`（压缩/归档体积与文件类型）、`SHA256SUMS`、SPDX JSON SBOM、第三方许可证清单和 GitHub artifact attestation。

各语言包本身也包含 Apache-2.0/MIT license 与 `THREAT_MODEL.md`。下载后先执行：

```sh
sha256sum --check SHA256SUMS
```

零 FFI 包可直接安装：Node 用 `npm install ./holtfs-pg-<ver>.tgz`，Python 用
`python -m pip install ./holtfs_pg-<ver>-py3-none-any.whl`；两者都无原生编译步骤。
内核 bundle 按包内 `pgext/README.md` 以 `CREATE EXTENSION holtfs;` 安装，安装后仍需执行
`post_install_grants.sql` 完成最小权限授权（安装扩展 ≠ 对业务角色放权）。

Go 零 FFI 客户端以 **Go module 子模块 tag** 发布：release workflow 在 GitHub Release 成功后幂等创建并推送
`sdk-go-pg/v<ver>`（本地可用 `make release-tag-go-pg`），因此
`go get github.com/popipo-ai/holtfs/sdk-go-pg@v<ver>` 直接可用。

**可选公共渠道发布（默认关闭）**：仓库变量 `PUBLISH_NPM=true` 时 release workflow 以
`npm publish --provenance --access public` 发布 `@holtfs/pg`；`PUBLISH_PYPI=true` 时通过
`pypa/gh-action-pypi-publish` 的 Trusted Publishing 发布 `holtfs_pg` wheel 与 sdist。两者都使用
GitHub OIDC（`id-token: write`）；npm 同时接受仓库 secret `NPM_TOKEN`，便于未启用 Trusted
Publishing 时回退。未设置变量时只发布 GitHub Release 资产，不触碰公共 registry。

同一 tag 的同名 asset 不允许覆盖；release workflow 的重跑遇到已存在 asset 会失败。若渠道发布失败，撤销 latest/channel 指针，但保留已经生成的 release、checksum 与 attestation 供审计，再以新版本修复。
创建 release tag 前先运行 `make prepare-release`，由 git-cliff 把对应版本写入 `CHANGELOG.md`；打包门禁同时校验 tag、Cargo、npm、Python metadata 与 changelog 标题一致。`make release` 在 `cargo release tag/push` 之后自动执行 `make release-tag-go-pg`。

## 配置与迁移角色

生产环境把 DDL 与 runtime 分离。migration role 运行 `holtfs migrate up`；SDK runtime 使用
`migrate=false`，启动时只读校验 schema contract version。PostgreSQL runtime role 的授权边界可以
收窄到 HoltFS 自有 schema：

```sql
GRANT CONNECT ON DATABASE app_database TO holtfs_runtime;
GRANT USAGE ON SCHEMA holtfs TO holtfs_runtime;
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA holtfs TO holtfs_runtime;
GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA holtfs TO holtfs_runtime;

ALTER DEFAULT PRIVILEGES FOR ROLE holtfs_migrator IN SCHEMA holtfs
  GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO holtfs_runtime;
ALTER DEFAULT PRIVILEGES FOR ROLE holtfs_migrator IN SCHEMA holtfs
  GRANT USAGE, SELECT ON SEQUENCES TO holtfs_runtime;
```

### 原生 OSS（`kind: "oss"`）最小配置

```yaml
storage:
  backend:
    kind: oss
    endpoint: https://oss-cn-<region>.aliyuncs.com   # 服务端请求（内网 endpoint 亦可）
    # presign_endpoint: https://public.example.com  # 生成 presign URL 的公网 endpoint；缺省回落 endpoint
    bucket: app-bucket
    access_key_id: ${OSS_ACCESS_KEY_ID}
    access_key_secret: ${OSS_ACCESS_KEY_SECRET}
    # security_token: ${OSS_STS_TOKEN}              # 可选 STS；长驻进程推荐 role_arn/OIDC 刷新
    # managed_prefix: holtfs                        # managed 对象物理前缀，默认 holtfs
    # addressing_style: virtual                     # virtual(默认)/path/cname
    # presign_addressing_style:                     # 缺省回落 addressing_style
```

对应的 RAM 授权形状（managed prefix 全动词、borrowed prefixes 只读默认无 DELETE）见下一节
「OSS（`kind: "oss"`）的 RAM policy 模板」；CLI flag/env 为 `--oss-*` / `HOLTFS_OSS_*`
九键（与 YAML 字段同名）。

不要给 runtime role 其他业务 schema 的权限。S3-compatible 凭证同样应只允许配置的 bucket/prefix
执行读、写、列举和删除；presign GET/PUT 仍受该身份权限约束。SQLite 场景用文件权限隔离数据库和
local storage root。

## OSS（`kind: "oss"`）的 RAM policy 模板

原生 OSS 后端（OpenDAL `services-oss`，0015 §2.3）的双区模型决定授权形状：**managed
prefix 全动词，borrowed prefixes 只读**。这与 §2.4 的 adapter locator 防线互证——
RAM 侧与 adapter 侧任一层失守都不致删除或覆写宿主既有对象：

```jsonc
{
  "Statement": [
    {
      "Effect": "Allow",
      "Action": [
        "oss:GetObject", "oss:PutObject", "oss:DeleteObject",
        "oss:CopyObject", "oss:GetObjectMeta", "oss:HeadObject"
      ],
      "Resource": [
        "acs:oss:*:*:<bucket>/<managed_prefix>/*"   // 默认 holtfs/*；HoltFS 独占 mutation authority
      ]
    },
    {
      "Effect": "Allow",
      "Action": ["oss:ListObjects"],
      "Resource": ["acs:oss:*:*:<bucket>"],        // list 的规范形态是 bucket 级资源 + Prefix 条件
      "Condition": { "StringLike": { "oss:Prefix": ["<managed_prefix>/*"] } }
    },
    {
      "Effect": "Allow",
      "Action": ["oss:GetObject", "oss:GetObjectMeta", "oss:HeadObject"],
      "Resource": [
        "acs:oss:*:*:<bucket>/<borrowed_prefix>/*"  // 宿主既有对象；**默认无 DELETE/PUT**
      ]
    },
    {
      "Effect": "Allow",
      "Action": ["oss:ListObjects"],
      "Resource": ["acs:oss:*:*:<bucket>"],
      "Condition": { "StringLike": { "oss:Prefix": ["<borrowed_prefix>/*"] } }
    }
  ]
}
```

要点：

- managed prefix（`content/` 与 `staging/` 逻辑命名空间映射后的物理前缀）授予
  GET/HEAD/PUT/LIST/DELETE/COPY 全动词；borrowed prefixes（adopt 的宿主既有对象）
  只授予 GET/HEAD/LIST——**不授予 DELETE**（adapter 的 `delete(Borrowed)` 防线与它
  同向，0023 Phase 1）。bucket 级 ACL 保持私有。
- presign URL 仍受该身份权限约束：presign PUT 只签 `staging/` managed key（§2.4 防线
  在 adapter 入口复检），所以 policy 不需要为浏览器直传单独放宽。
- **STS 优先**：长驻进程推荐 `role_arn` / OIDC 由 OpenDAL 内建刷新临时凭证，不要把
  即将过期的 `security_token` 固化进配置；长期 AK/SK 只用于开发与契约测试。
- `holtfs doctor` 的 storage probe 就是这份 policy 的在线验证：managed staging 探针
  对象即用即删，head/list/presign GET/PUT 双通道按 `StorageCaps` 断言——policy 缺
  PUT/DELETE 时 `storage_round_trip` FAIL，缺 presign 面时 `storage_presign` FAIL。

### 真实 OSS 凭证 smoke 清单（凭证齐备时按单执行）

以下清单不得以 mock/emulator 替代（0015 §3/D6）；CI 的 contract-matrix 在 secrets
齐备时对 OSS 列跑同一行为套件（`HOLTFS_REQUIRE_OSS=1` 防凭证静默失效），本清单是其
部署版核对项：

1. put / get / range / stream / list / copy / delete 全通（矩阵行为套件参数化覆盖）。
2. internal endpoint 服务端读写 + public endpoint presign GET/PUT 双通道：HTTP 回环
   验证 URL 可达且内容一致；presign URL host 为 virtual-hosted 形态。
3. borrowed key 不带 `managed_prefix` 物理前缀、GC 不删（RAM policy 与 adapter 防线
   双侧验证）；managed 列举返回逻辑 key，不泄漏物理前缀。
4. 长期 AK/SK 与 STS 两组凭证各跑一遍（`HOLTFS_TEST_OSS_*` 与 `HOLTFS_TEST_OSS_STS_*`
   组互换重跑 contract matrix）。
5. 403 / 404 / 签名错误 / 过期 URL / 网络超时 → 稳定 `FsError` 分类（`backend` /
   `not_found`；错误消息不含 endpoint/bucket/签名 query）。
6. 无凭证环境：OSS 列显式跳过并打日志（fork PR 路径）；`HOLTFS_REQUIRE_OSS=1` 时
   凭证不齐即红。

## Bound layout 的安全模型（`database.layout`，ADR-0011）

`managed`（默认）下 HoltFS 只读写自己的 schema，runtime role 的授权边界如上文所示。
`bound`（仅 PostgreSQL）把逻辑表/列绑定到宿主既有合约兼容表，安全承诺以**列粒度**
继续由权限系统强制执行——不是约定，是 `GRANT`：

1. **per-column manifest GRANT**：GRANT 模板由 contract descriptor 的语句注册表机械生成
   （`holtfs doctor` 的 `layout_privileges` 检查按它验证；`holtfs_schema::fixture::BoundFixture::grant_sql`
   可为 fixture/示例生成同形 SQL）。形态要点：
   - `revisions` / `revision_metadata`（immutable / append-only）只 `SELECT + INSERT`——
     DB 层即无 UPDATE/DELETE 可能；
   - `nodes` 的 `id` / `workspace_id` / `created_at` / `kind` 无 `UPDATE`（身份与创建事实不可改写）；
   - 未映射的业务列（Asset 名、租户标签、历史 path 等）**零授权**。
   PG 语法注意：列清单按 privilege 逐个给出（`GRANT SELECT (cols…), INSERT (cols…), UPDATE (cols…) ON …`），
   不能用一个列清单共享多个 privilege。
2. **fail-closed 门禁**：bound open 逐项硬校验（`layout_contract_violation`），不存在
   「warning 但能用」的形态——runtime role 是 superuser 或表 owner、持有表级权限
   （直接/继承/PUBLIC）、对未映射列有任何权限、映射列不满足 manifest、表上有
   trigger/rule、非 ordinary relkind、启用 RLS、约束类型超出 allowlist、未映射列
   NOT NULL 无 default/generated、fingerprint 缺失或不一致，一律拒绝 open。
   `holtfs doctor` 的 layout 分支（catalog/privileges/constraints/data_invariants/
   write_probes）给出完整证据与 provenance。
3. **single writer**：bound 表的映射字段只有 HoltFS 一个 mutation authority。宿主侧写
   映射字段的 RPC/trigger/任务必须在 flip 后下线；迁移窗口的 transition projector
   只能短期、可删除，禁止演变为长期双写。
4. **trigger 禁令**：bound v1 不接受 bound 表上任何非 internal trigger/rule（包括
   「只填业务列」的形态）；宿主 trigger 填充业务列的需求另立 ADR 评估。
5. **RLS 与 Data API 暴露**：bound 表启用 RLS 即 open 拒绝；表位于 exposed schema 时，
   宿主以 RLS 之外的机制（GRANT 回收、schema exposure 配置）管理 Data API 面——
   layout 配置本身不改变任何权限。
6. **fingerprint 运维**（schema 契约 v4 `holtfs.control`）：`holtfs migrate up`（携带
   bound 配置的迁移角色）是唯一的 claim/轮换动作；open 与 doctor 只读比对。布局变更
   后以同一命令重跑即可轮换；`layout_contract_violation` 的 mismatch 消息含期望/实际
   指纹各前 12 hex。

宿主业务表可以对 bound 的 node/revision 物理表建 FK（含 `(workspace_id, id)` 复合 FK，
需在 bound 表上加可引用的唯一键）；HoltFS 不感知这些 FK，也不依赖它们做授权。
完整接入示例（baseline → scan/投票 → managed provision → conformance + 两侧授权 →
verify → claim → doctor 验收；full 与 current_only 双场景）见
`examples/legacy-adoption/`。

## 事务能力

| 能力 | Rust in-process | Go / Node.js / Python |
|---|---|---|
| 单个 HoltFS op 原子性 | 支持 | 支持 |
| 多个 HoltFS op 原子提交 | staging | staging |
| 与宿主业务表共用同一 DB transaction | `OpCtx.tx` | 不跨 FFI |

外部 SDK 无法把宿主 driver 的连接交给 Rust sqlx。需要“业务提交后再发布一组文件”时，先创建
staging session；业务事务成功后 commit，失败时 abort，残留对象由 lease/grace/GC 规则收敛。
这是可补偿 saga，不是跨连接原子事务。

## Shell surfaces

| Surface | Implementation | Notes |
|---|---|---|
| Rust / Go / Python `exec` | Rust `holtfs-shell` via facade/FFI | Shared parity fixtures |
| Node `Client.exec` | Same Rust L2 over napi | Cross-SDK vertical gate only |
| Node `createRestrictedBash` | just-bash + `HoltFsFileSystem` | Primary Node shell UX; path `..` / NUL reject |

Rust↔just-bash golden alignment is deferred to appendix A (v1.1). Do not assume identical output.

## Browser upload、adopt 与 GC

Browser upload 只适用于支持 presign PUT 的 S3-compatible backend：声明 hash、size、mime 申请
ticket，上传到 staging key，再调用 finalize；memory/local 会稳定返回 `unsupported`。

`adopt` 用于登记已经存在的 caller-owned object。`Verify` 流式校验 hash/size，`Declare` 只核对
size 并保留 declared integrity 标记。adopt 内容是 borrowed ownership，HoltFS GC 永不删除；
`content/` 与 `staging/` 是 managed 保留前缀，不能 adopt。`gc_orphans` 只扫描这两个保留前缀，
并受 grace period、lease、staging/upload 状态和 DB live reference 保护。

## 兼容与升级

0.1 的 Cargo、npm、Python 与 release tag 使用同一 semver。Go UniFFI binding/header/native archive
必须来自同一 release；生成代码在初始化时校验 UniFFI contract version 和逐方法 checksum。SDK
升级时不要混用旧 native asset，并先运行 `holtfs migrate status`；runtime 接受 schema contract
version 大于或等于其最低版本，但永不自行执行 DDL。

**能力档位与 layout contract 版本**（0019/0022）：`full` 档的 fingerprint canonical 字节保持
不变——既有 bound-full 部署升级到支持 `current_only` 的 runtime 后**直接 open，无需重新
claim**（layout contract v1 的 hash 不含档位键）。切档（full ↔ current_only）是显式运维动作，
不是热切换：停止相关写入并排空旧进程与在途 session/upload，由宿主自己的变更流程准备目标表
形状与数据，再携带目标 layout 运行 `holtfs migrate up` 完成 claim 与 open。回滚同样必须走
「停写 + 宿主准备 + 显式 claim」——HoltFS 不自动搬运或转换数据，旧 full runtime 也不能直接
连到 current_only 布局上。调用方用 `capabilities()` 在发起操作前发现档位并降级（见
[errors.md](./errors.md) 的 current_only 条目）。

0.1 的自动化 S3-compatible qualification endpoint 是 PostgreSQL 17 + MinIO 组合；部署到其他托管实现前，应以目标环境的最小权限凭证重跑等价的 write/read、presign GET/PUT、finalize、adopt 与 GC 流程。
