# HoltFS

English | [简体中文](README.zh-CN.md)

**The Filesystem & Shell API for AI Agents — powered by a single PostgreSQL database, no VM sandbox required.**

> ⚠️ **Alpha.** The PostgreSQL static-function kernel (`managed`, `bound-full`, `bound-current-only`), pure-SQL extension packages (`pg_tle` / `pgext`), zero-FFI TypeScript / Python / Go thin clients, `holtfs mcp`, Rust facade/CLI, and legacy FFI SDKs are implemented and verified against real PostgreSQL 15–17 and MinIO/S3. Validate against your target database and object store before production use.

---

## Not an Agent Computer — a Single-PG Filesystem & Shell API

Most agent products do not need to give every user a Linux VM. If your agent writes reports, edits specs, searches knowledge bases, drafts support replies, or produces business artifacts — and never needs `gcc`, `pytest`, or `git clone` — spinning up a container sandbox per session adds cold starts, lifecycle orchestration, and a hard wall between agent files and your application database.

HoltFS takes the opposite path: **install a pure-SQL function kernel into the PostgreSQL database you already run**, and give your agent a restricted, database-backed **Filesystem & Shell API** (`ls`, `cat`, `grep`, `find`, `edit`, `diff`, `mv`, `rm`, `restore`, `savepoint`, `undo`, `|`) from TypeScript, Python, Go, Rust, or MCP.

| Dimension | Agent Computer / Execution Sandbox<br>*(E2B, Daytona, Modal, Cloudflare Computer, microVMs)* | **HoltFS: Single-PG Filesystem & Shell API**<br>*(PG pure-SQL kernel + zero-FFI clients / MCP)* |
|---|---|---|
| **Built for** | Running untrusted code & arbitrary binaries (`pytest`, `gcc`, `git`) | Business agents that read, search, edit, and publish workspace files |
| **New infrastructure** | Per-session microVMs/containers, image builds, volume sync | **None** — lives inside your existing PostgreSQL (`CREATE EXTENSION` / `pg_tle` / `migrate up`) |
| **Business data consistency** | Separate disk; sync back via webhooks or jobs | **Same DB, same transaction (`withTx`)** — order row + receipt file commit or roll back atomically |
| **Multi-tenancy** | One container / volume per workspace | **Row-level multi-tenancy** — 100k workspaces are rows in one table, queryable with plain SQL |
| **Security model** | Execution sandbox (isolates arbitrary code) | **Capability sandbox** (executes no user code; restricted verbs + PG `SECURITY INVOKER` column-level `GRANT`) |
| **Review & recovery** | Container snapshots or bespoke plumbing | Built-in `staging` approval sessions, `savepoint` / `undo`, single-RTT `edit`, structured JSON errors |

**Single PostgreSQL DB out of the box:** text and small/medium files stay inline inside PostgreSQL with zero external storage required. When you need large binary files or direct browser uploads, plug in S3, Alibaba Cloud OSS, or Supabase Storage as an optional byte-offload layer — PostgreSQL remains the transactional authority.

---

## 30-second quickstart

### 1. Install the pure-SQL kernel into PostgreSQL

Choose whichever deployment channel fits your PostgreSQL setup:

- **Standard PostgreSQL / Pigsty `pgext`** (non-superuser DB owner, `trusted = true`, `superuser = false` — see [packaging/pgext](packaging/pgext/README.md)):
  ```sql
  CREATE EXTENSION holtfs;
  -- then apply post_install_grants.sql to bind your least-privilege runtime role
  ```
- **Supabase `pg_tle` / `database.dev`** (non-superuser `pgtle_admin`): run `pgtle_extension.sql`, `CREATE EXTENSION holtfs;`, and `post_install_grants.sql` emitted by `holtfs kernel package`.
- **CLI / DBA migration pipeline** (supports both `managed` and `bound` existing host tables):
  ```sh
  holtfs migrate up --config holtfs.yaml
  # or export deterministic SQL offline for DBA review:
  holtfs kernel emit --config holtfs.yaml --runtime-role holtfs_runtime --out ./migrations/
  ```

Runtime clients never execute DDL; they verify the installed kernel via a read-only `capabilities()` handshake at open.

### 2. Give your agent a programmable Shell Tool + same-transaction writes

#### TypeScript (`@holtfs/pg` — zero FFI, no native compile)

```ts
import pg from "pg";
import { HoltFsPgClient, HoltFsBash, createHoltfsBashTool, poolExecutor } from "@holtfs/pg";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
const fs = await HoltFsPgClient.open({
  executor: poolExecutor(pool),
  workspaceId: "0198c511-4328-7a41-8ea2-cb554956d245",
  actor: "agent:support/42",
});

// 1) Atomic business transaction + file write (automatic SAVEPOINT on every kernel call)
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

// 2) Programmable Virtual Bash with staging approval + custom business command piping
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

// Invisible to outside readers until the host approves:
await bash.commitStaging();
```

