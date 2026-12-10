"""Offline unit tests for the zero-FFI client (no database required)."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any, cast

import pytest

from holtfs_pg import (
    CODE_TO_PG_SQLSTATE,
    PG_SQLSTATE_TO_CODE,
    AsyncpgExecutor,
    BorrowedLocator,
    FsErrorFields,
    HoltFsError,
    ManagedLocator,
    MemoryStorage,
    OssStorage,
    PsycopgExecutor,
    SavepointCounter,
    S3Storage,
    SupabaseStorage,
    asyncpg_executor,
    guard_storage_backend,
    map_kernel_probe_error,
    map_pg_error,
    psycopg_executor,
    rewrite_placeholders,
    run_in_savepoint,
    validate_actor,
    validate_adopted_object_key,
    validate_grep_pattern,
    validate_name_glob,
    validate_object_key,
    validate_schema_name,
    validate_uuid,
    validate_workspace_path,
    wrap_executor,
)
from holtfs_pg.executor import PgExecutor
from holtfs_pg.storage import StorageBackend, StorageCapabilities, StorageObject

FIXTURE = json.loads(
    (Path(__file__).resolve().parents[2] / "sdk-contract" / "fixture-v1.json").read_text(
        encoding="utf-8"
    )
)


def detail(fields: dict[str, Any]) -> str:
    return json.dumps(
        {
            "code": fields["code"],
            "message": fields["message"],
            "hint": fields.get("hint"),
            "path": fields.get("path"),
            "constraint": fields.get("constraint"),
            "retryable": fields.get("retryable", False),
        }
    )


class _Diag:
    def __init__(self, message_detail: str | None) -> None:
        self.message_detail = message_detail
        # These must never be consulted by the mapper.
        self.context = "CONTEXT secret"
        self.message_primary = "PRIMARY secret"


class _PsycopgLike(Exception):
    def __init__(self, sqlstate: str, message_detail: str | None) -> None:
        super().__init__("RAW DRIVER MESSAGE must not leak")
        self.sqlstate = sqlstate
        self.diag = _Diag(message_detail)


class _AsyncpgLike(Exception):
    def __init__(self, sqlstate: str, detail_value: str | None) -> None:
        super().__init__("RAW DRIVER MESSAGE must not leak")
        self.sqlstate = sqlstate
        self.detail = detail_value
        self.context = "CONTEXT secret"
        self.query = "SELECT secret FROM host_orders"


def test_sqlstate_map_is_a_complete_bijection() -> None:
    assert len(PG_SQLSTATE_TO_CODE) == 20
    assert len(CODE_TO_PG_SQLSTATE) == 20
    assert sorted(PG_SQLSTATE_TO_CODE)[0] == "P0101"
    assert sorted(PG_SQLSTATE_TO_CODE)[-1] == "P0120"
    for state, code in PG_SQLSTATE_TO_CODE.items():
        assert CODE_TO_PG_SQLSTATE[code] == state


@pytest.mark.parametrize("shape", ["psycopg", "asyncpg"])
def test_map_pg_error_restores_all_codes_from_detail_only(shape: str) -> None:
    cases = [
        "not_found",
        "already_exists",
        "conflict",
        "idempotency_conflict",
        "unsupported",
        "unsupported_syntax",
        "invalid_input",
        "invalid_path",
        "wrong_kind",
        "not_empty",
        "quota_exceeded",
        "is_directory",
        "timeout",
        "backend",
        "dialect_mismatch",
        "schema_missing",
        "schema_version_too_old",
        "layout_invalid",
        "layout_contract_violation",
        "internal",
    ]
    for code in cases:
        state = CODE_TO_PG_SQLSTATE[code]
        payload = detail(
            {
                "code": code,
                "message": f"message for {code}",
                "hint": f"hint for {code}",
                "path": "/notes/x",
                "constraint": f"constraint-{code}",
                "retryable": code in {"timeout", "backend"},
            }
        )
        driver: BaseException
        if shape == "psycopg":
            driver = _PsycopgLike(state, payload)
        else:
            driver = _AsyncpgLike(state, payload)
        mapped = map_pg_error("op_test", driver)
        assert mapped.code == code
        assert mapped.message == f"message for {code}"
        assert mapped.hint == f"hint for {code}"
        assert mapped.path == "/notes/x"
        assert mapped.constraint == f"constraint-{code}"
        rendered = json.dumps(mapped.to_dict())
        assert "RAW DRIVER MESSAGE" not in rendered
        assert "secret" not in rendered
        assert mapped.__cause__ is driver


@pytest.mark.parametrize("shape", ["psycopg", "asyncpg"])
def test_malformed_or_missing_detail_falls_back(shape: str) -> None:
    for payload in (None, "{not json", json.dumps({"code": "not_found"})):
        driver: BaseException = (
            _PsycopgLike("P0101", payload)
            if shape == "psycopg"
            else _AsyncpgLike("P0101", payload)
        )
        mapped = map_pg_error("op_test", driver)
        assert mapped.code == "not_found"
        assert mapped.constraint == "kernel_error_detail"


def test_maps_statement_timeout_and_sanitizes_native_errors() -> None:
    timeout = map_pg_error("op", _PsycopgLike("57014", None))
    assert timeout.code == "timeout"
    assert timeout.retryable is True

    for state in ("42501", "08006", "40001", "XX000"):
        mapped = map_pg_error("op", _AsyncpgLike(state, "contains /srv/app"))
        assert mapped.code == "backend"
        assert mapped.retryable is True
        assert "host_orders" not in mapped.message
        assert "/srv/app" not in mapped.message


def test_kernel_probe_reports_missing_kernel_fail_closed() -> None:
    for state in ("42883", "3F000", "42P01"):
        mapped = map_kernel_probe_error("capabilities", _PsycopgLike(state, None))
        assert mapped.code == "schema_missing"
        assert mapped.constraint == "pg_kernel"


def test_fixture_invalid_paths_are_all_rejected() -> None:
    for raw in FIXTURE["invalid_paths"]:
        with pytest.raises(HoltFsError) as caught:
            validate_workspace_path(raw)
        assert caught.value.code == FIXTURE["invalid_path_code"]
    for valid in ("/", "/notes", "/notes/payload.bin"):
        assert validate_workspace_path(valid) == valid
    with pytest.raises(HoltFsError):
        validate_workspace_path("/" + "a" * 256)


def test_actor_schema_uuid_glob_and_grep_validation() -> None:
    assert validate_actor("agent:s/t") == "agent:s/t"
    with pytest.raises(HoltFsError):
        validate_actor("")
    with pytest.raises(HoltFsError):
        validate_actor("agent\ns")
    assert validate_schema_name("holtfs_1") == "holtfs_1"
    with pytest.raises(HoltFsError):
        validate_schema_name("bad-name")
    assert validate_uuid("0198c511-4328-7a41-8ea2-cb554956d245")
    for bad in ("", "not-a-uuid", 42):
        with pytest.raises(HoltFsError):
            validate_uuid(bad)
    assert validate_name_glob("*.md") == "*.md"
    with pytest.raises(HoltFsError):
        validate_name_glob("a/b")
    assert validate_grep_pattern("draft") == "draft"
    with pytest.raises(HoltFsError):
        validate_grep_pattern("")
    with pytest.raises(HoltFsError):
        validate_grep_pattern("a\nb")


def test_adopted_keys_reject_reserved_prefixes_and_traversal() -> None:
    assert validate_adopted_object_key("imports/legacy.pdf") == "imports/legacy.pdf"
    for key in ("content/abc", "staging/ws/id", "imports/../escape", "/absolute", ""):
        with pytest.raises(HoltFsError):
            validate_adopted_object_key(key)
    with pytest.raises(HoltFsError):
        validate_object_key("a//b")


@pytest.mark.asyncio
async def test_memory_storage_defends_borrowed_content_and_prefixes_managed() -> None:
    storage = MemoryStorage("pfx", presign=True)
    await storage.put(ManagedLocator("content/x"), b"bytes", "text/plain")
    head = await storage.head(ManagedLocator("content/x"))
    assert head.key == "content/x"
    assert head.size_bytes == 5

    storage.seed_borrowed("imports/legacy.bin", b"legacy")
    borrowed = await storage.head(BorrowedLocator("imports/legacy.bin"))
    assert borrowed.key == "imports/legacy.bin"
    assert await storage.get(BorrowedLocator("imports/legacy.bin")) == b"legacy"

    with pytest.raises(HoltFsError) as caught:
        await storage.put(BorrowedLocator("imports/legacy.bin"), b"x", "text/plain")
    assert caught.value.code == "unsupported"
    assert caught.value.constraint == "borrowed_content"
    with pytest.raises(HoltFsError):
        await storage.delete(BorrowedLocator("imports/legacy.bin"))
    with pytest.raises(HoltFsError):
        await storage.copy(
            ManagedLocator("content/x"), BorrowedLocator("imports/legacy.bin")
        )
    with pytest.raises(HoltFsError) as scope:
        await storage.presign_put(ManagedLocator("content/x"), 60, "text/plain")
    assert scope.value.constraint == "presign_put_scope"
    with pytest.raises(HoltFsError):
        await storage.presign_put(BorrowedLocator("imports/legacy.bin"), 60, "text/plain")
    url = await storage.presign_put(ManagedLocator("staging/ws/id"), 60, "text/plain")
    assert url.startswith("memory://pfx/staging/ws/id")

    storage.set_object_age_for_test("content/x", _epoch())
    listed = await storage.list_objects("content/")
    assert [obj.key for obj in listed] == ["content/x"]
    assert listed[0].last_modified.timestamp() == 0


class _RawBackend:
    def __init__(self) -> None:
        self.written: list[Any] = []

    def capabilities(self) -> StorageCapabilities:
        return StorageCapabilities(True, True, True, True, True)

    async def put(self, locator: Any, data: bytes, content_type: str) -> None:
        self.written.append(locator)

    async def get(self, locator: Any) -> bytes:
        return b""

    async def head(self, locator: Any) -> StorageObject:
        key = locator.logical_key if locator.kind == "managed" else locator.object_key
        return StorageObject(key, 1, _epoch())

    async def copy(self, source: Any, destination: Any) -> None:
        self.written.append((source, destination))

    async def delete(self, locator: Any) -> None:
        self.written.append(locator)

    async def list_objects(self, prefix: str) -> list[StorageObject]:
        return []

    async def presign_get(self, locator: Any, ttl_sec: int) -> str:
        return f"get:{locator.logical_key if locator.kind == 'managed' else locator.object_key}"

    async def presign_put(self, locator: Any, ttl_sec: int, content_type: str) -> str:
        key = locator.logical_key if locator.kind == "managed" else locator.object_key
        return f"put:{key}"


def _epoch() -> Any:
    from datetime import datetime, timezone

    return datetime.fromtimestamp(0, tz=timezone.utc)


@pytest.mark.asyncio
async def test_guard_storage_backend_prefixes_managed_and_never_borrowed() -> None:
    raw = _RawBackend()
    guarded = guard_storage_backend(cast(StorageBackend, raw), managed_prefix="phys")
    await guarded.put(ManagedLocator("content/a"), b"a", "text/plain")
    assert isinstance(raw.written[0], ManagedLocator)
    assert raw.written[0].logical_key == "phys/content/a"
    head = await guarded.head(BorrowedLocator("imports/a"))
    assert head.key == "imports/a"
    url = await guarded.presign_put(ManagedLocator("staging/ws/id"), 30, "text/plain")
    assert url == "put:phys/staging/ws/id"


class _FakeS3:
    def __init__(self) -> None:
        self.sent: list[tuple[str, dict[str, Any]]] = []

    def put_object(self, **kwargs: Any) -> None:
        self.sent.append(("put", kwargs))

    def get_object(self, **kwargs: Any) -> dict[str, Any]:
        self.sent.append(("get", kwargs))
        return {"Body": b"\x01\x02"}

    def head_object(self, **kwargs: Any) -> dict[str, Any]:
        self.sent.append(("head", kwargs))
        return {"ContentLength": 2, "LastModified": _epoch()}

    def copy_object(self, **kwargs: Any) -> None:
        self.sent.append(("copy", kwargs))

    def delete_object(self, **kwargs: Any) -> None:
        self.sent.append(("delete", kwargs))

    def list_objects_v2(self, **kwargs: Any) -> dict[str, Any]:
        self.sent.append(("list", kwargs))
        return {"Contents": [], "IsTruncated": False}


class _FakePresign:
    def get(self, params: dict[str, Any], ttl: int) -> str:
        return f"get:{params['Key']}:{ttl}"

    def put(self, params: dict[str, Any], ttl: int) -> str:
        return f"put:{params['Key']}:{ttl}"


@pytest.mark.asyncio
async def test_s3_adapter_applies_prefix_and_refuses_borrowed_mutations() -> None:
    client = _FakeS3()
    storage = S3Storage(
        client, bucket="bucket", managed_prefix="pfx", presign=_FakePresign()
    )
    await storage.put(ManagedLocator("content/x"), b"ok", "text/plain")
    assert client.sent[-1][1]["Key"] == "pfx/content/x"
    assert client.sent[-1][1]["Bucket"] == "bucket"

    head = await storage.head(BorrowedLocator("imports/x"))
    assert head.key == "imports/x"
    assert client.sent[-1][1]["Key"] == "imports/x"

    with pytest.raises(HoltFsError):
        await storage.delete(BorrowedLocator("imports/x"))
    with pytest.raises(HoltFsError) as scope:
        await storage.presign_put(BorrowedLocator("imports/x"), 30, "text/plain")
    assert scope.value.constraint == "presign_put_scope"
    assert (
        await storage.presign_put(ManagedLocator("staging/x"), 30, "text/plain")
        == "put:pfx/staging/x:30"
    )


class _FakeOss:
    def __init__(self) -> None:
        self.calls: list[tuple[str, Any]] = []

    async def put(self, name: str, data: bytes, options: Any) -> None:
        self.calls.append(("put", name))

    async def get(self, name: str) -> dict[str, Any]:
        self.calls.append(("get", name))
        return {"content": b"oss"}

    async def head(self, name: str) -> dict[str, Any]:
        self.calls.append(("head", name))
        return {"res": {"headers": {"content-length": "3", "last-modified": "1970-01-01T00:00:00Z"}}}

    async def copy(self, name: str, source: str) -> None:
        self.calls.append(("copy", name))

    async def delete(self, name: str) -> None:
        self.calls.append(("delete", name))

    async def list(self, query: dict[str, Any]) -> dict[str, Any]:
        self.calls.append(("list", query))
        return {"objects": [], "isTruncated": False}

    async def signature_url(self, name: str, options: dict[str, Any]) -> str:
        self.calls.append(("sign", name))
        return f"oss:{name}"


@pytest.mark.asyncio
async def test_oss_adapter_applies_prefix_and_refuses_borrowed_mutations() -> None:
    client = _FakeOss()
    storage = OssStorage(client, managed_prefix="pfx")
    await storage.put(ManagedLocator("content/x"), b"oss", "text/plain")
    assert client.calls[-1] == ("put", "pfx/content/x")
    await storage.head(BorrowedLocator("imports/legacy"))
    assert client.calls[-1] == ("head", "imports/legacy")
    with pytest.raises(HoltFsError):
        await storage.put(BorrowedLocator("imports/legacy"), b"x", "text/plain")
    with pytest.raises(HoltFsError) as scope:
        await storage.presign_put(ManagedLocator("content/x"), 30, "text/plain")
    assert scope.value.constraint == "presign_put_scope"
    assert await storage.presign_put(ManagedLocator("staging/x"), 30, "text/plain") == "oss:pfx/staging/x"


class _FakeSupabase:
    def __init__(self) -> None:
        self.calls: list[tuple[str, Any]] = []

    async def upload(self, path: str, data: bytes, options: Any) -> dict[str, Any]:
        self.calls.append(("upload", path))
        return {"error": None}

    async def download(self, path: str) -> dict[str, Any]:
        self.calls.append(("download", path))
        return {"data": b"supabase", "error": None}

    async def list(self, path: str, options: Any) -> dict[str, Any]:
        self.calls.append(("list", path))
        return {"data": [], "error": None}

    async def copy(self, source: str, destination: str) -> dict[str, Any]:
        self.calls.append(("copy", (source, destination)))
        return {"error": None}

    async def remove(self, paths: list[str]) -> dict[str, Any]:
        self.calls.append(("remove", paths))
        return {"error": None}

    async def create_signed_url(self, path: str, expires: int) -> dict[str, Any]:
        return {"data": {"signedUrl": f"sb-get:{path}"}, "error": None}

    async def create_signed_upload_url(self, path: str) -> dict[str, Any]:
        return {"data": {"signedUrl": f"sb-put:{path}"}, "error": None}


@pytest.mark.asyncio
async def test_supabase_adapter_prefixes_managed_and_refuses_borrowed() -> None:
    bucket = _FakeSupabase()
    storage = SupabaseStorage(bucket, managed_prefix="pfx")
    await storage.put(ManagedLocator("content/x"), b"supabase", "text/plain")
    assert bucket.calls[-1] == ("upload", "pfx/content/x")
    assert (
        await storage.presign_put(ManagedLocator("staging/x"), 30, "text/plain")
        == "sb-put:pfx/staging/x"
    )
    assert (
        await storage.presign_get(BorrowedLocator("imports/x"), 30)
        == "sb-get:imports/x"
    )
    with pytest.raises(HoltFsError):
        await storage.delete(BorrowedLocator("imports/x"))
    with pytest.raises(HoltFsError):
        await storage.copy(
            ManagedLocator("content/x"), BorrowedLocator("imports/x")
        )


class _FakeSupabaseRecursive(_FakeSupabase):
    async def list(self, path: str, options: Any) -> dict[str, Any]:
        self.calls.append(("list", path))
        if path == "content/":
            return {
                "data": [
                    {"name": "sub", "id": None},
                    {"name": "a.bin", "id": "a", "size": 1, "updated_at": "2026-01-01T00:00:00Z"},
                ],
                "error": None,
            }
        if path == "content/sub/":
            return {
                "data": [
                    {"name": "b.bin", "id": "b", "size": 2, "updated_at": "2026-01-01T00:00:00Z"}
                ],
                "error": None,
            }
        return {"data": [], "error": None}


@pytest.mark.asyncio
async def test_supabase_list_recurses_into_folders() -> None:
    storage = SupabaseStorage(_FakeSupabaseRecursive())
    objects = await storage.list_objects("content/")
    assert [obj.key for obj in objects] == ["content/sub/b.bin", "content/a.bin"]


class _FakePsycopgCursor:
    description = ("result",)

    def __init__(self, value: Any) -> None:
        self._value = value

    async def fetchone(self) -> tuple[Any]:
        return (self._value,)


class _FakePsycopgConnection:
    cursor = None

    def __init__(self, value: Any = 1) -> None:
        self._value = value
        self.calls: list[tuple[str, Any]] = []

    async def execute(self, query: str, params: Any = None) -> _FakePsycopgCursor:
        self.calls.append((query, params))
        return _FakePsycopgCursor(self._value)


@pytest.mark.asyncio
async def test_psycopg_executor_rewrites_placeholders_and_keeps_literals() -> None:
    connection = _FakePsycopgConnection({"ok": True})
    executor = psycopg_executor(connection)
    value = await executor.fetch_val(
        "SELECT fn($1, $2::jsonb, $1) AS result", ["a", {"k": 1}]
    )
    assert value == {"ok": True}
    sql, params = connection.calls[-1]
    assert sql == "SELECT fn(%s, %s::jsonb, %s) AS result"
    assert params is not None
    assert len(params) == 3

    await executor.fetch_val("SELECT '$1' AS literal, $1 AS result", ["x"])
    sql, params = connection.calls[-1]
    assert sql == "SELECT '$1' AS literal, %s AS result"
    assert params is not None and len(params) == 1

    with pytest.raises(ValueError):
        await executor.fetch_val("SELECT $2", ["only-one"])


def test_placeholder_rewriter_skips_comments_and_dollar_quotes() -> None:
    sql, params = rewrite_placeholders(
        "SELECT $1, '$2', $$ $3 $$, $1 -- $4\n", ["a"]
    )
    assert sql == "SELECT %s, '$2', $$ $3 $$, %s -- $4\n"
    assert params == ["a", "a"]


class _FakeAsyncpg:
    def __init__(self, value: Any) -> None:
        self._value = value
        self.calls: list[tuple[str, tuple[Any, ...]]] = []

    async def fetchval(self, sql: str, *args: Any) -> Any:
        self.calls.append((sql, args))
        return self._value

    async def execute(self, sql: str, *args: Any) -> None:
        self.calls.append((sql, args))


@pytest.mark.asyncio
async def test_asyncpg_executor_encodes_jsonb_and_decodes_results() -> None:
    target = _FakeAsyncpg('{"ok":true}')
    executor = asyncpg_executor(target)
    value = await executor.fetch_val("SELECT fn($1::jsonb)", [{"k": 1}])
    assert value == {"ok": True}
    sql, args = target.calls[-1]
    assert sql == "SELECT fn($1::jsonb)"
    assert args == ('{"k":1}',)

    plain = _FakeAsyncpg("not json")
    assert await asyncpg_executor(plain).fetch_val("SELECT fn()") == "not json"


class _FakePsycopgPool:
    """A structural stand-in for ``psycopg_pool.AsyncConnectionPool``."""

    def __init__(self, value: Any) -> None:
        self._connection = _FakePsycopgConnection(value)
        self.acquired = 0

    def connection(self) -> Any:
        pool = self

        class _Context:
            async def __aenter__(self) -> _FakePsycopgConnection:
                pool.acquired += 1
                return pool._connection

            async def __aexit__(self, *args: Any) -> bool:
                return False

        return _Context()


@pytest.mark.asyncio
async def test_psycopg_executor_acquires_a_pool_connection_per_call() -> None:
    pool = _FakePsycopgPool("pooled")
    executor = PsycopgExecutor(pool)
    assert await executor.fetch_val("SELECT fn($1) AS result", ["x"]) == "pooled"
    assert pool.acquired == 1
    await executor.execute("SAVEPOINT holtfs_op_1")
    assert pool.acquired == 2


def test_wrap_executor_detects_all_shapes() -> None:
    assert isinstance(wrap_executor(_FakePsycopgConnection()), PsycopgExecutor)
    assert isinstance(wrap_executor(_FakeAsyncpg(1)), AsyncpgExecutor)
    existing: PgExecutor = _FakeExecutor()
    wrapped = wrap_executor(existing, host_transaction=True)
    assert wrapped.host_transaction is True


class _FakeExecutor:
    host_transaction = False

    def __init__(self) -> None:
        self.calls: list[str] = []

    async def fetch_val(self, sql: str, params: Any = ()) -> Any:
        self.calls.append(sql)
        return []

    async def execute(self, sql: str, params: Any = ()) -> None:
        self.calls.append(sql)


@pytest.mark.asyncio
async def test_run_in_savepoint_wraps_host_transactions_and_recovers() -> None:
    queries: list[str] = []

    class Executor:
        host_transaction = True

        async def fetch_val(self, sql: str, params: Any = ()) -> Any:
            queries.append(sql)
            if "FAIL" in sql:
                raise _PsycopgLike(
                    "P0101", detail({"code": "not_found", "message": "missing"})
                )
            return 1

        async def execute(self, sql: str, params: Any = ()) -> None:
            queries.append(sql)

    executor = Executor()
    counter = SavepointCounter()
    assert await run_in_savepoint(
        executor, counter, lambda: executor.fetch_val("SELECT 1")
    ) == 1
    assert queries == ["SAVEPOINT holtfs_op_1", "SELECT 1", "RELEASE SAVEPOINT holtfs_op_1"]

    queries.clear()
    with pytest.raises(_PsycopgLike):
        await run_in_savepoint(
            executor, counter, lambda: executor.fetch_val("SELECT FAIL")
        )
    assert queries == [
        "SAVEPOINT holtfs_op_2",
        "SELECT FAIL",
        "ROLLBACK TO SAVEPOINT holtfs_op_2",
        "RELEASE SAVEPOINT holtfs_op_2",
    ]


@pytest.mark.asyncio
async def test_autocommit_executors_add_no_savepoint_round_trips() -> None:
    executor = _FakeExecutor()
    await run_in_savepoint(
        cast(PgExecutor, executor), SavepointCounter(), lambda: executor.fetch_val("SELECT 1")
    )
    assert executor.calls == ["SELECT 1"]


class _CapsExecutor:
    host_transaction = False

    def __init__(self, capabilities: dict[str, Any]) -> None:
        self.capabilities = capabilities
        self.calls: list[str] = []

    async def fetch_val(self, sql: str, params: Any = ()) -> Any:
        self.calls.append(sql)
        if '"capabilities"' in sql:
            return self.capabilities
        return []

    async def execute(self, sql: str, params: Any = ()) -> None:
        self.calls.append(sql)


@pytest.mark.asyncio
async def test_open_handshake_is_read_only_and_with_tx_adds_savepoints() -> None:
    from holtfs_pg import HoltFsPgClient

    executor = _CapsExecutor(
        {
            "kernel_contract_version": 1,
            "layout_mode": "managed",
            "revision_chain": "full",
            "kernel_version": "test",
            "layout_contract_version": 1,
            "layout_fingerprint": "f" * 64,
            "schema_version": 4,
        }
    )
    client = await HoltFsPgClient.open(
        executor,
        workspace_id="0198c511-4328-7a41-8ea2-cb554956d245",
        actor="agent:test/1",
    )
    capabilities = client.capabilities()
    assert capabilities["revision_chain"] == "full"
    assert capabilities["kernel_contract_version"] == 1
    assert any('"capabilities"()' in sql for sql in executor.calls)
    assert not any(
        token in sql.upper() for sql in executor.calls for token in ("CREATE", "ALTER", "DROP", "INSERT")
    )

    tx = _FakeExecutor()
    scoped = client.with_tx(tx)
    await scoped.list("/")
    assert tx.calls[0] == "SAVEPOINT holtfs_op_1"
    assert tx.calls[-1] == "RELEASE SAVEPOINT holtfs_op_1"


@pytest.mark.asyncio
async def test_open_fails_closed_when_kernel_is_missing() -> None:
    from holtfs_pg import HoltFsPgClient

    class Missing(_CapsExecutor):
        async def fetch_val(self, sql: str, params: Any = ()) -> Any:
            raise _PsycopgLike("42883", None)

    with pytest.raises(HoltFsError) as caught:
        await HoltFsPgClient.open(
            Missing({}),
            workspace_id="0198c511-4328-7a41-8ea2-cb554956d245",
            actor="agent:test/1",
        )
    assert caught.value.code == "schema_missing"


def test_error_fields_round_trip() -> None:
    error = HoltFsError(
        FsErrorFields(
            code="not_found",
            message="missing",
            hint="list the parent",
            path="/notes/x",
            constraint="workspace_path",
            retryable=False,
        )
    )
    payload = error.to_dict()
    assert payload == {
        "code": "not_found",
        "message": "missing",
        "hint": "list the parent",
        "path": "/notes/x",
        "constraint": "workspace_path",
        "retryable": False,
    }
    assert json.loads(error.to_json_line()) == payload
