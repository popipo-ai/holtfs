# HoltFS recipes

Copy-paste workflows for common tasks. Shell snippets use the restricted command set; multi-step write transactions use the semantic API (shown as language-neutral calls — the same names exist in the Rust/Go/Node/Python SDKs).

## 1. Save working context for a later turn

```sh
mkdir -p -- /context
echo "current goal, decisions, open questions..." > /context/2026-08-22-notes.md
```

Later turns read it back with `cat -- /context/2026-08-22-notes.md`. Older versions stay reachable via `log -- /context/2026-08-22-notes.md`.

## 2. Produce an artifact and hand the host a link

```sh
echo "report contents" > /out/report.md
url --ttl 3600 -- /out/report.md        # presigned GET, valid 1 hour
```

`url` only works for external (object-storage) content on presign-capable backends. Small text stays inline — for those, hand the host the content directly (`cat`) instead of a link.

## 3. Stage a change set for review (two-phase commit)

Use this when the host wants to review your writes before they become visible. Staged operations are invisible until commit; one commit applies them atomically.

```text
session = fs.stage(ttl = 30min, idempotency_key = "turn-42")
session.write("/drafts/plan.md", ...)
session.mkdir("/drafts/figures", parents = true)
session.move("/drafts/plan.md", "/final/plan.md")
-- host reviews the staged ops --
session.commit()     -- all-or-nothing; replay returns the same result
-- or session.abort() to discard
```

Commit is idempotent: retrying `commit()` after a network hiccup returns the first result instead of double-applying. Sessions expire after their TTL; expired sessions are aborted automatically.

## 4. Undo a mistake

```sh
log -- /notes/draft.md                       # find revision ids, newest first
undo -- /notes/draft.md <older-revision-id>  # appends a new revision with the old content
```

`undo` never rewrites history — it adds a revision pointing at the earlier content, so the mistake stays auditable. For soft-deleted entries, `restore -- /notes/draft.md` is the undo.

## 5. Roll back a whole batch (session undo, SDK only)

Use this when a multi-write turn went wrong and every write since a known point should be reverted, not just one file. The host takes a savepoint before the turn; rolling back is one call.

```text
sp = fs.savepoint()              -- lightweight watermark token; persist it if needed
fs.write("/notes/draft.md", ...)
fs.move("/notes/draft.md", "/notes/v2.md")
fs.remove("/notes/old.md")
-- something went wrong; roll the whole batch back --
report = fs.undo_to(sp, UndoOptions { idempotency_key = "turn-43-rollback" })
-- report.completed == true  → every write above is compensated
-- report.conflicts non-empty → those nodes drifted (someone else wrote them); inspect before retrying
```

Like single-file `undo`, session undo never rewrites history: each compensation is a new audited op. Giving the batch an idempotency key makes retries safe — a replay returns the first report instead of double-compensating. The default conflict policy is `skip` (compensate what still matches, report the rest); `abort` rolls the whole batch back on the first conflict. The shell stays single-file (`undo -- path`) on purpose — batch rollback is a host/SDK-level flow.

## 6. Receive a large file from a browser/client (direct upload)

```text
ticket = fs.request_upload(path = "/incoming/video.mp4",
                           sha256 = declared_hash, size = declared_size,
                           mime = "video/mp4", ttl = 10min)
-- host gives ticket.upload_url to the client; client PUTs bytes directly to storage --
node = fs.finalize_upload(ticket.id)
-- finalize streams the bytes, recomputes hash/size, and rejects mismatches:
-- nothing enters the tree on a bad upload
```

## 7. Adopt an existing object without copying it

```text
fs.adopt("/imports/legacy.pdf", key = "imports/legacy.pdf", mode = Verify)
```

Registers the object in the tree as `borrowed` content: bytes are never moved and HoltFS will never garbage-collect them. `Verify` recomputes hash/size; `Declare { sha256, size }` trusts the declaration and marks the entry `integrity = declared`. Keys under `content/` and `staging/` are managed prefixes and are refused.

## 8. Reclaim storage (orphan GC)

```text
report = fs.gc_orphans(GcOptions { grace = 24h, batch = 100, dry_run = true })
-- inspect report.would_delete_keys, then rerun with dry_run = false
```

