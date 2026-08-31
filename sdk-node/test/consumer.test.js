const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");

const commandCatalogFixture = fs
  .readFileSync(path.join(__dirname, "../../sdk-contract/command-catalog-v1.json"), "utf8")
  .trimEnd();

test("CommonJS and ESM consumers observe the same public surface", async () => {
  const commonjs = require("../dist");
  const esm = await import("../dist/index.js");
  assert.equal(typeof commonjs.Client.open, "function");
  assert.equal(typeof commonjs.builtinCommandCatalog, "function");
  assert.equal(esm.Client, commonjs.Client);
  assert.equal(esm.builtinCommandCatalog, commonjs.builtinCommandCatalog);
  assert.equal(esm.HoltFsFileSystem, commonjs.HoltFsFileSystem);
});

test("command catalog is available without opening a client", () => {
  const { builtinCommandCatalog } = require("../dist");
  const catalog = builtinCommandCatalog();
  assert.equal(catalog.schema_version, 1);
  assert.equal(catalog.surface_id, "holtfs.shell.rust-l2");
  assert.equal(catalog.commands.length, 19);
  assert.equal(catalog.commands.some((command) => command.name === "help"), true);
  assert.equal(JSON.stringify(catalog), commandCatalogFixture);
});
