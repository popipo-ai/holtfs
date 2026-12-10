import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  CODE_TO_PG_SQLSTATE,
  HoltFsError,
  MemoryStorage,
  PG_SQLSTATE_TO_CODE,
  SavepointCounter,
  createOssStorage,
  createS3Storage,
  createSupabaseStorage,
  guardStorageBackend,
  mapKernelProbeError,
  mapPgError,
  runInSavepoint,
  validateActor,
  validateAdoptedObjectKey,
  validateGrepPattern,
  validateNameGlob,
  validateObjectLocator,
  validateSchemaName,
  validateUuid,
  validateWorkspacePath,
  quotePgIdent,
  drizzleExecutor,
  HoltFsPgClient,
} from "../dist/index.js";

const fixture = JSON.parse(
  readFileSync(new URL("../../sdk-contract/fixture-v1.json", import.meta.url), "utf8"),
);

function detail(fields) {
  return JSON.stringify({
    code: fields.code,
    message: fields.message,
    hint: fields.hint ?? null,
    path: fields.path ?? null,
    constraint: fields.constraint ?? null,
    retryable: fields.retryable ?? false,
  });
}

test("SQLSTATE map is a complete bijection over P0101..P0120", () => {
  assert.equal(Object.keys(PG_SQLSTATE_TO_CODE).length, 20);
  assert.equal(Object.keys(CODE_TO_PG_SQLSTATE).length, 20);
  const states = Object.keys(PG_SQLSTATE_TO_CODE).sort();
  assert.equal(states[0], "P0101");
  assert.equal(states.at(-1), "P0120");
  for (const [state, code] of Object.entries(PG_SQLSTATE_TO_CODE)) {
    assert.equal(CODE_TO_PG_SQLSTATE[code], state);
  }
});

test("mapPgError restores all 20 codes only from DETAIL", () => {
  const cases = [
    ["not_found", "/notes/missing"],
    ["already_exists", "/notes/a.md"],
    ["conflict", "/notes/a.md"],
    ["idempotency_conflict", null],
    ["unsupported", null],
    ["unsupported_syntax", null],
    ["invalid_input", null],
    ["invalid_path", "relative"],
    ["wrong_kind", "/notes"],
    ["not_empty", "/notes"],
    ["quota_exceeded", null],
    ["is_directory", "/notes"],
    ["timeout", null],
    ["backend", null],
    ["dialect_mismatch", null],
    ["schema_missing", null],
    ["schema_version_too_old", null],
    ["layout_invalid", null],
    ["layout_contract_violation", null],
    ["internal", null],
  ];
  for (const [code, path] of cases) {
    const state = CODE_TO_PG_SQLSTATE[code];
    const error = new HoltFsError({
      code,
      message: `message for ${code}`,
      hint: `hint for ${code}`,
      path,
      constraint: `constraint-${code}`,
      retryable: code === "timeout" || code === "backend",
    });
    const driver = {
      code: state,
      detail: detail(error),
      message: "RAW DRIVER MESSAGE must not leak",
      where: "WHERE secret",
      context: "CONTEXT secret",
    };
    const mapped = mapPgError("op_test", driver);
    assert.equal(mapped.code, code);
    assert.equal(mapped.message, `message for ${code}`);
    assert.equal(mapped.hint, `hint for ${code}`);
    assert.equal(mapped.path, path);
    assert.equal(mapped.constraint, `constraint-${code}`);
    const rendered = JSON.stringify(mapped.toJSON());
    assert.ok(!rendered.includes("RAW DRIVER MESSAGE"));
    assert.ok(!rendered.includes("secret"));
    assert.equal(mapped.cause, driver);
  }
});

