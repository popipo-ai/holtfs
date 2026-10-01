"""Async public client and staging lifecycle."""

from __future__ import annotations

# StagingSession is Client's same-module lifecycle collaborator.
# pyright: reportPrivateUsage=false

import asyncio
import json
import warnings
from datetime import timedelta
from typing import Any, Awaitable, Callable, TypeVar, cast

from . import _native
from .config import Config, duration_nanos, encode_config, nonnegative_int, positive_int
from .errors import ClientClosedError, invalid_input, map_native_error
from .types import (
    AdoptPolicy,
    Capabilities,
    DeclareAdopt,
    FileContent,
    GcOptions,
    GcReport,
    GrepHit,
    Node,
    NodeEntry,
    NodeStat,
    OpEntry,
    Revision,
    Savepoint,
    ShellResult,
    StagedCommit,
    StagedOpRecord,
    StagingSessionInfo,
    UndoOptions,
    UndoReport,
    UploadOptions,
    UploadTicket,
    WriteOptions,
)

T = TypeVar("T")


class Client:
    """Concurrency-safe asyncio facade bound to one workspace and actor."""

    def __init__(self, native: Any, max_file_size: int) -> None:
        self._native = native
        self._max_file_size = max_file_size
        self._next_operation_id = 0
        self._active_ids: set[int] = set()
        self._active: set[asyncio.Future[Any]] = set()
        self._closing = False
        self._close_task: asyncio.Task[None] | None = None

    @classmethod
    async def open(cls, config: Config, workspace: str, actor: str) -> Client:
        config_json, max_file_size = encode_config(config)
        try:
            native = _native.NativeClient(config_json, workspace, actor)
        except BaseException as error:
            raise map_native_error(error) from error
        client = cls(native, max_file_size)
        try:
            await client._run(lambda operation_id: native.open(operation_id))
            return client
        except BaseException:
            try:
                await client.close()
            except BaseException:
                pass
            raise

    async def __aenter__(self) -> Client:
        if self._closing:
            raise ClientClosedError("HoltFS client is closing or closed")
        return self

    async def __aexit__(self, _exc_type: object, _exc: object, _traceback: object) -> None:
        await self.close()

    def __del__(self) -> None:
        if self._closing:
            return
        native = self._native
        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            warnings.warn(
                "HoltFS Client was not closed and no running event loop can settle it",
                ResourceWarning,
                stacklevel=2,
            )
            return

        async def settle() -> None:
            try:
                await native.close()
            except BaseException:
                pass

        loop.create_task(settle())

    async def mkdir(self, path: str, parents: bool = False) -> Node:
        return await self._json(lambda operation_id: self._native.mkdir(operation_id, path, parents))

    async def write(
        self,
        path: str,
        content: bytes | bytearray | memoryview,
        options: WriteOptions = WriteOptions(),
    ) -> Node:
        owned = bytes(content)
        return await self._json(
            lambda operation_id: self._native.write(
                operation_id, path, owned, _write_options_json(options)
            )
        )

    async def read(self, path: str) -> FileContent:
        data, mime_type, inline = await self._run(
            lambda operation_id: self._native.read(operation_id, path)
        )
        return FileContent(data=bytes(data), mime_type=mime_type, inline=inline)

    async def read_url(self, path: str, ttl: timedelta) -> str:
        nanos = duration_nanos(ttl, "read_url_ttl")
        return await self._run(lambda operation_id: self._native.read_url(operation_id, path, nanos))

    async def edit(
        self,
        path: str,
        old_text: str,
        replacement: str,
        options: WriteOptions = WriteOptions(),
    ) -> Node:
        return await self._json(
            lambda operation_id: self._native.edit(
                operation_id,
                path,
                old_text,
                replacement,
                _write_options_json(options),
            )
        )

    async def move(self, source: str, destination: str) -> Node:
        return await self._json(
            lambda operation_id: self._native.move_path(operation_id, source, destination)
        )

    async def remove(self, path: str, recursive: bool = False) -> int:
        return await self._run(
            lambda operation_id: self._native.remove(operation_id, path, recursive)
        )

    async def restore(self, path: str) -> None:
        await self._run(lambda operation_id: self._native.restore(operation_id, path))

    async def list(self, path: str) -> list[NodeEntry]:
        return await self._json(lambda operation_id: self._native.list(operation_id, path))

    async def find(self, path: str, glob: str) -> list[NodeEntry]:
        return await self._json(lambda operation_id: self._native.find(operation_id, path, glob))

    async def grep(self, path: str, pattern: str, ignore_case: bool = False) -> list[GrepHit]:
        return await self._json(
            lambda operation_id: self._native.grep(operation_id, path, pattern, ignore_case)
        )

    async def stat(self, path: str) -> NodeStat:
        return await self._json(lambda operation_id: self._native.stat(operation_id, path))

    async def log(self, path: str | None = None, last: int = 100) -> list[OpEntry]:
        positive_int(last, "log_last")
        if last > 2**32 - 1:
            raise invalid_input("log_last exceeds the native u32 range", "log_last")
        return await self._json(lambda operation_id: self._native.log(operation_id, path, last))

    async def undo(self, path: str, revision_id: str) -> Revision:
        return await self._json(
            lambda operation_id: self._native.undo(operation_id, path, revision_id)
        )

    async def savepoint(self) -> Savepoint:
        """Read the current op-log watermark as a serializable token (spec 0013)."""
        return await self._json(lambda operation_id: self._native.savepoint(operation_id))

    async def capabilities(self) -> Capabilities:
        """Report the workspace capability declaration (spec 0019 §6)."""
        return await self._json(
            lambda operation_id: self._native.capabilities(operation_id)
        )

    async def undo_to(
        self,
        savepoint: Savepoint,
        options: UndoOptions = UndoOptions(),
    ) -> UndoReport:
        """Session-level undo: forward-compensate every write after the watermark."""
        return await self._json(
            lambda operation_id: self._native.undo_to(
                operation_id,
                json.dumps(savepoint, separators=(",", ":")),
                json.dumps(
                    {
                        "idempotencyKey": options.idempotency_key,
                        "onConflict": options.on_conflict,
                    },
                    separators=(",", ":"),
                ),
            )
        )

    async def stage(
        self,
        ttl: timedelta,
        idempotency_key: str | None = None,
    ) -> StagingSession:
        nanos = duration_nanos(ttl, "staging_ttl")
        info = await self._json(
            lambda operation_id: self._native.stage(operation_id, nanos, idempotency_key)
        )
        typed_info = cast(StagingSessionInfo, info)
        return StagingSession(self, typed_info["id"], typed_info)

    async def request_upload(self, path: str, options: UploadOptions) -> UploadTicket:
        expected_size = nonnegative_int(options.expected_size, "expected_size")
        ttl_nanos = duration_nanos(options.ttl, "upload_ttl")
        return await self._json(
            lambda operation_id: self._native.request_upload(
                operation_id,
                path,
                options.expected_sha256,
                expected_size,
                options.mime_type,
                ttl_nanos,
                _write_options_json(options.write),
            )
        )

    async def finalize_upload(self, upload_id: str) -> Node:
        return await self._json(
            lambda operation_id: self._native.finalize_upload(operation_id, upload_id)
        )

    async def adopt(
        self,
        path: str,
        key: str,
        policy: AdoptPolicy,
        options: WriteOptions = WriteOptions(),
    ) -> Node:
        sha256 = policy.sha256 if isinstance(policy, DeclareAdopt) else None
        size = nonnegative_int(policy.size_bytes, "declared_size") if isinstance(policy, DeclareAdopt) else None
        return await self._json(
            lambda operation_id: self._native.adopt(
                operation_id,
                path,
                key,
                policy.mode,
                sha256,
                size,
                _write_options_json(options),
            )
        )

    async def gc_orphans(self, options: GcOptions) -> GcReport:
        grace_nanos = duration_nanos(options.grace_period, "orphan_grace")
        batch_size = positive_int(options.batch_size, "gc_batch_size")
        return await self._json(
            lambda operation_id: self._native.gc_orphans(
                operation_id, grace_nanos, batch_size, options.dry_run
            )
        )

    async def exec(self, source: str) -> ShellResult:
        status, stdout, stderr = await self._run(
            lambda operation_id: self._native.exec(operation_id, source)
        )
        return ShellResult(status=status, stdout=bytes(stdout), stderr=stderr)

    async def close(self) -> None:
        if self._close_task is None:
            self._closing = True
            self._close_task = asyncio.create_task(self._settle_close())
        await asyncio.shield(self._close_task)

    async def _settle_close(self) -> None:
        close_error: BaseException | None = None
        try:
            await self._native.close()
        except BaseException as error:
            close_error = map_native_error(error)
        if self._active:
            await asyncio.gather(*tuple(self._active), return_exceptions=True)
        self._active_ids.clear()
        if close_error is not None:
            raise close_error

    async def _json(self, operation: Callable[[int], Awaitable[str]]) -> Any:
        encoded = await self._run(operation)
        try:
            return json.loads(encoded)
        except (TypeError, json.JSONDecodeError) as error:
            raise invalid_input("failed to decode native result", "native_boundary") from error

    async def _run(self, operation: Callable[[int], Awaitable[T]]) -> T:
        if self._closing:
            raise ClientClosedError("HoltFS client is closing or closed")
        operation_id = self._allocate_operation_id()
        try:
            self._native.begin_operation(operation_id)
        except BaseException as error:
            self._active_ids.discard(operation_id)
            raise map_native_error(error) from error
        try:
            awaitable = operation(operation_id)

            async def settle() -> tuple[bool, T | BaseException]:
                try:
                    return True, await awaitable
                except BaseException as error:
                    return False, error

            future = asyncio.create_task(settle())
        except BaseException as error:
            self._native.abandon_operation(operation_id)
            self._active_ids.discard(operation_id)
            raise map_native_error(error) from error
        self._active.add(future)
        try:
            succeeded, payload = await asyncio.shield(future)
            if succeeded:
                return cast(T, payload)
            failure = cast(BaseException, payload)
            raise map_native_error(failure) from failure
        except asyncio.CancelledError as cancellation:
            self._native.cancel_operation(operation_id)
            while not future.done():
                try:
                    await asyncio.shield(future)
                except asyncio.CancelledError:
                    continue
                except BaseException:
                    break
            raise cancellation
        finally:
            self._active.discard(future)
            self._active_ids.discard(operation_id)

    def _allocate_operation_id(self) -> int:
        for _ in range(2**16):
            self._next_operation_id = self._next_operation_id % (2**64 - 1) + 1
            if self._next_operation_id not in self._active_ids:
                self._active_ids.add(self._next_operation_id)
                return self._next_operation_id
        raise invalid_input("operation id allocation is exhausted", "operation_id")


