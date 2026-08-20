# HoltFS

**Embedded workspace filesystem for agents** — the workspace file tree as a first-class citizen in *your own* database.

> ⚠️ **Early stage — P1 implemented.** The Rust L0/L1 API, PostgreSQL/SQLite adapters, memory/local/S3 storage adapters, schema migrations, and the six-combination contract matrix are implemented. P2–P4 (staging, CLI, shell, SDKs, and release pipeline) are still pending, so this is not production-ready.

## What is this

HoltFS is a library (not a service, not a mount) that gives your agent a workspace filesystem on infrastructure you already own:

- **File tree in your database** — a fixed, versioned schema (PostgreSQL or SQLite) holding directories, files, and an immutable revision chain
- **Bytes in your object storage** — large/binary content lives in S3-compatible storage, indexed in the DB, delivered via presigned URLs
- **Three-layer API** — op primitives → semantic interface (`read`/`write`/`move`/`grep`…) → a shell layer (`ls`, `cat`, `grep`, `mv`) agents already know
- **Auditable by default** — every write lands in an op log with actor (session/turn), idempotency key, and CAS conflict detection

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

## What only HoltFS does

Three structural capabilities that mount-based platforms (S3 Files, `@cloudflare/computer`, Vercel Drives, JuiceFS) cannot offer:

1. **Same transaction as your business data** — "write the order row + produce the receipt file" commits atomically, or not at all
2. **Row-level multi-tenancy** — 100k workspaces are rows in one table; cross-workspace queries, reporting, and per-tenant quotas are plain SQL
3. **No sandbox required** — HoltFS runs inside your application process (`sandbox in agent`, not `agent in sandbox`); safety comes from never executing code, enforced by your DB's permission system

Platform-independent: Supabase + R2, self-hosted PG + MinIO, or local SQLite + in-memory storage all work.

## When *not* to use HoltFS

We'd rather lose you here than in production:

- You need to run arbitrary binaries or full POSIX semantics (compilers, `git clone`, mmap, file locks) — use a mount-based filesystem or a real sandbox
- You're already all-in on AWS with data in S3 and no need for transactional co-location with a business DB
- Single-tenant, local-first agent with modest file needs

## Status & docs

- **Current milestone**: P0 and P1 complete; the Rust API passes zero-dependency tests plus the PostgreSQL 17 + MinIO six-combination contract matrix
- **Design spec**: [specs/feat/0001-holtfs-design.md](specs/feat/0001-holtfs-design.md) — positioning, architecture, data model, phased plan
- **P1 implementation plan**: [specs/feat/0002-p1-core-impl-plan.md](specs/feat/0002-p1-core-impl-plan.md) — implemented deliverables and exit gates
- **ADRs**: [docs/adr/](docs/adr/README.md) — why a library not a mount, why direct use not sync, table ownership boundary
- **Research**: [docs/research/](docs/index.md#research) — competitive landscape survey and design spikes
- **Specs index**: [specs/README.md](specs/README.md)

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
