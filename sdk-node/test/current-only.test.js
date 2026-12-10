// current_only 档位的共享 parity 场景（0022 Phase 7）：真实 PG 单表 fixture
//（sdk-golang/testdata/current_only_fixture.sql 经 compose provision）+ 具 presign
// 能力的 storage。需要环境变量（缺省跳过——本地 sqlite 套件不承载 bound）：
//   HOLTFS_TEST_DATABASE_URL / HOLTFS_TEST_S3_ENDPOINT / _REGION / _BUCKET /
//   _ACCESS_KEY_ID / _SECRET_ACCESS_KEY
// 本机复现：见仓库 Makefile 的 compose 契约栈（sdk-golang/compose.contract.yaml）。
const assert = require("node:assert/strict");
const { createHash, randomUUID } = require("node:crypto");
const test = require("node:test");

const { Client, HoltFsError, HoltFsFileSystem } = require("../dist");

const databaseUrl = process.env.HOLTFS_TEST_DATABASE_URL;
const s3Endpoint = process.env.HOLTFS_TEST_S3_ENDPOINT;
const hasEnvironment = Boolean(databaseUrl && s3Endpoint);

const currentOnlyLayout = {
  mode: "bound",
  contractVersion: 2,
  revisionChain: "current_only",
  fileGraph: {
    nodes: {
      table: "legacy_co.files",
      columns: {
        id: "id",
        workspaceId: "workspace_id",
        parentId: "parent_file_id",
        name: "basename",
        kind: "node_kind",
        currentRevisionId: "current_version_id",
        deletedAt: "deleted_at",
        createdAt: "created_at",
        modifiedAt: "updated_at",
        contentText: "content",
        contentKey: "object_key",
        contentHash: "content_hash",
        sizeBytes: "size",
        mimeType: "mime",
        actor: "actor",
        integrityStatus: "integrity_status",
        contentOwnership: "content_ownership",
      },
    },
  },
};

