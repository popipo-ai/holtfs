# `@holtfs/pg`

Zero-FFI TypeScript client for the **HoltFS PostgreSQL static-function kernel**.
No native addon, no platform binary, no compile step: install it on macOS
arm64, Linux x64/arm64, Windows, and Node 20–24 alike. The only runtime
requirement is a Node-compatible `pg` driver (the peer dependency).

The database is the authority. Every call is one
`SELECT "<schema>"."op_*"(…)` round trip; large content lives in your object
storage; errors arrive as the same structured six-field `HoltFsError` used by the
Rust/FFI SDKs.

```sh
npm install @holtfs/pg pg
# optional native storage SDKs
npm install @aws-sdk/client-s3 @aws-sdk/s3-request-presigner
npm install ali-oss
npm install @supabase/storage-js
```

Peer dependencies are all optional — the client only needs `pg`.

## Open

```ts
import pg from "pg";
import { HoltFsPgClient, poolExecutor } from "@holtfs/pg";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
const fs = await HoltFsPgClient.open({
  executor: poolExecutor(pool),
  workspaceId: "0198c511-4328-7a41-8ea2-cb554956d245",
  actor: "agent:reporting/7",
  schema: "holtfs",          // default
  inlineThreshold: 65536,    // default
});
```

`open` performs a **read-only** `capabilities()` handshake and never executes
DDL. Provision the kernel first with `holtfs migrate up` (or `holtfs kernel
emit` + your DBA pipeline).

## Same transaction as your business data

Pass a checked-out transaction client; every kernel call is automatically
wrapped in `SAVEPOINT holtfs_op_<n>`, so a HoltFS error does not poison the host
transaction.

```ts
const tx = await pool.connect();
try {
  await tx.query("BEGIN");
  await tx.query("INSERT INTO orders (id) VALUES ($1)", [orderId]);

  const scoped = fs.withTx(tx);
  await scoped.write(`/receipts/${orderId}.md`, Buffer.from(receipt), {
    mimeType: "text/markdown",
  });

  await tx.query("COMMIT"); // order row + receipt commit atomically
} catch (error) {
  await tx.query("ROLLBACK");
  throw error;
} finally {
  tx.release();
}
```

### Drizzle

```ts
import { drizzleExecutor } from "@holtfs/pg";

// `tx.session.client` (node-postgres) is detected automatically.
const scoped = fs.withTx(drizzleExecutor(tx));
// Drivers without an underlying client need a value-binding adapter:
// drizzleExecutor(tx, (text, values) => /* return a bound SQL object */)
```

## Storage

Managed bytes are addressed by `content/<sha256>`; adopted host objects stay
`borrowed` and are never written, deleted, or garbage-collected by HoltFS.

```ts
import { MemoryStorage, createS3Storage } from "@holtfs/pg";
import { S3Client, PutObjectCommand, GetObjectCommand, HeadObjectCommand,
         CopyObjectCommand, DeleteObjectCommand, ListObjectsV2Command } from "@aws-sdk/client-s3";
import { getSignedUrl } from "@aws-sdk/s3-request-presigner";

const s3 = new S3Client({ region: "us-east-1" });
const storage = createS3Storage(s3, {
  bucket: "app-bucket",
  managedPrefix: "holtfs",
  commands: {
    putObject: (input) => new PutObjectCommand(input),
    getObject: (input) => new GetObjectCommand(input),
    headObject: (input) => new HeadObjectCommand(input),
    copyObject: (input) => new CopyObjectCommand(input),
    deleteObject: (input) => new DeleteObjectCommand(input),
    listObjectsV2: (input) => new ListObjectsV2Command(input),
  },
  presign: {
    get: (input, expiresIn) => getSignedUrl(s3, new GetObjectCommand(input), { expiresIn }),
    put: (input, expiresIn) => getSignedUrl(s3, new PutObjectCommand(input), { expiresIn }),
  },
});
```

`createOssStorage` (`ali-oss`) and `createSupabaseStorage`
(`@supabase/storage-js`) expose the same `StorageBackend` interface.
`MemoryStorage` is the default and supports `seedBorrowed` / `seedManaged` for
tests.

## Programmable virtual Bash

