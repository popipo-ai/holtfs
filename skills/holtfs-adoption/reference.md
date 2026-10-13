# HoltFS adoption reference

Machine contracts for `holtfs adopt scan` / `holtfs adopt verify`, the layout YAML shape, and the signal/rule vocabulary. If anything here disagrees with the CLI output, the CLI output is right — file a bug against this document.

## 1. `adopt scan` JSON (contract v1)

Top level (**four** keys — the CLI wraps the report body in an envelope; do not assert exactly three):

| key | meaning |
|---|---|
| `command` | CLI envelope discriminator; always `"adopt_scan"`. Added by the CLI, not part of the report body. |
| `scan_contract_version` | Output contract version (currently `1`). Field additions/removals bump it. |
| `schemas` | Schemas actually scanned (request after dedup). |
| `tables` | One entry per table/view, sorted by qualified name. May be empty for an empty schema. |

### Table entry

| field | values / meaning |
|---|---|
| `name` | Qualified `schema.table` identifier. |
| `relkind` | `r` ordinary, `p` partitioned, `v` view, `m` materialized view, `f` foreign. Only `r` can ever bind. |
| `estimated_rows` | `pg_class.reltuples` estimate (`-1` = never analyzed). Never a `COUNT(*)`. |
| `rls` | Row-level security enabled or forced. |
| `triggers` | User-defined trigger count (internal triggers excluded). |
| `rules` | Non-`_RETURN` rewrite rule count. |
| `has_inheritance` | Participates in table inheritance (either direction). |
| `columns` | See below. |
| `constraints` | See below. |
| `indexes` | See below. |
| `signals` | Fixed 11-key map, each `present`/`absent`/`unknown` (see §3). |

### Column entry

| field | meaning |
|---|---|
| `name` | Physical column identifier. |
| `type_family` | `uuid` / `text` (also varchar/char/name) / `bigint` / `integer` (also smallint) / `timestamptz` / `timestamp` / `jsonb` / `boolean` / `other` (incl. native enums, arrays, numerics). |
| `nullable` | Physical nullability. |
| `has_default` | A DEFAULT exists. The expression itself is never exported. |
| `generated` | Generated column. The expression itself is never exported. |

### Constraint entry

| field | meaning |
|---|---|
| `kind` | `primary_key` / `foreign_key` / `unique` / `check` / `other` (e.g. exclude). |
| `columns` | This table's columns covered by the constraint (expression-only CHECK constraints: empty). |
| `references` | FK target only: `{ "table", "columns", "on_delete" }`. `on_delete`: `no_action`/`restrict`/`cascade`/`set_null`/`set_default`/`other`. Empty `columns` = target outside the scan scope (never expanded into). |
| `checks` | CHECK only: rule verdicts (see §4). Absent when nothing matched. Raw definitions and literals are **never** exported — verdicts are computed inside the probe and only the rule id + three-state result leaves the process. |

### Index entry

| field | meaning |
|---|---|
| `unique` | Unique index. |
| `key_columns` | Directly referenced columns. When `has_expressions` is true this is **not** the complete key. |
| `has_expressions` | Contains expression items. |
| `has_predicate` | Partial index (has a WHERE). The predicate text is never exported. |
| `nulls_not_distinct` | `NULLS NOT DISTINCT` semantics. |

## 2. Reading scan safely (R5 discipline)

The whitelist exists because DEFAULT/CHECK/index/trigger/rule definitions can carry secrets. Scan exports identifiers, type families, booleans, column relationships, rule ids and three-state verdicts — nothing else, in no channel (JSON, human output, logs, errors). Row counts are estimates. Views get column facts too, but `relkind` tells you they can never bind.

## 3. Signal glossary (11 keys, three-state)

`present`/`absent` only when catalog evidence decides; `unknown` when it cannot (e.g. an unsupported expression shape). **Never read `unknown` as `absent`** — it is not a reason to drop a candidate, and verify will re-judge structurally.

| signal | definition (structural only — no claim about business semantics) |
|---|---|
| `has_name_like` | A text-family column exists. |
| `has_parent_link` | A self-referencing FK exists (a uuid column alone proves nothing). |
| `has_kind_like` | A column passes the known kind value-domain rule; unsupported CHECK/enum shapes yield `unknown`. |
| `has_soft_delete` | A nullable timestamptz column exists. |
| `has_workspace_scope` | A uuid column exists and is covered by an index. |
| `has_inline_content` / `has_external_key` / `has_hash` / `has_size` | A type-family-compatible candidate column exists for the descriptor's `content_text` / `content_key` (nullable text), `content_hash` (text), `size_bytes` (bigint). |
| `version_chain_like` | An FK points to another in-scope table with hash+size-compatible columns (`present`); the target is outside the scan scope (`unknown` — never expanded into); otherwise `absent`. |
| `sibling_unique_like` | A unique index covers uuid + nullable-uuid + text columns, with `NULLS NOT DISTINCT` and a soft-delete predicate provable from the definition; the shape exists but NULL/predicate is not provable → `unknown`; none → `absent`. |

## 4. Rule verdict ids (`constraints[].checks`)