test(
  "current_only profile: open, capabilities, degraded writes, receipts, staging, upload",
  { skip: !hasEnvironment && "requires HOLTFS_TEST_DATABASE_URL + HOLTFS_TEST_S3_*" },
  async (t) => {
    const runtimeUrl = databaseUrl.replace("postgres:postgres", "holtfs_runtime:holtfs-runtime");
    const client = await Client.open(
      {
        database: {
          url: runtimeUrl,
          schema: "holtfs_co",
          poolSize: 4,
          layout: currentOnlyLayout,
        },
        storage: {
          kind: "s3",
          endpoint: s3Endpoint,
          region: process.env.HOLTFS_TEST_S3_REGION,
          bucket: process.env.HOLTFS_TEST_S3_BUCKET,
          accessKeyId: process.env.HOLTFS_TEST_S3_ACCESS_KEY_ID,
          secretAccessKey: process.env.HOLTFS_TEST_S3_SECRET_ACCESS_KEY,
          pathStyle: true,
          prefix: `sdk-node-current-only/${randomUUID()}`,
        },
        inlineThreshold: 8,
        migrate: true,
      },
      randomUUID(),
      "agent:node/current-only-contract",
    );
    t.after(() => client.close());

    const capabilities = await client.capabilities();
    assert.equal(capabilities.revision_chain, "current_only");
    assert.equal(capabilities.presign.get, true);
    assert.equal(capabilities.presign.put, true);

    // 无 base 编辑与 shell 追加；公开 revision 字段恒为 null。
    await client.mkdir("/notes");

    // D-impl-7: the just-bash adapter branches on capabilities().revision_chain.
    const fsAdapter = new HoltFsFileSystem(client);
    await fsAdapter.writeFile("/notes/fs-write.txt", "fs body\n");
    await fsAdapter.appendFile("/notes/fs-write.txt", "fs appended\n");
    assert.equal(await fsAdapter.readFile("/notes/fs-write.txt"), "fs body\nfs appended\n");
    await fsAdapter.appendFile("/notes/fs-created.txt", "created by append\n");
    assert.equal(await fsAdapter.readFile("/notes/fs-created.txt"), "created by append\n");
    const written = await client.write("/notes/a.txt", Buffer.from("alpha\n"), {
      mimeType: "text/plain",
    });
    assert.equal(written.current_revision_id, null);
    await client.edit("/notes/a.txt", "alpha", "omega");
    const appended = await client.exec("echo beta >> /notes/a.txt");
    assert.equal(appended.status, 0, appended.stderr);
    assert.equal((await client.read("/notes/a.txt")).data.toString(), "omega\nbeta\n");

    // 降级面：显式 CAS base 与 undo/savepoint 结构化 unsupported。
    await assert.rejects(
      client.write("/notes/a.txt", Buffer.from("pinned"), { baseRevisionId: randomUUID() }),
      (error) => error instanceof HoltFsError && error.code === "unsupported",
    );
    await assert.rejects(
      client.undo("/notes/a.txt", randomUUID()),
      (error) => error instanceof HoltFsError && error.code === "unsupported",
    );
    await assert.rejects(
      client.savepoint(),
      (error) => error instanceof HoltFsError && error.code === "unsupported",
    );

    // 首次回执重放：移动+软删除后同键重放仍得首次快照；异指纹冲突。
    const first = await client.write("/notes/receipt.txt", Buffer.from("first receipt"), {
      mimeType: "text/plain",
      idempotencyKey: "node-co-receipt",
    });
    await client.move("/notes/receipt.txt", "/notes/receipt-moved.txt");
    await client.remove("/notes/receipt-moved.txt");
    const replayed = await client.write("/notes/receipt.txt", Buffer.from("first receipt"), {
      mimeType: "text/plain",
      idempotencyKey: "node-co-receipt",
    });
    assert.equal(replayed.id, first.id);
    assert.equal(replayed.current_revision_id, null);
    await assert.rejects(
      client.write("/notes/receipt.txt", Buffer.from("changed payload"), {
        mimeType: "text/plain",
        idempotencyKey: "node-co-receipt",
      }),
      (error) => error instanceof HoltFsError && error.code === "idempotency_conflict",
    );

    // staging：写 + commit + 重放。
    const session = await client.stage(300_000, "node-co-stage");
    await session.write("/notes/staged.txt", Buffer.from("staged body"), {
      mimeType: "text/plain",
    });
    const committed = await session.commit();
    assert.equal(committed.operations.length, 1);
    assert.deepEqual(await session.commit(), committed);
    assert.equal((await client.read("/notes/staged.txt")).data.toString(), "staged body");

    // upload：presign PUT + finalize + 重放（真实 S3）。
    const payload = Buffer.from("browser upload through current_only\n");
    const ticket = await client.requestUpload("/notes/upload.txt", {
      expectedSha256: createHash("sha256").update(payload).digest("hex"),
      expectedSize: payload.length,
      mimeType: "text/plain",
      ttlMs: 60_000,
    });
    const putResponse = await fetch(ticket.url, {
      method: "PUT",
      headers: ticket.headers,
      body: payload,
    });
    assert.ok(putResponse.ok, `presigned PUT status ${putResponse.status}`);
    const finalized = await client.finalizeUpload(ticket.upload_id);
    assert.equal(finalized.current_revision_id, null);
    const replayedFinalize = await client.finalizeUpload(ticket.upload_id);
    assert.equal(replayedFinalize.id, finalized.id);
    assert.deepEqual([...(await client.read("/notes/upload.txt")).data], [...payload]);

    // presign GET round-trip。
    const url = await client.readUrl("/notes/upload.txt", 60_000);
    const getResponse = await fetch(url);
    assert.ok(getResponse.ok, `presigned GET status ${getResponse.status}`);
    assert.equal(Buffer.from(await getResponse.arrayBuffer()).toString(), payload.toString());
  },
);
