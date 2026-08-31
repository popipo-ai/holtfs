# HoltFS Python SDK

Asyncio-native Python facade for HoltFS. It exposes Python dataclasses, typed dictionaries, owned `bytes`, and `HoltFsError`; the PyO3 module remains private.

## Supported platform

The first release provides one CPython stable-ABI wheel for Python 3.10–3.14 on Linux x86-64 glibc. The wheel contains its native module and performs no runtime download. A musllinux wheel is built and tested separately for Alpine consumers.

The release workflow emits manylinux/musllinux wheels and an sdist; it does not claim a public PyPI
publication until that channel is configured. Install the wheel matching the consumer libc.

## Quickstart

`migrate=True` is suitable for this isolated SQLite example. In production, run `holtfs migrate` separately with a migration role and grant the application role access only to the HoltFS-owned schema.

```python
import asyncio

from holtfs import Client, Config, DatabaseConfig, MemoryStorage


async def main() -> None:
    client = await Client.open(
        Config(
            database=DatabaseConfig(url="sqlite:///tmp/holtfs.db?mode=rwc"),
            storage=MemoryStorage(),
            migrate=True,
        ),
        "00000000-0000-0000-0000-000000000001",
        "agent:example",
    )
    async with client:
        await client.mkdir("/notes", parents=True)
        await client.write("/notes/hello.txt", b"hello\n")
        content = await client.read("/notes/hello.txt")
        print(content.data.decode("utf-8"), end="")


asyncio.run(main())
```

Task cancellation waits for the Rust future to settle before propagating `CancelledError`. `close()` is idempotent and safe under concurrent callers. Catch `HoltFsError` to inspect the stable `code`, `message`, `hint`, `path`, `constraint`, and `retryable` fields.

`builtin_command_catalog()` returns the canonical Rust L2 shell catalog without opening a client or touching a database or storage adapter. Its surface identity and fingerprint are stable discovery keys; the listed commands are statically registered, while current backend support remains dynamic.

Memory storage is intended for tests. Local storage requires a dedicated root. S3-compatible credentials should be limited to one bucket prefix; the database runtime role should have no permissions outside the HoltFS-owned schema.

See the repository [SDK and release guide](https://github.com/popipo-ai/holtfs/blob/main/docs/sdk.md) for transaction limits, migration roles,
browser upload, adopt/GC, checksums, and the complete compatibility matrix.
