# HoltFS Node.js SDK

Promise-based Node.js facade for HoltFS with a private Node-API addon and an optional async `just-bash` filesystem adapter.

## Supported platform

The first release supports Node.js 20.18.1 or newer on Linux x86-64 with glibc 2.30 or newer. The pinned Zig/cargo-zigbuild release toolchain fixes that ABI floor. The npm package contains its native addon and never downloads an executable at install or runtime.

The release workflow emits an installable `.tgz`; it does not claim a public npm publication until
that channel is configured. Install a downloaded artifact with `npm install ./holtfs-sdk-<version>.tgz`.

## Quickstart

`migrate: true` is suitable for this isolated SQLite example. In production, run `holtfs migrate` separately with a migration role, then give the application role access only to the HoltFS-owned schema.

```js
const { Client, HoltFsError } = require("@holtfs/sdk");

async function main() {
  const client = await Client.open(
    {
      database: { url: "sqlite:///tmp/holtfs.db?mode=rwc" },
      storage: { kind: "memory" },
      migrate: true,
    },
    "00000000-0000-0000-0000-000000000001",
    "agent:example",
  );

  try {
    await client.mkdir("/notes", true);
    await client.write("/notes/hello.txt", Buffer.from("hello\n"));
    const content = await client.read("/notes/hello.txt");
    process.stdout.write(content.data);
  } catch (error) {
    if (error instanceof HoltFsError) {
      console.error(error.code, error.message, error.hint);
    }
    throw error;
  } finally {
    await client.close();
  }
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
```

All I/O is asynchronous. Pass an `AbortSignal` as the final method argument when cancellation is required. Cancellation and concurrent `close()` wait for native work to settle before releasing the handle.

## Shell surfaces

`Client.exec(source)` runs the **Rust** restricted shell over the Node-API addon (same L2 as Go/Python; used by shared parity fixtures). `builtinCommandCatalog()` returns that Rust L2 surface's canonical catalog without opening a client or touching an adapter.

`HoltFsFileSystem` + `createRestrictedBash` is the **primary Node shell UX**: just-bash drives the session, HoltFS is the async whole-file backend. JavaScript, Python, and network commands are disabled. Path traversal above the workspace root and NUL bytes are **rejected** (`invalid_path`), not clamped. File descriptors, random/partial writes, permissions, links, and timestamps return stable `ENOSYS`.

The two surfaces are different implementations; do not assume identical output. In particular, `builtinCommandCatalog()` describes `Client.exec()` only and must not be used as a just-bash capability claim. Golden Rust↔just-bash alignment is deferred.

Memory storage is for tests. Local storage should use a dedicated root. S3-compatible credentials should be restricted to one bucket prefix; the database runtime role should have no permissions outside the HoltFS-owned schema.

See the repository [SDK and release guide](https://github.com/popipo-ai/holtfs/blob/main/docs/sdk.md) for transaction limits, migration roles,
browser upload, adopt/GC, checksums, and the complete compatibility matrix.
