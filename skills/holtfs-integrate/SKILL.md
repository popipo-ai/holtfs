---
name: holtfs-integrate
description: Integrate HoltFS (Single-PostgreSQL Filesystem & Shell API for AI agents) directly into an application or MCP host. Use when a user wants to add HoltFS to a TypeScript/Node, Python, Go, or Rust codebase, connect Claude Code/Cursor/Codex via `holtfs mcp`, install the PostgreSQL pure-SQL function kernel (`migrate up`, `pgext`, `pg_tle`, or DBA SQL), wire `withTx` same-transaction writes, or expose a restricted virtual bash tool with staging approval.
---

# HoltFS Integration Guide (for Coding Agents)

You are integrating **HoltFS** — a single-PostgreSQL **Filesystem & Shell API** for AI agents — into the user's application or MCP client.

HoltFS is a **capability sandbox** inside PostgreSQL (no VM sandbox, no FUSE mount, no arbitrary code execution). Text and small/medium files stay inline inside PostgreSQL out of the box; S3 / Alibaba Cloud OSS / Supabase Storage are optional byte-offload layers for large binaries or direct browser uploads.

---

## Step 0 — Fit & Scope Gate (always check before writing code)

Check these three questions against the user's request and repository first:

1. **Does the agent need to execute arbitrary code or binaries** (`pytest`, `gcc`, `npm install`, `git clone`, `mmap`, POSIX file locks, FUSE mount)?
   - If **yes** → **stop and tell the user honestly.** HoltFS never runs user code or mounts POSIX filesystems. Recommend an execution sandbox (E2B, Modal, Daytona, `@cloudflare/computer`, or a container/microVM) instead.
2. **Does the host already have existing PostgreSQL `files` / `documents` tables to take over in place** (rather than creating a new `holtfs` schema)?
   - If **yes** → follow [`../holtfs-adoption/SKILL.md`](../holtfs-adoption/SKILL.md) first (`adopt scan` → reviewed drafts → `adopt verify` → bound claim), then come back here for Step 3–5 (runtime client wiring & verification).
3. **Is PostgreSQL available?**
   - **PostgreSQL 15–17 (recommended)** → install the pure-SQL function kernel and wire the matching zero-FFI client (`@holtfs/pg`, `holtfs-pg`, `sdk-go-pg`), `holtfs mcp`, or Rust `holtfs` facade.
   - **Local dev / SQLite only (no PostgreSQL)** → use `holtfs mcp` or the Rust facade (`crates/facade`) / legacy native FFI SDKs on `sqlite://...`. Note that the zero-FFI `*-pg` clients and `bound` layout are PostgreSQL-only.

---

## Step 1 — Inspect the target repo & pick the integration path

Inspect the workspace root (`package.json`, `pyproject.toml`, `go.mod`, `Cargo.toml`, existing DB client/ORM, MCP config) and choose the matching path:

| Host stack | Recommended package / surface | Same-tx (`withTx`) | Virtual Bash & Tool Factory |
|---|---|---|---|
| **TypeScript / Node 20–24** (`pg`, Drizzle) | `@holtfs/pg` (zero FFI, no native compile) | `fs.withTx(tx)` + auto `SAVEPOINT` | `HoltFsBash` + `createHoltfsBashTool` (Vercel AI SDK v4/v5/v6 + JSON Schema) |
| **Python 3.10–3.14** (`psycopg` 3, `asyncpg`) | `holtfs-pg` (pure `py3-none-any`, zero compile) | `client.with_tx(conn)` + auto `SAVEPOINT` | `HoltFsBash` + `create_holtfs_bash_tool` (OpenAI / Anthropic / LangGraph) |
| **Go 1.23+** (`pgx/v5`, `database/sql`) | `github.com/popipo-ai/holtfs/sdk-go-pg` (`CGO_ENABLED=0`) | `client.WithTx(...)` + auto `SAVEPOINT` | `NewBash` + `NewBashTool` (JSON Schema) |
| **MCP host** (Claude Code, Cursor, Codex, stdio) | `holtfs mcp` (single Rust CLI binary) | N/A (process boundary; use `staging`) | 6 built-in MCP tools (`holtfs_bash`, `holtfs_edit`, `holtfs_diff`, `holtfs_savepoint`, `holtfs_undo_to`, `holtfs_staging`) |
| **Rust** (`sqlx`) | `holtfs` facade (`crates/facade`) | `OpCtx.tx` (`sqlx` connection) | `holtfs-shell` (`CommandRegistry`) |

