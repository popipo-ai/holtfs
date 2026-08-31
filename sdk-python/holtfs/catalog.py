"""Side-effect-free discovery for the restricted Rust L2 shell."""

from __future__ import annotations

import json
from typing import cast

from . import _native
from .errors import HoltFsError, map_native_error
from .types import CommandCatalog


def builtin_command_catalog() -> CommandCatalog:
    """Return the command contract without constructing or opening a client."""

    try:
        encoded = _native.builtin_command_catalog_json()
    except BaseException as error:
        mapped = map_native_error(error)
        raise mapped from error
    try:
        decoded: object = json.loads(encoded)
        if not _valid_catalog(decoded):
            raise TypeError("invalid command catalog shape")
        return cast(CommandCatalog, decoded)
    except (TypeError, ValueError, json.JSONDecodeError) as error:
        raise HoltFsError(
            code="internal",
            message="failed to decode native command catalog",
            hint=None,
            path=None,
            constraint="native_boundary",
            retryable=False,
        ) from error


def _valid_catalog(value: object) -> bool:
    if not isinstance(value, dict):
        return False
    fields = cast(dict[str, object], value)
    commands = fields.get("commands")
    fingerprint = fields.get("fingerprint")
    return (
        isinstance(fields.get("schema_version"), int)
        and fields.get("surface_id") == "holtfs.shell.rust-l2"
        and isinstance(fingerprint, str)
        and fingerprint.startswith("sha256:")
        and isinstance(commands, list)
        and commands != []
    )
