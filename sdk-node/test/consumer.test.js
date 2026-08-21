const assert = require("node:assert/strict");
const test = require("node:test");

test("CommonJS and ESM consumers observe the same public surface", async () => {
  const commonjs = require("../dist");
  const esm = await import("../dist/index.js");
  assert.equal(typeof commonjs.Client.open, "function");
  assert.equal(esm.Client, commonjs.Client);
  assert.equal(esm.HoltFsFileSystem, commonjs.HoltFsFileSystem);
});
