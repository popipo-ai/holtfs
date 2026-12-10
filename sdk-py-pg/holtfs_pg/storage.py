"""Storage backends and the ``Managed | Borrowed`` locator defense (0015 §2.4)."""

from __future__ import annotations

import asyncio
import inspect
from collections.abc import Sequence
from dataclasses import dataclass
from datetime import datetime, timezone
from typing import Any, Literal, Protocol, cast

from .errors import FsErrorFields, HoltFsError, unsupported
from .validate import validate_object_key


@dataclass(frozen=True, slots=True)
class ManagedLocator:
    """A HoltFS-owned object; managed prefixes are applied by the adapter."""

    logical_key: str
    kind: Literal["managed"] = "managed"


@dataclass(frozen=True, slots=True)
class BorrowedLocator:
    """A host-owned object; borrowed keys are passed through untouched."""

    object_key: str
    kind: Literal["borrowed"] = "borrowed"


ObjectLocator = ManagedLocator | BorrowedLocator


@dataclass(frozen=True, slots=True)
class StorageCapabilities:
    get: bool
    put: bool
    list: bool
    presign_get: bool
    presign_put: bool


@dataclass(frozen=True, slots=True)
class StorageObject:
    key: str
    size_bytes: int
    last_modified: datetime


class StorageBackend(Protocol):
    """Thin storage contract used by external (``content/…``) file content."""

    def capabilities(self) -> StorageCapabilities: ...

    async def put(self, locator: ObjectLocator, data: bytes, content_type: str) -> None: ...

    async def get(self, locator: ObjectLocator) -> bytes: ...

    async def head(self, locator: ObjectLocator) -> StorageObject: ...

    async def copy(self, source: ObjectLocator, destination: ObjectLocator) -> None: ...

    async def delete(self, locator: ObjectLocator) -> None: ...

    async def list_objects(self, prefix: str) -> list[StorageObject]: ...

    async def presign_get(self, locator: ObjectLocator, ttl_sec: int) -> str: ...

    async def presign_put(
        self, locator: ObjectLocator, ttl_sec: int, content_type: str
    ) -> str: ...


def normalize_prefix(prefix: str | None) -> str:
    if prefix is None or prefix == "":
        return ""
    return prefix[:-1] if prefix.endswith("/") else prefix


def physical_managed_key(prefix: str, logical_key: str) -> str:
    return logical_key if prefix == "" else f"{prefix}/{logical_key}"


def _is_borrowed(locator: ObjectLocator) -> bool:
    return locator.kind == "borrowed"


def _locator_key(locator: ObjectLocator) -> str:
    return locator.logical_key if locator.kind == "managed" else locator.object_key


def _field(value: Any, name: str, default: Any = None) -> Any:
    """Read one field from a dict-or-object backend response."""

    if isinstance(value, dict):
        return cast(dict[str, Any], value).get(name, default)
    return getattr(value, name, default)


def _borrowed_write_refusal(op: str) -> HoltFsError:
    return unsupported(
        "borrowed_content",
        f"{op} is not allowed on borrowed content; HoltFS owns managed objects only",
    )


def _require_staging_locator(locator: ObjectLocator) -> None:
    if locator.kind != "managed" or not locator.logical_key.startswith("staging/"):
        raise HoltFsError(
            FsErrorFields(
                code="invalid_input",
                message="presigned PUT is limited to managed `staging/` keys",
                hint="request an upload through `request_upload`",
                path=None,
                constraint="presign_put_scope",
                retryable=False,
            )
        )


def storage_backend_error(op: str, cause: BaseException | None) -> HoltFsError:
    not_found = False
    if cause is not None:
        name = getattr(cause, "name", None)
        status = getattr(cause, "status", None)
        status_code = getattr(cause, "status_code", None)
        if name == "NoSuchKey" or status == 404 or status_code == 404:
            not_found = True
        metadata = getattr(cause, "$metadata", None)
        if isinstance(metadata, dict) and cast(dict[str, Any], metadata).get(
            "httpStatusCode"
        ) == 404:
            not_found = True
        code = getattr(cause, "code", None)
        if code in {"NoSuchKey", "NotFound", "nosuchkey"}:
            not_found = True
    if not_found:
        return HoltFsError(
            FsErrorFields(
                code="not_found",
                message=f"{op}: object not found",
                hint="the object may have been deleted; re-read the node",
                path=None,
                constraint="object",
                retryable=False,
            ),
            cause=cause,
        )
    return HoltFsError(
        FsErrorFields(
            code="backend",
            message=f"{op}: the object storage backend rejected the request",
            hint="the failure is sanitized; retry, then inspect host logs if it persists",
            path=None,
            constraint="storage_backend",
            retryable=True,
        ),
        cause=cause,
    )