#### Python (`holtfs-pg` — pure `py3-none-any` wheel, `psycopg` 3 or `asyncpg`)

```python
async with pool.acquire() as conn:
    async with conn.transaction():
        scoped = client.with_tx(conn)  # automatic SAVEPOINT per call
        await conn.execute("INSERT INTO orders (id) VALUES ($1)", order_id)
        await scoped.write(f"/receipts/{order_id}.md", b"# Receipt\n", mime_type="text/markdown")
```

Full quickstart (OpenAI / Anthropic / LangGraph tool factories): [sdk-py-pg/README.md](sdk-py-pg/README.md).

#### Go (`sdk-go-pg` — `CGO_ENABLED=0`, `pgx/v5` or `database/sql`)

```go
tx, _ := pool.Begin(ctx)
defer tx.Rollback(ctx)
scoped := client.WithTx(holtfspg.PgxTxExecutor(tx)) // automatic SAVEPOINT per call
_, _ = tx.Exec(ctx, "INSERT INTO orders (id) VALUES ($1)", orderID)
_, _ = scoped.Write(ctx, "/receipts/"+orderID+".md", []byte("# Receipt\n"), holtfspg.WriteOptions{MimeType: "text/markdown"})
_ = tx.Commit(ctx)
```

Full quickstart (cross-compiles with `CGO_ENABLED=0` to Linux / macOS / Windows): [sdk-go-pg/README.md](sdk-go-pg/README.md).

#### MCP (`holtfs mcp` — Claude Code, Cursor, Codex, any stdio MCP host)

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

Exposes six restricted tools (`holtfs_bash`, `holtfs_edit`, `holtfs_diff`, `holtfs_savepoint`, `holtfs_undo_to`, `holtfs_staging`) over newline-delimited JSON-RPC 2.0 on stdio. Staging commit is refused by default unless the host explicitly passes `--allow-staging-commit`.

> Run the full reference example: `make example-single-pg-agent` (see [`examples/single-pg-agent/README.md`](examples/single-pg-agent/README.md)).

---

## Why not just build your own `files` table?

If a simple `files(id, path, content_key)` table already covers your needs, use it. HoltFS exists for the parts that are slow to build and easy to get wrong once agents start writing concurrently:

| Capability | Self-built `files` table | HoltFS |
|---|---|---|
| Content version chain & rollback | usually devolves to `version int` or overwrite | Immutable revisions, `base_revision_id` CAS, session `savepoint` / `undo_to` |
| Actor-level audit & replay | usually just `updated_at` | `op_log` with actor (session/turn) + workspace-scoped idempotency keys |
| Concurrent agent edits | last-write-wins by default | Optimistic CAS on every write + single-RTT `op_edit_text` |
| Soft delete, restore & orphan GC | the classic long-term storage leak | Soft delete, batch `restore`, lease- and grace-protected orphan GC |
| Human-in-the-loop review | roll your own draft tables | Transactional `staging` sessions + `readonly` / `staging` / `direct` shell write modes |
| Agent-facing verb set | one bespoke tool per endpoint | Restricted Virtual Bash (`ls/cat/grep/edit/diff/mv/rm`…) + custom command pipes |

And if you **already have** a `files` or `documents` table in PostgreSQL, you don't need to migrate data or double-write: **`bound` layout** compiles the static function kernel directly onto your existing table and column identifiers (`full` 3-table closure or single-table `current_only`), leaving your business columns untouched and inaccessible to the HoltFS DB role. Run `holtfs adopt scan` and `holtfs doctor` to verify bindability column by column — see [examples/legacy-adoption](examples/legacy-adoption/README.md).

---

## Restricted Shell API & Output Integrity

Every command is dispatched through a closed registry — HoltFS never inspects host `PATH`, never spawns subprocesses, and never evaluates host shell syntax.

- **Core 18 commands** (Rust `holtfs-shell` + all zero-FFI Virtual Bash clients):
  - Browse/search: `ls`, `tree`, `stat`, `find`, `grep`
  - Read/filter: `cat`, `head`, `tail`, `wc`, `url`
  - Mutate (whole-file / soft-delete / move only): `echo` (`>` / `>>`), `mkdir`, `mv`, `cp`, `rm`, `restore`
  - History: `log`, `undo`
- **Programmable Virtual Bash extensions** (`@holtfs/pg`, `holtfs-pg`, `sdk-go-pg`) & **MCP tools** (`holtfs mcp`):
  - `edit` (single-RTT `op_edit_text` exact-once replacement), `diff` (two files or two revisions), `savepoint`, `undo --to <savepoint>`
  - Write modes: `direct`, `staging` (invisible until host commits), `readonly` (refused before DB)
  - `registerCommand()` (zero-FFI clients): plug host business commands directly into `;`, `&&`, `||`, and `|` pipelines
  - Built-in tool factories with embedded skill instructions and UTF-8-safe output character/token budgets

