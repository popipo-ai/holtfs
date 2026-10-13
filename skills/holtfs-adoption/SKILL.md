---
name: holtfs-adoption
description: Take over existing PostgreSQL file tables with a HoltFS bound layout — scan the host catalog, propose a layout + additive conformance SQL + grants, and dry-run the gates before claiming. Use when integrating HoltFS into a host that already has file/document tables (adoption / legacy takeover, not greenfield).
---

# HoltFS adoption (bound takeover)

You are helping a host integrate HoltFS over tables that already exist. You **propose**; the existing gates **dispose**. Your output is always drafts a human reviews — you never execute SQL against the host database. Runtime file operations after the takeover are a different skill (`holtfs`); this one is the one-time integration flow.

## The flow (always this order)

```text
holtfs adopt scan --operator-db <operator-dsn> --host-schema legacy [--host-schema more]
        │  whitelisted catalog JSON (identifiers, type families, three-state facts; no literals)
        ▼
You: candidate table identification → mapping table → one of the four outcomes
        │  drafts: layout YAML + additive_conformance.sql + GRANT.sql
        ▼
Human review (checkpoint — your drafts are never applied unreviewed)
        ▼
operator: holtfs migrate up --config <managed-provision.yaml>   # layout mode managed; no claim
        ▼
host applies the reviewed additive SQL + both-side grants       # host's own migration tooling
        ▼
holtfs adopt verify --operator-db <operator-dsn> --layout <layout.yaml>
                   --runtime-role <role> --managed-schema holtfs
        │  FAIL → revise drafts against the structured report and re-run
        │  fingerprint PENDING is normal here (not a failure)
        ▼
operator: holtfs migrate up --config <bound-claim.yaml>          # same verified layout; claims fingerprint
        ▼
holtfs doctor --config <runtime.yaml> (full evidence) → open
```

Three configs, one database, one managed schema: provision (operator credentials, `mode: managed`), claim (operator credentials, the verified bound layout), runtime (the least-privilege role verify checked). Grants come only after the managed objects exist; the claim comes only after verify passes.

## Hard rules (never negotiable)

1. **You never execute SQL**. Everything you produce is a draft: layout YAML, additive conformance SQL, GRANT SQL. The host applies reviewed drafts through its own migration system. Do not ask for psql access, do not ask the human to paste raw catalog definitions (`pg_get_constraintdef`, index definitions, trigger bodies) or raw database errors back to you — work from the scan/verify structured reports only.
2. **Additive-only conformance**. Drafts may only `ADD COLUMN` (nullable or with default), add new constraints, new indexes, or new tables, plus backfills the host explicitly reviews. Never drop objects, never change an existing column's type, never touch the primary key or the host's business foreign keys. Existing rows that don't yet satisfy the contract need an explicit reviewed backfill — a merely-added nullable column does not make them compliant.
3. **Order is fixed**: managed provision (no claim) → host conformance + both-side grants → verify → bound claim → doctor → open. Never grant before the managed schema exists; never claim before verify passes. The runtime role's grants must include the managed-side template: `USAGE` on the managed schema, coordination-table DML, and **control read-only** — if the template grants `ALL ON ALL TABLES`, pair it with `REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON <managed>.control FROM <runtime-role>`.
4. **Zero-DDL requires full-profile conformance**. A single table is a *candidate* for `current_only`, not a guarantee: it must already carry the complete profile (all mapped columns with compatible types/nullability, the conditional content CHECK constraints, `current_revision_id IS NULL`, parent self-FK, sibling-uniqueness index with `NULLS NOT DISTINCT` and the soft-delete predicate). Missing pieces mean a reviewed additive conformance draft — or, if the host refuses changes, an honest refusal.
5. **`unknown` is not `absent`, and not a pass**. Scan signals and rule verdicts are three-state: `unknown` means the catalog evidence could not decide (unsupported expression shape). Do not conclude "no candidate" from unknowns, do not treat them as conformance — hand them to verify or to an operator-local check.
6. **Four outcomes, nothing else**: `managed` (no bindable candidate → full provision), `bound-full` (existing three-table closure, or the host explicitly wants history and accepts additive tables), `bound-current_only` (default candidate — smallest takeover surface), or an **honest refusal** with the reason list (unconvergeable semantics, cross-database, impossible relkind/constraints). There is no fifth output: no custom mapping DSLs, no "partial takeover".
7. **Prefer current_only first**, and say the cost plainly: no CAS/undo/history (last-writer-wins overwrite), the rest of the surface is unchanged. Recommend additive `revisions`/`revision_metadata` for the full profile only when the host explicitly wants history/CAS/undo.

## Files in this skill

- [reference.md](reference.md) — scan JSON field table (including the `command` envelope key), rule ids, signal glossary, layout YAML reference (full v1 / current_only v2), and how to read the verify report.

## Conventions that will save you turns

- `--operator-db` (env `HOLTFS_ADOPT_DB`) is the operator DSN, deliberately separate from any runtime config. scan needs only catalog visibility, never row access.
- scan rejects `pg_catalog`/`information_schema` and the managed schema; pass every candidate schema explicitly with repeated `--host-schema`. SQLite is rejected outright — bound is PostgreSQL-only.
- verify checks the **`--runtime-role`, not the operator**: superuser/table-level/unmapped-column/manifest probes all target that role. A passing operator connection proves nothing.
- verify emits a ready-to-review `grant_draft` (the bound manifest GRANTs). Diff it against your own draft; differences mean you misread the descriptor.
- doctor is the detailed diagnosis surface after the claim; verify's FAIL lines are deliberately terse templates. When verify says "conformance is not proven", it means the probe failed — not that a violation was proven.
