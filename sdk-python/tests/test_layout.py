"""Layout config encoding tests (spec 0014 SDK parity, unittest style)."""

from __future__ import annotations

import json
import unittest

from holtfs.config import (
    Config,
    DatabaseConfig,
    DatabaseLayout,
    FileGraphBinding,
    MetadataColumns,
    MetadataTableBinding,
    NodeColumns,
    NodeTableBinding,
    RevisionColumns,
    RevisionTableBinding,
    encode_config,
)
from holtfs.errors import HoltFsError


def bound_layout() -> DatabaseLayout:
    return DatabaseLayout(
        mode="bound",
        file_graph=FileGraphBinding(
            nodes=NodeTableBinding(
                table="legacy.files",
                columns=NodeColumns(
                    id="id",
                    workspace_id="workspace_id",
                    parent_id="parent_file_id",
                    name="basename",
                    kind="node_kind",
                    current_revision_id="current_version_id",
                    deleted_at="deleted_at",
                    created_at="created_at",
                    modified_at="updated_at",
                ),
            ),
            revisions=RevisionTableBinding(
                table="legacy.file_versions",
                columns=RevisionColumns(
                    id="id",
                    node_id="file_id",
                    base_revision_id="base_version_id",
                    storage="storage",
                    content_text="content",
                    content_key="object_key",
                    content_hash="content_hash",
                    size_bytes="size",
                    mime_type="mime",
                    status="commit_status",
                    actor="actor",
                    created_at="created_at",
                ),
            ),
            revision_metadata=MetadataTableBinding(
                table="legacy.file_version_provenance",
                columns=MetadataColumns(
                    revision_id="revision_id",
                    integrity_status="integrity_status",
                    content_ownership="content_ownership",
                    created_at="created_at",
                ),
            ),
        ),
    )


class LayoutEncodingTests(unittest.TestCase):
    def test_layout_encodes_core_serde_shape(self) -> None:
        config = Config(
            database=DatabaseConfig(url="postgres://localhost/holtfs", layout=bound_layout())
        )
        payload, _ = encode_config(config)
        layout = json.loads(json.loads(payload)["databaseLayout"])
        self.assertEqual(layout["mode"], "bound")
        self.assertEqual(layout["contract_version"], 1)
        self.assertEqual(layout["file_graph"]["nodes"]["table"], "legacy.files")
        self.assertEqual(layout["file_graph"]["nodes"]["columns"]["name"], "basename")
        self.assertEqual(
            layout["file_graph"]["nodes"]["columns"]["parent_id"], "parent_file_id"
        )
        self.assertEqual(layout["file_graph"]["revisions"]["columns"]["node_id"], "file_id")
        self.assertEqual(
            layout["file_graph"]["revision_metadata"]["table"],
            "legacy.file_version_provenance",
        )

    def test_absent_layout_stays_managed(self) -> None:
        config = Config(database=DatabaseConfig(url="postgres://localhost/holtfs"))
        payload, _ = encode_config(config)
        self.assertIsNone(json.loads(payload)["databaseLayout"])

    def test_bound_requires_file_graph(self) -> None:
        config = Config(
            database=DatabaseConfig(
                url="postgres://localhost/holtfs", layout=DatabaseLayout(mode="bound")
            )
        )
        with self.assertRaisesRegex(HoltFsError, "file_graph"):
            encode_config(config)

    def test_managed_rejects_file_graph(self) -> None:
        config = Config(
            database=DatabaseConfig(
                url="postgres://localhost/holtfs",
                layout=DatabaseLayout(mode="managed", file_graph=bound_layout().file_graph),
            )
        )
        with self.assertRaisesRegex(HoltFsError, "must not declare file_graph"):
            encode_config(config)

    def test_column_completeness_enforced(self) -> None:
        graph = bound_layout().file_graph
        assert graph is not None
        broken_nodes = NodeTableBinding(
            table="legacy.files",
            columns=NodeColumns(
                id="id",
                workspace_id="workspace_id",
                parent_id="parent_file_id",
                name="",
                kind="node_kind",
                current_revision_id="current_version_id",
                deleted_at="deleted_at",
                created_at="created_at",
                modified_at="updated_at",
            ),
        )
        config = Config(
            database=DatabaseConfig(
                url="postgres://localhost/holtfs",
                layout=DatabaseLayout(
                    mode="bound",
                    file_graph=FileGraphBinding(
                        nodes=broken_nodes,
                        revisions=graph.revisions,
                        revision_metadata=graph.revision_metadata,
                    ),
                ),
            )
        )
        with self.assertRaisesRegex(HoltFsError, "columns.name"):
            encode_config(config)


if __name__ == "__main__":
    unittest.main()
