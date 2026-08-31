"use strict";

const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const fs = require("node:fs/promises");
const os = require("node:os");
const path = require("node:path");
const { Client, HoltFsError, builtinCommandCatalog } = require("@holtfs/sdk");

async function main() {
  const imported = await import("@holtfs/sdk");
  assert.equal(imported.Client, Client);
  assert.equal(imported.HoltFsError, HoltFsError);
  assert.equal(imported.builtinCommandCatalog, builtinCommandCatalog);
  const catalog = builtinCommandCatalog();
  assert.equal(catalog.surface_id, "holtfs.shell.rust-l2");
  assert.match(catalog.fingerprint, /^sha256:[0-9a-f]{64}$/);
  assert.equal(catalog.commands.some((command) => command.name === "help"), true);
  const directory = await fs.mkdtemp(path.join(os.tmpdir(), "holtfs-node-package-"));
  const database = path.join(directory, "holtfs.db");
  const client = await Client.open(
    {
      database: { url: `sqlite://${database}?mode=rwc` },
      storage: { kind: "memory" },
      migrate: true,
    },
    crypto.randomUUID(),
    "agent:node/package-smoke",
  );
  try {
    await client.mkdir("/notes", true);
    await client.write("/notes/hello.txt", Buffer.from("hello from package"));
    const content = await client.read("/notes/hello.txt");
    assert.equal(content.data.toString("utf8"), "hello from package");
    await assert.rejects(
      client.read("/missing"),
      (error) => error instanceof HoltFsError && error.code === "not_found",
    );
  } finally {
    await client.close();
    await fs.rm(directory, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