def _validate_locator(locator: ObjectLocator) -> ObjectLocator:
    if locator.kind == "managed":
        validate_object_key(locator.logical_key, "object_locator")
    else:
        validate_object_key(locator.object_key, "object_locator")
    return locator


def guard_storage_backend(inner: StorageBackend, *, managed_prefix: str = "") -> StorageBackend:
    """Enforce the §2.4 locator defense and apply the managed prefix.

    The wrapped backend receives **physical** keys: managed locators already
    carry ``managed_prefix``, borrowed locators are passed through untouched.
    Borrowed objects never accept writes, deletes, copy destinations or
    presigned PUTs; presigned PUT is limited to managed ``staging/`` keys.
    """

    prefix = normalize_prefix(managed_prefix)

    def to_physical(locator: ObjectLocator) -> ObjectLocator:
        _validate_locator(locator)
        if locator.kind == "managed":
            return ManagedLocator(physical_managed_key(prefix, locator.logical_key))
        return locator

    def to_logical(physical: str) -> str:
        if prefix == "":
            return physical
        marker = f"{prefix}/"
        return physical[len(marker) :] if physical.startswith(marker) else physical

    class _Guarded:
        def capabilities(self) -> StorageCapabilities:
            return inner.capabilities()

        async def put(self, locator: ObjectLocator, data: bytes, content_type: str) -> None:
            if _is_borrowed(locator):
                raise _borrowed_write_refusal("put")
            await inner.put(to_physical(locator), data, content_type)

        async def get(self, locator: ObjectLocator) -> bytes:
            return await inner.get(to_physical(locator))

        async def head(self, locator: ObjectLocator) -> StorageObject:
            obj = await inner.head(to_physical(locator))
            return StorageObject(
                key=to_logical(obj.key),
                size_bytes=obj.size_bytes,
                last_modified=obj.last_modified,
            )

        async def copy(
            self, source: ObjectLocator, destination: ObjectLocator
        ) -> None:
            if _is_borrowed(destination):
                raise _borrowed_write_refusal("copy")
            await inner.copy(to_physical(source), to_physical(destination))

        async def delete(self, locator: ObjectLocator) -> None:
            if _is_borrowed(locator):
                raise _borrowed_write_refusal("delete")
            await inner.delete(to_physical(locator))

        async def list_objects(self, prefix_key: str) -> list[StorageObject]:
            if prefix_key != "":
                stem = prefix_key[:-1] if prefix_key.endswith("/") else prefix_key
                validate_object_key(stem)
            physical = prefix_key if prefix == "" else f"{prefix}/{prefix_key}"
            objects = await inner.list_objects(physical)
            return [
                StorageObject(
                    key=to_logical(obj.key),
                    size_bytes=obj.size_bytes,
                    last_modified=obj.last_modified,
                )
                for obj in objects
            ]

        async def presign_get(self, locator: ObjectLocator, ttl_sec: int) -> str:
            if not inner.capabilities().presign_get:
                raise unsupported(
                    "presign_get", "this storage backend cannot presign GET requests"
                )
            return await inner.presign_get(to_physical(locator), ttl_sec)

        async def presign_put(
            self, locator: ObjectLocator, ttl_sec: int, content_type: str
        ) -> str:
            if not inner.capabilities().presign_put:
                raise unsupported(
                    "presign_put", "this storage backend cannot presign PUT requests"
                )
            if locator.kind != "managed" or not locator.logical_key.startswith("staging/"):
                raise HoltFsError(
                    FsErrorFields(
                        code="invalid_input",
                        message="presigned PUT is limited to managed `staging/` keys",
                        hint=(
                            "request an upload through `request_upload`; do not presign "
                            "content/ or borrowed keys"
                        ),
                        path=None,
                        constraint="presign_put_scope",
                        retryable=False,
                    )
                )
            return await inner.presign_put(to_physical(locator), ttl_sec, content_type)

    return cast(StorageBackend, _Guarded())


def _utcnow() -> datetime:
    return datetime.now(timezone.utc)


