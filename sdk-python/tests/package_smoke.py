"""End-to-end smoke executed against an installed wheel."""

import asyncio
import tempfile
import uuid
from pathlib import Path

from holtfs import (
    Client,
    Config,
    DatabaseConfig,
    HoltFsError,
    MemoryStorage,
    builtin_command_catalog,
)


async def main() -> None:
    catalog = builtin_command_catalog()
    if catalog["surface_id"] != "holtfs.shell.rust-l2":
        raise AssertionError("installed wheel returned the wrong command surface")
    if not catalog["fingerprint"].startswith("sha256:"):
        raise AssertionError("installed wheel returned an invalid catalog fingerprint")
    if not any(command["name"] == "help" for command in catalog["commands"]):
        raise AssertionError("installed wheel omitted the help command")

    with tempfile.TemporaryDirectory(prefix="holtfs-python-package-") as directory:
        database = Path(directory, "holtfs.db").as_posix()
        client = await Client.open(
            Config(
                database=DatabaseConfig(url=f"sqlite://{database}?mode=rwc"),
                storage=MemoryStorage(),
                migrate=True,
            ),
            str(uuid.uuid4()),
            "agent:python/package-smoke",
        )
        try:
            await client.mkdir("/notes", parents=True)
            await client.write("/notes/hello.txt", b"hello from package")
            content = await client.read("/notes/hello.txt")
            if content.data != b"hello from package":
                raise AssertionError("installed wheel returned unexpected bytes")
            try:
                await client.read("/missing")
            except HoltFsError as error:
                if error.code != "not_found":
                    raise AssertionError(f"unexpected error code: {error.code}") from error
            else:
                raise AssertionError("installed wheel did not return a structured error")
        finally:
            await client.close()


if __name__ == "__main__":
    asyncio.run(main())