Decide two policy defaults with the user (or pick safe defaults and state them clearly):

- **Write mode**:
  - `staging` (**recommended default for autonomous agents**): writes stay invisible to outside readers until the host explicitly calls `commitStaging()` / `commit_staging()` / `CommitStaging()`.
  - `readonly`: for retrieval/search-only agents — every write is refused before touching the database.
  - `direct`: for trusted server-side flows or atomic business transactions via `withTx`.
- **Storage layer**:
  - **Single-PG inline (default)**: no external object store needed for text and files below `inline_threshold` (default `65536` bytes in zero-FFI clients, configurable). Pass `MemoryStorage` only for dev/tests or inline-only workloads.
  - **Optional byte offload**: configure S3 (`@aws-sdk/client-s3` / `boto3` / AWS Go SDK v2), Alibaba Cloud OSS (`ali-oss` / `oss2` / OSS Go SDK), or Supabase Storage when storing large binaries or issuing direct-upload presigned URLs.

---

## Step 2 — Provision PostgreSQL & least-privilege runtime role

Read [references/pg-provisioning.md](references/pg-provisioning.md) and pick the deployment channel that matches the user's database operations:

1. **CLI migration (fastest for apps & CI)**: `holtfs migrate up --config holtfs.yaml` (provisions managed tables + static PL/pgSQL kernel + control row).
2. **Offline DBA SQL pipeline**: `holtfs kernel emit --config holtfs.yaml --runtime-role holtfs_runtime --out ./migrations/` (zero DB connection; emits deterministic `kernel.sql`, `control.sql`, `grants.sql`, `manifest.json`).
3. **Standard PG / Pigsty `pgext`**: `holtfs kernel package --runtime-role holtfs_runtime --out ./kernel-packages` → `CREATE EXTENSION holtfs;` (non-superuser DB owner, `trusted = true`, `superuser = false`) + `post_install_grants.sql`.
4. **Supabase `pg_tle`**: apply `pgtle/pgtle_extension.sql`, `CREATE EXTENSION holtfs;`, and `pgtle/post_install_grants.sql`.

**Always separate provisioning credentials from runtime credentials**:
- Migrator / DB owner applies DDL and kernel installation.
- Application runtime connects as a least-privilege role (`holtfs_runtime`) that has `USAGE` on `holtfs`, `EXECUTE` on kernel functions, DML on the managed tables, and **read-only `SELECT` on `holtfs.control` and `holtfs.schema_migrations`** (never superuser, never access to unrelated business tables).

---

## Step 3 — Wire the client, `withTx`, Virtual Bash & custom commands

Read [references/sdk-wiring.md](references/sdk-wiring.md) for the exact, verified templates for the user's language or MCP host. For a runnable starting point, see the single-PostgreSQL reference example [`examples/single-pg-agent/`](../../examples/single-pg-agent/README.md) (`make example-single-pg-agent`): one database, two pools/two roles, `withTx`, Virtual Bash + staging approval, and `holtfs mcp`.

Follow these wiring patterns:
- **Open once per workspace/actor** via `open()` — it performs a read-only `capabilities()` handshake and fails closed with `schema_missing` if the kernel is not provisioned. Never execute DDL from app startup code.
- **Bind host transactions with `withTx` / `with_tx` / `WithTx`** whenever a business row and a file write must commit or roll back together. Every kernel call inside `withTx` automatically wraps itself in `SAVEPOINT holtfs_op_<n>`, so a filesystem error (`not_found`, `conflict`, etc.) never poisons the host's SQL transaction.
- **Expose business data via `registerCommand()`**, not by granting the HoltFS DB role access to business tables: custom commands run in host code on the host's own pool and participate directly in `;`, `&&`, `||`, and `|` pipelines (e.g. `orders --status open | grep priority`).
- **Keep staging approval on the host side**: in SDKs, expose the bash tool to the LLM and keep `commitStaging()` / `abortStaging()` in host approval code; in `holtfs mcp`, leave `--allow-staging-commit` **off** unless the user explicitly asks to let the agent self-commit.
- **Keep error boundaries clean**: return only the 6-field structured `HoltFsError` JSON (`code`, `message`, `hint`, `path`, `constraint`, `retryable`) to the model; log raw `cause` / `__cause__` / `Unwrap()` only on the server side.