def _parse_timestamp(value: Any) -> datetime:
    if isinstance(value, datetime):
        return value if value.tzinfo is not None else value.replace(tzinfo=timezone.utc)
    if isinstance(value, str):
        try:
            parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
        except ValueError:
            return datetime.fromtimestamp(0, tz=timezone.utc)
        return parsed if parsed.tzinfo is not None else parsed.replace(tzinfo=timezone.utc)
    return datetime.fromtimestamp(0, tz=timezone.utc)


# ---------------------------------------------------------------------------
# In-memory backend
# ---------------------------------------------------------------------------


@dataclass(frozen=True, slots=True)
class _MemoryObject:
    data: bytes
    last_modified: datetime


class MemoryStorage:
    """In-memory managed backend with optional deterministic presign URLs."""

    def __init__(self, managed_prefix: str = "", *, presign: bool = False) -> None:
        self._prefix = normalize_prefix(managed_prefix)
        self._presign = presign
        self._objects: dict[str, _MemoryObject] = {}

    def _physical(self, locator: ObjectLocator) -> str:
        return (
            physical_managed_key(self._prefix, locator.logical_key)
            if locator.kind == "managed"
            else locator.object_key
        )

    def capabilities(self) -> StorageCapabilities:
        return StorageCapabilities(
            get=True,
            put=True,
            list=True,
            presign_get=self._presign,
            presign_put=self._presign,
        )

    async def put(self, locator: ObjectLocator, data: bytes, content_type: str) -> None:
        if _is_borrowed(locator):
            raise _borrowed_write_refusal("put")
        self._objects[self._physical(locator)] = _MemoryObject(bytes(data), _utcnow())

    async def get(self, locator: ObjectLocator) -> bytes:
        obj = self._objects.get(self._physical(locator))
        if obj is None:
            raise storage_backend_error("get", _NoSuchKey())
        return obj.data

    async def head(self, locator: ObjectLocator) -> StorageObject:
        obj = self._objects.get(self._physical(locator))
        if obj is None:
            raise storage_backend_error("head", _NoSuchKey())
        return StorageObject(
            key=_locator_key(locator),
            size_bytes=len(obj.data),
            last_modified=obj.last_modified,
        )

    async def copy(self, source: ObjectLocator, destination: ObjectLocator) -> None:
        if _is_borrowed(destination):
            raise _borrowed_write_refusal("copy")
        obj = self._objects.get(self._physical(source))
        if obj is None:
            raise storage_backend_error("copy", _NoSuchKey())
        self._objects[self._physical(destination)] = _MemoryObject(obj.data, _utcnow())

    async def delete(self, locator: ObjectLocator) -> None:
        if _is_borrowed(locator):
            raise _borrowed_write_refusal("delete")
        self._objects.pop(self._physical(locator), None)

    async def list_objects(self, prefix: str) -> list[StorageObject]:
        physical = prefix if self._prefix == "" else f"{self._prefix}/{prefix}"
        out: list[StorageObject] = []
        for key, obj in self._objects.items():
            if key.startswith(physical):
                logical = (
                    key[len(self._prefix) + 1 :]
                    if self._prefix != "" and key.startswith(f"{self._prefix}/")
                    else key
                )
                out.append(StorageObject(logical, len(obj.data), obj.last_modified))
        return out

    async def presign_get(self, locator: ObjectLocator, ttl_sec: int) -> str:
        if not self._presign:
            raise unsupported("presign_get", "this storage backend cannot presign GET requests")
        return f"memory://{self._physical(locator)}?ttl={ttl_sec}"

    async def presign_put(
        self, locator: ObjectLocator, ttl_sec: int, content_type: str
    ) -> str:
        if not self._presign:
            raise unsupported("presign_put", "this storage backend cannot presign PUT requests")
        if locator.kind != "managed" or not locator.logical_key.startswith("staging/"):
            raise HoltFsError(
                FsErrorFields(
                    code="invalid_input",
                    message="presigned PUT is limited to managed `staging/` keys",
                    hint="request an upload through `request_upload`",
                    path=None,
                    constraint="presign_put_scope",
                    retryable=False,
                )
            )
        encoded = content_type.replace("%", "%25").replace("&", "%26").replace("=", "%3D")
        return (
            f"memory://{self._physical(locator)}?ttl={ttl_sec}&content-type={encoded}"
        )

    def seed_borrowed(
        self,
        object_key: str,
        data: bytes,
        last_modified: datetime | None = None,
    ) -> None:
        """Seed a borrowed (host-owned) object without going through the write guard."""

        validate_object_key(object_key, "object_key")
        self._objects[object_key] = _MemoryObject(bytes(data), last_modified or _utcnow())

    def seed_managed(
        self,
        logical_key: str,
        data: bytes,
        last_modified: datetime | None = None,
    ) -> None:
        validate_object_key(logical_key, "object_key")
        self._objects[physical_managed_key(self._prefix, logical_key)] = _MemoryObject(
            bytes(data), last_modified or _utcnow()
        )

    def set_object_age_for_test(self, key: str, last_modified: datetime) -> None:
        physical = (
            key
            if self._prefix == "" or key.startswith(f"{self._prefix}/")
            else physical_managed_key(self._prefix, key)
        )
        obj = self._objects.get(physical)
        if obj is None:
            raise KeyError(f"memory object not found: {key}")
        self._objects[physical] = _MemoryObject(obj.data, last_modified)


