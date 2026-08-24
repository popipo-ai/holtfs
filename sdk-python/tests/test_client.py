from __future__ import annotations

import asyncio
import json
import tempfile
import unittest
import uuid
from datetime import timedelta
from pathlib import Path
from typing import Any, TypedDict, cast

from holtfs import (
    Client,
    ClientClosedError,
    Config,
    DatabaseConfig,
    GcOptions,
    HoltFsError,
    Limits,
    LocalStorage,
    MemoryStorage,
    UndoOptions,
    UploadOptions,
    VerifyAdopt,
    WriteOptions,
)


class ContractFixture(TypedDict):
    version: int
    workspace_id: str
    actor: str
    directory: str
    file: str
    empty_file: str
    missing_path: str
    invalid_paths: list[str]
    content_bytes: list[int]
    mime_type: str
    shell_source: str
    not_found_code: str
    unsupported_code: str
    invalid_input_code: str
    invalid_path_code: str
    upload_path: str
    borrowed_path: str
    borrowed_key: str
    borrowed_content_bytes: list[int]
    reserved_adopt_path: str
    reserved_adopt_key: str
    orphan_key: str
    orphan_content_bytes: list[int]
    undo_path: str
    undo_content_bytes: list[int]
    undo_replacement_bytes: list[int]
    undo_reverted_count: int
    oss_storage_config: dict[str, str]


CONTRACT_FIXTURE = cast(
    ContractFixture,
    json.loads(Path(__file__).parents[2].joinpath("sdk-contract/fixture-v1.json").read_text()),
)


class ClientTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory(prefix="holtfs-python-")
        database = Path(self.temp.name, "holtfs.db").as_posix()
        self.client = await Client.open(
            Config(
                database=DatabaseConfig(url=f"sqlite://{database}?mode=rwc", pool_size=2),
                storage=MemoryStorage(),
                migrate=True,
            ),
            CONTRACT_FIXTURE["workspace_id"],
            CONTRACT_FIXTURE["actor"],
        )

    async def asyncTearDown(self) -> None:
        await self.client.close()
        self.temp.cleanup()

    async def test_complete_tree_history_staging_and_owned_bytes(self) -> None:
        self.assertEqual(CONTRACT_FIXTURE["version"], 1)
        directory = await self.client.mkdir(CONTRACT_FIXTURE["directory"], parents=True)
        self.assertEqual(directory["kind"], "directory")

        source = bytearray(CONTRACT_FIXTURE["content_bytes"])
        binary = await self.client.write(
            CONTRACT_FIXTURE["file"],
            source,
            WriteOptions(
                mime_type=CONTRACT_FIXTURE["mime_type"],
                idempotency_key="python-binary",
            ),
        )
        self.assertIsNotNone(binary["current_revision_id"])
        source[0] = 0x58
        content = await self.client.read(CONTRACT_FIXTURE["file"])
        self.assertEqual(content.data, bytes(CONTRACT_FIXTURE["content_bytes"]))

        # FFI-01: empty buffers round-trip losslessly across the bridge.
        await self.client.write(
            CONTRACT_FIXTURE["empty_file"],
            b"",
            WriteOptions(mime_type=CONTRACT_FIXTURE["mime_type"]),
        )
        empty = await self.client.read(CONTRACT_FIXTURE["empty_file"])
        self.assertEqual(empty.data, b"")
        self.assertEqual(empty.mime_type, CONTRACT_FIXTURE["mime_type"])
        parity_shell = await self.client.exec(CONTRACT_FIXTURE["shell_source"])
        self.assertEqual(parity_shell.status, 0)
        self.assertEqual(parity_shell.stdout, bytes(CONTRACT_FIXTURE["content_bytes"]))

        text = await self.client.write(
            "/notes/text.txt",
            b"alpha needle\nsecond\n",
            WriteOptions(mime_type="text/plain"),
        )
        initial_revision = text["current_revision_id"]
        self.assertIsNotNone(initial_revision)
        await self.client.edit(
            "/notes/text.txt",
            "alpha",
            "omega",
            WriteOptions(base_revision_id=initial_revision),
        )
        self.assertEqual(len(await self.client.grep("/notes", "NEEDLE", ignore_case=True)), 1)
        self.assertEqual(len(await self.client.find("/", "*.txt")), 1)
        self.assertEqual(len(await self.client.list("/notes")), 2)
        self.assertGreaterEqual(len(await self.client.log("/notes/text.txt", 20)), 2)

        await self.client.move("/notes/text.txt", "/notes/moved.txt")
        self.assertEqual(await self.client.remove("/notes/moved.txt"), 1)
        await self.client.restore("/notes/moved.txt")
        assert initial_revision is not None
        await self.client.undo("/notes/moved.txt", initial_revision)
        self.assertEqual(
            (await self.client.read("/notes/moved.txt")).data,
            b"alpha needle\nsecond\n",
        )
        with self.assertRaises(HoltFsError) as read_url:
            await self.client.read_url("/notes/moved.txt", timedelta(minutes=1))
        self.assertEqual(read_url.exception.code, CONTRACT_FIXTURE["invalid_input_code"])
        shell = await self.client.exec("cat /notes/moved.txt")
        self.assertEqual(shell.status, 0)
        self.assertEqual(shell.stdout, b"alpha needle\nsecond\n")

        staged = await self.client.stage(timedelta(minutes=1), "python-stage")
        await staged.mkdir("/staged", parents=True)
        await staged.write("/staged/file.txt", b"staged", WriteOptions(mime_type="text/plain"))
        with self.assertRaises(HoltFsError) as hidden:
            await self.client.read("/staged/file.txt")
        self.assertEqual(hidden.exception.code, "not_found")
        committed = await staged.commit()
        self.assertEqual(len(committed["operations"]), 2)
        self.assertEqual(await staged.commit(), committed)
        self.assertEqual((await self.client.read("/staged/file.txt")).data, b"staged")

        for path, content in {
            "/stage-edit.txt": b"edit before",
            "/stage-move.txt": b"move me",
            "/stage-remove.txt": b"remove me",
            "/stage-restore.txt": b"restore me",
        }.items():
            await self.client.write(path, content, WriteOptions(mime_type="text/plain"))
        await self.client.remove("/stage-restore.txt")
        mutations = await self.client.stage(timedelta(minutes=1), "python-stage-mutations")
        await mutations.edit("/stage-edit.txt", "before", "after")
        await mutations.move("/stage-move.txt", "/stage-moved.txt")
        await mutations.remove("/stage-remove.txt")
        await mutations.restore("/stage-restore.txt")
        self.assertEqual(len((await mutations.commit())["operations"]), 4)
        for path, expected in {
            "/stage-edit.txt": b"edit after",
            "/stage-moved.txt": b"move me",
            "/stage-restore.txt": b"restore me",
        }.items():
            self.assertEqual((await self.client.read(path)).data, expected)
        with self.assertRaises(HoltFsError) as removed:
            await self.client.read("/stage-remove.txt")
        self.assertEqual(removed.exception.code, CONTRACT_FIXTURE["not_found_code"])

        aborted = await self.client.stage(timedelta(minutes=1), "python-abort")
        await aborted.abort()
        self.assertEqual((await aborted.info())["status"], "aborted")

    async def test_savepoint_session_undo_report_parity(self) -> None:
        await self.client.mkdir(CONTRACT_FIXTURE["directory"], parents=True)
        await self.client.write(
            CONTRACT_FIXTURE["file"],
            bytes(CONTRACT_FIXTURE["content_bytes"]),
            WriteOptions(mime_type=CONTRACT_FIXTURE["mime_type"]),
        )

        savepoint = await self.client.savepoint()
        self.assertEqual(savepoint["workspace"], CONTRACT_FIXTURE["workspace_id"])
        self.assertTrue(savepoint["watermark"])

        await self.client.write(
            CONTRACT_FIXTURE["undo_path"],
            bytes(CONTRACT_FIXTURE["undo_content_bytes"]),
            WriteOptions(mime_type=CONTRACT_FIXTURE["mime_type"]),
        )
        await self.client.write(
            CONTRACT_FIXTURE["undo_path"],
            bytes(CONTRACT_FIXTURE["undo_replacement_bytes"]),
            WriteOptions(mime_type=CONTRACT_FIXTURE["mime_type"]),
        )

        options = UndoOptions(idempotency_key="python-undo-parity")
        report = await self.client.undo_to(savepoint, options)
        self.assertTrue(report["completed"])
        self.assertEqual(report["conflicts"], [])
        self.assertEqual(len(report["reverted"]), CONTRACT_FIXTURE["undo_reverted_count"])
        for reverted in report["reverted"]:
            self.assertTrue(reverted["source_log_id"])
            self.assertTrue(reverted["op"])
            self.assertIsNotNone(reverted["node_id"])
            compensation_key = reverted["compensation_idempotency_key"]
            self.assertIsNotNone(compensation_key)
            assert compensation_key is not None
            self.assertTrue(compensation_key.startswith("python-undo-parity:undo-comp:"))

        replayed = await self.client.undo_to(savepoint, options)
        self.assertEqual(replayed, report)

        with self.assertRaises(HoltFsError) as undone:
            await self.client.read(CONTRACT_FIXTURE["undo_path"])
        self.assertEqual(undone.exception.code, CONTRACT_FIXTURE["not_found_code"])
        self.assertEqual(
            (await self.client.read(CONTRACT_FIXTURE["file"])).data,
            bytes(CONTRACT_FIXTURE["content_bytes"]),
        )

        with self.assertRaises(HoltFsError) as invalid_policy:
            await self.client.undo_to(
                savepoint, UndoOptions(on_conflict=cast(Any, "merge"))
            )
        self.assertEqual(invalid_policy.exception.code, CONTRACT_FIXTURE["invalid_input_code"])
        with self.assertRaises(HoltFsError) as invalid_token:
            await self.client.undo_to(
                cast(Any, {"workspace": "not-a-uuid", "watermark": "x", "created_at": "y"})
            )
        self.assertEqual(invalid_token.exception.code, CONTRACT_FIXTURE["invalid_input_code"])

    async def test_structured_error_cancel_and_concurrent_close(self) -> None:
        with self.assertRaises(HoltFsError) as missing:
            await self.client.read(CONTRACT_FIXTURE["missing_path"])
        error = missing.exception
        self.assertEqual(error.code, CONTRACT_FIXTURE["not_found_code"])
        self.assertEqual(error.path, CONTRACT_FIXTURE["missing_path"])
        self.assertFalse(error.retryable)
        self.assertEqual(error.to_dict()["constraint"], error.constraint)
        for invalid_path in CONTRACT_FIXTURE["invalid_paths"]:
            with self.assertRaises(HoltFsError) as invalid:
                await self.client.mkdir(invalid_path, parents=True)
            self.assertEqual(invalid.exception.code, CONTRACT_FIXTURE["invalid_path_code"])

        task = asyncio.create_task(self.client.write("/cancelled.bin", b"x" * (16 * 1024 * 1024)))
        await asyncio.sleep(0)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        with self.assertRaises(HoltFsError) as cancelled_path:
            await self.client.stat("/cancelled.bin")
        self.assertEqual(cancelled_path.exception.code, "not_found")

        await asyncio.gather(*(self.client.close() for _ in range(8)))
        with self.assertRaises(ClientClosedError):
            await self.client.mkdir("/after-close")
        current = asyncio.current_task()
        pending = [
            task
            for task in asyncio.all_tasks()
            if task is not current and not task.done()
        ]
        self.assertEqual(pending, [])

    async def test_adopt_gc_and_unsupported_upload_contract(self) -> None:
        await self.client.close()
        storage_root = Path(self.temp.name, "objects")
        for key, content in (
            (CONTRACT_FIXTURE["borrowed_key"], CONTRACT_FIXTURE["borrowed_content_bytes"]),
            (CONTRACT_FIXTURE["orphan_key"], CONTRACT_FIXTURE["orphan_content_bytes"]),
        ):
            object_path = storage_root.joinpath(*key.split("/"))
            object_path.parent.mkdir(parents=True, exist_ok=True)
            object_path.write_bytes(bytes(content))
        database = Path(self.temp.name, "local-lifecycle.db").as_posix()
        self.client = await Client.open(
            Config(
                database=DatabaseConfig(url=f"sqlite://{database}?mode=rwc"),
                storage=LocalStorage(root=storage_root.as_posix()),
                inline_threshold=1,
                migrate=True,
            ),
            CONTRACT_FIXTURE["workspace_id"],
            CONTRACT_FIXTURE["actor"],
        )
        await self.client.mkdir(CONTRACT_FIXTURE["directory"], parents=True)

        with self.assertRaises(HoltFsError) as unsupported:
            await self.client.request_upload(
                CONTRACT_FIXTURE["upload_path"],
                UploadOptions(
                    expected_sha256=CONTRACT_FIXTURE["orphan_key"].removeprefix("content/"),
                    expected_size=len(CONTRACT_FIXTURE["orphan_content_bytes"]),
                    mime_type=CONTRACT_FIXTURE["mime_type"],
                    ttl=timedelta(minutes=1),
                ),
            )
        self.assertEqual(unsupported.exception.code, CONTRACT_FIXTURE["unsupported_code"])
        with self.assertRaises(HoltFsError) as invalid_upload:
            await self.client.finalize_upload("not-a-uuid")
        self.assertEqual(invalid_upload.exception.code, CONTRACT_FIXTURE["invalid_input_code"])
        adopted = await self.client.adopt(
            CONTRACT_FIXTURE["borrowed_path"],
            CONTRACT_FIXTURE["borrowed_key"],
            VerifyAdopt(),
            WriteOptions(mime_type=CONTRACT_FIXTURE["mime_type"]),
        )
        self.assertIsNotNone(adopted["current_revision_id"])
        self.assertEqual(
            (await self.client.read(CONTRACT_FIXTURE["borrowed_path"])).data,
            bytes(CONTRACT_FIXTURE["borrowed_content_bytes"]),
        )
        with self.assertRaises(HoltFsError) as reserved:
            await self.client.adopt(
                CONTRACT_FIXTURE["reserved_adopt_path"],
                CONTRACT_FIXTURE["reserved_adopt_key"],
                VerifyAdopt(),
            )
        self.assertEqual(reserved.exception.code, CONTRACT_FIXTURE["invalid_input_code"])

        await asyncio.sleep(0.01)
        dry_run = await self.client.gc_orphans(
            GcOptions(grace_period=timedelta(microseconds=1), batch_size=16, dry_run=True)
        )
        self.assertIn(CONTRACT_FIXTURE["orphan_key"], dry_run["would_delete_keys"])
        report = await self.client.gc_orphans(
            GcOptions(grace_period=timedelta(microseconds=1), batch_size=16)
        )
        self.assertIn(CONTRACT_FIXTURE["orphan_key"], report["deleted_keys"])
        self.assertFalse(storage_root.joinpath(*CONTRACT_FIXTURE["orphan_key"].split("/")).exists())
        self.assertEqual(
            (await self.client.read(CONTRACT_FIXTURE["borrowed_path"])).data,
            bytes(CONTRACT_FIXTURE["borrowed_content_bytes"]),
        )

    async def test_async_context_and_event_loop_progress(self) -> None:
        await self.client.close()
        database = Path(self.temp.name, "context.db").as_posix()
        context_client = await Client.open(
            Config(
                database=DatabaseConfig(url=f"sqlite://{database}?mode=rwc"),
                migrate=True,
            ),
            str(uuid.uuid4()),
            "agent:python/context",
        )
        ticks = 0
        running = True

        async def heartbeat() -> None:
            nonlocal ticks
            while running:
                ticks += 1
                await asyncio.sleep(0)

        heartbeat_task = asyncio.create_task(heartbeat())
        async with context_client:
            await context_client.write("/large.bin", b"z" * (8 * 1024 * 1024))
        running = False
        await heartbeat_task
        self.assertGreater(ticks, 0)
        with self.assertRaises(ClientClosedError):
            await context_client.stat("/large.bin")