Only objects under the managed prefixes (`content/`, `staging/`), older than the grace period, and referenced by no revision/staged op/pending upload/live lease are deleted. Borrowed (adopted) objects are never candidates.

## 9. Work a current_only workspace (no revision history)

A bound workspace can be declared `revision_chain: current_only` (host's file rows carry the current content; there is no version chain). Check first instead of discovering mid-flow:

```text
caps = fs.capabilities()
-- caps.revision_chain == "current_only" → plan for current-content work
```

What changes, and what doesn't:

- **No history**: `undo` / `savepoint` / `undo_to` and reading a revision by id return structured `unsupported`. `log` still works (the audit log is unaffected).
- **Writes are whole-file overwrites without CAS**: never pass `base_revision_id` (it fails fast with `unsupported`). Concurrent writers race as last-writer-wins — if losing an update would hurt, that's the wrong profile for the task.
- **Staging still works unchanged** (its state lives in HoltFS-managed tables): stage → write/edit/move/remove → commit, same as recipe 3. A staged `edit` computes its replacement when the op is appended; commit applies it as one overwrite.
- **Keyed writes still replay the first result**: a retry with the same idempotency key returns the first write's `Node` snapshot — even after the file is overwritten, moved, or soft-deleted in between. Same key + different payload is `idempotency_conflict`.
- **adopt and GC are unchanged**; soft-deleted content survives GC and `restore` brings it back.

## Error handling in every recipe

Every call returns structured errors. Follow the playbook in [errors.md](errors.md): policy refusals mean "adjust the request", `conflict` means "re-read and retry", only `backend`/`timeout` are retryable as-is.

## 10. Zero-FFI `@holtfs/pg`: same transaction as your business data

Use the pure-TypeScript client when the host is Node/edge and already owns a
PostgreSQL pool. `withTx` joins your transaction and wraps every kernel call in
an automatic `SAVEPOINT`, so a filesystem refusal never poisons the business
transaction.

```ts
import { HoltFsPgClient, poolExecutor } from "@holtfs/pg";

const fs = await HoltFsPgClient.open({
  executor: poolExecutor(pool),
  workspaceId,
  actor: "agent:reports/7",
});

// One checked-out connection owns the whole transaction: BEGIN, business
// writes, HoltFS writes, COMMIT/ROLLBACK, then release.
const tx = await pool.connect();
try {
  await tx.query("BEGIN");
  await tx.query("INSERT INTO orders (id) VALUES ($1)", [orderId]);
  const scoped = fs.withTx(tx);

  await scoped.mkdir("/receipts", true);
  await scoped.write(`/receipts/${orderId}.md`, receiptBytes, {
    mimeType: "text/markdown",
  });

  // A kernel error is recoverable; the host transaction stays usable.
  await scoped.read("/receipts/missing.md").catch((error) => {
    if (error.code !== "not_found") throw error;
  });

  await scoped.write(`/receipts/${orderId}.txt`, auditBytes);
  await tx.query("COMMIT"); // order row + receipt + audit commit together
} catch (error) {
  await tx.query("ROLLBACK"); // both sides disappear together
  throw error;
} finally {
  tx.release();
}
```

Key points:

- `withTx` accepts a `pg.PoolClient`, a Drizzle transaction (`drizzleExecutor`),
  or any `{ query }` object.
- Every kernel read/write gets `SAVEPOINT holtfs_op_<seq>`; after a
  `not_found`/`already_exists`/`conflict` the savepoint is rolled back and
  released, and the outer transaction can keep writing.
- `commit` / `rollback` semantics are the host's: nothing commits until you
  commit.

## 11. Agent Bash with staged approval, `edit`/`diff`, and business commands

The zero-FFI client also exposes a programmable virtual Bash. Register host
business commands and run them in the same pipelines as filesystem commands.

```ts
import { HoltFsBash, createHoltfsBashTool } from "@holtfs/pg";

const bash = new HoltFsBash({ client: fs, writeMode: "staging" });

bash.registerCommand("orders", {
  description: "list host orders by status",
  async execute({ args, stdin }) {
    const status = args[args.indexOf("--status") + 1] ?? "open";
    const { rows } = await pool.query(
      "SELECT id, status, priority FROM orders WHERE status = $1 ORDER BY id",
      [status],
    );
    return rows.map((row) => `${row.id}\t${row.status}\t${row.priority}`).join("\n") + "\n";
  },
});

const tool = createHoltfsBashTool(bash, { maxOutputChars: 16000 });

await tool.execute({ command: "orders --status open | grep priority" });
await tool.execute({ command: "mkdir -p -- /reports" });
await tool.execute({ command: "echo '# Daily report' > /reports/daily.md" });
await tool.execute({
  command: "edit -- /reports/daily.md '# Daily report' '# Daily report v2'",
});
await tool.execute({ command: "diff -- /reports/daily.md" }); // shows the staged diff

// Staged writes stay invisible to external readers until the host approves.
await fs.read("/reports/daily.md"); // not_found
await bash.commitStaging();          // atomic publish; abortStaging() discards
```

For a risky direct-mode turn, take a savepoint first and roll the whole batch
back with one command:

```text
token = bash.execute("savepoint")        // capture the JSON line in host code
bash.execute('echo "oops" > /reports/mistake.md')
bash.execute(`undo --to '${token.stdout.trim()}'`)
# undo_to compensates every write after the token
```

The restricted grammar has no command substitution or arbitrary redirects, so
capture the savepoint JSON in the host language and pass it back as a quoted
literal.

`writeMode: "readonly"` refuses every write before touching the database. Use it
for retrieval-only agents.

## 12. Connect an MCP host with `holtfs mcp`

When the host speaks MCP (Claude Code, Cursor, Codex, or any stdio client), run
the Rust CLI directly — no Node/Python runtime, no native addon:

```json
{
  "mcpServers": {
    "holtfs": {
      "command": "holtfs",
      "args": [
        "mcp",
        "--workspace", "0198c511-4328-7a41-8ea2-cb554956d245",
        "--database-url", "postgres://app@127.0.0.1/host",
        "--write-mode", "staging"
      ]
    }
  }
}
```

The server exposes six tools: `holtfs_bash`, `holtfs_edit`, `holtfs_diff`,
`holtfs_savepoint`, `holtfs_undo_to`, and `holtfs_staging`. stdout carries only
JSON-RPC responses; diagnostics stay on stderr.

**Write modes** (`--write-mode`):

- `direct` — reads and writes hit the workspace immediately. `holtfs_savepoint`
  + `holtfs_undo_to` can roll a whole turn back (`undo_to` is direct-only).
- `staging` — reads pass through, while a single simple write command
  (`mkdir`, `mv`, `rm`, `restore`, `echo >` / `echo >>`) and `holtfs_edit`
  enter a session-local staging session. External readers see nothing until
  commit. Complex write pipelines and `cp`/`undo` are refused with
  `unsupported`; use one step per call or `holtfs_edit`.
- `readonly` — every write command and `holtfs_edit` / `holtfs_undo_to` is
  refused before touching the database (`unsupported`,
  `constraint: "write_mode_readonly"`).

**Approval gate**: staging commit is off by default. `holtfs_staging` with
`action: "info"` reports `session_id` / `status` / `expires_at`, and `abort`
discards the batch. The host enables `action: "commit"` only by restarting the
server with `--allow-staging-commit`; otherwise the tool returns
`unsupported` / `staging_commit_requires_host_approval`.

`--max-output-chars <N>` (default 16000) truncates `holtfs_bash` / `holtfs_diff` text
output on UTF-8 character boundaries and sets `truncated: true` in the JSON payload.

### Python and Go zero-FFI `with_tx` comparison

The same kernel-first transaction rule applies outside Rust:

```python
# Python: psycopg 3 / asyncpg
scoped = client.with_tx(tx_conn)   # SAVEPOINT holtfs_op_<n> per kernel call
await scoped.write("/reports/daily.md", b"# Daily\n")
await tx_conn.commit()             # business row + file commit together
```

```go
// Go: pgx/v5 or database/sql
scoped := client.WithTx(holtfspg.PgxTxExecutor(tx))
_, err := scoped.Write(ctx, "/reports/daily.md", []byte("# Daily\n"),
    holtfspg.WriteOptions{})
if err != nil { return err }
return tx.Commit(ctx)              // business row + file commit together
```

Both clients never run DDL; provision the kernel with `holtfs migrate up`
first. A kernel refusal rolls back only its own savepoint, so the host
transaction remains usable.