test("mapPgError falls back safely on missing or malformed DETAIL", () => {
  for (const detailValue of [undefined, "{not json", JSON.stringify({ code: "not_found" })]) {
    const mapped = mapPgError("op_test", { code: "P0101", detail: detailValue });
    assert.equal(mapped.code, "not_found");
    assert.equal(mapped.message, "the PostgreSQL function kernel returned a malformed error detail");
  }
  const mapped = mapPgError("op_test", {
    code: "P0101",
    detail: detail({ code: "not_found", message: "path not found: /missing.md" }),
  });
  assert.equal(mapped.code, "not_found");
  assert.equal(mapped.message, "path not found: /missing.md");
});

test("mapPgError maps statement timeouts and sanitizes native errors", () => {
  const timeout = mapPgError("op", { code: "57014", message: "canceling statement" });
  assert.equal(timeout.code, "timeout");
  assert.equal(timeout.retryable, true);

  for (const state of ["42501", "08006", "40001", "XX000"]) {
    const mapped = mapPgError("op", {
      code: state,
      message: "permission denied for table host_orders",
      detail: "contains a host path /srv/app",
    });
    assert.equal(mapped.code, "backend");
    assert.equal(mapped.retryable, true);
    assert.ok(!mapped.message.includes("host_orders"));
    assert.ok(!mapped.message.includes("/srv/app"));
  }
});

test("mapKernelProbeError reports a missing kernel fail-closed", () => {
  for (const code of ["42883", "3F000", "42P01"]) {
    const mapped = mapKernelProbeError("capabilities", { code, message: "secret" });
    assert.equal(mapped.code, "schema_missing");
    assert.equal(mapped.constraint, "pg_kernel");
  }
});

test("fixture invalid paths are all rejected", () => {
  for (const input of fixture.invalid_paths) {
    assert.throws(() => validateWorkspacePath(input), (error) => {
      assert.ok(error instanceof HoltFsError);
      assert.equal(error.code, "invalid_path");
      return true;
    }, `expected rejection for ${JSON.stringify(input)}`);
  }
  for (const valid of ["/", "/notes", "/notes/payload.bin"]) {
    assert.equal(validateWorkspacePath(valid), valid);
  }
  assert.throws(() => validateWorkspacePath(`/${"a".repeat(256)}`), /segment exceeds/);
});

test("actor, schema, glob and grep validation reject degenerate input", () => {
  assert.equal(validateActor("agent:s/t"), "agent:s/t");
  assert.throws(() => validateActor(""));
  assert.throws(() => validateActor("agent\ns"));
  assert.equal(validateSchemaName("holtfs_1"), "holtfs_1");
  assert.throws(() => validateSchemaName("bad-name"));
  assert.equal(quotePgIdent("holtfs"), '"holtfs"');
  assert.throws(() => quotePgIdent('bad"name'));
  assert.equal(validateNameGlob("*.md"), "*.md");
  assert.throws(() => validateNameGlob("a/b"));
  assert.equal(validateGrepPattern("draft"), "draft");
  assert.throws(() => validateGrepPattern(""));
  assert.throws(() => validateGrepPattern("a\nb"));
});

test("adopted keys reject reserved managed prefixes and traversal", () => {
  assert.equal(validateAdoptedObjectKey("imports/legacy.pdf"), "imports/legacy.pdf");
  for (const key of [
    "content/abc",
    "staging/ws/id",
    "imports/../escape",
    "/absolute",
    "",
  ]) {
    assert.throws(() => validateAdoptedObjectKey(key), `expected ${key} to be rejected`);
  }
  assert.equal(validateObjectLocator({ kind: "managed", logicalKey: "content/x" }).kind, "managed");
});

