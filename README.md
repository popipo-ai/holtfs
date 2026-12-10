# HoltFS

**Embedded workspace filesystem for agents** — the workspace file tree as a first-class citizen in *your own* database.

> ⚠️ **Early stage — P0–P8 complete, plus the PostgreSQL static-function kernel and the zero-FFI TypeScript/Python/Go clients and `holtfs mcp`.** The Rust API, restricted shell/CLI, Go, Node.js, and Python SDKs, native package matrix, release provenance pipeline, bound layout, `current_only` capability profile, native OSS, and the generated PL/pgSQL function kernel (three arms: `managed`, `bound-full`, `bound-current-only`) are implemented. Three zero-FFI thin clients — pure-TypeScript `@holtfs/pg`, pure-Python `holtfs-pg` (`py3-none-any`), and pure-Go `sdk-go-pg` (`CGO_ENABLED=0`) — add `withTx` / `with_tx` / `WithTx` with automatic `SAVEPOINT`s, native S3/OSS/Supabase storage adapters, and a programmable Agent Bash (`edit`/`diff`/`savepoint`/staging/custom commands). `holtfs mcp` exposes the same restricted surface as a standard stdio MCP server for Claude Code, Cursor, Codex, and any MCP host. The project remains alpha and should be validated against your target PostgreSQL/S3-compatible deployment before production use.

## What is this

HoltFS is a library (not a service, not a mount) that gives your agent a workspace filesystem on infrastructure you already own:

- **File tree in your database** — a fixed, versioned *logical contract* (PostgreSQL or SQLite) holding directories, files, and an immutable revision chain; the physical layout is either HoltFS-owned canonical tables or, on PostgreSQL, tables you already have bound in place
- **Bytes in your object storage** — large/binary content lives in S3-compatible storage, indexed in the DB, delivered via presigned URLs
- **Layered API** — op primitives, semantic Rust methods (`read`/`write`/`move`/`grep`…), and a registry-dispatched restricted shell
- **Auditable by default** — every write lands in an op log with actor (session/turn), idempotency key, and CAS conflict detection
- **Optional zero-FFI kernel** — `holtfs migrate up` can install a generated PL/pgSQL function kernel (`managed`, `bound-full`, `bound-current-only`); `@holtfs/pg` then calls one `SELECT "<schema>"."op_*"(…)` per operation with no native addon, including inside your own transaction

## Why not just a `files` table

The real baseline is the table every team writes in a day: `files(id, path, content_key …)` + direct S3 upload. It works — and it's co-located with your business data for free. What it doesn't give you is the part that's slow to build and easy to get wrong:

| Capability | Self-built `files` table | HoltFS |
|---|---|---|
| Content version chain / undo | usually devolves to `version int` or overwrite | immutable revisions + `base_revision_id` |
| actor-level audit (session/turn + idempotency) | usually just `updated_at` | `op_log` in your DB — join it yourself |
| CAS conflict detection (concurrent agents) | last-write-wins by default | optimistic concurrency on every write |
| Soft delete + restore + orphan byte GC | the classic long-term leak | built in |
| Multi-file atomic commit | roll your own | staging two-phase commit |
| Agent-facing verb set | one bespoke tool per operation | shell subset (`ls/cat/grep/mv`…) |

If none of these matter to you, a `files` table is the right answer.

And if some of them do, you don't have to give up the table you already wrote. On PostgreSQL, `bound` layout maps the logical contract onto your existing tables by identifier: no migration, no row copying, no dual writes, and your own extension columns stay yours. `holtfs doctor` tells you column by column whether a table is bindable before you commit to it — see [examples/legacy-adoption](examples/legacy-adoption/README.md).

## What only HoltFS does

Three structural capabilities that mount-based platforms (S3 Files, `@cloudflare/computer`, Vercel Drives, JuiceFS) cannot offer:

1. **Same transaction as your business data** — "write the order row + produce the receipt file" commits atomically, or not at all; under `bound` layout it can even be the same table
2. **Row-level multi-tenancy** — 100k workspaces are rows in one table; cross-workspace queries, reporting, and per-tenant quotas are plain SQL
3. **No sandbox required** — HoltFS runs inside your application process (`sandbox in agent`, not `agent in sandbox`); safety comes from never executing code, enforced by your DB's permission system

Platform-independent: Supabase + R2, self-hosted PG + MinIO, or local SQLite + in-memory storage all work.

## Language SDKs