---

## Step 4 — Equip the runtime agent with the HoltFS usage contract

There are **two different skills** in HoltFS — keep them clear:
- **`holtfs-integrate` (this skill)**: used by *you* (the developer's coding agent) once to install and wire HoltFS into the project.
- **`holtfs` ([`../holtfs/SKILL.md`](../holtfs/SKILL.md))**: used by the *runtime AI agent* operating inside a wired workspace.

How the runtime agent receives it:
- **TypeScript / Python / Go tool factories** (`createHoltfsBashTool`, `create_holtfs_bash_tool`, `NewBashTool`): already embed a condensed copy of `skills/holtfs/` (write mode, hard rules, built-in + custom commands, error recovery mnemonic) directly in the tool `description` and enforce `maxOutputChars` (default `16000`).
- **Custom tool wrappers or MCP hosts**: attach or reference [`../holtfs/SKILL.md`](../holtfs/SKILL.md) (plus `commands.md`, `errors.md`, `recipes.md`) in the runtime agent's system prompt or agent skills directory.

---

## Step 5 — Verify end-to-end before declaring done

Do not stop after writing boilerplate. Run the checks in [references/verification-checklist.md](references/verification-checklist.md):

1. **Provisioning & role gate**: `holtfs doctor --config <runtime.yaml>` exits `0` (or `open()` succeeds under `holtfs_runtime` and `capabilities()` reports the expected `layout_mode` and `revision_chain`).
2. **Happy path**: `mkdir` → `write` → `read` → `edit` → `diff` passes.
3. **Transaction safety** (when using `withTx`): verify (a) outer `ROLLBACK` removes both business row and file, and (b) a kernel error inside `withTx` does not abort the outer transaction (subsequent writes still commit).
4. **Staging isolation** (when using `writeMode: "staging"`): verify uncommitted writes return `not_found` to an outside reader until `commitStaging()` runs.
5. **Capability check on `bound` / `current_only`**: verify code checks `capabilities().revision_chain` before using `base_revision_id`, `undo`, `savepoint`, or `undo_to`.

---

## Hard Rules (never negotiable)

1. **Runtime never runs DDL.** Provision the kernel through `holtfs migrate up`, `holtfs kernel emit`, `pgext`, or `pg_tle` — never put schema migrations inside an agent tool call.
2. **Enforce least privilege.** Never instruct the user to run app traffic as PostgreSQL superuser, never alter kernel functions to `SECURITY DEFINER`, and never grant `holtfs_runtime` access to host business tables.
3. **Never leak raw DB internals to the LLM.** Only surface the 6-field `HoltFsError` JSON (`code`, `message`, `hint`, `path`, `constraint`, `retryable`), never PG `CONTEXT`, physical table names, DSNs, or raw SQL.
4. **Never auto-enable `--allow-staging-commit` in `holtfs mcp`** unless the user explicitly approves agent self-commit.
5. **Be honest about package distribution.** Check whether the user is installing from GitHub Release artifacts, a local checkout (`sdk-pg/`, `sdk-py-pg/`, `sdk-go-pg/`), or an internal registry — do not pretend unpublished registries exist if `npm install` / `pip install` cannot resolve them (see `docs/sdk.md`).
6. **Respect `current_only` boundaries.** On `revision_chain == "current_only"`, `undo`, `savepoint`, `undo_to`, `readRevision`, and CAS `base_revision_id` return structured `unsupported` — never assume history exists without checking `capabilities()`.

## Reference files in this skill

- [references/pg-provisioning.md](references/pg-provisioning.md) — PostgreSQL kernel installation (`migrate up`, `kernel emit`, `pgext`, `pg_tle`), `holtfs.yaml` format, least-privilege role grants, and SQLite local dev setup
- [references/sdk-wiring.md](references/sdk-wiring.md) — Copy-paste wiring templates for TypeScript (`@holtfs/pg`), Python (`holtfs-pg`), Go (`sdk-go-pg`), MCP (`holtfs mcp`), and Rust (`holtfs` facade), including `withTx`, `HoltFsBash`, tool factories, and S3/OSS/Supabase storage
- [references/verification-checklist.md](references/verification-checklist.md) — Post-integration smoke tests and production-readiness gate checklist