The grammar supports quoting, escaping, `;`, `&&`, `||`, `|`, and `echo`-only `>`/`>>`. Command substitution `$(...)`, backticks, `$VAR` expansion, background jobs `&`, arbitrary redirects, compound loops, and external commands are rejected with structured `unsupported_syntax` errors and actionable hints.

### Agent output integrity

Three guarantees make output safe for an agent to parse — see [docs/agent-trust-boundary.md](docs/agent-trust-boundary.md):

- **Metadata carries no control characters.** Path segments and actor strings reject every Unicode `Cc` character at parse time (and in PostgreSQL via `CHECK`), so filenames cannot forge extra `ls -l` rows or TSV fields. File bytes remain untrusted data.
- **Bounded searches fail instead of truncating.** `find` / `grep` exceeding configured limits return `quota_exceeded` with a narrowing hint rather than a silently shortened list.
- **Degenerate arguments are rejected.** Empty `grep` patterns and `head -n 0` / `tail -n 0` return `invalid_input`, so empty output always means "no match".

---

## Security model

HoltFS is a **capability sandbox**, not an execution sandbox:

- **Zero arbitrary code execution** — no FUSE mount, no host shell fallback, no user code execution.
- **Database-enforced least privilege** — every generated PG kernel function is `SECURITY INVOKER` with `SET search_path = ''`, zero `EXECUTE`/`format()`, and zero `SELECT *`. Under `managed` layout, the runtime role only touches the `holtfs` schema (with `control` and `schema_migrations` read-only). Under `bound` layout, PostgreSQL **column-level `GRANT`** enforces that your unmapped business columns remain zero-privilege even if an agent is prompt-injected.
- **Structured, redacted errors** — every error is a 6-field JSON object (`code`, `message`, `hint`, `path`, `constraint`, `retryable`) over PostgreSQL custom `SQLSTATE P0101..P0120` + `DETAIL`. Clients never expose `CONTEXT`, table names, credentials, or raw SQL. See [docs/errors.md](docs/errors.md) and [THREAT_MODEL.md](THREAT_MODEL.md).

---

## When *not* to use HoltFS

We'd rather lose you here than in production:

- **You need an Agent Computer / execution sandbox** (running compilers, `pytest`, `npm install`, `git clone`, `mmap`, POSIX file locks, or arbitrary binaries) — use E2B, Modal, Daytona, `@cloudflare/computer`, or a real container/microVM.
- **You don't need transactional co-location with a database** and are happy with plain S3 or local disk.
- **You want a POSIX mount** — HoltFS is strictly an API/library/MCP surface and will never ship FUSE/NFS/CSI (see [ADR-0001](docs/adr/0001-library-not-mount.md)).

Current intentional boundaries: memory and local storage do not issue browser-facing presigned URLs (direct browser upload requires S3/OSS/Supabase Storage); `bound` layout is PostgreSQL-only and maps identifiers only (no SQL expressions or DB triggers); the legacy native FFI SDKs (`sdk-node`, `sdk-python`, `sdk-golang`) do not share a host DB transaction (use the zero-FFI PG-kernel clients `@holtfs/pg` / `holtfs-pg` / `sdk-go-pg` for `withTx`, or `staging` for FFI).

---

## SDKs & Integrations

### Zero-FFI PostgreSQL-kernel clients (recommended for PostgreSQL)

| Package | Runtime & Build | DB Drivers (`withTx` + auto `SAVEPOINT`) | Storage Adapters |
|---|---|---|---|
| [`@holtfs/pg`](sdk-pg/README.md) | TypeScript / Node 20–24, macOS / Linux / Windows, zero compile | `pg.Pool`, `pg.PoolClient`, Drizzle `tx` | Memory, S3, OSS, Supabase |
| [`holtfs-pg`](sdk-py-pg/README.md) | Pure Python 3.10–3.14 (`py3-none-any`), zero compile | `psycopg` 3, `asyncpg` | Memory, S3, OSS, Supabase |
| [`sdk-go-pg`](sdk-go-pg/README.md) | Pure Go 1.23+ (`CGO_ENABLED=0`), Linux / macOS / Windows | `pgx/v5` (`pgxpool`/`pgx.Tx`), `database/sql` | Memory, S3, OSS, Supabase |
| `holtfs mcp` | Single Rust CLI binary, stdio JSON-RPC 2.0 | PostgreSQL or SQLite | Memory, LocalFs, S3, OSS |

### Rust facade & legacy FFI SDKs (in-process Rust / SQLite / Linux x64 native)

