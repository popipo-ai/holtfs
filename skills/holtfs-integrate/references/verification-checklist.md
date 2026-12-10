# Post-Integration Verification Checklist

Run these five checks against the target project before telling the user the integration is complete.

---

## 1. Provisioning & Least-Privilege Role Gate

Run with the **runtime** configuration (as `holtfs_runtime`, never as superuser/migrator):

```sh
holtfs doctor --config holtfs.runtime.yaml
```

Confirm:
- Exit code `0` and zero failed checks.
- Kernel contract version & fingerprint match.
- `holtfs_runtime` cannot mutate `holtfs.control` or `holtfs.schema_migrations` and has no access to unrelated host business tables.
- Application `open()` succeeds and `capabilities()` returns the expected `layout_mode` (`managed` or `bound`) and `revision_chain` (`full` or `current_only`).

---

## 2. Core Read / Write / Edit / Diff Happy Path

Execute through the wired client or bash tool:

1. `mkdir -p -- /smoke`
2. `echo '# Smoke v1' > /smoke/check.md`
3. `edit -- /smoke/check.md '# Smoke v1' '# Smoke v2'`
4. `cat -- /smoke/check.md` → contains `# Smoke v2`
5. `rm -- /smoke/check.md` → `restore -- /smoke/check.md` → file returns intact

---

## 3. Same-Transaction Atomicity & `SAVEPOINT` Recovery (when using `withTx`)

Verify both properties in an automated test against PostgreSQL:

1. **Atomic rollback**: inside `BEGIN ... ROLLBACK`, insert a business row and call `fs.withTx(tx).write("/tx/rollback.md", ...)`, then `ROLLBACK`. Assert **neither** the business row **nor** `/tx/rollback.md` exists afterward.
2. **Error isolation via automatic `SAVEPOINT`**: inside `BEGIN ... COMMIT`, trigger a HoltFS error (e.g., `scoped.read("/tx/does-not-exist.md")` → `not_found`), catch it, then write a business row + `scoped.write("/tx/after-error.md", ...)` and `COMMIT`. Assert both the business row and `/tx/after-error.md` committed cleanly without `25P02: current transaction is aborted`.

---

## 4. Staging Approval Isolation (when using `writeMode: "staging"`)

1. Run a write via the bash tool or `holtfs mcp` (`--write-mode staging`): e.g. `echo 'draft' > /staged/plan.md`.
2. Read `/staged/plan.md` from a separate client instance → must return `not_found`.
3. In `holtfs mcp` without `--allow-staging-commit`, call `holtfs_staging(action="commit")` → must return `unsupported` with `constraint: "staging_commit_requires_host_approval"`.
4. Commit from the host (`commitStaging()` / `commit_staging()` / `CommitStaging()`) → outside reader now sees `draft`.

---

## 5. Error Redaction & Profile Capability Check

1. Trigger an invalid syntax command (e.g. `echo $(whoami)`) → verify the tool returns structured JSON with `code: "unsupported_syntax"` and a non-empty `hint`, and executes nothing on the host.
2. Verify raw PostgreSQL `CONTEXT`, physical table names, DSNs, and SQL strings never appear in the tool output returned to the LLM.
3. If targeting a `bound` `current_only` workspace (`capabilities().revision_chain === "current_only"`), verify your code never passes `base_revision_id` and handles `unsupported` on `undo` / `savepoint` / `undo_to`.
