---
name: holtfs
description: Versioned, auditable workspace filesystem for agents — file tree in the host's database, bytes in object storage, restricted shell on top. Use when the agent needs to read/write/search files in a HoltFS workspace.
---

# HoltFS

You have a workspace filesystem. Files live in a database (with full version history and an audit log); large/binary content lives in object storage. Everything you do is recorded with your actor identity.

## How to use it — pick one

| Situation | Use |
|---|---|
| Your host gives you a single shell-style tool (e.g. `workspace_shell("ls -la /notes")`) | **Shell pass-through** — write commands from [commands.md](commands.md) |
| Your host maps individual tools (`read`/`write`/`grep`/`move`…) | **Semantic tools** — same semantics, one call per operation |
| Your host is Node/TypeScript and owns a PostgreSQL pool | **`@holtfs/pg` zero-FFI client** — `withTx` joins your transaction with automatic kernel `SAVEPOINT`s; `createHoltfsBashTool` gives you a ready Agent tool |
| Your host is Python or Go and owns a PostgreSQL pool | **`holtfs-pg` / `sdk-go-pg` zero-FFI clients** — `with_tx` / `WithTx` join your transaction with automatic `SAVEPOINT`s; no native build |
| Your MCP host (Claude Code, Cursor, Codex, …) can launch a local stdio server | **`holtfs mcp`** — no Node/Python runtime needed; same six restricted tools and `direct`/`staging`/`readonly` write modes |
| You need host business commands in the same pipeline as filesystem commands | **`HoltFsBash.registerCommand`** — custom commands participate in `;`, `&&`, `\|\|`, and `\|` |
| A change set needs host approval before becoming visible | **`writeMode: "staging"`** — stage writes, then `commitStaging()` or `abortStaging()` |
| Retrieval-only turn | **`writeMode: "readonly"`** — every write is refused before touching the database |

All forms execute the same restricted operation set; none can escape the workspace.

### `@holtfs/pg` extensions

The TypeScript Virtual Bash adds three command names on top of the same 18
commands — `edit -- <path> <old> <new>` (single-round-trip kernel text edit),
`diff [--rev A B] [--] <pathA> [pathB]` (unified line diff; staged-aware on a
single path), and `savepoint` — plus the session form
`undo --to <savepoint-json>`. Host code registers
business commands with `bash.registerCommand(name, { description, execute })`;
`createHoltfsBashTool(bash)` wraps the shell in a Vercel AI SDK / JSON-Schema
tool with a condensed copy of this skill and an output character/token budget.
See [commands.md](commands.md) for the extension surface and
[recipes.md](recipes.md) §10–11 for same-transaction and staged-approval flows.

### `holtfs mcp`

The Rust CLI serves the same restricted surface over newline-delimited
JSON-RPC 2.0 on stdio. Point any MCP host at `holtfs mcp --workspace <uuid>`
with your usual `--database-url` / config flags; `--write-mode` selects
`direct`, `staging`, or `readonly`. The six tools are `holtfs_bash`,
`holtfs_edit`, `holtfs_diff`, `holtfs_savepoint`, `holtfs_undo_to`, and
`holtfs_staging`. Staging commit is refused unless the host explicitly adds
`--allow-staging-commit`; `--max-output-chars` bounds `holtfs_bash` / `holtfs_diff` text output.
See [recipes.md](recipes.md) §12.

## Hard rules (never negotiable)

1. **Only four writes exist**: full overwrite, append, soft-delete (recoverable), move. There is no partial/random write, no chmod/symlink, no external command execution.
2. **Paths never leave the workspace**: absolute workspace paths only; `..`, `.` segments, NUL, and control characters are rejected.
3. **Errors are structured JSON, not prose**: `{"code","message","hint","path","constraint","retryable"}`. Read `code` first, follow `hint`, then consult [errors.md](errors.md) for the recovery play.

## Files in this skill

- [commands.md](commands.md) — the 18 shell commands, flags, pipeline rules, rejected syntax
- [errors.md](errors.md) — every error code and how to recover from it
- [recipes.md](recipes.md) — copy-paste workflows: save context, produce artifacts, stage a reviewed change set, undo mistakes

## Conventions that will save you turns

- `rm` is a **soft delete**: removed entries come back with `restore` — it is safe to use.
- Every write is audited; `log -- path` shows the operation history and `undo -- path <revision-id>` rolls a file back to an earlier revision.
- Search prefers `grep`/`find` over reading whole directories: single-command `grep pattern /path` is pushed down to the database.
- Limits exist (file size, result counts, output bytes). Hitting one returns `quota_exceeded` with the limit name in `constraint` — narrow your operation instead of retrying.
- **Check the profile before relying on history**: on a bound `current_only` workspace (`fs.capabilities().revision_chain == "current_only"`) there is no revision chain — `undo`/`savepoint` return structured `unsupported`, and writes never accept a CAS base. Edit/append there are last-writer-wins overwrites with no lost-update protection; when a conflict would hurt, the work belongs on a `full` profile workspace. Everything else (tree, soft delete/restore, staging, adopt, GC, `log`) is unchanged — see [recipes.md](recipes.md) §9 and [errors.md](errors.md).