test("MemoryStorage defends borrowed content and prefixes managed keys", async () => {
  const storage = new MemoryStorage({ managedPrefix: "pfx", presign: true });
  await storage.put({ kind: "managed", logicalKey: "content/x" }, Buffer.from("bytes"), "text/plain");
  const stored = await storage.head({ kind: "managed", logicalKey: "content/x" });
  assert.equal(stored.key, "content/x");
  assert.equal(stored.size_bytes, 5);

  storage.seedBorrowed("imports/legacy.bin", Buffer.from("legacy"));
  const borrowed = await storage.head({ kind: "borrowed", objectKey: "imports/legacy.bin" });
  assert.equal(borrowed.key, "imports/legacy.bin");
  assert.deepEqual(
    Buffer.from(await storage.get({ kind: "borrowed", objectKey: "imports/legacy.bin" })),
    Buffer.from("legacy"),
  );

  await assert.rejects(
    storage.put({ kind: "borrowed", objectKey: "imports/legacy.bin" }, Buffer.from("x"), "text/plain"),
    (error) => error.code === "unsupported" && error.constraint === "borrowed_content",
  );
  await assert.rejects(
    storage.delete({ kind: "borrowed", objectKey: "imports/legacy.bin" }),
    /borrowed/,
  );
  await assert.rejects(
    storage.copy(
      { kind: "managed", logicalKey: "content/x" },
      { kind: "borrowed", objectKey: "imports/legacy.bin" },
    ),
    /borrowed/,
  );
  await assert.rejects(
    storage.presignPut({ kind: "managed", logicalKey: "content/x" }, 60, "text/plain"),
    (error) => error.constraint === "presign_put_scope",
  );
  await assert.rejects(
    storage.presignPut({ kind: "borrowed", objectKey: "imports/legacy.bin" }, 60, "text/plain"),
    (error) => error.constraint === "presign_put_scope",
  );
  const stagingUrl = await storage.presignPut(
    { kind: "managed", logicalKey: "staging/ws/id" },
    60,
    "text/plain",
  );
  assert.match(stagingUrl, /^memory:\/\/pfx\/staging\/ws\/id/);

  storage.setObjectAgeForTest("content/x", new Date(0));
  const listed = await storage.list("content/");
  assert.equal(listed.length, 1);
  assert.equal(listed[0].key, "content/x");
  assert.equal(listed[0].last_modified.getTime(), 0);
});

test("guardStorageBackend prefixes managed locators and never borrowed ones", async () => {
  const written = [];
  const raw = {
    capabilities: () => ({ get: true, put: true, list: true, presign_get: true, presign_put: true }),
    async put(locator) {
      written.push(locator);
    },
    async get() {
      return Buffer.alloc(0);
    },
    async head(locator) {
      return { key: locator.logicalKey ?? locator.objectKey, size_bytes: 1, last_modified: new Date(0) };
    },
    async copy() {},
    async delete() {},
    async list() {
      return [];
    },
    async presignPut(locator) {
      return `presigned:${locator.kind === "managed" ? locator.logicalKey : locator.objectKey}`;
    },
  };
  const guarded = guardStorageBackend(raw, { managedPrefix: "phys" });
  await guarded.put({ kind: "managed", logicalKey: "content/a" }, Buffer.from("a"), "text/plain");
  assert.deepEqual(written[0], { kind: "managed", logicalKey: "phys/content/a" });
  const head = await guarded.head({ kind: "borrowed", objectKey: "imports/a" });
  assert.equal(head.key, "imports/a");
  const url = await guarded.presignPut(
    { kind: "managed", logicalKey: "staging/ws/id" },
    30,
    "text/plain",
  );
  assert.equal(url, "presigned:phys/staging/ws/id");
});

class FakeS3Client {
  constructor() {
    this.sent = [];
  }
  async send(command) {
    this.sent.push(command);
    if (command.op === "get") return { Body: new Uint8Array([1, 2]) };
    if (command.op === "head") return { ContentLength: 2, LastModified: new Date(0) };
    if (command.op === "list") return { Contents: [] };
    return {};
  }
}

function s3Commands() {
  return {
    putObject: (input) => ({ op: "put", input }),
    getObject: (input) => ({ op: "get", input }),
    headObject: (input) => ({ op: "head", input }),
    copyObject: (input) => ({ op: "copy", input }),
    deleteObject: (input) => ({ op: "delete", input }),
    listObjectsV2: (input) => ({ op: "list", input }),
  };
}

