"""Boundary validation (AGENTS.md: validate at the boundary, reject don't sanitize)."""

from __future__ import annotations

import re
import unicodedata
from typing import Final

from .errors import FsErrorFields, HoltFsError

MAX_SEGMENT_BYTES: Final[int] = 255

_SCHEMA_IDENT = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_UUID = re.compile(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
_RESERVED_PREFIXES: Final[tuple[str, ...]] = ("content/", "staging/")


def _has_control_char(value: str) -> bool:
    return any(unicodedata.category(ch) == "Cc" for ch in value)


def _reject_path(value: str, message: str, hint: str) -> HoltFsError:
    return HoltFsError(
        FsErrorFields(
            code="invalid_path",
            message=message,
            hint=hint,
            path="<empty>" if value == "" else value,
            constraint="workspace_path",
            retryable=False,
        )
    )


def validate_workspace_path(value: object) -> str:
    """Validate and return a canonical absolute workspace path."""

    if not isinstance(value, str):
        raise _reject_path("", "path must be a string", "pass an absolute workspace path")
    if value == "":
        raise _reject_path(value, "path is empty", "use `/` for the workspace root")
    if not value.startswith("/"):
        raise _reject_path(value, "path is relative", "paths must start with `/`")
    if _has_control_char(value):
        raise _reject_path(
            value,
            "path contains a control character",
            "remove the control character; control characters are rejected, not escaped",
        )
    if len(value) > 1 and value.endswith("/"):
        raise _reject_path(value, "path has a trailing `/`", "drop the trailing slash")
    if value != "/":
        for segment in value.split("/")[1:]:
            if segment == "":
                raise _reject_path(
                    value,
                    "path contains an empty segment",
                    "remove duplicate `/` separators",
                )
            if segment in {".", ".."}:
                raise _reject_path(
                    value,
                    "path contains `.` or `..`",
                    "resolve `.` and `..` before calling; they are rejected, not normalized",
                )
            if len(segment.encode("utf-8")) > MAX_SEGMENT_BYTES:
                raise _reject_path(
                    value,
                    f"segment exceeds {MAX_SEGMENT_BYTES} bytes",
                    "shorten the file or directory name",
                )
    return value


def validate_uuid(value: object, constraint: str = "uuid") -> str:
    if not isinstance(value, str) or _UUID.fullmatch(value) is None:
        raise HoltFsError(
            FsErrorFields(
                code="invalid_input",
                message=f"invalid UUID: {value!s}",
                hint="pass a canonical UUID string, e.g. 0198c511-4328-7a41-8ea2-cb554956d245",
                path=None,
                constraint=constraint,
                retryable=False,
            )
        )
    return value


def validate_actor(actor: object) -> str:
    if not isinstance(actor, str) or actor == "":
        raise HoltFsError(
            FsErrorFields(
                code="invalid_input",
                message="actor must be a non-empty string",
                hint="pass an actor such as `agent:<session>/<turn>`",
                path=None,
                constraint="actor",
                retryable=False,
            )
        )
    if _has_control_char(actor):
        raise HoltFsError(
            FsErrorFields(
                code="invalid_input",
                message="actor contains a control character",
                hint="remove control characters from the actor identity",
                path=None,
                constraint="actor",
                retryable=False,
            )
        )
    return actor


def validate_schema_name(schema: object) -> str:
    if not isinstance(schema, str) or _SCHEMA_IDENT.fullmatch(schema) is None:
        raise HoltFsError(
            FsErrorFields(
                code="invalid_input",
                message=f"invalid PostgreSQL identifier: {schema!s}",
                hint="use characters matching [A-Za-z_][A-Za-z0-9_]*",
                path=None,
                constraint="pg_identifier",
                retryable=False,
            )
        )
    return schema


def quote_pg_ident(ident: str) -> str:
    validate_schema_name(ident)
    return f'"{ident}"'


def validate_object_key(key: object, constraint: str = "object_key") -> str:
    if not isinstance(key, str) or key == "":
        raise HoltFsError(
            FsErrorFields(
                code="invalid_path",
                message="object key must be a non-empty string",
                hint="pass a relative object key without a leading slash",
                path=None,
                constraint=constraint,
                retryable=False,
            )
        )
    if key.startswith("/") or "\u0000" in key or _has_control_char(key):
        raise HoltFsError(
            FsErrorFields(
                code="invalid_path",
                message="object key is not a canonical relative key",
                hint="use a relative key with no leading slash, NUL, or control characters",
                path=None,
                constraint=constraint,
                retryable=False,
            )
        )
    for segment in key.split("/"):
        if segment in {"", ".", ".."}:
            raise HoltFsError(
                FsErrorFields(
                    code="invalid_path",
                    message="object key contains an empty, `.` or `..` segment",
                    hint="remove empty/`.`/`..` segments from the key",
                    path=None,
                    constraint=constraint,
                    retryable=False,
                )
            )
    return key


def validate_adopted_object_key(key: object) -> str:
    normalized = validate_object_key(key, "adopted_object_key")
    for prefix in _RESERVED_PREFIXES:
        stem = prefix[:-1]
        if normalized == stem or normalized.startswith(prefix):
            raise HoltFsError(
                FsErrorFields(
                    code="invalid_input",
                    message=f"reserved managed prefix cannot be adopted: {prefix}",
                    hint="adopt only host-owned objects outside `content/` and `staging/`",
                    path=None,
                    constraint="adopted_object_key",
                    retryable=False,
                )
            )
    return normalized


def validate_name_glob(glob: object) -> str:
    if not isinstance(glob, str) or glob == "" or "/" in glob or _has_control_char(glob):
        raise HoltFsError(
            FsErrorFields(
                code="invalid_input",
                message="invalid basename glob",
                hint="use a non-empty find pattern without `/` or control characters",
                path=None,
                constraint="name_glob",
                retryable=False,
            )
        )
    return glob


def validate_grep_pattern(pattern: object) -> str:
    if not isinstance(pattern, str) or pattern == "" or _has_control_char(pattern):
        raise HoltFsError(
            FsErrorFields(
                code="invalid_input",
                message="invalid grep pattern",
                hint="pass a non-empty pattern without control characters",
                path=None,
                constraint="grep_pattern",
                retryable=False,
            )
        )
    return pattern


def parent_path(path: str) -> str:
    index = path.rfind("/")
    return "/" if index <= 0 else path[:index]


def base_name(path: str) -> str:
    index = path.rfind("/")
    return path[index + 1 :]


def join_path(parent: str, segment: str) -> str:
    return f"/{segment}" if parent == "/" else f"{parent}/{segment}"
