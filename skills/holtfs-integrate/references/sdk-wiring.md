# SDK & MCP Wiring Templates

All snippets below match the verified public exports in this repository. Before installing packages, confirm the user's package source (GitHub Release tarball/wheel, local workspace dependency `sdk-pg` / `sdk-py-pg` / `sdk-go-pg`, or internal registry).

---

## 1. TypeScript / Node (`@holtfs/pg` — Zero FFI)

Dependencies: `@holtfs/pg` + `pg` (only required peer dep). Optional storage SDKs: `@aws-sdk/client-s3` + `@aws-sdk/s3-request-presigner`, `ali-oss`, `@supabase/storage-js`.

### Open + Same-Transaction `withTx` + Virtual Bash Tool

```ts
import pg from "pg";
import {
  HoltFsPgClient,
  HoltFsBash,
  createHoltfsBashTool,
  poolExecutor,
  drizzleExecutor, // optional: for Drizzle ORM transactions
} from "@holtfs/pg";

const pool = new pg.Pool({ connectionString: process.env.HOLTFS_RUNTIME_DATABASE_URL });

const fs = await HoltFsPgClient.open({
  executor: poolExecutor(pool),
  workspaceId: "0198c511-4328-7a41-8ea2-cb554956d245",
  actor: "agent:support/42",
  schema: "holtfs",        // default
  inlineThreshold: 65536,  // default: <= 64 KiB stored inline in PG
});

// 1) Atomic business row + file write (auto SAVEPOINT holtfs_op_<seq> per kernel call)
const tx = await pool.connect();
try {
  await tx.query("BEGIN");
  await tx.query("INSERT INTO orders (id, status) VALUES ($1, 'open')", [orderId]);
  await fs.withTx(tx).write(`/receipts/${orderId}.md`, Buffer.from("# Receipt\n"), {
    mimeType: "text/markdown",
  });
  await tx.query("COMMIT");
} catch (err) {
  await tx.query("ROLLBACK");
  throw err;
} finally {
  tx.release();
}

// Drizzle transaction variant:
// const scoped = fs.withTx(drizzleExecutor(drizzleTx));

// 2) Programmable Virtual Bash + host business command + staging approval
const bash = new HoltFsBash({ client: fs, writeMode: "staging" }); // "direct" | "staging" | "readonly"

bash.registerCommand("orders", {
  description: "list open orders from the host database",
  execute: async ({ args, stdin }) => {
    const { rows } = await pool.query("SELECT id, status FROM orders WHERE status = 'open'");
    return rows.map((r) => `${r.id}\t${r.status}`).join("\n") + "\n";
  },
});

// Returns one object carrying `description`, `inputSchema` (Vercel AI SDK v5/v6),
// `parameters` (legacy v4), `jsonSchema` (OpenAI/Anthropic JSON Schema), and `execute`.
const tool = createHoltfsBashTool(bash, { maxOutputChars: 16_000 });

// Expose `tool` to the LLM; keep approval on the host side:
// await bash.commitStaging(); // or await bash.abortStaging();
```

### Optional Object Storage (`createS3Storage` / `createOssStorage` / `createSupabaseStorage`)

```ts
import { createS3Storage } from "@holtfs/pg";
import {
  S3Client, PutObjectCommand, GetObjectCommand, HeadObjectCommand,
  CopyObjectCommand, DeleteObjectCommand, ListObjectsV2Command,
} from "@aws-sdk/client-s3";
import { getSignedUrl } from "@aws-sdk/s3-request-presigner";

const s3 = new S3Client({ region: "us-east-1" });
const storage = createS3Storage(s3, {
  bucket: "app-bucket",
  managedPrefix: "holtfs",
  commands: {
    putObject: (i) => new PutObjectCommand(i),
    getObject: (i) => new GetObjectCommand(i),
    headObject: (i) => new HeadObjectCommand(i),
    copyObject: (i) => new CopyObjectCommand(i),
    deleteObject: (i) => new DeleteObjectCommand(i),
    listObjectsV2: (i) => new ListObjectsV2Command(i),
  },
  presign: {
    get: (i, expiresIn) => getSignedUrl(s3, new GetObjectCommand(i), { expiresIn }),
    put: (i, expiresIn) => getSignedUrl(s3, new PutObjectCommand(i), { expiresIn }),
  },
});
// Pass `storage` into HoltFsPgClient.open({ executor, workspaceId, actor, storage })
```

---

## 2. Python (`holtfs-pg` — Pure `py3-none-any` Wheel)

Extras: `holtfs-pg[psycopg]` or `holtfs-pg[asyncpg]`, plus optional `s3`, `oss`, `supabase`.

### Open + `with_tx` (`psycopg` 3 or `asyncpg`) + Virtual Bash Tool

```python
import psycopg
from holtfs_pg import (
    HoltFsPgClient,
    HoltFsBash,
    MemoryStorage,
    create_holtfs_bash_tool,
    psycopg_executor,   # or asyncpg_executor
)

conn = await psycopg.AsyncConnection.connect(runtime_dsn, autocommit=True)
client = await HoltFsPgClient.open(
    psycopg_executor(conn),
    workspace_id="0198c511-4328-7a41-8ea2-cb554956d245",
    actor="agent:support/42",
    schema="holtfs",
    storage=MemoryStorage(),  # or S3Storage / OssStorage / SupabaseStorage
)

# 1) Same transaction (asyncpg example; psycopg works identically with `client.with_tx(tx_conn)`)
async with pool.acquire() as tx_conn:
    async with tx_conn.transaction():
        scoped = client.with_tx(tx_conn)  # automatic SAVEPOINT holtfs_op_<n> per call
        await tx_conn.execute("INSERT INTO orders (id) VALUES ($1)", order_id)
        await scoped.write(f"/receipts/{order_id}.md", b"# Receipt\n", mime_type="text/markdown")

# 2) Virtual Bash + tool factory (OpenAI / Anthropic / LangGraph)
bash = HoltFsBash(client, write_mode="staging")  # "direct" | "staging" | "readonly"
bash.register_command(
    "orders",
    lambda ctx: "id\tstatus\n1\topen\n",
    description="list open orders from the host database",
)

tool = create_holtfs_bash_tool(bash, max_output_chars=16_000)
openai_tool = tool.to_openai_tool()
anthropic_tool = tool.to_anthropic_tool()
langchain_tool = tool.to_langchain_tool()  # optional langchain-core

# Host-side approval:
# await bash.commit_staging()  # or await bash.abort_staging()
```