test("S3 adapter applies the managed prefix and refuses borrowed mutations", async () => {
  const client = new FakeS3Client();
  const storage = createS3Storage(client, {
    bucket: "bucket",
    managedPrefix: "pfx",
    commands: s3Commands(),
    presign: {
      get: async (input, ttl) => `get:${input.Key}:${ttl}`,
      put: async (input, ttl) => `put:${input.Key}:${ttl}`,
    },
  });
  await storage.put({ kind: "managed", logicalKey: "content/x" }, Buffer.from("ok"), "text/plain");
  const put = client.sent.at(-1);
  assert.equal(put.input.Key, "pfx/content/x");
  assert.equal(put.input.Bucket, "bucket");

  const head = await storage.head({ kind: "borrowed", objectKey: "imports/x" });
  assert.equal(head.key, "imports/x");
  assert.equal(client.sent.at(-1).input.Key, "imports/x");

  await assert.rejects(
    storage.delete({ kind: "borrowed", objectKey: "imports/x" }),
    (error) => error.code === "unsupported",
  );
  await assert.rejects(
    storage.presignPut({ kind: "borrowed", objectKey: "imports/x" }, 30, "text/plain"),
    (error) => error.constraint === "presign_put_scope",
  );
  assert.equal(
    await storage.presignPut({ kind: "managed", logicalKey: "staging/x" }, 30, "text/plain"),
    "put:pfx/staging/x:30",
  );
});

function fakeOssClient() {
  const calls = [];
  return {
    calls,
    async put(name, data, options) {
      calls.push({ op: "put", name, data, options });
    },
    async get(name) {
      calls.push({ op: "get", name });
      return { content: Buffer.from("oss") };
    },
    async head(name) {
      calls.push({ op: "head", name });
      return { res: { headers: { "content-length": "3", "last-modified": new Date(0).toUTCString() } } };
    },
    async copy(name, source) {
      calls.push({ op: "copy", name, source });
    },
    async delete(name) {
      calls.push({ op: "delete", name });
    },
    async list(query) {
      calls.push({ op: "list", query });
      return { objects: [] };
    },
    signatureUrl(name, options) {
      calls.push({ op: "sign", name, options });
      return `oss:${name}`;
    },
  };
}

test("OSS adapter applies the managed prefix and refuses borrowed mutations", async () => {
  const client = fakeOssClient();
  const storage = createOssStorage(client, { managedPrefix: "pfx" });
  await storage.put({ kind: "managed", logicalKey: "content/x" }, Buffer.from("oss"), "text/plain");
  assert.equal(client.calls.at(-1).name, "pfx/content/x");
  await storage.head({ kind: "borrowed", objectKey: "imports/legacy" });
  assert.equal(client.calls.at(-1).name, "imports/legacy");
  await assert.rejects(
    storage.put({ kind: "borrowed", objectKey: "imports/legacy" }, Buffer.from("x"), "text/plain"),
    (error) => error.code === "unsupported",
  );
  await assert.rejects(
    storage.presignPut({ kind: "managed", logicalKey: "content/x" }, 30, "text/plain"),
    (error) => error.constraint === "presign_put_scope",
  );
  assert.equal(
    await storage.presignPut({ kind: "managed", logicalKey: "staging/x" }, 30, "text/plain"),
    "oss:pfx/staging/x",
  );
});

