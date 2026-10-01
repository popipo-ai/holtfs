"""current_only 档位的共享 parity 场景（0022 Phase 7）：真实 PG 单表 fixture
（sdk-golang/testdata/current_only_fixture.sql 经 compose provision）+ 具 presign
能力的 storage。需要环境变量（缺省跳过——本地 sqlite 套件不承载 bound）：
HOLTFS_TEST_DATABASE_URL / HOLTFS_TEST_S3_ENDPOINT / _REGION / _BUCKET /
_ACCESS_KEY_ID / _SECRET_ACCESS_KEY。

本机复现（compose 栈以发布端口暴露给 host；VM 按需换成对应 socket）：

    docker compose -f sdk-golang/compose.contract.yaml -f <发布 5432/9000 的 override> \
        up --detach --wait postgres minio
    docker compose -f sdk-golang/compose.contract.yaml run --rm create-bucket
    docker compose -f sdk-golang/compose.contract.yaml run --rm current-only-fixture
    HOLTFS_TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1:55432/postgres \
    HOLTFS_TEST_S3_ENDPOINT=http://127.0.0.1:59000 \
    HOLTFS_TEST_S3_REGION=us-east-1 HOLTFS_TEST_S3_BUCKET=holtfs-sdk-go-contract \
    HOLTFS_TEST_S3_ACCESS_KEY_ID=minioadmin HOLTFS_TEST_S3_SECRET_ACCESS_KEY=minioadmin \
        uv run python -m unittest tests.test_current_only -v
"""

from __future__ import annotations

import hashlib
import os
import unittest
import urllib.request
import uuid
from datetime import timedelta

from holtfs import Client, HoltFsError, S3Storage, UploadOptions
from holtfs.config import (
    Config,
    CurrentOnlyFileGraphBinding,
    CurrentOnlyNodeColumns,
    CurrentOnlyNodeTableBinding,
    DatabaseConfig,
    DatabaseLayout,
)
from holtfs.types import WriteOptions

DATABASE_URL = os.environ.get("HOLTFS_TEST_DATABASE_URL", "")
S3_ENDPOINT = os.environ.get("HOLTFS_TEST_S3_ENDPOINT", "")
HAS_ENVIRONMENT = bool(DATABASE_URL and S3_ENDPOINT)