- [Go](sdk-golang/README.md): Go 1.23–1.25, Linux x86-64 glibc/musl, cgo, context cancellation, static native asset
- [Node.js](sdk-node/README.md): Node 20.18.1–24, Linux x86-64 with glibc ≥ 2.30, Promise API and restricted just-bash adapter
- [Python](sdk-python/README.md): CPython 3.10–3.14 abi3, manylinux/musllinux, asyncio API
- [`@holtfs/pg`](sdk-pg/README.md): zero-FFI TypeScript client for the PostgreSQL function kernel — Node 20–24, macOS arm64, Linux x64/arm64, Windows, no native compile; `withTx` + automatic `SAVEPOINT`s, native storage adapters, programmable Agent Bash
- [`holtfs-pg`](sdk-py-pg/README.md): zero-FFI Python client — pure `py3-none-any` wheel over `psycopg` 3 or `asyncpg`; `with_tx` + automatic `SAVEPOINT`s, tool factories for OpenAI/Anthropic/LangGraph
- [`sdk-go-pg`](sdk-go-pg/README.md): zero-FFI Go client — `CGO_ENABLED=0`, only `pgx/v5`; `WithTx` + automatic `SAVEPOINT`s, `pgxpool` / `pgx.Tx` / `database/sql`

The [SDK and release guide](docs/sdk.md) records the exact compatibility matrix, artifact installation,
least-privilege configuration, transaction boundary, browser upload, adopt/GC, and upgrade rules.

## Try it

Run the deterministic, zero-dependency semantic demo:

```sh
cargo run -p holtfs-cli -- demo
```

Provision and inspect a local SQLite database (the file must already exist):

```sh
touch /tmp/holtfs.db
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db migrate up
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db migrate status
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db doctor
```

Execute one restricted shell source or enter the interactive shell against that provisioned database:

```sh
WORKSPACE_ID=00000000-0000-0000-0000-000000000001
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db sh --workspace "$WORKSPACE_ID" -c \
  'mkdir -p -- /notes; echo hello > /notes/hello.txt; cat -- /notes/hello.txt | grep hello'
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db sh --workspace "$WORKSPACE_ID"
```

Serve the same restricted surface to any MCP host over newline-delimited JSON-RPC 2.0 on stdio
(no Node/Python runtime required):

```sh
cargo run -p holtfs-cli -- --db sqlite:///tmp/holtfs.db mcp \
  --workspace "$WORKSPACE_ID" --write-mode staging
```

The six tools are `holtfs_bash`, `holtfs_edit`, `holtfs_diff`, `holtfs_savepoint`,
`holtfs_undo_to`, and `holtfs_staging`. `readonly` refuses every write before the database;
`staging` keeps writes invisible until the host approves a commit (opt in with
`--allow-staging-commit`); `--max-output-chars` bounds bash/diff text output. stdout carries only JSON-RPC
responses — diagnostics stay on stderr.

`migrate`, `doctor`, and `demo` support `--json`. Shell stdout remains raw bytes so `cat` is binary-safe; shell failures always use one `FsError` JSON line on stderr and a non-zero exit code. Command-line flags override `HOLTFS_*` environment variables, which override YAML configuration. PostgreSQL deployments should provision the target schema for the runtime role before migration; `doctor` reports schema drift, endpoint failures, optional index warnings, storage behavior, and excessive privileges without exposing credentials, and for bound layouts it votes on catalog shape, contract constraints, per-column privileges, and the layout fingerprint.

## Restricted shell surface

All commands are resolved through `CommandRegistry`; HoltFS never looks at the host `PATH` or executes a process.

- Browse/search: `ls`, `tree`, `stat`, `find`, `grep`
- Read/filter: `cat`, `head`, `tail`, `wc`, `url`
- Mutate: `echo`, `mkdir`, `mv`, `cp`, `rm`, `restore`
- History: `log`, `undo`

The grammar supports quoting, escaping, `;`, `&&`, `||`, `|`, and `echo`-only `>`/`>>`. It deliberately rejects command/parameter expansion, assignments, background jobs, compound syntax, arbitrary redirects, and every external command. Writes remain whole-file operations, `>>` is a checked read-concatenate-write, and `rm` is always a soft delete.

`@holtfs/pg` ships the same restricted surface as a programmable TypeScript `HoltFsBash` (identical 18 built-ins plus `edit`/`diff`/`savepoint`/`undo --to`), with `readonly`/`staging`/`direct` write modes, host business commands via `registerCommand()`, and a ready `createHoltfsBashTool()` for Vercel AI SDK / JSON-Schema tool registries. `holtfs-pg` and `sdk-go-pg` provide equivalent programmable Bash clients in Python and Go, and `holtfs mcp` exposes the six-tool surface to any MCP host with the same write-mode semantics.

`grep` matching is a substring match over whole-file content (no regex, no `LIKE` wildcards, so no ReDoS or escaping surprises), case-sensitive by default. `-i` folds case through the database's `LOWER()` on both sides: ASCII folding is byte-identical on PostgreSQL and SQLite, but Unicode case folding is **not** part of the contract — the database candidate gate folds ASCII only, while the per-line filter applies Unicode-aware folding, so a cross-case non-ASCII match surfaces only in files that also contain an ASCII-equivalent match of the pattern. Matching is line-oriented, so patterns containing control characters are rejected outright rather than silently never matching. Whether a hit carries a path prefix is decided by the target, not by a flag: a directory target always emits `path:…` so multi-file hits stay attributable, a single-file target emits bare lines, and `-r` is accepted for GNU familiarity without changing either (search is always subtree-wide).

