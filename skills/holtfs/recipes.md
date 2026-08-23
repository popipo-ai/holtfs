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

## Error handling in every recipe

Every call returns structured errors. Follow the playbook in [errors.md](errors.md): policy refusals mean "adjust the request", `conflict` means "re-read and retry", only `backend`/`timeout` are retryable as-is.
