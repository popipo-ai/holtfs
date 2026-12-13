# Single-PG Agent — the reference example

English | [简体中文](README.zh-CN.md)

One PostgreSQL database holds **both** your business tables and the HoltFS
filesystem kernel. This example provisions `app.orders`, the `holtfs` schema,
two least-privilege roles and two connection pools, then runs a deterministic
scenario that asserts the whole Single-PG story end to end: same-transaction
writes, staging approval, a programmable Virtual Bash with a host business
command, and the `holtfs mcp` stdio server.

No LLM API key and no cloud services required (only `postgres:17.6-alpine` and
local `npm` packages on first run).

> **Example-only credentials.** Every role/password in this directory is
> deliberately obvious (`example-only-...`) and is scoped to the disposable
> `docker compose` database on port `55433`. Never reuse them anywhere else.

## 60-second quickstart

```sh
make example-single-pg-agent
```

On macOS with Colima and no default Docker socket, export
`DOCKER_HOST=unix://$HOME/.colima/default/docker.sock` first.

The target:

1. starts `postgres:17.6-alpine` on `127.0.0.1:55433` and loads `sql/*.sql`;
2. builds the CLI and runs `holtfs migrate up` as `app_owner`;
3. generates least-privilege runtime grants with `holtfs kernel package`
   (`post_install_grants.sql`) and applies the generated SQL as `app_owner`;
4. runs `holtfs doctor` as `holtfs_runtime` (must exit `0`);
5. installs/builds `sdk-pg`, then runs `node src/demo.mjs` and
   `node src/mcp-smoke.mjs`;
6. always tears the database down (`docker compose down -v`), even on failure.

Expected tail:

```text
PASS 9/9
single-PG agent example: OK
PASS 6/6
holtfs mcp stdio smoke: OK
example-single-pg-agent: OK
```

Tear down manually at any time with `make example-single-pg-agent-down`.

### Manual walkthrough

```sh
# 1. PostgreSQL + roles + seed rows
docker compose -f examples/single-pg-agent/compose.yaml up -d --wait

# 2. Provision as the DDL role
cargo build -q -p holtfs-cli --locked
target/debug/holtfs migrate up --config examples/single-pg-agent/holtfs.provision.yaml

# 3. Generated grants (do not hand-write kernel grants)
tmp=$(mktemp -d)
target/debug/holtfs kernel package --config examples/single-pg-agent/holtfs.provision.yaml \
  --runtime-role holtfs_runtime --out "$tmp/package"
docker compose -f examples/single-pg-agent/compose.yaml exec -T pg \
  psql "postgres://app_owner:example-only-owner@127.0.0.1:5432/postgres" \
  -v ON_ERROR_STOP=1 -f - < "$tmp/package/pgext/post_install_grants.sql"

# 4. Runtime health as the agent-facing role
target/debug/holtfs doctor --config examples/single-pg-agent/holtfs.runtime.yaml

# 5. SDK + demo + MCP smoke
( cd sdk-pg && npm ci && npm run build )
( cd examples/single-pg-agent && npm install --no-package-lock )
HOLTFS_CLI_BIN="$PWD/target/debug/holtfs" node examples/single-pg-agent/src/demo.mjs
HOLTFS_CLI_BIN="$PWD/target/debug/holtfs" node examples/single-pg-agent/src/mcp-smoke.mjs

# 6. Teardown
docker compose -f examples/single-pg-agent/compose.yaml down -v
```

## Architecture: one database, two pools, two roles

```text
                    ┌────────────────────── PostgreSQL :55433 ──────────────────────┐
                    │                                                               │
  app_runtime ──────┤  app.orders            (business DML)                         │
  (host app pool)   │      +                holtfs.*  (kernel tables)               │
        │           │   inherits holtfs_runtime                                     │
        │           │      └─ withTx(host tx) → order row + receipt file atomically  │
        │           │                                                               │
  holtfs_runtime ───┤  kernel EXECUTE + managed-table DML, ZERO privileges on app.* │
  (agent/MCP pool)  │                                                               │
                    └───────────────────────────────────────────────────────────────┘
```