Optional storage backends:

```python
from holtfs_pg import S3Storage, OssStorage, SupabaseStorage

storage = S3Storage(boto3_client, bucket="app-bucket", managed_prefix="holtfs")
storage = OssStorage(oss_client, managed_prefix="holtfs")
storage = SupabaseStorage(bucket_client, managed_prefix="holtfs")
```

---

## 3. Go (`github.com/popipo-ai/holtfs/sdk-go-pg` — `CGO_ENABLED=0`)

Pure Go 1.23+, only direct dependency is `github.com/jackc/pgx/v5`.

```go
package app

import (
	"context"

	"github.com/jackc/pgx/v5/pgxpool"
	holtfspg "github.com/popipo-ai/holtfs/sdk-go-pg"
)

func wireHoltFS(ctx context.Context, pool *pgxpool.Pool, workspaceID string) (*holtfspg.Client, *holtfspg.Bash, *holtfspg.BashTool, error) {
	client, err := holtfspg.Open(ctx, holtfspg.Config{
		Executor:    holtfspg.PgxPoolExecutor(pool), // or holtfspg.StdSQLDBExecutor(db)
		WorkspaceID: workspaceID,
		Actor:       "agent:support/42",
		Schema:      "holtfs",
		Storage:     holtfspg.NewMemoryStorage(holtfspg.MemoryStorageOptions{}),
		// Optional: holtfspg.NewS3Storage / NewOSSStorage / NewSupabaseStorage
	})
	if err != nil {
		return nil, nil, nil, err
	}

	bash := holtfspg.NewBash(client, holtfspg.BashOptions{
		WriteMode: holtfspg.WriteModeStaging, // WriteModeDirect | WriteModeStaging | WriteModeReadOnly
	})
	_ = bash.RegisterCommand("orders", "list open orders from the host database",
		func(ctx context.Context, cmd holtfspg.CommandContext) (holtfspg.CommandResult, error) {
			return holtfspg.CommandOutput("42\topen\n"), nil
		})

	tool := holtfspg.NewBashTool(bash, holtfspg.BashToolOptions{
		MaxOutputChars: 16_000,
	})
	return client, bash, tool, nil
}

// Same-transaction write (auto SAVEPOINT holtfs_op_<n> per kernel call):
func createOrderWithReceipt(ctx context.Context, pool *pgxpool.Pool, client *holtfspg.Client, orderID string) error {
	tx, err := pool.Begin(ctx)
	if err != nil {
		return err
	}
	defer tx.Rollback(ctx)

	if _, err := tx.Exec(ctx, "INSERT INTO orders (id) VALUES ($1)", orderID); err != nil {
		return err
	}
	scoped := client.WithPgxTx(tx) // or client.WithSQLTx(sqlTx) for database/sql
	if _, err := scoped.Write(ctx, "/receipts/"+orderID+".md", []byte("# Receipt\n"), holtfspg.WriteOptions{
		MimeType: "text/markdown",
	}); err != nil {
		return err
	}
	return tx.Commit(ctx)
}
```

---

## 4. MCP Host (`holtfs mcp` — Claude Code, Cursor, Codex, any stdio client)

No Node/Python runtime required — uses the `holtfs` Rust CLI binary directly over newline-delimited JSON-RPC 2.0 on stdio (stdout = protocol frames only; diagnostics go to stderr).

```json
{
  "mcpServers": {
    "holtfs": {
      "command": "holtfs",
      "args": [
        "mcp",
        "--workspace", "0198c511-4328-7a41-8ea2-cb554956d245",
        "--database-url", "postgres://holtfs_runtime@127.0.0.1/app",
        "--actor", "agent:claude-code/session",
        "--write-mode", "staging",
        "--max-output-chars", "16000"
      ]
    }
  }
}
```

Key flags:
- `--config <path>` (or `HOLTFS_CONFIG`) can replace `--database-url` when configuring S3/OSS storage, limits, or bound layout.
- `--write-mode`: `direct` (default in CLI — set `staging` or `readonly` explicitly for safer agent sessions), `staging`, `readonly`.
- `--allow-staging-commit`: **off by default** (`holtfs_staging(action="commit")` returns `unsupported` / `staging_commit_requires_host_approval`). Only pass this flag when the human explicitly wants the agent to self-commit staged batches.
- Exposed tools: `holtfs_bash`, `holtfs_edit`, `holtfs_diff`, `holtfs_savepoint`, `holtfs_undo_to`, `holtfs_staging`.

---

## 5. Rust In-Process Facade (`crates/facade`)

For Rust services that already hold a `sqlx` connection/transaction:

- Use `holtfs::open(config, workspace_id, actor)` (never executes DDL; validates contract read-only).
- Pass the host's `sqlx` transaction via `OpCtx.tx: Option<&mut (dyn Any + Send)>` so adapter operations execute in the same transaction with automatic savepoints.
- Dispatch shell strings strictly through `holtfs::CommandRegistry` (`holtfs-shell`).
