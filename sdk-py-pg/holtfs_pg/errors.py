"""Structured HoltFS errors and the SQLSTATE/DETAIL unwrapping contract.

Only ``SQLSTATE`` and the sanitized ``DETAIL`` JSON are consulted.  Raw driver
messages, ``CONTEXT``/``where`` payloads, table names and SQL fragments are
never copied into a returned error; the original exception is preserved on
``__cause__`` for host logging only (0024 §5).
"""

from __future__ import annotations

import json
from dataclasses import asdict, dataclass
from typing import Any, cast

PG_SQLSTATE_TO_CODE: dict[str, str] = {
    "P0101": "not_found",
    "P0102": "already_exists",
    "P0103": "conflict",
    "P0104": "idempotency_conflict",
    "P0105": "unsupported",
    "P0106": "unsupported_syntax",
    "P0107": "invalid_input",
    "P0108": "invalid_path",
    "P0109": "wrong_kind",
    "P0110": "not_empty",
    "P0111": "quota_exceeded",
    "P0112": "is_directory",
    "P0113": "timeout",
    "P0114": "backend",
    "P0115": "dialect_mismatch",
    "P0116": "schema_missing",
    "P0117": "schema_version_too_old",
    "P0118": "layout_invalid",
    "P0119": "layout_contract_violation",
    "P0120": "internal",
}

CODE_TO_PG_SQLSTATE: dict[str, str] = {code: state for state, code in PG_SQLSTATE_TO_CODE.items()}


@dataclass(frozen=True, slots=True)
class FsErrorFields:
    """The six stable fields every HoltFS error carries (0024 §5.2)."""

    code: str
    message: str
    hint: str | None = None
    path: str | None = None
    constraint: str | None = None
    retryable: bool = False


class HoltFsError(Exception):
    """Stable, machine-readable filesystem failure."""

    __slots__ = ("code", "hint", "path", "constraint", "retryable")

    code: str
    hint: str | None
    path: str | None
    constraint: str | None
    retryable: bool

    def __init__(self, fields: FsErrorFields, *, cause: BaseException | None = None) -> None:
        super().__init__(fields.message)
        self.code = fields.code
        self.hint = fields.hint
        self.path = fields.path
        self.constraint = fields.constraint
        self.retryable = fields.retryable
        if cause is not None:
            self.__cause__ = cause

    @property
    def message(self) -> str:
        return str(self.args[0]) if self.args else ""

    def to_dict(self) -> dict[str, Any]:
        fields = FsErrorFields(
            code=self.code,
            message=self.message,
            hint=self.hint,
            path=self.path,
            constraint=self.constraint,
            retryable=self.retryable,
        )
        return asdict(fields)

    def to_json_line(self) -> str:
        return json.dumps(self.to_dict(), separators=(",", ":"), ensure_ascii=False) + "\n"

    def __str__(self) -> str:
        return self.message


def _detail_from_driver(exc: BaseException) -> str | None:
    """Read the sanitized DETAIL without ever touching CONTEXT/where.

    ``psycopg`` 3 exposes it as ``exc.diag.message_detail``; ``asyncpg``
    exposes ``exc.detail``.
    """

    diag = getattr(exc, "diag", None)
    if diag is not None:
        detail = getattr(diag, "message_detail", None)
        if isinstance(detail, str):
            return detail
        return None
    detail = getattr(exc, "detail", None)
    if isinstance(detail, str):
        return detail
    return None


def _sqlstate_from_driver(exc: BaseException) -> str | None:
    state = getattr(exc, "sqlstate", None)
    if isinstance(state, str):
        return state
    code = getattr(exc, "code", None)
    if isinstance(code, str):
        return code
    return None


def malformed_detail(code: str, cause: BaseException) -> HoltFsError:
    return HoltFsError(
        FsErrorFields(
            code=code,
            message="the PostgreSQL function kernel returned a malformed error detail",
            hint=None,
            path=None,
            constraint="kernel_error_detail",
            retryable=False,
        ),
        cause=cause,
    )


def _decode_detail(code: str, detail: str | None, cause: BaseException) -> HoltFsError:
    if detail is None:
        return malformed_detail(code, cause)
    try:
        parsed: Any = json.loads(detail)
    except (ValueError, TypeError):
        return malformed_detail(code, cause)
    if not isinstance(parsed, dict):
        return malformed_detail(code, cause)
    parsed_map = cast(dict[str, Any], parsed)
    parsed_code = parsed_map.get("code")
    parsed_message = parsed_map.get("message")
    if not isinstance(parsed_code, str) or not isinstance(parsed_message, str):
        return malformed_detail(code, cause)

    hint = parsed_map.get("hint")
    path = parsed_map.get("path")
    constraint = parsed_map.get("constraint")
    retryable = parsed_map.get("retryable")
    return HoltFsError(
        FsErrorFields(
            code=parsed_code,
            message=parsed_message,
            hint=hint if isinstance(hint, str) else None,
            path=path if isinstance(path, str) else None,
            constraint=constraint if isinstance(constraint, str) else None,
            retryable=retryable if isinstance(retryable, bool) else False,
        ),
        cause=cause,
    )


def map_pg_error(op: str, exc: BaseException) -> HoltFsError:
    """Map a driver error to a :class:`HoltFsError`.

    Only ``SQLSTATE`` and the sanitized ``DETAIL`` JSON are consulted.  The
    raw driver message never reaches the returned error.
    """

    if isinstance(exc, HoltFsError):
        return exc
    state = _sqlstate_from_driver(exc)
    if state is not None:
        code = PG_SQLSTATE_TO_CODE.get(state)
        if code is not None:
            return _decode_detail(code, _detail_from_driver(exc), exc)
        if state == "57014":
            return HoltFsError(
                FsErrorFields(
                    code="timeout",
                    message=f"{op}: database query timed out",
                    hint="narrow the operation or raise the statement timeout",
                    path=None,
                    constraint="statement_timeout",
                    retryable=True,
                ),
                cause=exc,
            )
    return HoltFsError(
        FsErrorFields(
            code="backend",
            message=f"{op}: the database rejected the request",
            hint="the failure is sanitized; retry, then inspect host logs if it persists",
            path=None,
            constraint="backend",
            retryable=True,
        ),
        cause=exc,
    )


def map_kernel_probe_error(op: str, exc: BaseException) -> HoltFsError:
    """Open-time probe mapping: a missing function/schema fails closed."""

    if isinstance(exc, HoltFsError):
        return exc
    state = _sqlstate_from_driver(exc)
    if state in {"42883", "3F000", "42P01"}:
        return HoltFsError(
            FsErrorFields(
                code="schema_missing",
                message=f"{op}: the PostgreSQL function kernel is not installed in this schema",
                hint="run `holtfs migrate up` (or `holtfs kernel emit`) before opening the client",
                path=None,
                constraint="pg_kernel",
                retryable=False,
            ),
            cause=exc,
        )
    return map_pg_error(op, exc)


def unsupported(constraint: str, message: str) -> HoltFsError:
    return HoltFsError(
        FsErrorFields(
            code="unsupported",
            message=message,
            hint="check capabilities() before relying on this operation",
            path=None,
            constraint=constraint,
            retryable=False,
        )
    )


def invalid_input(message: str, constraint: str) -> HoltFsError:
    return HoltFsError(
        FsErrorFields(
            code="invalid_input",
            message=message,
            hint=None,
            path=None,
            constraint=constraint,
            retryable=False,
        )
    )