class _NoSuchKey(Exception):
    name = "NoSuchKey"


async def _call(target: Any, name: str, *args: Any, **kwargs: Any) -> Any:
    """Call a sync or async backend method without blocking the event loop."""

    method = getattr(target, name)
    if inspect.iscoroutinefunction(method):
        return await method(*args, **kwargs)
    result = await asyncio.to_thread(method, *args, **kwargs)
    return await result if inspect.isawaitable(result) else result


def _is_bytes_like(value: object) -> bool:
    return isinstance(value, (bytes, bytearray, memoryview))


async def _read_body(body: Any) -> bytes:
    if _is_bytes_like(body):
        return bytes(body)
    reader = getattr(body, "read", None)
    if reader is None:
        raise storage_backend_error("get", TypeError("unsupported response body"))
    if inspect.iscoroutinefunction(reader):
        data = await reader()
    else:
        data = await asyncio.to_thread(reader)
        if inspect.isawaitable(data):
            data = await data
    if isinstance(data, str):
        return data.encode("utf-8")
    if _is_bytes_like(data):
        return bytes(data)
    raise storage_backend_error("get", TypeError("unsupported response body"))


# ---------------------------------------------------------------------------
# Amazon S3 / S3-compatible
# ---------------------------------------------------------------------------


class S3Storage:
    """Wrap a boto3/aioboto3 S3 client with the managed/borrowed locator defense."""

    def __init__(
        self,
        client: Any,
        *,
        bucket: str,
        managed_prefix: str = "",
        presign: Any | None = None,
    ) -> None:
        self._client = client
        self._bucket = bucket
        self._presign = presign
        self._prefix = normalize_prefix(managed_prefix)

    def _key(self, locator: ObjectLocator) -> str:
        _validate_locator(locator)
        return (
            physical_managed_key(self._prefix, locator.logical_key)
            if locator.kind == "managed"
            else locator.object_key
        )

    def capabilities(self) -> StorageCapabilities:
        return StorageCapabilities(
            get=True,
            put=True,
            list=True,
            presign_get=self._presign is not None
            or callable(getattr(self._client, "generate_presigned_url", None)),
            presign_put=self._presign is not None
            or callable(getattr(self._client, "generate_presigned_url", None)),
        )

    async def put(self, locator: ObjectLocator, data: bytes, content_type: str) -> None:
        if _is_borrowed(locator):
            raise _borrowed_write_refusal("put")
        try:
            await _call(
                self._client,
                "put_object",
                Bucket=self._bucket,
                Key=self._key(locator),
                Body=data,
                ContentType=content_type,
            )
        except HoltFsError:
            raise
        except BaseException as exc:  # noqa: BLE001 - sanitized below
            raise storage_backend_error("put", exc) from exc

    async def get(self, locator: ObjectLocator) -> bytes:
        try:
            response = await _call(
                self._client,
                "get_object",
                Bucket=self._bucket,
                Key=self._key(locator),
            )
            body = _field(response, "Body")
            return await _read_body(body)
        except HoltFsError:
            raise
        except BaseException as exc:  # noqa: BLE001 - sanitized below
            raise storage_backend_error("get", exc) from exc

    async def head(self, locator: ObjectLocator) -> StorageObject:
        try:
            response = await _call(
                self._client,
                "head_object",
                Bucket=self._bucket,
                Key=self._key(locator),
            )
            size = _field(response, "ContentLength", 0)
            modified = _field(response, "LastModified")
            return StorageObject(
                key=_locator_key(locator),
                size_bytes=int(size or 0),
                last_modified=_parse_timestamp(modified),
            )
        except HoltFsError:
            raise
        except BaseException as exc:  # noqa: BLE001 - sanitized below
            raise storage_backend_error("head", exc) from exc

    async def copy(self, source: ObjectLocator, destination: ObjectLocator) -> None:
        if _is_borrowed(destination):
            raise _borrowed_write_refusal("copy")
        try:
            await _call(
                self._client,
                "copy_object",
                Bucket=self._bucket,
                Key=self._key(destination),
                CopySource=f"{self._bucket}/{self._key(source)}",
            )
        except HoltFsError:
            raise
        except BaseException as exc:  # noqa: BLE001 - sanitized below
            raise storage_backend_error("copy", exc) from exc

    async def delete(self, locator: ObjectLocator) -> None:
        if _is_borrowed(locator):
            raise _borrowed_write_refusal("delete")
        try:
            await _call(
                self._client,
                "delete_object",
                Bucket=self._bucket,
                Key=self._key(locator),
            )
        except HoltFsError:
            raise
        except BaseException as exc:  # noqa: BLE001 - sanitized below
            raise storage_backend_error("delete", exc) from exc

    async def list_objects(self, prefix: str) -> list[StorageObject]:
        if prefix != "":
            validate_object_key(prefix[:-1] if prefix.endswith("/") else prefix)
        physical = prefix if self._prefix == "" else f"{self._prefix}/{prefix}"
        out: list[StorageObject] = []
        token: str | None = None
        while True:
            response = await _call(
                self._client,
                "list_objects_v2",
                Bucket=self._bucket,
                Prefix=physical,
                **({"ContinuationToken": token} if token is not None else {}),
            )
            contents = cast(list[Any], _field(response, "Contents", []))
            for entry in contents:
                key = _field(entry, "Key")
                size = _field(entry, "Size", 0)
                modified = _field(entry, "LastModified")
                if key is not None:
                    out.append(
                        StorageObject(
                            key=_logical_from_physical(self._prefix, str(key)),
                            size_bytes=int(size or 0),
                            last_modified=_parse_timestamp(modified),
                        )
                    )
            truncated = _field(response, "IsTruncated", False)
            token = _field(response, "NextContinuationToken") if truncated else None
            if token is None:
                return out

    async def presign_get(self, locator: ObjectLocator, ttl_sec: int) -> str:
        key = self._key(locator)
        if self._presign is not None:
            return await _presign_call(
                self._presign, "get", {"Bucket": self._bucket, "Key": key}, ttl_sec
            )
        return await _boto_presign(self._client, self._bucket, key, ttl_sec, None)

    async def presign_put(
        self, locator: ObjectLocator, ttl_sec: int, content_type: str
    ) -> str:
        _require_staging_locator(locator)
        key = self._key(locator)
        if self._presign is not None:
            return await _presign_call(
                self._presign,
                "put",
                {"Bucket": self._bucket, "Key": key, "ContentType": content_type},
                ttl_sec,
            )
        return await _boto_presign(self._client, self._bucket, key, ttl_sec, content_type)


