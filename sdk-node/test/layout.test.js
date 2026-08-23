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
