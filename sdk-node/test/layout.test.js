const assert = require("node:assert/strict");
const test = require("node:test");
const { encodeConfig } = require("../dist/config.js");

function boundLayout() {
  return {
    mode: "bound",
    fileGraph: {
      nodes: {
        table: "legacy.files",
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
        },
      },
      revisions: {
        table: "legacy.file_versions",
        columns: {
          id: "id",
          nodeId: "file_id",
          baseRevisionId: "base_version_id",
          storage: "storage",
          contentText: "content",
          contentKey: "object_key",
          contentHash: "content_hash",
          sizeBytes: "size",
          mimeType: "mime",
          status: "commit_status",
          actor: "actor",
          createdAt: "created_at",
        },
      },
      revisionMetadata: {
        table: "legacy.file_version_provenance",
        columns: {
          revisionId: "revision_id",
          integrityStatus: "integrity_status",
          contentOwnership: "content_ownership",
          createdAt: "created_at",
        },
      },
    },
  };
}

test("layout encodes into holtfs-core serde shape", () => {
  const { json } = encodeConfig({
    database: { url: "postgres://localhost/holtfs", layout: boundLayout() },
  });
  const native = JSON.parse(json);
  assert.ok(native.databaseLayout, "databaseLayout must be present");
  const layout = JSON.parse(native.databaseLayout);
  assert.equal(layout.mode, "bound");
  assert.equal(layout.contract_version, 1);
  assert.equal(layout.file_graph.nodes.table, "legacy.files");
  assert.equal(layout.file_graph.nodes.columns.name, "basename");
  assert.equal(layout.file_graph.nodes.columns.parent_id, "parent_file_id");
  assert.equal(layout.file_graph.revisions.columns.node_id, "file_id");
  assert.equal(
    layout.file_graph.revision_metadata.table,
    "legacy.file_version_provenance",
  );
});

test("absent layout stays managed without a transport field", () => {
  const { json } = encodeConfig({ database: { url: "postgres://localhost/holtfs" } });
  const native = JSON.parse(json);
  assert.equal(native.databaseLayout, null);
});

test("bound layout requires file_graph", () => {
  assert.throws(
    () =>
      encodeConfig({
        database: { url: "postgres://localhost/holtfs", layout: { mode: "bound" } },
      }),
    /file_graph/,
  );
});

test("managed layout rejects file_graph bindings", () => {
  assert.throws(
    () =>
      encodeConfig({
        database: { url: "postgres://localhost/holtfs", layout: boundLayout() && { ...boundLayout(), mode: "managed" } },
      }),
    /managed layout must not declare file_graph/,
  );
});

test("layout column completeness is enforced", () => {
  const broken = boundLayout();
  delete broken.fileGraph.nodes.columns.name;
  assert.throws(
    () => encodeConfig({ database: { url: "postgres://localhost/holtfs", layout: broken } }),
    /columns\.name/,
  );
});

function currentOnlyLayout() {
  return {
    mode: "bound",
    contractVersion: 2,
    revisionChain: "current_only",
    fileGraph: {
      nodes: {
        table: "legacy.files",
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
}

test("current_only layout encodes the single-table v2 shape", () => {
  const { json } = encodeConfig({
    database: { url: "postgres://localhost/holtfs", layout: currentOnlyLayout() },
  });
  const layout = JSON.parse(JSON.parse(json).databaseLayout);
  assert.equal(layout.mode, "bound");
  assert.equal(layout.contract_version, 2);
  assert.equal(layout.revision_chain, "current_only");
  assert.equal(layout.file_graph.nodes.table, "legacy.files");
  assert.equal(layout.file_graph.nodes.columns.content_text, "content");
  assert.equal(layout.file_graph.nodes.columns.integrity_status, "integrity_status");
  assert.equal("revisions" in layout.file_graph, false);
  assert.equal("revision_metadata" in layout.file_graph, false);
});

test("current_only requires explicit contractVersion 2", () => {
  const layout = currentOnlyLayout();
  delete layout.contractVersion;
  assert.throws(
    () => encodeConfig({ database: { url: "postgres://localhost/holtfs", layout } }),
    /contractVersion 2/,
  );
});

test("current_only rejects the three-table closure", () => {
  const layout = currentOnlyLayout();
  layout.fileGraph.revisions = boundLayout().fileGraph.revisions;
  assert.throws(
    () => encodeConfig({ database: { url: "postgres://localhost/holtfs", layout } }),
    /only the nodes table/,
  );
});

test("a nodes-only binding without revisionChain is rejected", () => {
  const layout = currentOnlyLayout();
  delete layout.revisionChain;
  assert.throws(
    () => encodeConfig({ database: { url: "postgres://localhost/holtfs", layout } }),
    /revisionChain: "current_only"/,
  );
});

test("the full nodes binding rejects content columns", () => {
  const layout = boundLayout();
  layout.fileGraph.nodes.columns.contentHash = "content_hash";
  assert.throws(
    () => encodeConfig({ database: { url: "postgres://localhost/holtfs", layout } }),
    /must not carry contentHash/,
  );
});

test("current_only requires every content column", () => {
  const layout = currentOnlyLayout();
  delete layout.fileGraph.nodes.columns.contentKey;
  assert.throws(
    () => encodeConfig({ database: { url: "postgres://localhost/holtfs", layout } }),
    /columns\.contentKey/,
  );
});
