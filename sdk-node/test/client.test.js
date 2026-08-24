const assert = require("node:assert/strict");
const { randomUUID } = require("node:crypto");
const { access, mkdir, mkdtemp, rm, writeFile } = require("node:fs/promises");
const { once } = require("node:events");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const { Worker } = require("node:worker_threads");

const {
  Client,
  ClientClosedError,
  HoltFsError,
  HoltFsFileSystem,
  UnsupportedFsOperationError,
  createRestrictedBash,
} = require("../dist");
const fixture = require("../../sdk-contract/fixture-v1.json");

async function openClient(t, limits, storage) {
  const directory = await mkdtemp(path.join(os.tmpdir(), "holtfs-node-"));
  const databasePath = path.join(directory, "holtfs.db").replaceAll("\\", "/");
  const client = await Client.open(
    {
      database: { url: `sqlite://${databasePath}?mode=rwc`, poolSize: 2 },
      storage: storage ?? { kind: "memory" },
      limits,
      migrate: true,
    },
    fixture.workspace_id || randomUUID(),
    fixture.actor,
  );
  t.after(async () => {
    await client.close();
    await rm(directory, { recursive: true, force: true });
  });
  return client;
}

test("complete tree, history, staging, bytes, and lifecycle contract", async (t) => {
  const client = await openClient(t);
  assert.equal(fixture.version, 1);
  const directory = await client.mkdir(fixture.directory, true);
  assert.equal(directory.kind, "directory");

  const input = Buffer.from(fixture.content_bytes);
  const written = await client.write(fixture.file, input, {
    mimeType: fixture.mime_type,
    idempotencyKey: "node-initial",
  });
  input[0] = 0x58;
  const firstRevision = written.current_revision_id;
  assert.ok(firstRevision);
  const content = await client.read(fixture.file);
  assert.deepEqual([...content.data], fixture.content_bytes);
  content.data[0] = 0x59;
  assert.deepEqual([...(await client.read(fixture.file)).data], fixture.content_bytes);

  // FFI-01: empty buffers round-trip losslessly across the bridge.
  await client.write(fixture.empty_file, Buffer.alloc(0), { mimeType: fixture.mime_type });
  const empty = await client.read(fixture.empty_file);
  assert.equal(empty.data.length, 0);
  assert.equal(empty.mimeType, fixture.mime_type);

  const parityShell = await client.exec(fixture.shell_source);
  assert.equal(parityShell.status, 0);
  assert.deepEqual([...parityShell.stdout], fixture.content_bytes);

  await client.write("/notes/text.txt", Buffer.from("alpha needle\nsecond\n"), {
    mimeType: "text/plain",
  });
  const textStat = await client.stat("/notes/text.txt");
  const initialTextRevision = textStat.current_revision_id;
  assert.ok(initialTextRevision);
  await client.edit("/notes/text.txt", "alpha", "omega", {
    baseRevisionId: initialTextRevision,
  });
  assert.equal((await client.grep("/notes", "NEEDLE", true)).length, 1);
  assert.equal((await client.find("/", "*.txt")).length, 1);
  assert.equal((await client.list("/notes")).length, 2);
  assert.ok((await client.log("/notes/text.txt", 20)).length >= 2);

  await client.move("/notes/text.txt", "/notes/moved.txt");
  assert.equal(await client.remove("/notes/moved.txt"), 1);
  await client.restore("/notes/moved.txt");
  assert.ok((await client.log("/notes/moved.txt", 20)).length >= 4);
  await client.undo("/notes/moved.txt", initialTextRevision);
  assert.equal((await client.read("/notes/moved.txt")).data.toString(), "alpha needle\nsecond\n");
  await assert.rejects(
    client.readUrl("/notes/moved.txt", 60_000),
    (error) => error instanceof HoltFsError && error.code === fixture.invalid_input_code,
  );

  const shell = await client.exec("cat /notes/moved.txt");
  assert.equal(shell.status, 0);
  assert.equal(shell.stdout.toString(), "alpha needle\nsecond\n");

  const staged = await client.stage(60_000, "node-stage");
  await staged.mkdir("/staged", true);
  await staged.write("/staged/file.txt", Buffer.from("staged"), { mimeType: "text/plain" });
  await assert.rejects(client.read("/staged/file.txt"), (error) => error instanceof HoltFsError && error.code === "not_found");
  const committed = await staged.commit();
  assert.equal(committed.operations.length, 2);
  assert.deepEqual(await staged.commit(), committed);
  assert.equal((await client.read("/staged/file.txt")).data.toString(), "staged");

  for (const [path, content] of Object.entries({
    "/stage-edit.txt": "edit before",
    "/stage-move.txt": "move me",
    "/stage-remove.txt": "remove me",
    "/stage-restore.txt": "restore me",
  })) {
    await client.write(path, Buffer.from(content), { mimeType: "text/plain" });
  }
  await client.remove("/stage-restore.txt");
  const mutations = await client.stage(60_000, "node-stage-mutations");
  await mutations.edit("/stage-edit.txt", "before", "after");
  await mutations.move("/stage-move.txt", "/stage-moved.txt");
  await mutations.remove("/stage-remove.txt");
  await mutations.restore("/stage-restore.txt");
  assert.equal((await mutations.commit()).operations.length, 4);
  for (const [path, expected] of Object.entries({
    "/stage-edit.txt": "edit after",
    "/stage-moved.txt": "move me",
    "/stage-restore.txt": "restore me",
  })) {
    assert.equal((await client.read(path)).data.toString(), expected);
  }
  await assert.rejects(
    client.read("/stage-remove.txt"),
    (error) => error instanceof HoltFsError && error.code === fixture.not_found_code,
  );

  const aborted = await client.stage(60_000, "node-abort");
  await aborted.abort();
  assert.equal((await aborted.info()).status, "aborted");

  await Promise.all(Array.from({ length: 8 }, () => client.close()));
  await assert.rejects(client.mkdir("/after-close"), ClientClosedError);
});

