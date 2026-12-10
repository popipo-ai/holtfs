"""Real PostgreSQL 17 end-to-end contract for ``holtfs-pg`` (0026 Phase 1).

Provisions the three kernel arms (``managed``, ``bound-full``,
``bound-current-only``) with the repository CLI, then replays the shared
``sdk-contract/fixture-v1.json`` behavior suite, host-transaction commit /
rollback / savepoint recovery, workspace ownership gates, and an end-to-end
Agent Bash task chain -- for both the ``psycopg`` 3 and ``asyncpg`` drivers.

Local run:
    DOCKER_HOST=unix://$HOME/.colima/default/docker.sock \\
        uv run pytest tests/test_pg_e2e.py -v
Reuse an existing server with ``HOLTFS_TEST_PG_URL=postgres://...``.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
import time
import uuid
from collections.abc import AsyncGenerator, Iterator
from contextlib import asynccontextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import Any, cast

import asyncpg
import psycopg
import pytest

from holtfs_pg import (
    AdoptPolicy,
    HoltFsBash,
    HoltFsError,
    HoltFsPgClient,
    Limits,
    ManagedLocator,
    MemoryStorage,
    create_holtfs_bash_tool,
    psycopg_executor,
    rewrite_placeholders,
)

REPO = Path(__file__).resolve().parents[2]
FIXTURE: dict[str, Any] = json.loads(
    (REPO / "sdk-contract" / "fixture-v1.json").read_text(encoding="utf-8")
)
CLI = Path(os.environ.get("HOLTFS_CLI_BIN", str(REPO / "target" / "debug" / "holtfs")))
KINDS = ("managed", "bound-full", "bound-current-only")

MANAGED_LAYOUT = "    mode: managed"

FULL_LAYOUT = """    mode: bound
    contract_version: 1
    file_graph:
      nodes:
        table: {host}.workspace_files
        columns:
          id: id
          workspace_id: workspace_id
          parent_id: parent_file_id
          name: basename
          kind: node_kind
          current_revision_id: current_revision_id
          deleted_at: deleted_at
          created_at: created_at
          modified_at: updated_at
      revisions:
        table: {host}.workspace_revisions
        columns:
          id: id
          node_id: file_id
          base_revision_id: base_revision_id
          storage: storage
          content_text: content
          content_key: object_key
          content_hash: content_hash
          size_bytes: size
          mime_type: mime
          status: commit_status
          actor: actor
          created_at: created_at
      revision_metadata:
        table: {host}.workspace_revision_provenance
        columns:
          revision_id: revision_id
          integrity_status: integrity_status
          content_ownership: content_ownership
          created_at: created_at"""

CO_LAYOUT = """    mode: bound
    contract_version: 2
    revision_chain: current_only
    file_graph:
      nodes:
        table: {host}.workspace_files
        columns:
          id: id
          workspace_id: workspace_id
          parent_id: parent_file_id
          name: basename
          kind: node_kind
          current_revision_id: current_version_id
          deleted_at: deleted_at
          created_at: created_at
          modified_at: updated_at
          content_text: content
          content_key: object_key
          content_hash: content_hash
          size_bytes: size
          mime_type: mime
          actor: actor
          integrity_status: integrity_status
          content_ownership: content_ownership"""


def full_ddl(host: str) -> list[str]:
    files = f"{host}.workspace_files"
    return [
        f"CREATE SCHEMA {host}",
        f"""CREATE TABLE {files} (
      id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
      workspace_id UUID NOT NULL,
      parent_file_id UUID,
      basename TEXT NOT NULL,
      node_kind TEXT NOT NULL,
      current_revision_id UUID,
      deleted_at TIMESTAMPTZ,
      created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      CHECK (length(basename) > 0 AND length(basename) <= 255
             AND basename NOT LIKE '%/%' AND basename <> '.' AND basename <> '..'),
      CHECK (node_kind IN ('file','directory')),
      FOREIGN KEY (parent_file_id) REFERENCES {files}(id) ON DELETE RESTRICT,
      asset_name TEXT,
      tenant_slug TEXT NOT NULL DEFAULT 'contract'
    )""",
        f"""ALTER TABLE {files} ADD CONSTRAINT workspace_files_name_no_control_chars
       CHECK (basename !~ '[\\x01-\\x1F\\x7F]')""",
        f"""CREATE UNIQUE INDEX workspace_files_uniq_idx ON {files}
       (workspace_id, parent_file_id, basename) NULLS NOT DISTINCT WHERE deleted_at IS NULL""",
        f"""CREATE INDEX workspace_files_children_idx ON {files}
       (workspace_id, parent_file_id) WHERE deleted_at IS NULL""",
        f"""CREATE INDEX workspace_files_ws_idx ON {files} (workspace_id) WHERE deleted_at IS NULL""",
        f"""CREATE TABLE {host}.workspace_revisions (
      id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
      file_id UUID NOT NULL,
      base_revision_id UUID,
      storage TEXT NOT NULL,
      content TEXT,
      object_key TEXT,
      content_hash TEXT NOT NULL,
      size BIGINT NOT NULL,
      mime TEXT NOT NULL,
      commit_status TEXT NOT NULL DEFAULT 'committed',
      actor TEXT,
      created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      FOREIGN KEY (file_id) REFERENCES {files}(id),
      CHECK (storage IN ('inline','external')),
      CHECK (size >= 0),
      CHECK (commit_status IN ('committed','staging','abandoned')),
      CHECK (storage = 'inline'   AND content IS NOT NULL AND object_key IS NULL
          OR storage = 'external' AND object_key IS NOT NULL)
    )""",
        f"CREATE INDEX workspace_revisions_file_idx ON {host}.workspace_revisions (file_id, created_at DESC)",
        f"""ALTER TABLE {files} ADD CONSTRAINT workspace_files_current_revision_fk
       FOREIGN KEY (current_revision_id) REFERENCES {host}.workspace_revisions(id)""",
        f"""CREATE TABLE {host}.workspace_revision_provenance (
      revision_id UUID PRIMARY KEY REFERENCES {host}.workspace_revisions(id) ON DELETE RESTRICT,
      integrity_status TEXT NOT NULL,
      content_ownership TEXT NOT NULL,
      created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      CHECK (integrity_status IN ('verified','declared')),
      CHECK (content_ownership IN ('managed','borrowed'))
    )""",
        f"CREATE INDEX workspace_provenance_integrity_idx ON {host}.workspace_revision_provenance (integrity_status)",
        f"CREATE INDEX workspace_provenance_ownership_idx ON {host}.workspace_revision_provenance (content_ownership)",
    ]


def current_only_ddl(host: str) -> list[str]:
    files = f"{host}.workspace_files"
    return [
        f"CREATE SCHEMA {host}",
        f"""CREATE TABLE {files} (
      id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
      workspace_id UUID NOT NULL,
      parent_file_id UUID,
      basename TEXT NOT NULL,
      node_kind TEXT NOT NULL,
      current_version_id UUID,
      deleted_at TIMESTAMPTZ,
      created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      content TEXT,
      object_key TEXT,
      content_hash TEXT,
      size BIGINT,
      mime TEXT,
      actor TEXT,
      integrity_status TEXT,
      content_ownership TEXT,
      asset_name TEXT,
      tenant_slug TEXT NOT NULL DEFAULT 'contract',
      CHECK (length(basename) > 0 AND length(basename) <= 255
             AND basename NOT LIKE '%/%' AND basename <> '.' AND basename <> '..'),
      CHECK (node_kind IN ('file','directory')),
      FOREIGN KEY (parent_file_id) REFERENCES {files}(id) ON DELETE RESTRICT,
      CONSTRAINT workspace_files_no_current_revision CHECK (current_version_id IS NULL),
      CONSTRAINT workspace_files_content_shape CHECK (
        (node_kind = 'directory'
          AND content IS NULL AND object_key IS NULL AND content_hash IS NULL AND size IS NULL
          AND mime IS NULL AND actor IS NULL AND integrity_status IS NULL
          AND content_ownership IS NULL)
        OR (node_kind = 'file'
          AND content_hash IS NOT NULL AND size IS NOT NULL AND mime IS NOT NULL
          AND integrity_status IS NOT NULL AND content_ownership IS NOT NULL
          AND (content IS NOT NULL) <> (object_key IS NOT NULL)
          AND size >= 0
          AND integrity_status IN ('declared','verified')
          AND content_ownership IN ('managed','borrowed')))
    )""",
        f"""ALTER TABLE {files} ADD CONSTRAINT workspace_files_name_no_control_chars
       CHECK (basename !~ '[\\x01-\\x1F\\x7F]')""",
        f"""CREATE UNIQUE INDEX workspace_files_uniq_idx ON {files}
       (workspace_id, parent_file_id, basename) NULLS NOT DISTINCT WHERE deleted_at IS NULL""",
        f"""CREATE INDEX workspace_files_children_idx ON {files}
       (workspace_id, parent_file_id) WHERE deleted_at IS NULL""",
        f"CREATE INDEX workspace_files_ws_idx ON {files} (workspace_id) WHERE deleted_at IS NULL",
    ]


def _docker(args: list[str]) -> str:
    return subprocess.run(
        ["docker", *args], check=True, capture_output=True, text=True
    ).stdout.strip()


def _wait_for_postgres(url: str, timeout_s: float = 60.0) -> bool:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            with psycopg.connect(url, connect_timeout=2) as connection:
                connection.execute("SELECT 1")
            return True
        except psycopg.Error:
            time.sleep(0.5)
    return False


def _ensure_cli() -> None:
    if CLI.exists():
        return
    subprocess.run(
        ["cargo", "build", "-q", "-p", "holtfs-cli", "--locked"],
        cwd=REPO,
        check=True,
    )


@dataclass(frozen=True, slots=True)
class Arm:
    kind: str
    schema: str
    host: str


def _provision_arm(url: str, tmp: Path, kind: str) -> Arm:
    suffix = uuid.uuid4().hex[:10]
    schema = f"holtfs_e2e_{kind.replace('-', '_')}_{suffix}"
    host = f"host_e2e_{kind.replace('-', '_')}_{suffix}"
    layout = MANAGED_LAYOUT
    admin: Any = psycopg.connect(url, autocommit=True)
    try:
        if kind == "bound-full":
            for statement in full_ddl(host):
                admin.execute(statement)
            layout = FULL_LAYOUT.format(host=host)
        elif kind == "bound-current-only":
            for statement in current_only_ddl(host):
                admin.execute(statement)
            layout = CO_LAYOUT.format(host=host)
    finally:
        admin.close()
    config = tmp / f"{kind}.yaml"
    config.write_text(
        f"""db:
  url: {url}
  schema: {schema}
  pool_size: 4
  layout:
{layout}
storage:
  backend:
    kind: memory
