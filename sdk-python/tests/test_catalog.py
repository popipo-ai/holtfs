"""Command discovery does not require a workspace or client lifecycle."""

import json
import unittest
from pathlib import Path

from holtfs import builtin_command_catalog


class CatalogTests(unittest.TestCase):
    def test_builtin_command_catalog(self) -> None:
        catalog = builtin_command_catalog()
        self.assertEqual(catalog["schema_version"], 1)
        self.assertEqual(catalog["surface_id"], "holtfs.shell.rust-l2")
        self.assertEqual(len(catalog["commands"]), 19)
        self.assertTrue(any(command["name"] == "help" for command in catalog["commands"]))
        fixture = (
            Path(__file__)
            .parents[2]
            .joinpath("sdk-contract/command-catalog-v1.json")
            .read_text(encoding="utf-8")
            .rstrip("\n")
        )
        self.assertEqual(
            json.dumps(catalog, ensure_ascii=False, separators=(",", ":")), fixture
        )