class ConfigurationTests(unittest.IsolatedAsyncioTestCase):
    async def test_failed_open_returns_structured_error_and_settles_runtime(self) -> None:
        with tempfile.TemporaryDirectory(prefix="holtfs-python-open-failure-") as directory:
            database = Path(directory, "unprovisioned.db").as_posix()
            with self.assertRaises(HoltFsError) as failure:
                await Client.open(
                    Config(
                        database=DatabaseConfig(url=f"sqlite://{database}?mode=rwc"),
                        migrate=False,
                    ),
                    str(uuid.uuid4()),
                    "agent:python/open-failure",
                )
            self.assertEqual(failure.exception.code, "schema_missing")
            with self.assertRaises(HoltFsError) as invalid_config:
                await Client.open(
                    cast(Config, object()),
                    str(uuid.uuid4()),
                    "agent:python/invalid-config",
                )
            self.assertEqual(invalid_config.exception.constraint, "sdk_config")

    async def test_limit_rejects_whole_write_without_visibility(self) -> None:
        with tempfile.TemporaryDirectory(prefix="holtfs-python-limit-") as directory:
            database = Path(directory, "holtfs.db").as_posix()
            client = await Client.open(
                Config(
                    database=DatabaseConfig(url=f"sqlite://{database}?mode=rwc"),
                    limits=Limits(max_file_size=4),
                    migrate=True,
                ),
                str(uuid.uuid4()),
                "agent:python/limit",
            )
            try:
                with self.assertRaises(HoltFsError) as oversized:
                    await client.write("/too-large", b"12345")
                self.assertEqual(oversized.exception.code, "quota_exceeded")
                with self.assertRaises(HoltFsError) as absent:
                    await client.read("/too-large")
                self.assertEqual(absent.exception.code, "not_found")
            finally:
                await client.close()

    async def test_oss_storage_config_parity(self) -> None:
        """0015: fixture 的 oss_storage_config 经 encode_config 产出同一 FFI 形状。"""
        from holtfs.config import OssStorage, encode_config

        oss = CONTRACT_FIXTURE["oss_storage_config"]
        config = Config(
            database=DatabaseConfig(url="sqlite://oss-parity.db"),
            storage=OssStorage(
                endpoint=oss["endpoint"],
                presign_endpoint=oss["presign_endpoint"],
                bucket=oss["bucket"],
                access_key_id=oss["access_key_id"],
                access_key_secret=oss["access_key_secret"],
                security_token=oss["security_token"],
                managed_prefix=oss["managed_prefix"],
                addressing_style=oss["addressing_style"],
                presign_addressing_style=oss["presign_addressing_style"],
            ),
        )
        payload, _max_file_size = encode_config(config)
        native = json.loads(payload)
        for field, expected in (
            ("ossEndpoint", oss["endpoint"]),
            ("ossPresignEndpoint", oss["presign_endpoint"]),
            ("ossBucket", oss["bucket"]),
            ("ossAccessKeyId", oss["access_key_id"]),
            ("ossAccessKeySecret", oss["access_key_secret"]),
            ("ossSecurityToken", oss["security_token"]),
            ("ossManagedPrefix", oss["managed_prefix"]),
            ("ossAddressingStyle", oss["addressing_style"]),
            ("ossPresignAddressingStyle", oss["presign_addressing_style"]),
        ):
            self.assertEqual(native[field], expected, field)
        self.assertEqual(native["storageKind"], "oss")

        # repr 不得泄漏凭证（0012）。
        rendered = repr(config)
        for secret in (oss["access_key_secret"], oss["security_token"], oss["access_key_id"]):
            self.assertNotIn(secret, rendered)

        # 缺必填字段 → invalid_input + constraint。
        from holtfs.errors import HoltFsError

        with self.assertRaises(HoltFsError) as missing:
            encode_config(
                Config(
                    database=DatabaseConfig(url="sqlite://oss-missing.db"),
                    storage=OssStorage(
                        endpoint="",
                        bucket=oss["bucket"],
                        access_key_id=oss["access_key_id"],
                        access_key_secret=oss["access_key_secret"],
                    ),
                )
            )
        self.assertEqual(missing.exception.constraint, "oss_endpoint")

        # 非法 addressing style → invalid_input，且不回显被拒值。
        with self.assertRaises(HoltFsError) as bad_style:
            encode_config(
                Config(
                    database=DatabaseConfig(url="sqlite://oss-style.db"),
                    storage=OssStorage(
                        endpoint=oss["endpoint"],
                        bucket=oss["bucket"],
                        access_key_id=oss["access_key_id"],
                        access_key_secret=oss["access_key_secret"],
                        addressing_style="dns-magic",
                    ),
                )
            )
        self.assertEqual(bad_style.exception.constraint, "oss_addressing_style")
        self.assertNotIn("dns-magic", bad_style.exception.message)

    async def test_configuration_repr_redacts_credentials(self) -> None:
        config = Config(
            database=DatabaseConfig(url="postgres://user:database-secret@example.invalid/db"),
            migrate=False,
        )
        self.assertNotIn("database-secret", repr(config))
        self.assertNotIn(
            "database-secret",
            repr(DatabaseConfig(url="postgres://user:database-secret@example.invalid/db")),
        )


if __name__ == "__main__":
    unittest.main()