def _logical_from_physical(prefix: str, key: str) -> str:
    if prefix == "":
        return key
    marker = f"{prefix}/"
    return key[len(marker) :] if key.startswith(marker) else key


async def _presign_call(
    presign: Any, method: str, params: dict[str, Any], ttl_sec: int
) -> str:
    return str(await _call(presign, method, params, ttl_sec))


async def _boto_presign(
    client: Any,
    bucket: str,
    key: str,
    ttl_sec: int,
    content_type: str | None,
) -> str:
    params: dict[str, Any] = {"Bucket": bucket, "Key": key}
    if content_type is not None:
        params["ContentType"] = content_type
    url = await _call(
        client,
        "generate_presigned_url",
        "put_object" if content_type is not None else "get_object",
        Params=params,
        ExpiresIn=ttl_sec,
    )
    return str(url)


# ---------------------------------------------------------------------------
# Alibaba Cloud OSS (ali-oss / oss2)
# ---------------------------------------------------------------------------


class OssStorage:
    """Wrap an ali-oss or oss2-style OSS client with the locator defense."""

    def __init__(
        self,
        client: Any,
        *,
        managed_prefix: str = "",
        presign: Any | None = None,
    ) -> None:
        self._client = client
        self._prefix = normalize_prefix(managed_prefix)
        self._presign = presign

    def _key(self, locator: ObjectLocator) -> str:
        _validate_locator(locator)
        return (
            physical_managed_key(self._prefix, locator.logical_key)
            if locator.kind == "managed"
            else locator.object_key
        )

    def capabilities(self) -> StorageCapabilities:
        presign = self._presign is not None or hasattr(self._client, "signature_url") or hasattr(
            self._client, "sign_url"
        )
        return StorageCapabilities(
            get=True, put=True, list=True, presign_get=presign, presign_put=presign
        )

    async def put(self, locator: ObjectLocator, data: bytes, content_type: str) -> None:
        if _is_borrowed(locator):
            raise _borrowed_write_refusal("put")
        key = self._key(locator)
        try:
            if hasattr(self._client, "put"):
                await _call(self._client, "put", key, data, {"mime": content_type})
            else:
                await _call(
                    self._client,
                    "put_object",
                    key,
                    data,
                    headers={"Content-Type": content_type},
                )
        except HoltFsError:
            raise
        except BaseException as exc:  # noqa: BLE001 - sanitized below
            raise storage_backend_error("put", exc) from exc

    async def get(self, locator: ObjectLocator) -> bytes:
        key = self._key(locator)
        try:
            if hasattr(self._client, "get"):
                response = await _call(self._client, "get", key)
                content = _field(response, "content", response)
            else:
                content = await _call(self._client, "get_object", key)
            if isinstance(content, str):
                return content.encode("utf-8")
            if _is_bytes_like(content):
                return bytes(content)
            return await _read_body(content)
        except HoltFsError:
            raise
        except BaseException as exc:  # noqa: BLE001 - sanitized below
            raise storage_backend_error("get", exc) from exc

    async def head(self, locator: ObjectLocator) -> StorageObject:
        key = self._key(locator)
        try:
            if hasattr(self._client, "head"):
                response = await _call(self._client, "head", key)
                headers: Any = _attribute_path(response, ("res", "headers"))
            else:
                headers = await _call(self._client, "head_object", key)
            if headers is None:
                headers = {}
            size = _field(headers, "content-length", _field(headers, "Content-Length", 0))
            modified = _field(headers, "last-modified", _field(headers, "Last-Modified"))
            return StorageObject(
                key=_locator_key(locator),
                size_bytes=int(size or 0),
                last_modified=_parse_timestamp(modified),
            )
        except HoltFsError:
            raise
        except BaseException as exc:  # noqa: BLE001 - sanitized below
            raise storage_backend_error("head", exc) from exc

    async def copy(self, source: ObjectLocator, destination: ObjectLocator) -> None:
        if _is_borrowed(destination):
            raise _borrowed_write_refusal("copy")
        try:
            if hasattr(self._client, "copy"):
                await _call(
                    self._client, "copy", self._key(destination), self._key(source)
                )
            else:
                await _call(
                    self._client,
                    "copy_object",
                    self._key(destination),
                    self._key(source),
                )
        except HoltFsError:
            raise
        except BaseException as exc:  # noqa: BLE001 - sanitized below
            raise storage_backend_error("copy", exc) from exc

    async def delete(self, locator: ObjectLocator) -> None:
        if _is_borrowed(locator):
            raise _borrowed_write_refusal("delete")
        try:
            name = "delete" if hasattr(self._client, "delete") else "delete_object"
            await _call(self._client, name, self._key(locator))
        except HoltFsError:
            raise
        except BaseException as exc:  # noqa: BLE001 - sanitized below
            raise storage_backend_error("delete", exc) from exc

    async def list_objects(self, prefix: str) -> list[StorageObject]:
        if prefix != "":
            validate_object_key(prefix[:-1] if prefix.endswith("/") else prefix)
        physical = prefix if self._prefix == "" else f"{self._prefix}/{prefix}"
        out: list[StorageObject] = []
        if hasattr(self._client, "list"):
            marker: str | None = None
            while True:
                query: dict[str, Any] = {"prefix": physical, "max-keys": 1000}
                if marker is not None:
                    query["marker"] = marker
                response = await _call(self._client, "list", query)
                entries = cast(
                    list[Any],
                    _field(response, "objects", _field(response, "object_list", [])),
                )
                truncated = _field(
                    response, "isTruncated", _field(response, "is_truncated", False)
                )
                marker = (
                    _field(response, "nextMarker", _field(response, "next_marker"))
                    if truncated
                    else None
                )
                for entry in entries:
                    name = _field(entry, "name", _field(entry, "key"))
                    size = _field(entry, "size", 0)
                    modified = _field(entry, "lastModified", _field(entry, "last_modified"))
                    if name is not None:
                        out.append(
                            StorageObject(
                                key=_logical_from_physical(self._prefix, str(name)),
                                size_bytes=int(size or 0),
                                last_modified=_parse_timestamp(modified),
                            )
                        )
                if marker is None:
                    return out
        marker = ""
        while True:
            response = await _call(
                self._client,
                "list_objects",
                prefix=physical,
                max_keys=1000,
                marker=marker,
            )
            entries = cast(list[Any], _field(response, "object_list", []))
            for entry in entries:
                key = _field(entry, "key")
                size = _field(entry, "size", 0)
                modified = _field(entry, "last_modified")
                if key is not None:
                    out.append(
                        StorageObject(
                            key=_logical_from_physical(self._prefix, str(key)),
                            size_bytes=int(size or 0),
                            last_modified=_parse_timestamp(modified),
                        )
                    )
            truncated = _field(response, "is_truncated", False)
            marker = _field(response, "next_marker", "") if truncated else ""
            if marker == "":
                return out

    async def presign_get(self, locator: ObjectLocator, ttl_sec: int) -> str:
        key = self._key(locator)
        if self._presign is not None:
            return str(await _call(self._presign, "get", key, ttl_sec))
        if hasattr(self._client, "signature_url"):
            return str(await _call(self._client, "signature_url", key, {"expires": ttl_sec}))
        return str(await _call(self._client, "sign_url", "GET", key, ttl_sec))

    async def presign_put(
        self, locator: ObjectLocator, ttl_sec: int, content_type: str
    ) -> str:
        _require_staging_locator(locator)
        key = self._key(locator)
        if self._presign is not None:
            return str(await _call(self._presign, "put", key, ttl_sec, content_type))
        if hasattr(self._client, "signature_url"):
            return str(
                await _call(
                    self._client,
                    "signature_url",
                    key,
                    {"expires": ttl_sec, "method": "PUT", "Content-Type": content_type},
                )
            )
        return str(await _call(self._client, "sign_url", "PUT", key, ttl_sec, content_type))