Zero `child_process`, zero `eval`, zero host filesystem access. The grammar is
quoted words, `;`, `&&`, `||`, `|`, and `echo`-only `>`/`>>`; expansions,
background jobs, compound statements, and non-echo redirects return structured
`unsupported_syntax`.

```ts
import { HoltFsBash, createHoltfsBashTool } from "@holtfs/pg";

const bash = new HoltFsBash({ client: fs, writeMode: "staging" });

bash.registerCommand("orders", {
  description: "list host orders by status",
  execute: async ({ args, stdin }) => {
    // query your own business tables on the same connection pool
    return rows.map((row) => `${row.id}\t${row.status}`).join("\n") + "\n";
  },
});

const tool = createHoltfsBashTool(bash, { maxOutputChars: 16_000 });

await tool.execute({ command: "orders --status open | grep priority" });
await tool.execute({ command: "mkdir -p -- /reports" });
await tool.execute({ command: "echo '# Daily report' > /reports/daily.md" });
await tool.execute({ command: "edit -- /reports/daily.md '# Daily report' '# Daily report v2'" });
await tool.execute({ command: "diff -- /reports/daily.md" });

// Staged writes are invisible to other readers until the host approves:
await fs.read("/reports/daily.md"); // not_found
await bash.commitStaging();         // atomic publish
```

`writeMode` is one of:

| Mode | Behavior |
|---|---|
| `direct` | Writes land immediately (or inside the host transaction from `withTx`). |
| `staging` | Writes become staged ops; `commitStaging()` / `abortStaging()` decide their fate. |
| `readonly` | Every write is refused with `unsupported` / `write_mode_readonly` before touching the DB. |

Built-ins: `ls`, `tree`, `stat`, `find`, `cat`, `head`, `tail`, `wc`, `url`,
`grep`, `echo`, `mkdir`, `mv`, `cp`, `rm`, `restore`, `log`, `undo`, plus
`edit`, `diff`, `savepoint`, and `undo --to <savepoint-json>`.

## Tool factory

`createHoltfsBashTool` returns one object carrying `description`, `inputSchema`
(Vercel AI SDK v5/v6), `parameters` (legacy v4), `jsonSchema` (OpenAI/Anthropic
JSON Schema), and `execute`. The description embeds a condensed
`skills/holtfs/` prompt — current write mode, hard rules, the command list
(including host-registered commands), and the error-recovery mnemonic — and the
result is bounded by `maxOutputChars` (default 16 000, ~4 000 tokens).

```ts
{
  exitCode: 0,
  stdout: "…",
  stderr: "",
  truncated: false,
  writeMode: "staging",
  outputChars: 1234
}
```

## Error contract

```ts
import { HoltFsError, mapPgError } from "@holtfs/pg";
```

Kernel errors arrive as PostgreSQL custom `SQLSTATE` `P0101..P0120` with a
fixed six-key JSON `DETAIL`. `mapPgError` reads **only** `SQLSTATE` and
`DETAIL`; it never copies `CONTEXT`, table names, or SQL fragments into the
agent-facing message. Native errors (`42501`, `08xxx`, `40001`, …) become a
sanitized, retryable `backend` error; the raw driver error stays on `cause` for
host logs.

## Current-only workspaces

`fs.capabilities().revision_chain === "current_only"` means there is no
revision chain. Writes never take a CAS base, and `undo` / `savepoint` /
`undoTo` / `readRevision` return structured `unsupported`. Tree, search,
staging, adopt, GC, and the audit `log` keep working. `appendFile` on the
Node `@holtfs/sdk` adapter follows the same rule (D-impl-7).

## Tests

```sh
npm run typecheck
npm run build
npm test               # offline unit + Bash suites
npm run test:pg        # real PostgreSQL 17: three arms, withTx, Agent chain
```

`npm run test:pg` starts `postgres:17.6-alpine` with Docker, or reuses
`HOLTFS_TEST_PG_URL`. It provisions `managed`, `bound-full`, and
`bound-current-only` arms with the repository CLI, then replays
`sdk-contract/fixture-v1.json`, host-transaction rollback/commit/savepoint
recovery, and an end-to-end Agent Bash task chain.