function fakeSupabaseBucket() {
  const calls = [];
  return {
    calls,
    async upload(path, data, options) {
      calls.push({ op: "upload", path, data, options });
      return { error: null };
    },
    async download(path) {
      calls.push({ op: "download", path });
      return { data: new Blob([Buffer.from("supabase")]), error: null };
    },
    async list(path, options) {
      calls.push({ op: "list", path, options });
      return {
        data: path === "" ? [] : [{ name: path.split("/").at(-1), size: 8, updated_at: new Date(0).toISOString() }],
        error: null,
      };
    },
    async copy(from, to) {
      calls.push({ op: "copy", from, to });
      return { error: null };
    },
    async remove(paths) {
      calls.push({ op: "remove", paths });
      return { error: null };
    },
    async createSignedUrl(path, expires) {
      calls.push({ op: "sign-get", path, expires });
      return { data: { signedUrl: `sb-get:${path}` } };
    },
    async createSignedUploadUrl(path) {
      calls.push({ op: "sign-put", path });
      return { data: { signedUrl: `sb-put:${path}` }, error: null };
    },
  };
}

test("Supabase adapter applies the managed prefix and refuses borrowed mutations", async () => {
  const bucket = fakeSupabaseBucket();
  const storage = createSupabaseStorage(bucket, { managedPrefix: "pfx" });
  await storage.put({ kind: "managed", logicalKey: "content/x" }, Buffer.from("supabase"), "text/plain");
  assert.equal(bucket.calls.at(-1).path, "pfx/content/x");
  assert.equal(
    await storage.presignPut({ kind: "managed", logicalKey: "staging/x" }, 30, "text/plain"),
    "sb-put:pfx/staging/x",
  );
  assert.equal(
    await storage.presignGet({ kind: "borrowed", objectKey: "imports/x" }, 30),
    "sb-get:imports/x",
  );
  await assert.rejects(
    storage.delete({ kind: "borrowed", objectKey: "imports/x" }),
    (error) => error.code === "unsupported",
  );
  await assert.rejects(
    storage.copy(
      { kind: "managed", logicalKey: "content/x" },
      { kind: "borrowed", objectKey: "imports/x" },
    ),
    (error) => error.code === "unsupported",
  );
});

test("runInSavepoint wraps host transactions and recovers after errors", async () => {
  const queries = [];
  const executor = {
    hostTransaction: true,
    async query(text) {
      queries.push(text);
      if (text.includes("FAIL")) {
        const error = new Error("boom");
        error.code = "P0101";
        error.detail = detail({ code: "not_found", message: "missing" });
        throw error;
      }
      return { rows: [] };
    },
  };
  const counter = new SavepointCounter();
  await runInSavepoint(executor, counter, () => executor.query("SELECT 1"));
  assert.deepEqual(queries, ["SAVEPOINT holtfs_op_1", "SELECT 1", "RELEASE SAVEPOINT holtfs_op_1"]);

  queries.length = 0;
  await assert.rejects(
    runInSavepoint(executor, counter, () => executor.query("SELECT FAIL")),
    /boom/,
  );
  assert.deepEqual(queries, [
    "SAVEPOINT holtfs_op_2",
    "SELECT FAIL",
    "ROLLBACK TO SAVEPOINT holtfs_op_2",
    "RELEASE SAVEPOINT holtfs_op_2",
  ]);
});

test("autocommit executors add no savepoint round trips", async () => {
  const queries = [];
  const executor = {
    async query(text) {
      queries.push(text);
      return { rows: [] };
    },
  };
  await runInSavepoint(executor, new SavepointCounter(), () => executor.query("SELECT 1"));
  assert.deepEqual(queries, ["SELECT 1"]);
});

class MockExecutor {
  constructor(capabilities) {
    this.capabilities = capabilities;
    this.queries = [];
  }
  async query(text, values) {
    this.queries.push({ text, values });
    if (text.includes('"capabilities"')) {
      return { rows: [{ result: this.capabilities }] };
    }
    return { rows: [{ result: [] }] };
  }
}

