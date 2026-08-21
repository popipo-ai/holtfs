"""Stable public exception contract."""

from __future__ import annotations

import json
from typing import TypedDict, cast

from . import _native

_NATIVE_ERROR_PREFIX = "HOLTFS_STRUCTURED_ERROR:"


class _ErrorPayload(TypedDict):
    code: str
    message: str
    hint: str | None
    path: str | None
    constraint: str | None
    retryable: bool


class HoltFsError(Exception):
    """Machine-readable six-field filesystem failure."""

    __slots__ = ("_code", "_hint", "_path", "_constraint", "_retryable")

    def __init__(
        self,
        *,
        code: str,
        message: str,
        hint: str | None,
        path: str | None,
        constraint: str | None,
        retryable: bool,
    ) -> None:
        super().__init__(message)
        self._code = code
        self._hint = hint
        self._path = path
        self._constraint = constraint
        self._retryable = retryable

    @property
    def code(self) -> str:
        return self._code

    @property
    def message(self) -> str:
        return str(self)

    @property
    def hint(self) -> str | None:
        return self._hint

    @property
    def path(self) -> str | None:
        return self._path

    @property
    def constraint(self) -> str | None:
        return self._constraint

    @property
    def retryable(self) -> bool:
        return self._retryable

    def to_dict(self) -> dict[str, object]:
        return {
            "code": self.code,
            "message": self.message,
            "hint": self.hint,
            "path": self.path,
            "constraint": self.constraint,
            "retryable": self.retryable,
        }


class ClientClosedError(Exception):
    """Raised when work starts after close has begun."""


def invalid_input(message: str, constraint: str) -> HoltFsError:
    return HoltFsError(
        code="invalid_input",
        message=message,
        hint=None,
        path=None,
        constraint=constraint,
        retryable=False,
    )


def map_native_error(error: BaseException) -> BaseException:
    if not isinstance(error, _native.NativeError):
        return error
    message = str(error)
    marker = message.find(_NATIVE_ERROR_PREFIX)
    if marker < 0:
        return HoltFsError(
            code="internal",
            message="native SDK error did not contain a structured payload",
            hint=None,
            path=None,
            constraint="native_boundary",
            retryable=False,
        )
    try:
        decoded: object = json.loads(message[marker + len(_NATIVE_ERROR_PREFIX) :])
        if not isinstance(decoded, dict):
            raise TypeError("invalid structured error shape")
        fields = cast(dict[str, object], decoded)
        code = fields.get("code")
        public_message = fields.get("message")
        hint = fields.get("hint")
        path = fields.get("path")
        constraint = fields.get("constraint")
        retryable = fields.get("retryable")
        if (
            not isinstance(code, str)
            or not isinstance(public_message, str)
            or not (isinstance(hint, str) or hint is None)
            or not (isinstance(path, str) or path is None)
            or not (isinstance(constraint, str) or constraint is None)
            or not isinstance(retryable, bool)
        ):
            raise TypeError("invalid structured error fields")
        payload: _ErrorPayload = {
            "code": code,
            "message": public_message,
            "hint": hint,
            "path": path,
            "constraint": constraint,
            "retryable": retryable,
        }
        return HoltFsError(
            code=payload["code"],
            message=payload["message"],
            hint=payload["hint"],
            path=payload["path"],
            constraint=payload["constraint"],
            retryable=payload["retryable"],
        )
    except (TypeError, ValueError, json.JSONDecodeError):
        return HoltFsError(
            code="internal",
            message="failed to decode native structured error",
            hint=None,
            path=None,
            constraint="native_boundary",
            retryable=False,
        )
