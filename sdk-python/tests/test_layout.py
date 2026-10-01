"""Layout config encoding tests (spec 0014 SDK parity, unittest style)."""

from __future__ import annotations

import json
import unittest

from holtfs.config import (
    Config,
    CurrentOnlyFileGraphBinding,
    CurrentOnlyNodeColumns,
    CurrentOnlyNodeTableBinding,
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
        assert isinstance(graph, FileGraphBinding)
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


def current_only_layout() -> DatabaseLayout:
    return DatabaseLayout(
        mode="bound",
        contract_version=2,
        revision_chain="current_only",
        file_graph=CurrentOnlyFileGraphBinding(
            nodes=CurrentOnlyNodeTableBinding(
                table="legacy.files",
                columns=CurrentOnlyNodeColumns(
                    id="id",
                    workspace_id="workspace_id",
                    parent_id="parent_file_id",
                    name="basename",
                    kind="node_kind",
                    current_revision_id="current_version_id",
                    deleted_at="deleted_at",
                    created_at="created_at",
                    modified_at="updated_at",
                    content_text="content",
                    content_key="object_key",
                    content_hash="content_hash",
                    size_bytes="size",
                    mime_type="mime",
                    actor="actor",
                    integrity_status="integrity_status",
                    content_ownership="content_ownership",
                ),
            ),
        ),
    )


class CurrentOnlyLayoutEncodingTests(unittest.TestCase):
    """schema/0005 §1：current_only 单表 + 显式 v2 的编码与校验（0022 Phase 7）。"""

    def test_current_only_encodes_the_single_table_v2_shape(self) -> None:
        config = Config(
            database=DatabaseConfig(
                url="postgres://localhost/holtfs", layout=current_only_layout()
            )
        )
        payload, _ = encode_config(config)
        layout = json.loads(json.loads(payload)["databaseLayout"])
        self.assertEqual(layout["mode"], "bound")
        self.assertEqual(layout["contract_version"], 2)
        self.assertEqual(layout["revision_chain"], "current_only")
        nodes = layout["file_graph"]["nodes"]
        self.assertEqual(nodes["table"], "legacy.files")
        self.assertEqual(nodes["columns"]["content_text"], "content")
        self.assertEqual(nodes["columns"]["integrity_status"], "integrity_status")
        self.assertNotIn("revisions", layout["file_graph"])
        self.assertNotIn("revision_metadata", layout["file_graph"])

    def test_current_only_requires_explicit_version_2(self) -> None:
        layout = current_only_layout()
        layout = DatabaseLayout(
            mode=layout.mode,
            contract_version=1,
            revision_chain=layout.revision_chain,
            file_graph=layout.file_graph,
        )
        config = Config(
            database=DatabaseConfig(url="postgres://localhost/holtfs", layout=layout)
        )
        with self.assertRaisesRegex(HoltFsError, "contract_version 2"):
            encode_config(config)

    def test_current_only_rejects_the_full_closure(self) -> None:
        layout = current_only_layout()
        full_graph = bound_layout().file_graph
        mismatched = DatabaseLayout(
            mode=layout.mode,
            contract_version=layout.contract_version,
            revision_chain=layout.revision_chain,
            file_graph=full_graph,
        )
        config = Config(
            database=DatabaseConfig(url="postgres://localhost/holtfs", layout=mismatched)
        )
        with self.assertRaisesRegex(HoltFsError, "only the nodes table"):
            encode_config(config)

    def test_full_rejects_a_nodes_only_binding(self) -> None:
        layout = current_only_layout()
        mismatched = DatabaseLayout(
            mode=layout.mode,
            contract_version=1,
            revision_chain="full",
            file_graph=layout.file_graph,
        )
        config = Config(
            database=DatabaseConfig(url="postgres://localhost/holtfs", layout=mismatched)
        )
        with self.assertRaisesRegex(HoltFsError, 'revision_chain "current_only"'):
            encode_config(config)

    def test_current_only_requires_every_content_column(self) -> None:
        graph = current_only_layout().file_graph
        assert isinstance(graph, CurrentOnlyFileGraphBinding)
        broken = CurrentOnlyNodeTableBinding(
            table="legacy.files",
            columns=CurrentOnlyNodeColumns(
                id="id",
                workspace_id="workspace_id",
                parent_id="parent_file_id",
                name="basename",
                kind="node_kind",
                current_revision_id="current_version_id",
                deleted_at="deleted_at",
                created_at="created_at",
                modified_at="updated_at",
                content_text="content",
                content_key="",
                content_hash="content_hash",
                size_bytes="size",
                mime_type="mime",
                actor="actor",
                integrity_status="integrity_status",
                content_ownership="content_ownership",
            ),
        )
        config = Config(
            database=DatabaseConfig(
                url="postgres://localhost/holtfs",
                layout=DatabaseLayout(
                    mode="bound",
                    contract_version=2,
                    revision_chain="current_only",
                    file_graph=CurrentOnlyFileGraphBinding(nodes=broken),
                ),
            )
        )
        with self.assertRaisesRegex(HoltFsError, "columns.content_key"):
            encode_config(config)


if __name__ == "__main__":
    unittest.main()