def current_only_layout() -> DatabaseLayout:
    return DatabaseLayout(
        mode="bound",
        contract_version=2,
        revision_chain="current_only",
        file_graph=CurrentOnlyFileGraphBinding(
            nodes=CurrentOnlyNodeTableBinding(
                table="legacy_co.files",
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


@unittest.skipUnless(HAS_ENVIRONMENT, "requires HOLTFS_TEST_DATABASE_URL + HOLTFS_TEST_S3_*")
class CurrentOnlyContractTests(unittest.IsolatedAsyncioTestCase):
    async def test_current_only_profile_end_to_end(self) -> None:
        runtime_url = DATABASE_URL.replace("postgres:postgres", "holtfs_runtime:holtfs-runtime")
        client = await Client.open(
            Config(
                database=DatabaseConfig(
                    url=runtime_url,
                    schema="holtfs_co",
                    pool_size=4,
                    layout=current_only_layout(),
                ),
                storage=S3Storage(
                    endpoint=S3_ENDPOINT,
                    region=os.environ["HOLTFS_TEST_S3_REGION"],
                    bucket=os.environ["HOLTFS_TEST_S3_BUCKET"],
                    access_key_id=os.environ["HOLTFS_TEST_S3_ACCESS_KEY_ID"],
                    secret_access_key=os.environ["HOLTFS_TEST_S3_SECRET_ACCESS_KEY"],
                    path_style=True,
                    prefix=f"sdk-python-current-only/{uuid.uuid4()}",
                ),
                inline_threshold=8,
                migrate=True,
            ),
            str(uuid.uuid4()),
            "agent:python/current-only-contract",
        )
        try:
            capabilities = await client.capabilities()
            self.assertEqual(capabilities["revision_chain"], "current_only")
            self.assertTrue(capabilities["presign"]["get"])
            self.assertTrue(capabilities["presign"]["put"])

            # 无 base 编辑与 shell 追加；公开 revision 字段恒为 null。
            await client.mkdir("/notes")
            written = await client.write(
                "/notes/a.txt", b"alpha\n", WriteOptions(mime_type="text/plain")
            )
            self.assertIsNone(written["current_revision_id"])
            await client.edit("/notes/a.txt", "alpha", "omega")
            appended = await client.exec("echo beta >> /notes/a.txt")
            self.assertEqual(appended.status, 0, appended.stderr)
            self.assertEqual((await client.read("/notes/a.txt")).data, b"omega\nbeta\n")

            # 降级面：显式 CAS base 与 undo/savepoint 结构化 unsupported。
            with self.assertRaises(HoltFsError) as base_rejected:
                await client.write(
                    "/notes/a.txt",
                    b"pinned",
                    WriteOptions(base_revision_id=str(uuid.uuid4())),
                )
            self.assertEqual(base_rejected.exception.code, "unsupported")
            with self.assertRaises(HoltFsError) as undo_rejected:
                await client.undo("/notes/a.txt", str(uuid.uuid4()))
            self.assertEqual(undo_rejected.exception.code, "unsupported")
            with self.assertRaises(HoltFsError) as savepoint_rejected:
                await client.savepoint()
            self.assertEqual(savepoint_rejected.exception.code, "unsupported")

            # 首次回执重放：移动+软删除后同键重放仍得首次快照；异指纹冲突。
            first = await client.write(
                "/notes/receipt.txt",
                b"first receipt",
                WriteOptions(mime_type="text/plain", idempotency_key="python-co-receipt"),
            )
            await client.move("/notes/receipt.txt", "/notes/receipt-moved.txt")
            await client.remove("/notes/receipt-moved.txt")
            replayed = await client.write(
                "/notes/receipt.txt",
                b"first receipt",
                WriteOptions(mime_type="text/plain", idempotency_key="python-co-receipt"),
            )
            self.assertEqual(replayed["id"], first["id"])
            self.assertIsNone(replayed["current_revision_id"])
            with self.assertRaises(HoltFsError) as conflict:
                await client.write(
                    "/notes/receipt.txt",
                    b"changed payload",
                    WriteOptions(mime_type="text/plain", idempotency_key="python-co-receipt"),
                )
            self.assertEqual(conflict.exception.code, "idempotency_conflict")

            # staging：写 + commit + 重放。
            session = await client.stage(timedelta(minutes=5), "python-co-stage")
            await session.write(
                "/notes/staged.txt", b"staged body", WriteOptions(mime_type="text/plain")
            )
            committed = await session.commit()
            self.assertEqual(len(committed["operations"]), 1)
            self.assertEqual(await session.commit(), committed)
            self.assertEqual((await client.read("/notes/staged.txt")).data, b"staged body")

            # upload：presign PUT + finalize + 重放（真实 S3）。
            payload = b"browser upload through current_only\n"
            ticket = await client.request_upload(
                "/notes/upload.txt",
                UploadOptions(
                    expected_sha256=hashlib.sha256(payload).hexdigest(),
                    expected_size=len(payload),
                    mime_type="text/plain",
                    ttl=timedelta(minutes=1),
                ),
            )
            request = urllib.request.Request(
                ticket["url"], data=payload, method="PUT", headers=ticket["headers"]
            )
            with urllib.request.urlopen(request) as response:
                self.assertEqual(response.status, 200)
            finalized = await client.finalize_upload(ticket["upload_id"])
            self.assertIsNone(finalized["current_revision_id"])
            replayed_finalize = await client.finalize_upload(ticket["upload_id"])
            self.assertEqual(replayed_finalize["id"], finalized["id"])
            self.assertEqual((await client.read("/notes/upload.txt")).data, payload)

            # presign GET round-trip。
            url = await client.read_url("/notes/upload.txt", timedelta(minutes=1))
            with urllib.request.urlopen(url) as response:
                self.assertEqual(response.read(), payload)
        finally:
            await client.close()


if __name__ == "__main__":
    unittest.main()
