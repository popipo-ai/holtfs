# holtfs-pg — zero-FFI Python client for the HoltFS PostgreSQL kernel

`holtfs-pg` is a pure-Python, async-first thin client for the HoltFS
PostgreSQL static-function kernel (0024 / 0025 Phase 6 / 0026 Phase 1).

- **No native code.** The wheel is `py3-none-any`: no Rust, no C, no
  platform tag, no build hook. `pip install` never compiles anything.
- **Bring your own driver.** Works with `psycopg` 3 (`AsyncConnection` /
  `AsyncConnectionPool`) and `asyncpg` (`Connection` / `Pool`, included in
  the tests). They are optional extras: the base install has zero runtime
  dependencies.
- **Same transaction as your host.** `client.with_tx(conn)` binds a host
  transaction and wraps every kernel call in `SAVEPOINT holtfs_op_<n>`, so a
  kernel error never poisons the business transaction.
- **Four storage backends.** In-memory, Amazon S3 (boto3/aioboto3), Alibaba
  Cloud OSS (ali-oss/oss2) and Supabase Storage, all behind the
  `Managed | Borrowed` locator defense.
- **Agent surface included.** `HoltFsBash` is a programmable virtual shell
  (18 core commands plus `edit`, `diff`, `savepoint`, `undo --to`), and
  `create_holtfs_bash_tool` exports it for OpenAI, Anthropic and LangGraph /
  LangChain.

## Install

```bash
pip install "holtfs-pg[psycopg]"     # or [asyncpg]
# optional object stores
pip install "holtfs-pg[psycopg,s3]"  # boto3
pip install "holtfs-pg[psycopg,oss]" # oss2
pip install "holtfs-pg[psycopg,supabase]"
```

Provision the kernel first (the client never runs DDL):

```bash
holtfs migrate up --config holtfs.yaml   # managed / bound layout
```

## Quickstart (psycopg 3)

```python
import asyncio

import psycopg

from holtfs_pg import HoltFsPgClient, MemoryStorage, psycopg_executor


async def main() -> None:
    conn = await psycopg.AsyncConnection.connect(
        "postgres://postgres:postgres@127.0.0.1/postgres", autocommit=True
    )
    client = await HoltFsPgClient.open(
        psycopg_executor(conn),
        workspace_id="0198c511-4328-7a41-8ea2-cb554956d245",
        actor="agent:demo/1",
        schema="holtfs",
        storage=MemoryStorage(presign=True),
    )
    print(client.capabilities()["revision_chain"])

    await client.mkdir("/notes", parents=True)
    await client.write("/notes/todo.md", b"# Todo\n", mime_type="text/markdown")
    print((await client.read("/notes/todo.md")).data.decode())
    await client.edit("/notes/todo.md", "# Todo", "# Done")
    await conn.close()


asyncio.run(main())
```

`HoltFsPgClient.open` performs one read-only `SELECT <schema>.capabilities()`
and fails closed with `schema_missing` when the kernel is not installed.

## Same host transaction (`psycopg` or `asyncpg`)

```python
tx = await psycopg.AsyncConnection.connect(url)  # autocommit=False
await tx.execute("BEGIN")
try:
    scoped = client.with_tx(tx)
    await tx.execute("INSERT INTO host_orders (status) VALUES ('open')")
    await scoped.write("/reports/daily.md", b"# Daily\n")
    await tx.commit()  # business row and file become visible together
except BaseException:
    await tx.rollback()
```

With `asyncpg`:

```python
async with pool.acquire() as conn:
    async with conn.transaction():
        scoped = client.with_tx(conn)
        await conn.execute("INSERT INTO host_orders (status) VALUES ('open')")
        await scoped.write("/reports/daily.md", b"# Daily\n")
```

Every read and write on a `with_tx` client runs inside
`SAVEPOINT holtfs_op_<n>`. When the kernel rejects an operation the savepoint
is rolled back and released, and the host transaction remains usable:

```python
scoped = client.with_tx(conn)
await scoped.mkdir("/sp")
await scoped.write("/sp/a.txt", b"a")
try:
    await scoped.write("/sp/a.txt", b"b", base_revision_id="stale")
except HoltFsError as error:
    assert error.code == "conflict"
await scoped.write("/sp/ok.txt", b"after-errors")  # still inside the host tx
```

## Storage backends

All external content is addressed by an explicit locator:

- `ManagedLocator("content/<sha256>")` — HoltFS-owned. A backend configured
  with `managed_prefix` prepends it.
- `BorrowedLocator("imports/legacy.bin")` — host-owned. The prefix is never
  applied and writes/deletes/copy destinations/presigned PUTs are refused.

```python
from holtfs_pg import S3Storage, OssStorage, SupabaseStorage

storage = S3Storage(boto3_client, bucket="holtfs", managed_prefix="tenant-a")
storage = OssStorage(oss_client, managed_prefix="tenant-a")
storage = SupabaseStorage(bucket_client, managed_prefix="tenant-a")
```

The adapters accept sync or async clients; sync boto3 calls are dispatched
through `asyncio.to_thread` so the event loop never blocks.

## Virtual Bash for agents

```python
from holtfs_pg import HoltFsBash, create_holtfs_bash_tool

bash = HoltFsBash(client, write_mode="staging")  # "direct" | "staging" | "readonly"
bash.register_command(
    "orders",
    lambda ctx: "id\tstatus\n1\topen\n",
    description="list host orders by status (business table in the same database)",
)

result = await bash.execute("orders --status open | grep open")
print(result.stdout.decode())

await bash.execute("mkdir -p -- /reports")
await bash.execute("echo '# Daily report' > /reports/daily.md")
await bash.execute("edit -- /reports/daily.md '# Daily report' '# Daily report v2'")
print((await bash.execute("diff -- /reports/daily.md")).stdout.decode())

agent.read("/reports/daily.md")  # still invisible: the write is staged
await bash.commit_staging()

tool = create_holtfs_bash_tool(bash, max_output_chars=4000)
openai_tool = tool.to_openai_tool()
anthropic_tool = tool.to_anthropic_tool()
langchain_tool = tool.to_langchain_tool()  # optional langchain-core
```

`readonly` refuses every write before touching the database; `staging`
routes writes into a persisted `StagingSession`, exposes `staging_info()`,
`commit_staging()` and `abort_staging()`, and keeps read commands working
against a shadow of the uncommitted content.

Restricted grammar: quotes and escapes, `;`, `&&`, `||`, `|`, and
`echo`-only `>` / `>>`. Command substitution, backticks, `$VAR` expansion,
`&`, `<`, `2>`, and control keywords (`if`, `for`, `while`, `{...}`) return
structured `unsupported_syntax`.

## Errors

Every failure is a `HoltFsError` with six stable fields:

```python
{
    "code": "not_found",
    "message": "path not found: /notes/missing.md",
    "hint": "list the parent directory, then retry with the correct path",
    "path": "/notes/missing.md",
    "constraint": "workspace_path",
    "retryable": False,
}
```

`code` is the machine-readable contract; `hint` is the recovery play.
Driver messages, `CONTEXT`, `where` and SQL fragments never leak: only the
kernel's sanitized `DETAIL` JSON is decoded, and the original exception stays
on `__cause__` for host logging.

## Layouts

The client adapts to whatever `capabilities()` reports:

- `revision_chain: "full"` — revisions, savepoints and `undo_to` are
  available.
- `revision_chain: "current_only"` — `read_revision`, `undo`, `savepoint` and
  `undo_to` return structured `unsupported`; writes reject a CAS base.

`layout_mode` is `managed` or `bound`; the client never inspects or writes
host business tables. All by-id kernel results are checked for workspace
ownership before they are returned.

## License

MIT OR Apache-2.0.
