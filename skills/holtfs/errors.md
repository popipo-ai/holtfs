# Error recovery playbook

Every HoltFS error is one JSON line: `{"code","message","hint","path","constraint","retryable"}`.

**Recovery order**: 1) read `code` → find it below; 2) follow `hint`; 3) only retry when `retryable` is `true`. Policy refusals are not failures — adjust the request, never retry them blindly.

| code | What happened | Your play |
|---|---|---|
| `not_found` | The path does not exist | `ls` the parent directory; fix the path. If you just deleted it, `restore` brings it back |
| `already_exists` | An entry with that name already exists there | Pick another name, or `rm`/`restore` the existing entry first |
| `conflict` | CAS failure — someone wrote after your base revision | Re-read the file, apply your change to the fresh content, retry with the new `base_revision_id`. Never force-write over it |
| `idempotency_conflict` | Your idempotency key was already used with a different payload | To replay: resend the exact same request. For a new request: use a fresh key |
| `dialect_mismatch` | Host passed a transaction handle of the wrong database dialect | Host-side fix: pass the dereferenced connection (`&mut *tx`) matching the adapter |
| `unsupported` | The backend lacks the capability (e.g. presign on memory/local storage) | Check `capabilities()` first; use S3-compatible storage for presign/upload flows |
| `unsupported_syntax` | Shell syntax outside the supported subset | Rewrite using the supported grammar (see commands.md rejection list); the hint says what to use |
| `invalid_path` | Illegal path (relative, `..`, `.`, NUL, control chars, overlong segment) | Use a canonical absolute workspace path |
| `invalid_input` | Other bad argument (bad glob, empty grep pattern, oversize value) | Follow the hint; an empty grep pattern is treated as a likely bug — pass a non-empty pattern |
| `wrong_kind` | File op on a directory or vice versa | `stat` the path; use the matching operation |
| `not_empty` | Removing a non-empty directory without recursion | If you mean it: `rm -r` (still a soft delete, recoverable) |
| `is_directory` | Tried to read a directory as a file | Use `ls`/`tree` instead |
| `quota_exceeded` | A configured limit was hit | `constraint` names the limit (file size / node count / result count / output bytes); narrow the operation — do not retry unchanged |
| `timeout` | Operation exceeded its deadline | Safe to retry with a narrower scope; persistent timeouts mean the query is too broad |
| `backend` | Transient database/storage failure | Retry (it is safe). Persistent failure → tell the host; suggest running `holtfs doctor` |
| `schema_missing` | HoltFS tables not provisioned | Host runs `holtfs migrate up` |
| `schema_version_too_old` | Schema older than the runtime requires | Host runs `holtfs migrate up` |
| `layout_invalid` | DbLayout config invalid (mode / incomplete file_graph / bad identifier / bound on SQLite) | Host fixes the layout YAML at the path named in `constraint` |
| `layout_contract_violation` | Bound table fails the logical contract (shape, constraints, privileges, or layout fingerprint) | Host runs `holtfs doctor` for the exact table/column; after an intended layout change, host re-claims with `holtfs migrate up` |
| `internal` | Unexpected internal error | Retry once; then report with the operation context |

## `unsupported` on a current_only workspace (0022)

Besides storage-capability gaps (e.g. no presign on memory/local), `unsupported` also fires when the workspace's bound layout is `revision_chain: current_only` (content lives on the file row; there is no revision chain — contract: `specs/schema/0005`). These calls then fail with a structured `unsupported` **before any side effect**:

- `write` / `edit` / `adopt` / `request_upload` carrying an explicit `base_revision_id`, and the staged session's `write` / `edit` with one (CAS does not exist without history — HoltFS never fakes a version);
- `undo` / `savepoint` / `undo_to` (no history to read or return to).

Recovery play (same as the hint):

1. Call `capabilities()` first (0019 §6) — when `revision_chain == "current_only"`, work with current content;
2. Drop `base_revision_id`: edit/append is read-current-then-overwrite with last-writer-wins concurrency (no lost-update protection; pick the full profile when you need CAS);
3. Don't route history-dependent work to a current_only workspace. Tree ops, soft delete/restore, staging, adopt, GC, and the audit `log` all keep working unchanged.

Write replay on current_only: the first keyed write persists its first `Node` snapshot in the op log (the `current_only_result` payload) — a retry with the same key and fingerprint returns that first receipt even after the file is overwritten, moved, or soft-deleted, and never appends another op; the same key with a different payload answers `idempotency_conflict`.

## Reading a refusal correctly

- `invalid_*` / `quota_exceeded` / `unsupported*` mean **your request needs adjustment** — they are the contract working as intended, not HoltFS misbehaving.
- `conflict` / `already_exists` / `not_found` / `wrong_kind` / `not_empty` / `is_directory` are **namespace facts** — the tree is not what you assumed; re-read it.
- `backend` / `timeout` are the only retryable codes (`retryable: true`).