- **Rust facade (`crates/facade`)**: direct in-process library with `OpCtx.tx` host transactions (`sqlx`), PostgreSQL + SQLite, Memory / LocalFs / S3 / native Alibaba Cloud OSS.
- **Legacy native FFI SDKs** (Linux x86-64, supports SQLite + PostgreSQL): [Go (`sdk-golang`)](sdk-golang/README.md), [Node.js (`sdk-node`)](sdk-node/README.md), [Python (`sdk-python`)](sdk-python/README.md).

Full compatibility matrix, least-privilege policies, RAM templates, and upgrade rules: [docs/sdk.md](docs/sdk.md).

---

## Agent Skills (direct integration by coding agents)

Install HoltFS skills into Claude Code, Cursor, Codex, or any Agent Skills-compatible host:

```sh
npx skills add popipo-ai/holtfs
```

| Skill | Purpose | Entry |
|---|---|---|
| **`holtfs-integrate`** | Let your coding agent integrate HoltFS into your app or MCP host (fit check, PG kernel install, least-privilege role, `@holtfs/pg` / `holtfs-pg` / `sdk-go-pg` / `holtfs mcp` wiring, end-to-end checks) | [skills/holtfs-integrate/SKILL.md](skills/holtfs-integrate/SKILL.md) |
| **`holtfs`** | Runtime workspace contract for AI agents operating inside a HoltFS workspace (commands, error recovery, recipes) | [skills/holtfs/SKILL.md](skills/holtfs/SKILL.md) |
| **`holtfs-adoption`** | Operator workflow for taking over existing PostgreSQL file tables in place (`bound` layout) | [skills/holtfs-adoption/SKILL.md](skills/holtfs-adoption/SKILL.md) |

---

## Zero-dependency local tryout (CLI & SQLite)

Try HoltFS locally without PostgreSQL or Docker:

```sh
# Deterministic in-memory semantic demo
cargo run -p holtfs-cli -- demo

# Provision a local SQLite workspace and run the restricted shell
touch /tmp/holtfs.db
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db migrate up
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db doctor

WORKSPACE_ID=00000000-0000-0000-0000-000000000001
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db sh --workspace "$WORKSPACE_ID" -c \
  'mkdir -p -- /notes; echo hello > /notes/hello.txt; cat -- /notes/hello.txt | grep hello'

# Or start a local stdio MCP server in staging mode
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db mcp \
  --workspace "$WORKSPACE_ID" --write-mode staging
```

---

## Docs, ADRs & Specs

- **Docs index**: [docs/index.md](docs/index.md) — SDK guide, error playbook ([docs/errors.md](docs/errors.md)), agent trust boundary, threat model ([THREAT_MODEL.md](THREAT_MODEL.md))
- **Benchmarks**: [docs/benchmarks.md](docs/benchmarks.md) — reproducible Single-PG vs container-sandbox measurements (`make benchmark-single-pg`); [简体中文](docs/benchmarks.zh-CN.md)
- **Agent skills**: [holtfs-integrate](skills/holtfs-integrate/SKILL.md) (coding-agent onboarding), [holtfs](skills/holtfs/SKILL.md) (runtime workspace contract), [holtfs-adoption](skills/holtfs-adoption/SKILL.md) (legacy PG table takeover)
- **Pure-SQL PostgreSQL packaging**: [packaging/pgext/README.md](packaging/pgext/README.md) (`pg_tle` + Pigsty `pgext`)
- **Single-PG agent reference example**: [examples/single-pg-agent/README.md](examples/single-pg-agent/README.md) (`make example-single-pg-agent`)
- **In-place legacy table adoption**: [examples/legacy-adoption/README.md](examples/legacy-adoption/README.md)
- **Architecture Decision Records**: [docs/adr/](docs/adr/README.md) — notably [ADR-0001](docs/adr/0001-library-not-mount.md) (library not mount), [ADR-0011](docs/adr/0011-file-graph-closure-and-fail-closed-gates.md) (column-level `bound` gates), [ADR-0012](docs/adr/0012-capability-profiles-not-migration-tools.md) (`current_only` profile), and [ADR-0013](docs/adr/0013-pg-static-function-kernel.md) (PG static function kernel + zero-FFI clients)
- **Specs index**: [specs/README.md](specs/README.md) — [0001 anchor design](specs/feat/0001-holtfs-design.md), [0024 PG kernel design](specs/feat/0024-pg-kernel-emitter-design.md), [0025 kernel impl plan](specs/feat/0025-pg-kernel-emitter-impl-plan.md), [0026 Python/Go/MCP impl plan](specs/feat/0026-pg-kernel-followup-impl-plan.md)
- **Contributing**: [CONTRIBUTING.md](CONTRIBUTING.md) — development setup, verification targets, and PR/commit conventions
- **Security**: [SECURITY.md](SECURITY.md) — supported versions, private vulnerability reporting, and security scope

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