Verdicts are deterministic comparisons against known contract shapes — they say the candidate structure *matches a known form*, not that it is the right column. Full layout conformance is verify's job. `violates` is only ever produced by the enum-domain comparison (the literal set is fully comparable: intersecting but unequal = proven deviation). Token-shape rules only produce `conforms`/`unknown`.

| rule | matches |
|---|---|
| `kind_values` | value domain `{file, directory}` |
| `status_values` | `{committed, staging, abandoned}` |
| `integrity_status_values` | `{verified, declared}` |
| `content_ownership_values` | `{managed, borrowed}` |
| `storage_values` | `{inline, external}` |
| `enum_domain` | an `= ANY (…)`-shaped CHECK whose literal set could not be parsed (always `unknown`) |
| `name_rules` | length bounds + `NOT LIKE '%/%'` + `<> '.'`/`<> '..'` shape |
| `name_no_control_chars` | control-character regex ban (contract v3) |
| `size_non_negative` | `size >= 0` |
| `current_revision_null` | whole constraint is `<col> IS NULL` (current_only reserved pointer) |
| `storage_content_xor` | inline/external content XOR shape (full revisions) |
| `content_shape` | current_only conditional content shape (directory all-NULL; file required-facts + XOR + size + provenance enums) |

## 5. Layout YAML reference

The file verify takes via `--layout` is a bare `DbLayout` document (not a full holtfs config). Logical keys are fixed; physical table/column names are the host's.

**full profile (contract v1 — `contract_version: 1` may be omitted):**

```yaml
mode: bound
file_graph:
  nodes:
    table: legacy.files
    columns:
      id: id
      workspace_id: workspace_id
      parent_id: parent_file_id
      name: basename
      kind: node_kind
      current_revision_id: current_version_id
      deleted_at: deleted_at
      created_at: created_at
      modified_at: updated_at
  revisions:
    table: legacy.file_versions
    columns:
      id: id
      node_id: file_id
      base_revision_id: base_version_id
      storage: storage
      content_text: content
      content_key: object_key
      content_hash: content_hash
      size_bytes: size
      mime_type: mime
      status: commit_status
      actor: actor
      created_at: created_at
  revision_metadata:
    table: legacy.file_version_provenance
    columns:
      revision_id: revision_id
      integrity_status: integrity_status
      content_ownership: content_ownership
      created_at: created_at
```

**current_only profile (contract v2 — both version keys mandatory and explicit):**

```yaml
mode: bound
contract_version: 2
revision_chain: current_only
file_graph:
  nodes:
    table: legacy_co.documents
    columns:
      id: id
      workspace_id: workspace_id
      parent_id: parent_document_id
      name: title
      kind: document_kind
      current_revision_id: current_version_id   # reserved; every row must hold NULL
      deleted_at: deleted_at
      created_at: created_at
      modified_at: updated_at
      content_text: body
      content_key: object_key
      content_hash: content_hash
      size_bytes: size
      mime_type: mime
      actor: actor
      integrity_status: integrity_status
      content_ownership: content_ownership
```

Rules: `mode` is `managed` or `bound`; `revision_chain` defaults to `full`; `bound + current_only` requires `contract_version: 2` and binds **only** the 17-column `nodes` table (coordination tables stay managed; revision tables must not appear). Anything else is `layout_invalid`. The fingerprint canonical form differs per version — an existing full claim matches a v1 layout byte-for-byte, and a v2 layout never matches a v1 claim.

## 6. `adopt verify` report

Envelope: `command: "adopt_verify"`, `ok` (true = no FAIL), `checks`, `grant_draft`. Exit code `5` when any check FAILs, else `0` (PENDING is not a failure). verify itself writes nothing — it never claims and never runs your drafts.

| check | what it proves / its wording |
|---|---|
| `layout_valid` | The layout file parses and validates (mode, contract version) — checked before connecting. |
| `managed_provision` | The managed schema exists with `control` at the current contract version. FAIL = the provision prerequisite is incomplete: run `holtfs migrate up` with a managed-mode config first. |
| `fingerprint` | `pass` claimed fingerprint matches the proposal; `pending` control row not claimed yet — claim with `holtfs migrate up` using this verified bound config (normal mid-flow state); `fail` another layout claimed this database (mismatch) or provision is incomplete. |
| `catalog` | Bound tables match the logical contract shape (relkind/RLS/trigger/rule/allowlist/columns + the profile's constraint definitions). Bound layouts only. |
| `privileges` | The **runtime role** holds every per-column manifest privilege and zero access to unmapped columns; rejects superuser and table-level grants. Bound layouts only, always parameterized by `--runtime-role`. |
| `managed_privileges` | The runtime role holds USAGE + coordination-table DML on the managed schema, and `control` is read-only (SELECT yes; INSERT/UPDATE/DELETE/TRUNCATE no). |

FAIL messages are fixed templates with identifiers — they name which column/GRANT is missing, never raw definitions or backend error text. When a probe itself fails (e.g. the bound table does not exist yet), the wording is **"conformance is not proven"** — a failed probe is not a proven violation, and itemized table/column-level diagnosis after provisioning belongs to `holtfs doctor`.

`grant_draft` is the bound manifest GRANT set rendered from the descriptor (same source as the fixture generator) — review, then apply as the table owner. Managed-side grant gaps instead come with the least-privilege template guidance in the `managed_privileges` message.