test("savepoint, session undo, and report shape parity", async (t) => {
  const client = await openClient(t);
  await client.mkdir(fixture.directory, true);
  await client.write(fixture.file, Buffer.from(fixture.content_bytes), {
    mimeType: fixture.mime_type,
  });

  const savepoint = await client.savepoint();
  assert.equal(savepoint.workspace, fixture.workspace_id);
  assert.ok(savepoint.watermark);

  await client.write(fixture.undo_path, Buffer.from(fixture.undo_content_bytes), {
    mimeType: fixture.mime_type,
  });
  await client.write(fixture.undo_path, Buffer.from(fixture.undo_replacement_bytes), {
    mimeType: fixture.mime_type,
  });

  const options = { idempotencyKey: "node-undo-parity" };
  const report = await client.undoTo(savepoint, options);
  assert.equal(report.completed, true);
  assert.deepEqual(report.conflicts, []);
  assert.equal(report.reverted.length, fixture.undo_reverted_count);
  for (const reverted of report.reverted) {
    assert.ok(reverted.source_log_id);
    assert.ok(reverted.op);
    assert.ok(reverted.node_id);
    assert.ok(reverted.compensation_idempotency_key.startsWith("node-undo-parity:undo-comp:"));
  }

  const replayed = await client.undoTo(savepoint, options);
  assert.deepEqual(replayed, report);

  await assert.rejects(
    client.read(fixture.undo_path),
    (error) => error instanceof HoltFsError && error.code === fixture.not_found_code,
  );
  assert.deepEqual([...(await client.read(fixture.file)).data], fixture.content_bytes);

  await assert.rejects(
    client.undoTo(savepoint, { onConflict: "merge" }),
    (error) => error instanceof HoltFsError && error.code === fixture.invalid_input_code,
  );
  await assert.rejects(
    client.undoTo({ workspace: "not-a-uuid", watermark: "x", created_at: "y" }),
    (error) => error instanceof HoltFsError && error.code === fixture.invalid_input_code,
  );
});