def _attribute_path(value: Any, path: Sequence[str]) -> Any:
    current = value
    for name in path:
        current = _field(current, name)
        if current is None:
            return None
    return current


# ---------------------------------------------------------------------------
# Supabase Storage
# ---------------------------------------------------------------------------


class SupabaseStorage:
    """Wrap a Supabase Storage bucket client with the locator defense."""

    def __init__(
        self,
        bucket: Any,
        *,
        managed_prefix: str = "",
    ) -> None:
        self._bucket = bucket
        self._prefix = normalize_prefix(managed_prefix)

    def _key(self, locator: ObjectLocator) -> str:
        _validate_locator(locator)
        return (
            physical_managed_key(self._prefix, locator.logical_key)
            if locator.kind == "managed"
            else locator.object_key
        )

    def capabilities(self) -> StorageCapabilities:
        return StorageCapabilities(
            get=True,
            put=True,
            list=True,
            presign_get=self._has("create_signed_url", "createSignedUrl"),
            presign_put=self._has("create_signed_upload_url", "createSignedUploadUrl"),
        )

    def _has(self, snake: str, camel: str) -> bool:
        return callable(getattr(self._bucket, snake, None)) or callable(
            getattr(self._bucket, camel, None)
        )

    def _method(self, snake: str, camel: str) -> str:
        if callable(getattr(self._bucket, snake, None)):
            return snake
        if callable(getattr(self._bucket, camel, None)):
            return camel
        raise unsupported("storage_backend", f"Supabase bucket has no {snake} method")

    async def _invoke(self, snake: str, camel: str, *args: Any) -> Any:
        result = await _call(self._bucket, self._method(snake, camel), *args)
        error = _field(result, "error")
        if error is not None:
            raise _supabase_error(snake, error)
        return result

    async def put(self, locator: ObjectLocator, data: bytes, content_type: str) -> None:
        if _is_borrowed(locator):
            raise _borrowed_write_refusal("put")
        await self._invoke(
            "upload",
            "upload",
            self._key(locator),
            data,
            {"content-type": content_type, "upsert": True},
        )

    async def get(self, locator: ObjectLocator) -> bytes:
        result = await self._invoke("download", "download", self._key(locator))
        payload = _field(result, "data", result)
        if _is_bytes_like(payload):
            return bytes(payload)
        return await _read_body(payload)

    async def head(self, locator: ObjectLocator) -> StorageObject:
        key = self._key(locator)
        directory, _, name = key.rpartition("/")
        result = await self._invoke(
            "list", "list", directory, {"limit": 100, "search": name}
        )
        rows = _field(result, "data", result)
        if not isinstance(rows, list):
            raise storage_backend_error("head", None)
        for entry in cast(list[Any], rows):
            entry_name = _field(entry, "name")
            if entry_name == name:
                size = _field(entry, "size", 0)
                modified = _field(entry, "updated_at")
                return StorageObject(
                    key=_locator_key(locator),
                    size_bytes=int(size or 0),
                    last_modified=_parse_timestamp(modified),
                )
        raise storage_backend_error("head", _http_404())

    async def copy(self, source: ObjectLocator, destination: ObjectLocator) -> None:
        if _is_borrowed(destination):
            raise _borrowed_write_refusal("copy")
        await self._invoke(
            "copy", "copy", self._key(source), self._key(destination)
        )

    async def delete(self, locator: ObjectLocator) -> None:
        if _is_borrowed(locator):
            raise _borrowed_write_refusal("delete")
        await self._invoke("remove", "remove", [self._key(locator)])

    async def list_objects(self, prefix: str) -> list[StorageObject]:
        if prefix != "":
            validate_object_key(prefix[:-1] if prefix.endswith("/") else prefix)
        physical = prefix if self._prefix == "" else f"{self._prefix}/{prefix}"
        out: list[StorageObject] = []

        async def walk(path: str, depth: int) -> None:
            if depth > 32:
                raise storage_backend_error(
                    "list", RuntimeError("supabase folder depth exceeded")
                )
            result = await self._invoke("list", "list", path, {"limit": 1000})
            rows = _field(result, "data", result)
            if not isinstance(rows, list):
                return
            for entry in cast(list[Any], rows):
                name = _field(entry, "name")
                if name is None:
                    continue
                key = str(name) if path == "" else f"{path}{name}"
                entry_id = _field(entry, "id")
                if entry_id is None:
                    await walk(f"{key}/", depth + 1)
                    continue
                size = _field(entry, "size", 0)
                modified = _field(entry, "updated_at")
                out.append(
                    StorageObject(
                        key=_logical_from_physical(self._prefix, key),
                        size_bytes=int(size or 0),
                        last_modified=_parse_timestamp(modified),
                    )
                )

        await walk(physical, 0)
        return out

    async def presign_get(self, locator: ObjectLocator, ttl_sec: int) -> str:
        result = await self._invoke(
            "create_signed_url", "createSignedUrl", self._key(locator), ttl_sec
        )
        return _signed_url(result)

    async def presign_put(
        self, locator: ObjectLocator, ttl_sec: int, content_type: str
    ) -> str:
        _require_staging_locator(locator)
        result = await self._invoke(
            "create_signed_upload_url", "createSignedUploadUrl", self._key(locator)
        )
        return _signed_url(result)


def _signed_url(result: Any) -> str:
    payload = _field(result, "data", result)
    for key in ("signedUrl", "signedURL", "signed_url", "url"):
        value = _field(payload, key)
        if isinstance(value, str):
            return value
    raise storage_backend_error("presign", None)


class _Http404(Exception):
    status_code = 404


def _http_404() -> BaseException:
    return _Http404()


def _supabase_error(op: str, error: Any) -> HoltFsError:
    status = _field(error, "status_code", _field(error, "statusCode"))
    if status in {404, "404"}:
        return storage_backend_error(op, _http_404())
    return storage_backend_error(
        op, error if isinstance(error, BaseException) else RuntimeError(str(error))
    )


__all__ = [
    "BorrowedLocator",
    "ManagedLocator",
    "MemoryStorage",
    "ObjectLocator",
    "OssStorage",
    "S3Storage",
    "StorageBackend",
    "StorageCapabilities",
    "StorageObject",
    "SupabaseStorage",
    "guard_storage_backend",
    "normalize_prefix",
    "physical_managed_key",
    "storage_backend_error",
]