class StagingSession:
    """Persistent multi-operation write set attached to one Client."""

    def __init__(self, client: Client, session_id: str, initial_info: StagingSessionInfo) -> None:
        self._client = client
        self.id = session_id
        self.initial_info = initial_info

    async def info(self) -> StagingSessionInfo:
        return await self._client._json(
            lambda operation_id: self._client._native.staging_info(operation_id, self.id)
        )

    async def write(
        self,
        path: str,
        content: bytes | bytearray | memoryview,
        options: WriteOptions = WriteOptions(),
    ) -> StagedOpRecord:
        owned = bytes(content)
        return await self._client._json(
            lambda operation_id: self._client._native.staging_write(
                operation_id, self.id, path, owned, _write_options_json(options)
            )
        )

    async def edit(
        self,
        path: str,
        old_text: str,
        replacement: str,
        options: WriteOptions = WriteOptions(),
    ) -> StagedOpRecord:
        return await self._client._json(
            lambda operation_id: self._client._native.staging_edit(
                operation_id,
                self.id,
                path,
                old_text,
                replacement,
                _write_options_json(options),
            )
        )

    async def mkdir(self, path: str, parents: bool = False) -> StagedOpRecord:
        return await self._client._json(
            lambda operation_id: self._client._native.staging_mkdir(
                operation_id, self.id, path, parents
            )
        )

    async def move(self, source: str, destination: str) -> StagedOpRecord:
        return await self._client._json(
            lambda operation_id: self._client._native.staging_move(
                operation_id, self.id, source, destination
            )
        )

    async def remove(self, path: str, recursive: bool = False) -> StagedOpRecord:
        return await self._client._json(
            lambda operation_id: self._client._native.staging_remove(
                operation_id, self.id, path, recursive
            )
        )

    async def restore(self, path: str) -> StagedOpRecord:
        return await self._client._json(
            lambda operation_id: self._client._native.staging_restore(
                operation_id, self.id, path
            )
        )

    async def commit(self) -> StagedCommit:
        return await self._client._json(
            lambda operation_id: self._client._native.staging_commit(operation_id, self.id)
        )

    async def abort(self) -> None:
        await self._client._run(
            lambda operation_id: self._client._native.staging_abort(operation_id, self.id)
        )


def _write_options_json(options: WriteOptions) -> str:
    return json.dumps(
        {
            "baseRevisionId": options.base_revision_id,
            "mimeType": options.mime_type,
            "idempotencyKey": options.idempotency_key,
        },
        separators=(",", ":"),
    )
