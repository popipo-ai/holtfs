// Offline regression for D-impl-7: `HoltFsFileSystem.appendFile` must branch on
// capabilities().revision_chain instead of treating `current_revision_id == null`
// as a CAS `conflict`. No native addon is required: the stub Client implements
// only the methods the just-bash adapter calls.
const assert = require("node:assert/strict");
const test = require("node:test");

const { HoltFsError } = require("../dist/errors.js");
const { HoltFsFileSystem } = require("../dist/just-bash-fs.js");

function notFound(path) {
  return new HoltFsError({
    code: "not_found",
    message: `path not found: ${path}`,
    hint: "list the parent",
    path,
    constraint: null,
    retryable: false,
  });
}

class StubClient {
  constructor(options) {
    this.files = new Map(options.files ?? []);
    this.revisionChain = options.revisionChain;
    this.currentRevisionId = options.currentRevisionId ?? null;
    this.writes = [];
    this.readCalls = 0;
    this.statCalls = 0;
  }

  async capabilities() {
    return {
      revision_chain: this.revisionChain,
      presign: { get: false, put: false },
    };
  }

  async read(path) {
    this.readCalls += 1;
    const data = this.files.get(path);
    if (data === undefined) throw notFound(path);
    return { data: Buffer.from(data), mimeType: "text/plain", inline: true };
  }

  async stat(path) {
    this.statCalls += 1;
    if (!this.files.has(path)) throw notFound(path);
    return { current_revision_id: this.currentRevisionId };
  }

  async write(path, data, options) {
    this.writes.push({ path, data: Buffer.from(data), options });
    this.files.set(path, Buffer.from(data));
    return { id: "node", current_revision_id: "rev-next" };
  }
}

test("current_only append reads current content and writes without a CAS base", async () => {
  const client = new StubClient({
    revisionChain: "current_only",
    files: [["/notes/a.txt", Buffer.from("alpha\n")]],
  });
  const fs = new HoltFsFileSystem(client);
  await fs.appendFile("/notes/a.txt", "beta\n");

  assert.equal(client.statCalls, 0, "current_only must not consult a revision id");
  assert.equal(client.writes.length, 1);
  assert.equal(client.writes[0].path, "/notes/a.txt");
  assert.equal(client.writes[0].data.toString(), "alpha\nbeta\n");
  assert.equal(client.writes[0].options?.baseRevisionId, undefined);
  assert.equal(client.writes[0].options.mimeType, "text/plain");
});

test("current_only append creates a missing file from the suffix", async () => {
  const client = new StubClient({ revisionChain: "current_only" });
  const fs = new HoltFsFileSystem(client);
  await fs.appendFile("/notes/new.txt", "first\n");

  assert.equal(client.writes.length, 1);
  assert.equal(client.writes[0].data.toString(), "first\n");
  assert.equal(client.writes[0].options?.baseRevisionId, undefined);
});

test("full append keeps the CAS base and stat probe", async () => {
  const client = new StubClient({
    revisionChain: "full",
    currentRevisionId: "rev-1",
    files: [["/notes/a.txt", Buffer.from("alpha\n")]],
  });
  const fs = new HoltFsFileSystem(client);
  await fs.appendFile("/notes/a.txt", "beta\n");

  assert.equal(client.statCalls, 1);
  assert.equal(client.writes.length, 1);
  assert.equal(client.writes[0].options?.baseRevisionId, "rev-1");
  assert.equal(client.writes[0].data.toString(), "alpha\nbeta\n");
});

test("full append reports conflict when the target has no committed revision", async () => {
  const client = new StubClient({
    revisionChain: "full",
    currentRevisionId: null,
    files: [["/notes/a.txt", Buffer.from("alpha\n")]],
  });
  const fs = new HoltFsFileSystem(client);
  await assert.rejects(
    fs.appendFile("/notes/a.txt", "beta\n"),
    (error) => error instanceof HoltFsError && error.code === "conflict",
  );
  assert.equal(client.writes.length, 0);
});

test("writeFile and readFile round-trip through the stub", async () => {
  const client = new StubClient({ revisionChain: "current_only" });
  const fs = new HoltFsFileSystem(client);
  await fs.writeFile("/notes/a.txt", "hello");
  assert.equal(await fs.readFile("/notes/a.txt"), "hello");
  assert.equal(client.writes[0].options?.baseRevisionId, undefined);
});
