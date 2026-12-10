# Error recovery playbook

Every HoltFS error is one JSON line: `{"code","message","hint","path","constraint","retryable"}`.

**Recovery order**: 1) read `code` → find it below; 2) follow `hint`; 3) only retry when `retryable` is `true`. Policy refusals are not failures — adjust the request, never retry them blindly.

| code | What happened | Your play | SQLSTATE |
|---|---|---|---|
| `not_found` | The path does not exist | `ls` the parent directory; fix the path. If you just deleted it, `restore` brings it back | `P0101` |
| `already_exists` | An entry with that name already exists there | Pick another name, or `rm`/`restore` the existing entry first | `P0102` |
| `conflict` | CAS failure — someone wrote after your base revision | Re-read the file, apply your change to the fresh content, retry with the new `base_revision_id`. Never force-write over it | `P0103` |
| `idempotency_conflict` | Your idempotency key was already used with a different payload | To replay: resend the exact same request. For a new request: use a fresh key | `P0104` |
| `dialect_mismatch` | Host passed a transaction handle of the wrong database dialect | Host-side fix: pass the dereferenced connection (`&mut *tx`) matching the adapter | `P0115` |
| `unsupported` | The backend lacks the capability (e.g. presign on memory/local storage) | Check `capabilities()` first; use S3-compatible storage for presign/upload flows | `P0105` |
| `unsupported_syntax` | Shell syntax outside the supported subset | Rewrite using the supported grammar (see commands.md rejection list); the hint says what to use | `P0106` |
| `invalid_path` | Illegal path (relative, `..`, `.`, NUL, control chars, overlong segment) | Use a canonical absolute workspace path | `P0108` |
| `invalid_input` | Other bad argument (bad glob, empty grep pattern, oversize value) | Follow the hint; an empty grep pattern is treated as a likely bug — pass a non-empty pattern | `P0107` |
| `wrong_kind` | File op on a directory or vice versa | `stat` the path; use the matching operation | `P0109` |
| `not_empty` | Removing a non-empty directory without recursion | If you mean it: `rm -r` (still a soft delete, recoverable) | `P0110` |
| `is_directory` | Tried to read a directory as a file | Use `ls`/`tree` instead | `P0112` |
| `quota_exceeded` | A configured limit was hit | `constraint` names the limit (file size / node count / result count / output bytes); narrow the operation — do not retry unchanged | `P0111` |
| `timeout` | Operation exceeded its deadline | Safe to retry with a narrower scope; persistent timeouts mean the query is too broad | `P0113` |
| `backend` | Transient database/storage failure | Retry (it is safe). Persistent failure → tell the host; suggest running `holtfs doctor` | `P0114` |
| `schema_missing` | HoltFS tables not provisioned | Host runs `holtfs migrate up` | `P0116` |
| `schema_version_too_old` | Schema older than the runtime requires | Host runs `holtfs migrate up` | `P0117` |
| `layout_invalid` | DbLayout config invalid (mode / incomplete file_graph / bad identifier / bound on SQLite) | Host fixes the layout YAML at the path named in `constraint` | `P0118` |
| `layout_contract_violation` | Bound table fails the logical contract (shape, constraints, privileges, or layout fingerprint) | Host runs `holtfs doctor` for the exact table/column; after an intended layout change, host re-claims with `holtfs migrate up` | `P0119` |
| `internal` | Unexpected internal error | Retry once; then report with the operation context | `P0120` |

## `unsupported` on a current_only workspace (0022)

Besides storage-capability gaps (e.g. no presign on memory/local), `unsupported` also fires when the workspace's bound layout is `revision_chain: current_only` (content lives on the file row; there is no revision chain — contract: `specs/schema/0005`). These calls then fail with a structured `unsupported` **before any side effect**:

- `write` / `edit` / `adopt` / `request_upload` carrying an explicit `base_revision_id`, and the staged session's `write` / `edit` with one (CAS does not exist without history — HoltFS never fakes a version);
- `undo` / `savepoint` / `undo_to` (no history to read or return to).

Recovery play (same as the hint):

1. Call `capabilities()` first (0019 §6) — when `revision_chain == "current_only"`, work with current content;
2. Drop `base_revision_id`: edit/append is read-current-then-overwrite with last-writer-wins concurrency (no lost-update protection; pick the full profile when you need CAS);
3. Don't route history-dependent work to a current_only workspace. Tree ops, soft delete/restore, staging, adopt, GC, and the audit `log` all keep working unchanged.

Write replay on current_only: the first keyed write persists its first `Node` snapshot in the op log (the `current_only_result` payload) — a retry with the same key and fingerprint returns that first receipt even after the file is overwritten, moved, or soft-deleted, and never appends another op; the same key with a different payload answers `idempotency_conflict`.

## `op_edit_text` (single-round-trip edits)

The kernel's `op_edit_text` does read-current → unique replacement → hash/size
recompute → write-back in one round trip:

- zero matches → `not_found` (`constraint: edit_pattern`); re-read the file;
- more than one match → `conflict`; include more surrounding context;
- empty pattern → `invalid_input`;
- external object-storage content → `unsupported` (`content_storage`); rewrite the file instead;
- `current_only` → an explicit `base_revision_id` is refused (`unsupported`; no history to CAS).

## Zero-FFI unwrapping discipline (`@holtfs/pg`)

The `SQLSTATE` column is the stable kernel → thin-client error channel. A thin
client may only:

1. map `P0101..P0120` and parse the fixed six-key JSON `DETAIL`;
2. map `57014` to a retryable `timeout`;
3. map every other native PG error to a fixed-phrase, sanitized, retryable `backend` (raw error stays in host logs / JS `cause`).

**Never read or relay `CONTEXT`**: it contains server function names, line
numbers, and SQL fragments. A missing/invalid `DETAIL` falls back to a
same-code sanitized error; it is never retried as a fresh operation.

## Reading a refusal correctly

- `invalid_*` / `quota_exceeded` / `unsupported*` mean **your request needs adjustment** — they are the contract working as intended, not HoltFS misbehaving.
- `conflict` / `already_exists` / `not_found` / `wrong_kind` / `not_empty` / `is_directory` are **namespace facts** — the tree is not what you assumed; re-read it.
- `backend` / `timeout` are the only retryable codes (`retryable: true`).