inline_threshold: 4096
""",
        encoding="utf-8",
    )
    subprocess.run(
        [str(CLI), "migrate", "up", "--config", str(config)],
        check=True,
        capture_output=True,
        text=True,
    )
    return Arm(kind=kind, schema=schema, host=host)


@pytest.fixture(scope="module")
def stack() -> Iterator[dict[str, Any]]:
    url = os.environ.get("HOLTFS_TEST_PG_URL")
    container: str | None = None
    if url is None:
        try:
            _docker(["version"])
        except (OSError, subprocess.CalledProcessError):
            pytest.skip("docker is not available and HOLTFS_TEST_PG_URL is unset")
        container = f"holtfs-sdkpy-e2e-{os.getpid()}-{uuid.uuid4().hex[:6]}"
        _docker(
            [
                "run",
                "--rm",
                "-d",
                "--name",
                container,
                "-e",
                "POSTGRES_PASSWORD=postgres",
                "-p",
                "127.0.0.1::5432",
                "postgres:17.6-alpine",
            ]
        )
        mapping = _docker(["port", container, "5432/tcp"])
        url = f"postgres://postgres:postgres@127.0.0.1:{mapping.rsplit(':', 1)[-1]}/postgres"
    if not _wait_for_postgres(url):
        if container is not None:
            subprocess.run(["docker", "rm", "-f", container], check=False)
        pytest.skip(f"PostgreSQL at {url} is not reachable")
    _ensure_cli()
    tmp = Path(tempfile.mkdtemp(prefix="holtfs-sdk-py-pg-"))
    try:
        with psycopg.connect(url, autocommit=True) as admin:
            admin.execute(
                """CREATE TABLE IF NOT EXISTS public.host_orders (
                id BIGSERIAL PRIMARY KEY,
                status TEXT NOT NULL,
                priority TEXT NOT NULL,
                note TEXT
            )"""
            )
            admin.execute("TRUNCATE public.host_orders")
        arms = {kind: _provision_arm(url, tmp, kind) for kind in KINDS}
        yield {"url": url, "arms": arms}
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
        if container is not None:
            subprocess.run(["docker", "rm", "-f", container], check=False)


class Harness:
    """One real driver connection or pool plus its client factory."""

    def __init__(
        self,
        driver: str,
        executor: Any,
        fetch: Any,
        fetch_val: Any,
        execute: Any,
        raw: Any,
    ) -> None:
        self.driver = driver
        self.executor = executor
        self.raw = raw
        self._fetch = fetch
        self._fetch_val = fetch_val
        self._execute = execute

    async def fetch(self, sql: str, params: Any = ()) -> list[Any]:
        return await self._fetch(sql, params)

    async def fetch_val(self, sql: str, params: Any = ()) -> Any:
        return await self._fetch_val(sql, params)

    async def execute(self, sql: str, params: Any = ()) -> None:
        await self._execute(sql, params)

    async def open_client(
        self,
        *,
        workspace_id: str,
        schema: str,
        storage: MemoryStorage,
        actor: str = "agent:sdk-py/parity",
        inline_threshold: int = 16,
        max_output_bytes: int | None = None,
    ) -> HoltFsPgClient:
        return await HoltFsPgClient.open(
            self.executor,
            workspace_id=workspace_id,
            actor=actor,
            schema=schema,
            storage=storage,
            inline_threshold=inline_threshold,
            limits=Limits(max_output_bytes=max_output_bytes or 1024 * 1024),
        )


@asynccontextmanager
async def harness(driver: str, url: str) -> AsyncGenerator[Harness]:
    if driver == "psycopg":
        connection: Any = await psycopg.AsyncConnection.connect(url, autocommit=True)

        async def fetch(sql: str, params: Any = ()) -> list[Any]:
            text, values = rewrite_placeholders(sql, list(params))
            cursor = await connection.execute(text, values or None)
            return list(await cursor.fetchall())

        async def fetch_val(sql: str, params: Any = ()) -> Any:
            text, values = rewrite_placeholders(sql, list(params))
            cursor = await connection.execute(text, values or None)
            row = await cursor.fetchone()
            return None if row is None else row[0]

        async def execute(sql: str, params: Any = ()) -> None:
            text, values = rewrite_placeholders(sql, list(params))
            await connection.execute(text, values or None)

        try:
            yield Harness(
                driver,
                psycopg_executor(connection),
                fetch,
                fetch_val,
                execute,
                connection,
            )
        finally:
            await connection.close()
        return
    pool: Any = await cast(Any, asyncpg).create_pool(url, min_size=1, max_size=4)

    async def pg_fetch(sql: str, params: Any = ()) -> list[Any]:
        return list(await pool.fetch(sql, *params))

    async def pg_fetch_val(sql: str, params: Any = ()) -> Any:
        return await pool.fetchval(sql, *params)

    async def pg_execute(sql: str, params: Any = ()) -> None:
        await pool.execute(sql, *params)

    try:
        from holtfs_pg import asyncpg_executor

        yield Harness(
            driver, asyncpg_executor(pool), pg_fetch, pg_fetch_val, pg_execute, pool
        )
    finally:
        await pool.close()


async def _expect_error(coro: Any, code: str) -> None:
    try:
        await coro
    except HoltFsError as error:
        assert error.code == code, f"expected {code}, got {error.code}: {error.message}"
        return
    raise AssertionError(f"expected HoltFsError({code})")


async def parity_suite(
    h: Harness,
    client: HoltFsPgClient,
    storage: MemoryStorage,
    kind: str,
    workspace: str,
) -> None:
    expected_chain = "current_only" if kind == "bound-current-only" else "full"
    assert client.capabilities()["revision_chain"] == expected_chain

    await client.mkdir(FIXTURE["directory"])
    payload = bytes(FIXTURE["content_bytes"])
    await client.write(FIXTURE["file"], payload, mime_type=FIXTURE["mime_type"])
    assert (await client.read(FIXTURE["file"])).data == payload
    stat = await client.stat(FIXTURE["file"])
    assert stat["size_bytes"] == len(payload)
    assert stat["mime_type"] == FIXTURE["mime_type"]

    await client.write(FIXTURE["empty_file"], b"", mime_type=FIXTURE["mime_type"])
    assert (await client.read(FIXTURE["empty_file"])).data == b""

    for invalid in FIXTURE["invalid_paths"]:
        await _expect_error(
            client.write(invalid, b"x"), FIXTURE["invalid_path_code"]
        )
    await _expect_error(client.read(FIXTURE["missing_path"]), FIXTURE["not_found_code"])

    shell = HoltFsBash(client, write_mode="direct")
    shell_result = await shell.execute(FIXTURE["shell_source"])
    assert shell_result.exit_code == 0, shell_result.stderr
    assert shell_result.stdout == payload

    storage.seed_borrowed(
        FIXTURE["borrowed_key"], bytes(FIXTURE["borrowed_content_bytes"])
    )
    adopted = await client.adopt(
        FIXTURE["borrowed_path"], FIXTURE["borrowed_key"], AdoptPolicy.verify()
    )
    assert adopted["kind"] == "file"
    assert (
        await client.stat(FIXTURE["borrowed_path"])
    )["content_ownership"] == "borrowed"
    assert (await client.read(FIXTURE["borrowed_path"])).data == bytes(
        FIXTURE["borrowed_content_bytes"]
    )
    await _expect_error(
        client.adopt(
            FIXTURE["reserved_adopt_path"],
            FIXTURE["reserved_adopt_key"],
            AdoptPolicy.declare(sha256="0" * 64, size_bytes=1),
        ),
        FIXTURE["invalid_input_code"],
    )

    orphan_key = f"content/{uuid.uuid4().hex}{uuid.uuid4().hex}"
    await storage.put(ManagedLocator(orphan_key), b"orphan", "application/octet-stream")
    # Force the object strictly into the past so a zero grace period collects it.
    from datetime import datetime, timezone

    storage.set_object_age_for_test(
        orphan_key, datetime.fromtimestamp(0, tz=timezone.utc)
    )
    report = await client.gc_orphans(grace_period_ms=0, batch_size=64)
    assert orphan_key in report.deleted_keys
    await _expect_error(storage.head(ManagedLocator(orphan_key)), "not_found")
    assert (await client.read(FIXTURE["borrowed_path"])).data == bytes(
        FIXTURE["borrowed_content_bytes"]
    )

    if kind == "bound-current-only":
        await _expect_error(
            client.write(FIXTURE["file"], b"pinned", base_revision_id=str(uuid.uuid4())),
            FIXTURE["unsupported_code"],
        )
        await _expect_error(client.savepoint(), FIXTURE["unsupported_code"])
        await _expect_error(
            client.undo(FIXTURE["file"], str(uuid.uuid4())), FIXTURE["unsupported_code"]
        )
        await _expect_error(
            client.read_revision(str(uuid.uuid4())), FIXTURE["unsupported_code"]
        )

        suffix = uuid.uuid4().hex[:8]
        receipt_path = f"/notes/receipt-{suffix}.txt"
        receipt_key = f"co-receipt-{suffix}"
        receipt = await client.write(
            receipt_path,
            b"first receipt",
            mime_type="text/plain",
            idempotency_key=receipt_key,
        )
        assert receipt["current_revision_id"] is None
        moved_path = f"/notes/receipt-moved-{suffix}.txt"
        await client.move(receipt_path, moved_path)
        await client.remove(moved_path)
        replay = await client.write(
            receipt_path,
            b"first receipt",
            mime_type="text/plain",
            idempotency_key=receipt_key,
        )
        assert replay["id"] == receipt["id"]
        await _expect_error(
            client.write(
                receipt_path,
                b"different payload",
                mime_type="text/plain",
                idempotency_key=receipt_key,
            ),
            "idempotency_conflict",
        )
        return

    suffix = uuid.uuid4().hex[:8]
    edit_path = f"/notes/edit-{suffix}.txt"
    edit_key = f"edit-{suffix}"
    await client.write(edit_path, b"alpha\nbeta\n", mime_type="text/markdown")
    first_edit = await client.edit(
        edit_path, "alpha", "omega", idempotency_key=edit_key
    )
    replay_edit = await client.edit(
        edit_path, "alpha", "omega", idempotency_key=edit_key
    )
    assert replay_edit["id"] == first_edit["id"]
    assert (await client.read(edit_path)).data == b"omega\nbeta\n"
    await _expect_error(
        client.edit(edit_path, "omega", "other", idempotency_key=edit_key),
        "idempotency_conflict",
    )

    await client.write(FIXTURE["undo_path"], bytes(FIXTURE["undo_content_bytes"]))
    savepoint = await client.savepoint()
    await client.write(
        FIXTURE["undo_path"], bytes(FIXTURE["undo_replacement_bytes"])
    )
    await client.mkdir("/undo-extra")
    undo = await client.undo_to(
        savepoint,
        on_conflict="skip",
        idempotency_key=f"parity-undo-{uuid.uuid4()}",
    )
    assert undo["completed"] is True
    assert len(undo["reverted"]) == FIXTURE["undo_reverted_count"]
    assert (await client.read(FIXTURE["undo_path"])).data == bytes(
        FIXTURE["undo_content_bytes"]
    )
    assert workspace  # exercised by the ownership gates


@pytest.mark.asyncio
@pytest.mark.parametrize("driver", ["psycopg", "asyncpg"])
async def test_fixture_parity_three_arms(stack: dict[str, Any], driver: str) -> None:
    workspace = (
        FIXTURE["workspace_id"] if driver == "psycopg" else str(uuid.uuid4())
    )
    for kind in KINDS:
        arm: Arm = stack["arms"][kind]
        async with harness(driver, stack["url"]) as h:
            storage = MemoryStorage(presign=True)
            client = await h.open_client(
                workspace_id=workspace, schema=arm.schema, storage=storage
            )
            await parity_suite(h, client, storage, kind, workspace)


async def transaction_suite(
    h: Harness,
    schema: str,
    storage: MemoryStorage,
    url: str,
    kind: str,
) -> None:
    tx_client = await h.open_client(
        workspace_id=str(uuid.uuid4()), schema=schema, storage=storage
    )
    await tx_client.mkdir("/tx")
    run = uuid.uuid4().hex[:8]

    if h.driver == "psycopg":
        connection = await psycopg.AsyncConnection.connect(url)
        try:
            # 1) ROLLBACK removes both the business row and the file write.
            await connection.execute("BEGIN")
            await connection.execute(
                "INSERT INTO public.host_orders (status, priority, note) VALUES "
                "('rollback', 'low', %s)",
                [f"{kind}-{run}-rollback"],
            )
            scoped = tx_client.with_tx(connection)
            await scoped.write("/tx/rollback.txt", b"rollback")
            await connection.rollback()
            rolled = await h.fetch_val(
                "SELECT count(*) FROM public.host_orders WHERE note = $1",
                [f"{kind}-{run}-rollback"],
            )
            assert rolled == 0
            await _expect_error(tx_client.read("/tx/rollback.txt"), "not_found")

            # 2) COMMIT makes both visible together.
            await connection.execute("BEGIN")
            await connection.execute(
                "INSERT INTO public.host_orders (status, priority, note) VALUES "
                "('commit', 'high', %s)",
                [f"{kind}-{run}-commit"],
            )
            committed_scope = tx_client.with_tx(connection)
            await committed_scope.write("/tx/commit.txt", b"commit")
            await connection.commit()
            committed = await h.fetch_val(
                "SELECT count(*) FROM public.host_orders WHERE note = $1",
                [f"{kind}-{run}-commit"],
            )
            assert committed == 1
            assert (await tx_client.read("/tx/commit.txt")).data == b"commit"

            # 3) Kernel errors roll back to the automatic SAVEPOINT.
            await connection.execute("BEGIN")
            recovering = tx_client.with_tx(connection)
            directory = await recovering.mkdir("/sp")
            assert directory["kind"] == "directory"
            await recovering.write("/sp/a.txt", b"a")
            await recovering.write("/sp/b.txt", b"b")
            await _expect_error(
                recovering.move("/sp/a.txt", "/sp/b.txt"), "already_exists"
            )
            await _expect_error(recovering.read("/sp/missing.txt"), "not_found")
            await recovering.write("/sp/ok.txt", b"after-errors")
            await connection.execute(
                "INSERT INTO public.host_orders (status, priority, note) VALUES "
                "('recovered', 'high', %s)",
                [f"{kind}-{run}-recovered"],
            )
            await connection.commit()
            assert (await tx_client.read("/sp/ok.txt")).data == b"after-errors"
            recovered = await h.fetch_val(
                "SELECT count(*) FROM public.host_orders WHERE note = $1",
                [f"{kind}-{run}-recovered"],
            )
            assert recovered == 1
        finally:
            try:
                await connection.rollback()
            except psycopg.Error:
                pass
            await connection.close()
        return

    pool: Any = h.raw
    connection: Any = await pool.acquire()
    transaction: Any = connection.transaction()
    await transaction.start()
    try:
        await connection.execute(
            "INSERT INTO public.host_orders (status, priority, note) VALUES "
            "($1, 'low', $2)",
            "rollback",
            f"{kind}-{run}-rollback",
        )
        scoped = tx_client.with_tx(connection)
        await scoped.write("/tx/rollback.txt", b"rollback")
        await transaction.rollback()
        rolled = await h.fetch_val(
            "SELECT count(*) FROM public.host_orders WHERE note = $1",
            [f"{kind}-{run}-rollback"],
        )
        assert rolled == 0
        await _expect_error(tx_client.read("/tx/rollback.txt"), "not_found")

        transaction = connection.transaction()
        await transaction.start()
        await connection.execute(
            "INSERT INTO public.host_orders (status, priority, note) VALUES "
            "($1, 'high', $2)",
            "commit",
            f"{kind}-{run}-commit",
        )
        committed_scope = tx_client.with_tx(connection)
        await committed_scope.write("/tx/commit.txt", b"commit")
        await transaction.commit()
        committed = await h.fetch_val(
            "SELECT count(*) FROM public.host_orders WHERE note = $1",
            [f"{kind}-{run}-commit"],
        )
        assert committed == 1
        assert (await tx_client.read("/tx/commit.txt")).data == b"commit"

        transaction = connection.transaction()
        await transaction.start()
        recovering = tx_client.with_tx(connection)
        directory = await recovering.mkdir("/sp")
        assert directory["kind"] == "directory"
        await recovering.write("/sp/a.txt", b"a")
        await recovering.write("/sp/b.txt", b"b")
        await _expect_error(
            recovering.move("/sp/a.txt", "/sp/b.txt"), "already_exists"
        )
        await _expect_error(recovering.read("/sp/missing.txt"), "not_found")
        await recovering.write("/sp/ok.txt", b"after-errors")
        await connection.execute(
            "INSERT INTO public.host_orders (status, priority, note) VALUES "
            "($1, 'high', $2)",
            "recovered",
            f"{kind}-{run}-recovered",
        )
        await transaction.commit()
        assert (await tx_client.read("/sp/ok.txt")).data == b"after-errors"
        recovered = await h.fetch_val(
            "SELECT count(*) FROM public.host_orders WHERE note = $1",
            [f"{kind}-{run}-recovered"],
        )
        assert recovered == 1
    finally:
        if connection.is_in_transaction():
            await transaction.rollback()
        await pool.release(connection)


@pytest.mark.asyncio
@pytest.mark.parametrize("driver", ["psycopg", "asyncpg"])
async def test_host_transactions_and_savepoint_recovery(
    stack: dict[str, Any], driver: str
) -> None:
    for kind in KINDS:
        arm: Arm = stack["arms"][kind]
        async with harness(driver, stack["url"]) as h:
            storage = MemoryStorage(presign=True)
            await transaction_suite(h, arm.schema, storage, stack["url"], kind)


@pytest.mark.asyncio
@pytest.mark.parametrize("driver", ["psycopg", "asyncpg"])
async def test_workspace_ownership_gates_revisions_and_staging(
    stack: dict[str, Any], driver: str
) -> None:
    arm: Arm = stack["arms"]["managed"]
    async with harness(driver, stack["url"]) as h:
        storage = MemoryStorage(presign=True)
        main = await h.open_client(
            workspace_id=str(uuid.uuid4()), schema=arm.schema, storage=storage
        )
        other = await h.open_client(
            workspace_id=str(uuid.uuid4()),
            schema=arm.schema,
            storage=storage,
            actor="agent:sdk-py/other-workspace",
        )
        session = await main.stage()
        await main.staging_mkdir(session.id, "/owned", True)
        await _expect_error(other.staging_info(session.id), "not_found")
        await _expect_error(other.staging_commit(session.id), "not_found")
        await _expect_error(other.staging_abort(session.id), "not_found")
        await session.abort()

        await main.mkdir("/notes", parents=True)
        node = await main.write(
            f"/notes/owner-{uuid.uuid4().hex[:8]}.txt", b"owned"
        )
        revision_id = node["current_revision_id"]
        assert revision_id is not None
        await _expect_error(other.read_revision(revision_id), "not_found")


async def agent_chain_suite(h: Harness, arm: Arm) -> None:
    storage = MemoryStorage(presign=True)
    agent = await h.open_client(
        workspace_id=str(uuid.uuid4()),
        schema=arm.schema,
        storage=storage,
        actor="agent:sdk-py/agent-chain",
    )
    status = f"agent-open-{uuid.uuid4().hex[:8]}"
    await h.execute(
        "INSERT INTO public.host_orders (status, priority, note) VALUES "
        "($1, 'priority=high', 'first'), ($1, 'priority=low', 'second'), "
        "('closed', 'priority=high', 'third')",
        [status],
    )

    async def orders_handler(ctx: Any) -> str:
        wanted = "open"
        args = list(ctx.args)
        index = 0
        while index < len(args):
            if args[index] == "--status":
                wanted = args[index + 1] if index + 1 < len(args) else wanted
                index += 2
                continue
            index += 1
        rows = await h.fetch(
            "SELECT id, status, priority, note FROM public.host_orders "
            "WHERE status = $1 ORDER BY id",
            [wanted],
        )
        return "".join(
            f"{row[0]}\t{row[1]}\t{row[2]}\t{row[3]}\n" for row in rows
        )

    bash = HoltFsBash(agent, write_mode="staging")
    bash.register_command(
        "orders",
        orders_handler,
        description="list host orders by status (business table in the same PostgreSQL database)",
    )
    tool = create_holtfs_bash_tool(bash, max_output_chars=4000)
    assert "orders: list host orders" in tool.description
    assert "Write mode: staging" in tool.description

    result = await tool.execute(f"orders --status {status} | grep priority")
    assert result.exit_code == 0, result.stderr
    assert "priority=high" in result.stdout
    assert "priority=low" in result.stdout
    assert "third" not in result.stdout

    result = await tool.execute("mkdir -p -- /reports")
    assert result.exit_code == 0, result.stderr
    result = await tool.execute("echo '# Daily report' > /reports/daily.md")
    assert result.exit_code == 0, result.stderr
    result = await tool.execute(
        "edit -- /reports/daily.md '# Daily report' '# Daily report v2'"
    )
    assert result.exit_code == 0, result.stderr
    result = await tool.execute("diff -- /reports/daily.md")
    assert "+# Daily report v2" in result.stdout

    await _expect_error(agent.read("/reports/daily.md"), "not_found")
    await bash.commit_staging()
    assert (
        await agent.read("/reports/daily.md")
    ).data == b"# Daily report v2\n"

    direct = HoltFsBash(agent, write_mode="direct")
    result = await direct.execute("savepoint")
    savepoint = json.loads(result.stdout)
    result = await direct.execute("echo oops > /reports/mistake.md")
    assert result.exit_code == 0, result.stderr
    assert (await agent.read("/reports/mistake.md")).data == b"oops\n"
    result = await direct.execute(f"undo --to '{json.dumps(savepoint)}'")
    assert result.exit_code == 0, result.stderr
    await _expect_error(agent.read("/reports/mistake.md"), "not_found")


@pytest.mark.asyncio
@pytest.mark.parametrize("driver", ["psycopg", "asyncpg"])
async def test_end_to_end_agent_bash_chain(
    stack: dict[str, Any], driver: str
) -> None:
    arm: Arm = stack["arms"]["managed"]
    async with harness(driver, stack["url"]) as h:
        await agent_chain_suite(h, arm)