| Role | Used by | Privileges |
|---|---|---|
| `app_owner` | `holtfs migrate up`, grants | DDL inside `holtfs`; no runtime traffic |
| `app_runtime` | host application pool | `SELECT, INSERT` on `app.orders`; **inherits** `holtfs_runtime` so `withTx` commits business + file on one connection |
| `holtfs_runtime` | `@holtfs/pg` agent client, `holtfs doctor`, `holtfs mcp` | kernel `EXECUTE` + managed-table DML; `control` / `schema_migrations` read-only; **no `USAGE` on schema `app`** |

The inheritance is one-way. The agent-facing role gains nothing on business
tables, so a prompt-injected agent cannot read `app.orders` (proven in demo
step 9 with PostgreSQL `42501`).

## What each demo step proves

| Step | Assertion |
|---|---|
| 1 | `capabilities()` reports `layout_mode = "managed"` and `revision_chain = "full"` |
| 2 | `BEGIN` → `INSERT app.orders` → `withTx(tx).write(...)` → `COMMIT`: both rows exist |
| 3 | Same sequence with `ROLLBACK`: neither the order nor the file exists |
| 4 | A kernel `not_found` inside a host transaction is savepoint-isolated; a later INSERT + write still commits (no `25P02`) |
| 5 | `HoltFsBash.registerCommand("orders", …)` queries `app.orders` on the **host pool**, then `orders --status open \| grep priority` works |
| 6 | In `staging` mode an outside reader gets `not_found` until `bash.commitStaging()`; then it sees `# Daily v2` |
| 7 | `direct` mode `savepoint` → write → `undo --to` removes the file |
| 8 | `echo $(whoami)` is refused as structured `unsupported_syntax`; nothing executes on the host |
| 9 | `holtfs_runtime` gets SQLSTATE `42501` on `app.orders`; the agent-facing error JSON carries only the six fields and no `CONTEXT`, table names, or DSN |

`src/mcp-smoke.mjs` additionally spawns the real `holtfs mcp` binary with a
fresh workspace UUID per run and asserts: `initialize`, exactly six tools,
a staged `holtfs_bash` write, `holtfs_staging info`, the `commit` refusal
(`unsupported` / `staging_commit_requires_host_approval`), and `abort`.

## Point Claude Code / Cursor at it

`.mcp.json` in this directory is a drop-in stdio server config:

```json
{
  "mcpServers": {
    "holtfs": {
      "command": "holtfs",
      "args": [
        "mcp", "--workspace", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
        "--database-url", "postgres://holtfs_runtime:example-only-holtfs@127.0.0.1:55433/postgres",
        "--write-mode", "staging"
      ]
    }
  }
}
```

- Put the binary on `PATH`: `export PATH="$PWD/target/debug:$PATH"` (or use a
  release build). The command resolves `holtfs` from `PATH`.
- **Claude Code** reads `.mcp.json` from the project root. Copy this file there
  (or start Claude Code with this directory as the project root).
- **Cursor** reads `.cursor/mcp.json`; copy the `mcpServers` object into it.
- `--write-mode staging` keeps agent writes invisible until the host approves;
  `commit` is refused unless the server is restarted with
  `--allow-staging-commit`.

## What this example does **not** cover

- **No LLM loop.** The demo script stands in for the model so the result is
  deterministic and key-free; wire any tool-calling SDK to
  `createHoltfsBashTool(...)` / the MCP server.
- **No S3 / OSS / Supabase offload.** Files stay inline below the 64 KiB
  `inline_threshold` using `memory` storage. See [`docs/sdk.md`](../../docs/sdk.md)
  for byte-offload backends.
- **`managed` layout only.** Taking over existing `files`/`documents` tables
  (PostgreSQL `bound` layout, column-level grants) is covered by
  [`../legacy-adoption/`](../legacy-adoption/README.md).
- **No production hardening.** The container uses example passwords on
  `127.0.0.1`; production deployments use a secret manager, TLS, and a real
  backup/HA story.
