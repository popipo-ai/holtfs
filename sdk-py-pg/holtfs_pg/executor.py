"""Minimal database executor abstraction and the host-transaction SAVEPOINT protocol.

Two concrete executors cover the real drivers:

* :class:`PsycopgExecutor` accepts a ``psycopg.AsyncConnection`` or a
  ``psycopg_pool.AsyncConnectionPool`` and rewrites the kernel's ``$1..$N``
  placeholders to psycopg's ``%s`` form without touching string literals.
* :class:`AsyncpgExecutor` accepts an ``asyncpg.Connection`` or
  ``asyncpg.Pool``; asyncpg already understands ``$1..$N``, so only JSON
  encoding/decoding is adjusted.
"""

from __future__ import annotations

import inspect
import json
from collections.abc import Awaitable, Callable, Sequence
from contextlib import AbstractAsyncContextManager
from typing import Any, Protocol, TypeVar, cast

T = TypeVar("T")

_DIGITS = frozenset("0123456789")
_TAG_CHARS = frozenset("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_")


class PgExecutor(Protocol):
    """Structural executor accepted by :class:`~holtfs_pg.client.HoltFsPgClient`.

    ``host_transaction`` marks an executor already inside a host transaction;
    every kernel call is then wrapped in a ``SAVEPOINT`` (0024 §5.3).
    """

    @property
    def host_transaction(self) -> bool: ...

    async def fetch_val(self, sql: str, params: Sequence[Any] = ()) -> Any: ...

    async def execute(self, sql: str, params: Sequence[Any] = ()) -> None: ...


class SavepointCounter:
    """Monotonic per-client SAVEPOINT suffix allocator."""

    __slots__ = ("_value",)

    def __init__(self) -> None:
        self._value = 0

    def next(self) -> int:
        self._value += 1
        return self._value


async def run_in_savepoint(
    executor: PgExecutor,
    counter: SavepointCounter,
    operation: Callable[[], Awaitable[T]],
) -> T:
    """Run ``operation`` in ``SAVEPOINT holtfs_op_<n>`` when inside a host transaction.

    Autocommit executors issue no extra round trip.  On failure the savepoint is
    rolled back and released before the original (already mapped) error is
    re-raised, so the host transaction stays usable.
    """

    if not executor.host_transaction:
        return await operation()
    name = f"holtfs_op_{counter.next()}"
    await executor.execute(f"SAVEPOINT {name}")
    try:
        result = await operation()
    except BaseException:
        try:
            await executor.execute(f"ROLLBACK TO SAVEPOINT {name}")
            await executor.execute(f"RELEASE SAVEPOINT {name}")
        except BaseException:
            # Best effort: the original mapped error is the useful one.
            pass
        raise
    await executor.execute(f"RELEASE SAVEPOINT {name}")
    return result


def rewrite_placeholders(sql: str, params: Sequence[Any]) -> tuple[str, list[Any]]:
    """Rewrite ``$N`` placeholders to ``%s``, duplicating repeated params in order.

    Single-quoted strings, quoted identifiers, dollar-quoted bodies and SQL
    comments are copied verbatim; a ``$`` inside them is never treated as a
    placeholder.
    """

    out: list[str] = []
    ordered: list[Any] = []
    index = 0
    length = len(sql)
    while index < length:
        char = sql[index]
        if char == "'":
            end = _skip_quoted(sql, index, "'")
            out.append(sql[index:end])
            index = end
            continue
        if char == '"':
            end = _skip_quoted(sql, index, '"')
            out.append(sql[index:end])
            index = end
            continue
        if char == "-" and index + 1 < length and sql[index + 1] == "-":
            end = sql.find("\n", index)
            end = length if end == -1 else end
            out.append(sql[index:end])
            index = end
            continue
        if char == "/" and index + 1 < length and sql[index + 1] == "*":
            end = sql.find("*/", index + 2)
            end = length if end == -1 else end + 2
            out.append(sql[index:end])
            index = end
            continue
        if char == "$":
            if index + 1 < length and sql[index + 1] in _DIGITS:
                cursor = index + 1
                while cursor < length and sql[cursor] in _DIGITS:
                    cursor += 1
                position = int(sql[index + 1 : cursor])
                if position < 1 or position > len(params):
                    raise ValueError(
                        f"placeholder ${position} has no matching parameter "
                        f"({len(params)} supplied)"
                    )
                out.append("%s")
                ordered.append(params[position - 1])
                index = cursor
                continue
            cursor = index + 1
            while cursor < length and sql[cursor] in _TAG_CHARS:
                cursor += 1
            if cursor < length and sql[cursor] == "$":
                tag = sql[index : cursor + 1]
                end = sql.find(tag, cursor + 1)
                if end == -1:
                    raise ValueError("unterminated dollar-quoted string")
                out.append(sql[index : end + len(tag)])
                index = end + len(tag)
                continue
            out.append(char)
            index += 1
            continue
        out.append(char)
        index += 1
    return "".join(out), ordered


def _skip_quoted(sql: str, start: int, quote: str) -> int:
    index = start + 1
    length = len(sql)
    while index < length:
        if sql[index] == quote:
            if index + 1 < length and sql[index + 1] == quote:
                index += 2
                continue
            return index + 1
        index += 1
    return length


def _adapt_psycopg(value: Any) -> Any:
    if isinstance(value, dict):
        from psycopg.types.json import Jsonb

        return Jsonb(value)
    return value


def _adapt_asyncpg(value: Any) -> Any:
    if isinstance(value, dict):
        return json.dumps(value, separators=(",", ":"), ensure_ascii=False)
    return value