test("structured errors and pre-aborted operations preserve invariants", async (t) => {
  const client = await openClient(t);
  await assert.rejects(
    client.read(fixture.missing_path),
    (error) =>
      error instanceof HoltFsError &&
      error.code === fixture.not_found_code &&
      error.path === fixture.missing_path &&
      error.retryable === false,
  );
  for (const invalidPath of fixture.invalid_paths) {
    await assert.rejects(
      client.mkdir(invalidPath, true),
      (error) => error instanceof HoltFsError && error.code === fixture.invalid_path_code,
    );
  }

  const controller = new AbortController();
  controller.abort(new Error("cancelled by test"));
  await assert.rejects(client.mkdir("/cancelled", true, controller.signal), /cancelled by test/);
  await assert.rejects(client.stat("/cancelled"), (error) => error instanceof HoltFsError && error.code === "not_found");
});

test("failed open returns a structured error and settles its native runtime", async (t) => {
  const directory = await mkdtemp(path.join(os.tmpdir(), "holtfs-node-open-failure-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const databasePath = path.join(directory, "unprovisioned.db").replaceAll("\\", "/");
  await assert.rejects(
    Client.open(
      {
        database: { url: `sqlite://${databasePath}?mode=rwc` },
        storage: { kind: "memory" },
        migrate: false,
      },
      randomUUID(),
      "agent:node/open-failure",
    ),
    (error) => error instanceof HoltFsError && error.code === "schema_missing",
  );
  await assert.rejects(
    Client.open({}, randomUUID(), "agent:node/invalid-config"),
    (error) => error instanceof HoltFsError && error.constraint === "database",
  );
});

test("mid-flight cancellation settles and native I/O does not block the event loop", async (t) => {
  const client = await openClient(t);
  let ticks = 0;
  let running = true;
  const heartbeat = () => {
    if (running) {
      ticks += 1;
      setImmediate(heartbeat);
    }
  };
  setImmediate(heartbeat);
  await client.write("/event-loop.bin", Buffer.alloc(8 * 1024 * 1024, 0x5a));
  running = false;
  await new Promise((resolve) => setImmediate(resolve));
  assert.ok(ticks > 0);

  const controller = new AbortController();
  const reason = new Error("mid-flight cancellation");
  const pending = client.write(
    "/cancelled-mid-flight.bin",
    Buffer.alloc(32 * 1024 * 1024, 0x78),
    {},
    controller.signal,
  );
  setImmediate(() => controller.abort(reason));
  await assert.rejects(pending, (error) => error === reason);
  await assert.rejects(
    client.stat("/cancelled-mid-flight.bin"),
    (error) => error instanceof HoltFsError && error.code === fixture.not_found_code,
  );
});

test("native client loads, settles, and exits in an ESM worker", async (t) => {
  const directory = await mkdtemp(path.join(os.tmpdir(), "holtfs-node-worker-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const worker = new Worker(path.join(__dirname, "worker-client.mjs"), {
    workerData: {
      databasePath: path.join(directory, "holtfs.db").replaceAll("\\", "/"),
      workspace: randomUUID(),
    },
  });
  t.after(() => worker.terminate());
  const timeout = AbortSignal.timeout(30_000);
  const exit = once(worker, "exit", { signal: timeout });
  const [outcome] = await once(worker, "message", { signal: timeout });
  assert.deepEqual(outcome, { content: "worker", closed: true });
  const [exitCode] = await exit;
  assert.equal(exitCode, 0);
});

test("just-bash adapter uses whole-file operations and rejects POSIX-only surfaces", async (t) => {
  const client = await openClient(t);
  const fs = new HoltFsFileSystem(client);
  await fs.mkdir("/shell", { recursive: true });
  await fs.writeFile("/shell/data.bin", Uint8Array.from([0x00, 0xff]));
  await fs.appendFile("/shell/data.bin", Uint8Array.from([0x41]));
  assert.deepEqual([...await fs.readFileBuffer("/shell/data.bin")], [0x00, 0xff, 0x41]);
  assert.equal((await fs.readFileBytes("/shell/data.bin")).length, 3);
  await fs.writeFile("/shell/plain.txt", "plain text");
  assert.equal(await fs.readFile("/shell/plain.txt"), "plain text");
  assert.equal(await fs.exists("/shell/plain.txt"), true);
  assert.equal(await fs.exists("/shell/absent.txt"), false);
  assert.equal((await fs.stat("/shell/data.bin")).isFile, true);
  assert.equal((await fs.lstat("/shell/data.bin")).isFile, true);
  assert.deepEqual(await fs.readdir("/shell"), ["data.bin", "plain.txt"]);
  assert.deepEqual(
    (await fs.readdirWithFileTypes("/shell")).map((entry) => entry.name),
    ["data.bin", "plain.txt"],
  );
  await fs.cp("/shell/data.bin", "/shell/copy.bin");
  await fs.mv("/shell/copy.bin", "/shell/moved.bin");
  await fs.rm("/shell/moved.bin");
  assert.equal(fs.getAllPaths().length, 0);
  assert.equal(fs.resolvePath("/shell/sub", "../plain.txt"), "/shell/plain.txt");
  assert.throws(
    () => fs.resolvePath("/", "../escape"),
    (error) => error instanceof HoltFsError && error.code === fixture.invalid_path_code,
  );
  assert.throws(
    () => fs.resolvePath("/shell", "plain\0.txt"),
    (error) =>
      error instanceof HoltFsError &&
      error.code === fixture.invalid_path_code &&
      error.constraint === "path_nul",
  );
  assert.equal(await fs.realpath("/shell/plain.txt"), "/shell/plain.txt");
  for (const operation of [
    () => fs.chmod("/shell/data.bin", 0o600),
    () => fs.symlink("/shell/data.bin", "/shell/link.bin"),
    () => fs.link("/shell/data.bin", "/shell/hard.bin"),
    () => fs.readlink("/shell/data.bin"),
    () => fs.utimes("/shell/data.bin", new Date(), new Date()),
  ]) {
    await assert.rejects(operation(), (error) => error instanceof UnsupportedFsOperationError && error.code === "ENOSYS");
  }

  const bash = createRestrictedBash(client, { cwd: "/" });
  const result = await bash.exec("printf 'hello' > /shell/text.txt; cat /shell/text.txt");
  assert.equal(result.exitCode, 0, result.stderr);
  assert.equal(result.stdout, "hello");
  for (const source of ["python3 -c 'print(1)'", "js-exec -c '1+1'", "curl https://example.com"]) {
    const prohibited = await bash.exec(source);
    assert.notEqual(prohibited.exitCode, 0, source);
  }
});

test("max file size rejects whole write without partial visibility", async (t) => {
  const client = await openClient(t, { maxFileSize: 4 });
  await assert.rejects(
    client.write("/too-large", Buffer.from("12345")),
    (error) => error instanceof HoltFsError && error.code === "quota_exceeded",
  );
  await assert.rejects(client.read("/too-large"), (error) => error instanceof HoltFsError && error.code === "not_found");
});

test("adopt, GC, and unsupported upload preserve storage ownership", async (t) => {
  const storageRoot = await mkdtemp(path.join(os.tmpdir(), "holtfs-node-storage-"));
  t.after(() => rm(storageRoot, { recursive: true, force: true }));
  for (const [key, content] of [
    [fixture.borrowed_key, fixture.borrowed_content_bytes],
    [fixture.orphan_key, fixture.orphan_content_bytes],
  ]) {
    const objectPath = path.join(storageRoot, ...key.split("/"));
    await mkdir(path.dirname(objectPath), { recursive: true });
    await writeFile(objectPath, Buffer.from(content));
  }
  const client = await openClient(t, undefined, { kind: "local", root: storageRoot });
  await client.mkdir(fixture.directory, true);

  await assert.rejects(
    client.requestUpload(fixture.upload_path, {
      expectedSha256: fixture.orphan_key.slice("content/".length),
      expectedSize: fixture.orphan_content_bytes.length,
      mimeType: fixture.mime_type,
      ttlMs: 60_000,
    }),
    (error) => error instanceof HoltFsError && error.code === fixture.unsupported_code,
  );
  await assert.rejects(
    client.finalizeUpload("not-a-uuid"),
    (error) => error instanceof HoltFsError && error.code === fixture.invalid_input_code,
  );
  const adopted = await client.adopt(
    fixture.borrowed_path,
    fixture.borrowed_key,
    { mode: "verify" },
    { mimeType: fixture.mime_type },
  );
  assert.ok(adopted.current_revision_id);
  assert.deepEqual([...(await client.read(fixture.borrowed_path)).data], fixture.borrowed_content_bytes);
  await assert.rejects(
    client.adopt(
      fixture.reserved_adopt_path,
      fixture.reserved_adopt_key,
      { mode: "declare", sha256: "a".repeat(64), sizeBytes: 1 },
    ),
    (error) => error instanceof HoltFsError && error.code === fixture.invalid_input_code,
  );

  await new Promise((resolve) => setTimeout(resolve, 5));
  const dryRun = await client.gcOrphans({ gracePeriodMs: 1, batchSize: 16, dryRun: true });
  assert.ok(dryRun.would_delete_keys.includes(fixture.orphan_key));
  const report = await client.gcOrphans({ gracePeriodMs: 1, batchSize: 16 });
  assert.ok(report.deleted_keys.includes(fixture.orphan_key));
  await assert.rejects(access(path.join(storageRoot, ...fixture.orphan_key.split("/"))), { code: "ENOENT" });
  assert.deepEqual([...(await client.read(fixture.borrowed_path)).data], fixture.borrowed_content_bytes);
});

test("oss storage config parity (0015)", async (t) => {
  const oss = fixture.oss_storage_config;
  // Full-shape config opens a client: backend construction performs no network I/O.
  const client = await openClient(t, undefined, {
    kind: "oss",
    endpoint: oss.endpoint,
    presignEndpoint: oss.presign_endpoint,
    bucket: oss.bucket,
    accessKeyId: oss.access_key_id,
    accessKeySecret: oss.access_key_secret,
    securityToken: oss.security_token,
    managedPrefix: oss.managed_prefix,
    addressingStyle: oss.addressing_style,
    presignAddressingStyle: oss.presign_addressing_style,
  });
  await client.close();

  // Missing a required field fails at the boundary with the stable constraint.
  await assert.rejects(
    Client.open(
      {
        database: { url: "sqlite://oss-missing.db" },
        storage: { kind: "oss", bucket: oss.bucket, accessKeyId: oss.access_key_id, accessKeySecret: oss.access_key_secret },
      },
      fixture.workspace_id,
      "agent:node/oss-missing",
    ),
    (error) => error instanceof HoltFsError && error.constraint === "oss_endpoint",
  );

  // Unknown addressing styles are rejected without echoing the rejected value.
  await assert.rejects(
    Client.open(
      {
        database: { url: "sqlite://oss-style.db" },
        storage: {
          kind: "oss",
          endpoint: oss.endpoint,
          bucket: oss.bucket,
          accessKeyId: oss.access_key_id,
          accessKeySecret: oss.access_key_secret,
          addressingStyle: "dns-magic",
        },
      },
      fixture.workspace_id,
      "agent:node/oss-style",
    ),
    (error) =>
      error instanceof HoltFsError &&
      error.constraint === "oss_addressing_style" &&
      !error.message.includes("dns-magic"),
  );

  // A native-side failure must not render the credentials (0012 redaction).
  await assert.rejects(
    Client.open(
      {
        database: { url: "sqlite://oss-redaction.db" },
        storage: {
          kind: "oss",
          endpoint: oss.endpoint,
          bucket: oss.bucket,
          accessKeyId: oss.access_key_id,
          accessKeySecret: oss.access_key_secret,
          managedPrefix: "/absolute",
        },
      },
      fixture.workspace_id,
      "agent:node/oss-redaction",
    ),
    (error) =>
      error instanceof HoltFsError &&
      !error.message.includes(oss.access_key_secret) &&
      !error.message.includes(oss.access_key_id),
  );
});