test("open performs a read-only capabilities handshake and withTx adds savepoints", async () => {
  const executor = new MockExecutor({
    kernel_contract_version: 1,
    layout_mode: "managed",
    revision_chain: "full",
    kernel_version: "test",
    layout_contract_version: 1,
    layout_fingerprint: "f".repeat(64),
    schema_version: 4,
  });
  const client = await HoltFsPgClient.open({
    executor,
    workspaceId: "0198c511-4328-7a41-8ea2-cb554956d245",
    actor: "agent:test/1",
  });
  const capabilities = client.capabilities();
  assert.equal(capabilities.revision_chain, "full");
  assert.equal(capabilities.kernel_contract_version, 1);
  assert.ok(executor.queries.some((query) => query.text.includes('"capabilities"()')));
  assert.ok(!executor.queries.some((query) => /CREATE|ALTER|DROP|INSERT/i.test(query.text)));

  const txQueries = [];
  const tx = {
    async query(text) {
      txQueries.push(text);
      if (text.startsWith("SELECT")) {
        return { rows: [{ result: [] }] };
      }
      return { rows: [] };
    },
  };
  const scoped = client.withTx(tx);
  await scoped.list("/");
  assert.equal(txQueries[0], "SAVEPOINT holtfs_op_1");
  assert.equal(txQueries.at(-1), "RELEASE SAVEPOINT holtfs_op_1");
});

test("UUID validation rejects typos as invalid_input", () => {
  assert.equal(
    validateUuid("0198c511-4328-7a41-8ea2-cb554956d245"),
    "0198c511-4328-7a41-8ea2-cb554956d245",
  );
  for (const value of ["", "not-a-uuid", "0198c511-4328-7a41-8ea2", 42]) {
    assert.throws(
      () => validateUuid(value),
      (error) => error instanceof HoltFsError && error.code === "invalid_input",
      String(value),
    );
  }
});

test("drizzleExecutor binds values through a two-argument sqlRaw", async () => {
  const seen = [];
  const executor = drizzleExecutor(
    {
      async execute(query) {
        seen.push(query);
        return [{ result: 1 }];
      },
    },
    (text, values) => ({ text, values }),
  );
  const result = await executor.query("SELECT $1::text AS result", ["bound"]);
  assert.deepEqual(result.rows, [{ result: 1 }]);
  assert.deepEqual(seen[0], { text: "SELECT $1::text AS result", values: ["bound"] });
  await assert.rejects(
    drizzleExecutor({ async execute() { return []; } }, (text) => ({ text })).query(
      "SELECT $1",
      ["dropped"],
    ),
    /two-argument sqlRaw/,
  );
});

test("drizzleExecutor finds the underlying client on a transaction session", async () => {
  const queries = [];
  const executor = drizzleExecutor(
    {
      session: {
        client: {
          async query(text, values) {
            queries.push({ text, values });
            return { rows: [{ result: 2 }] };
          },
        },
      },
    },
    undefined,
    { hostTransaction: true },
  );
  const result = await executor.query("SELECT $1", [7]);
  assert.deepEqual(queries, [{ text: "SELECT $1", values: [7] }]);
  assert.deepEqual(result.rows, [{ result: 2 }]);
  assert.equal(executor.hostTransaction, true);
});

test("Supabase list recurses into folders for GC completeness", async () => {
  const calls = [];
  const bucket = {
    async upload() { return { error: null }; },
    async download() { return { data: null, error: null }; },
    async list(path) {
      calls.push(path);
      if (path === "content/") {
        return {
          data: [
            { name: "sub", id: null },
            { name: "a.bin", id: "a", size: 1, updated_at: "2026-01-01T00:00:00Z" },
          ],
          error: null,
        };
      }
      if (path === "content/sub/") {
        return {
          data: [{ name: "b.bin", id: "b", size: 2, updated_at: "2026-01-01T00:00:00Z" }],
          error: null,
        };
      }
      return { data: [], error: null };
    },
    async copy() { return { error: null }; },
    async remove() { return { error: null }; },
  };
  const storage = createSupabaseStorage(bucket);
  const objects = await storage.list("content/");
  assert.deepEqual(objects.map((object) => object.key), ["content/sub/b.bin", "content/a.bin"]);
  assert.deepEqual(calls, ["content/", "content/sub/"]);
});