### Agent output integrity

Three guarantees make shell output safe to parse — see [docs/agent-trust-boundary.md](docs/agent-trust-boundary.md):

- **Metadata carries no control characters.** Path segments and actor text reject every Unicode `Cc` character at construction (and, on PostgreSQL, at the DB `CHECK`), so a file name can never forge an extra `ls -l` row or TSV field. Content bytes are still passed through verbatim — `cat` output must be treated as untrusted data.
- **Bounded searches fail instead of truncating.** `find`/`grep` exceeding `max_find_results`/`max_grep_results` return `quota_exceeded` with a narrowing hint rather than a silently shortened list, so a successful result is always the complete result. `tree` and `ls -R` inherit this through `find`.
- **Degenerate arguments are rejected.** An empty `grep` pattern and `head -n 0`/`tail -n 0` return `invalid_input`, so empty output always means "nothing there" rather than "you passed a no-op argument".

## When *not* to use HoltFS

We'd rather lose you here than in production:

- You need to run arbitrary binaries or full POSIX semantics (compilers, `git clone`, mmap, file locks) — use a mount-based filesystem or a real sandbox
- You're already all-in on AWS with data in S3 and no need for transactional co-location with a business DB
- Single-tenant, local-first agent with modest file needs

Current limits are intentional: memory and local storage do not issue browser-facing presigned URLs; direct browser upload requires S3-compatible storage. HoltFS does not mount a filesystem, execute user code, provide full POSIX semantics, or silently fall back to a host shell. External language SDKs do not share a transaction with a host-language database driver; use staging as the documented compensating workflow. Bound layout is PostgreSQL-only and binds identifiers only — SQLite always uses HoltFS-owned canonical tables, and no layout mode ever accepts arbitrary SQL expressions or host callbacks.

## Security model

HoltFS executes no code — it is a capability sandbox, not an execution sandbox. An agent can only perform four write operations (overwrite, append, soft-delete, move) inside one workspace, the database role only ever needs rights to the columns HoltFS actually maps — the `holtfs` schema alone under the default layout, or exactly the named columns of your bound tables, with your business columns on those same tables granted nothing at all (column-level `GRANT`, enforced by your database rather than by HoltFS's good behavior) — and every rejection is a structured error that says what was refused and what to do instead. The full threat model — who can do damage, what they can do, and where each line of defense is enforced and tested — lives in [THREAT_MODEL.md](THREAT_MODEL.md).

## Status & docs

- **Current milestone**: P0–P8, the PostgreSQL static-function kernel, the three zero-FFI clients (TypeScript/Python/Go), and `holtfs mcp` are implemented; Rust, Go, Node.js, and Python surfaces share the versioned SDK parity contract, and release packages pass clean-consumer tests
- **Design spec**: [specs/feat/0001-holtfs-design.md](specs/feat/0001-holtfs-design.md) — positioning, architecture, data model, phased plan
- **P1 implementation plan**: [specs/feat/0002-p1-core-impl-plan.md](specs/feat/0002-p1-core-impl-plan.md) — implemented deliverables and exit gates
- **P2 implementation and verification**: [specs/feat/0003-p2-staging-cli-impl-plan.md](specs/feat/0003-p2-staging-cli-impl-plan.md), [specs/feat/0004-p2-verification-plan.md](specs/feat/0004-p2-verification-plan.md)
- **P3 shell implementation and verification**: [specs/feat/0005-p3-shell-impl-plan.md](specs/feat/0005-p3-shell-impl-plan.md), [specs/feat/0006-p3-shell-verification-plan.md](specs/feat/0006-p3-shell-verification-plan.md)
- **P4 SDK implementation and verification**: [specs/feat/0007-p4-sdk-release-impl-plan.md](specs/feat/0007-p4-sdk-release-impl-plan.md), [specs/feat/0008-p4-sdk-release-verification-plan.md](specs/feat/0008-p4-sdk-release-verification-plan.md)
- **P6 `DbLayout` design, implementation, and review**: [specs/feat/0014-db-layout-design.md](specs/feat/0014-db-layout-design.md), [specs/feat/0018-p6-db-layout-impl-plan.md](specs/feat/0018-p6-db-layout-impl-plan.md), [specs/feat/0020-p6-db-layout-review.md](specs/feat/0020-p6-db-layout-review.md)
- **ADRs**: [docs/adr/](docs/adr/README.md) — why a library not a mount, why direct use not sync, field-level table ownership, the `file_graph` closure with fail-closed bound gates, capability profiles
- **Research**: [docs/research/](docs/index.md#research) — competitive landscape survey and design spikes
- **Specs index**: [specs/README.md](specs/README.md)

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