def _decode_asyncpg(value: Any) -> Any:
    if isinstance(value, str):
        try:
            return json.loads(value)
        except ValueError:
            return value
    return value


class _PsycopgCursor(Protocol):
    @property
    def description(self) -> Any: ...

    async def fetchone(self) -> Any: ...


class _PsycopgConnection(Protocol):
    async def execute(self, query: str, params: Sequence[Any] | None = ...) -> _PsycopgCursor: ...


class _PsycopgPool(Protocol):
    def connection(self) -> AbstractAsyncContextManager[_PsycopgConnection]: ...


async def _psycopg_fetch(
    connection: _PsycopgConnection,
    sql: str,
    params: list[Any],
) -> Any:
    cursor = await connection.execute(sql, params if params else None)
    if cursor.description is None:
        return None
    row = await cursor.fetchone()
    return None if row is None else row[0]


class PsycopgExecutor:
    """Adapt ``psycopg`` 3 connections and pools to :class:`PgExecutor`."""

    def __init__(self, connection_or_pool: Any, *, host_transaction: bool = False) -> None:
        self.host_transaction = host_transaction
        self._pool: _PsycopgPool | None = None
        self._connection: _PsycopgConnection | None = None
        if hasattr(connection_or_pool, "connection") and not hasattr(
            connection_or_pool, "cursor"
        ):
            self._pool = cast(_PsycopgPool, connection_or_pool)
        else:
            self._connection = cast(_PsycopgConnection, connection_or_pool)

    async def fetch_val(self, sql: str, params: Sequence[Any] = ()) -> Any:
        text, values = rewrite_placeholders(sql, params)
        adapted = [_adapt_psycopg(value) for value in values]
        connection = self._connection
        if connection is not None:
            return await _psycopg_fetch(connection, text, adapted)
        pool = self._pool
        if pool is None:
            raise TypeError("PsycopgExecutor has neither a connection nor a pool")
        async with pool.connection() as pooled:
            return await _psycopg_fetch(pooled, text, adapted)

    async def execute(self, sql: str, params: Sequence[Any] = ()) -> None:
        text, values = rewrite_placeholders(sql, params)
        adapted = [_adapt_psycopg(value) for value in values]
        connection = self._connection
        if connection is not None:
            await connection.execute(text, adapted if adapted else None)
            return
        pool = self._pool
        if pool is None:
            raise TypeError("PsycopgExecutor has neither a connection nor a pool")
        async with pool.connection() as pooled:
            await pooled.execute(text, adapted if adapted else None)


class AsyncpgExecutor:
    """Adapt ``asyncpg`` connections and pools to :class:`PgExecutor`."""

    def __init__(self, connection_or_pool: Any, *, host_transaction: bool = False) -> None:
        self.host_transaction = host_transaction
        self._target = connection_or_pool

    async def fetch_val(self, sql: str, params: Sequence[Any] = ()) -> Any:
        payload = [_adapt_asyncpg(value) for value in params]
        value = await self._target.fetchval(sql, *payload)
        return _decode_asyncpg(value)

    async def execute(self, sql: str, params: Sequence[Any] = ()) -> None:
        payload = [_adapt_asyncpg(value) for value in params]
        await self._target.execute(sql, *payload)


class _ReboundExecutor:
    """Delegate to an existing executor while overriding ``host_transaction``."""

    def __init__(self, inner: PgExecutor, *, host_transaction: bool) -> None:
        self._inner = inner
        self.host_transaction = host_transaction

    async def fetch_val(self, sql: str, params: Sequence[Any] = ()) -> Any:
        return await self._inner.fetch_val(sql, params)

    async def execute(self, sql: str, params: Sequence[Any] = ()) -> None:
        await self._inner.execute(sql, params)


def psycopg_executor(
    connection_or_pool: Any,
    *,
    host_transaction: bool = False,
) -> PsycopgExecutor:
    return PsycopgExecutor(connection_or_pool, host_transaction=host_transaction)


def asyncpg_executor(
    connection_or_pool: Any,
    *,
    host_transaction: bool = False,
) -> AsyncpgExecutor:
    return AsyncpgExecutor(connection_or_pool, host_transaction=host_transaction)


def wrap_executor(connection_or_pool: Any, *, host_transaction: bool = False) -> PgExecutor:
    """Recognize a :class:`PgExecutor`, a psycopg object or an asyncpg object."""

    if callable(getattr(connection_or_pool, "fetch_val", None)) and callable(
        getattr(connection_or_pool, "execute", None)
    ):
        return _ReboundExecutor(
            cast(PgExecutor, connection_or_pool), host_transaction=host_transaction
        )
    if callable(getattr(connection_or_pool, "fetchval", None)):
        return AsyncpgExecutor(connection_or_pool, host_transaction=host_transaction)
    if hasattr(connection_or_pool, "connection") or hasattr(connection_or_pool, "cursor"):
        return PsycopgExecutor(connection_or_pool, host_transaction=host_transaction)
    raise TypeError(
        "wrap_executor expects a PgExecutor, psycopg AsyncConnection/AsyncConnectionPool "
        "or asyncpg Connection/Pool"
    )


async def maybe_await(value: Any) -> Any:
    """Await ``value`` when it is awaitable, otherwise return it unchanged."""

    if inspect.isawaitable(value):
        return await value
    return value


__all__ = [
    "AsyncpgExecutor",
    "PgExecutor",
    "PsycopgExecutor",
    "SavepointCounter",
    "asyncpg_executor",
    "maybe_await",
    "psycopg_executor",
    "rewrite_placeholders",
    "run_in_savepoint",
    "wrap_executor",
]
