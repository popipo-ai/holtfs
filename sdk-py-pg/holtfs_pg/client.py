"""L1 semantic client over the HoltFS PostgreSQL function kernel."""

from __future__ import annotations

import hashlib
import json
import uuid
from datetime import datetime, timedelta, timezone
from typing import Any, Protocol, cast

from .errors import (
    FsErrorFields,
    HoltFsError,
    invalid_input,
    map_kernel_probe_error,
    map_pg_error,
    unsupported,
)
from .executor import PgExecutor, SavepointCounter, run_in_savepoint, wrap_executor
from .storage import (
    BorrowedLocator,
    ManagedLocator,
    MemoryStorage,
    ObjectLocator,
    StorageBackend,
)
from .types import (
    AdoptPolicy,
    Capabilities,
    ConflictPolicy,
    ContentOwnership,
    CurrentContent,
    FileContent,
    GcFailure,
    GcReport,
    GrepHit,
    Limits,
    Node,
    NodeEntry,
    NodeStat,
    OpEntry,
    Revision,
    RevisionContent,
    Savepoint,
    StagedCommit,
    StagedOpRecord,
    StagedOperation,
    StagingSessionInfo,
    StoredUploadResult,
    UndoReport,
    UploadRequest,
    UploadTicket,
    VersionedRevision,
)
from .validate import (
    base_name,
    join_path,
    parent_path,
    quote_pg_ident,
    validate_actor,
    validate_adopted_object_key,
    validate_grep_pattern,
    validate_name_glob,
    validate_schema_name,
    validate_uuid,
    validate_workspace_path,
)

NIL_UUID = "00000000-0000-0000-0000-000000000000"
MAX_REFERENCE_KEY_BATCH = 256
OBJECT_LEASE_MS = 10 * 60 * 1000

PreparedRevision = dict[str, Any]
WriteTarget = dict[str, Any]


def _utcnow() -> datetime:
    return datetime.now(timezone.utc)


def _now_iso() -> str:
    return _utcnow().isoformat()


def _new_uuid() -> str:
    return str(uuid.uuid4())


def _sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _guess_mime(path: str) -> str:
    name = base_name(path).lower()
    if name.endswith((".md", ".markdown")):
        return "text/markdown"
    if name.endswith(".json"):
        return "application/json"
    if name.endswith(".xml"):
        return "application/xml"
    if name.endswith((".html", ".htm")):
        return "text/html"
    if name.endswith(".css"):
        return "text/css"
    if name.endswith((".js", ".mjs")):
        return "text/javascript"
    if name.endswith(".ts"):
        return "text/typescript"
    if name.endswith(".csv"):
        return "text/csv"
    if name.endswith((".txt", ".log")):
        return "text/plain"
    return "application/octet-stream"


def _is_text_mime(mime: str) -> bool:
    return mime.startswith("text/") or mime in {"application/json", "application/xml"}


def _decode_utf8(data: bytes, path: str) -> str:
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise invalid_input(
            f"{path} is not valid UTF-8 text", "content_encoding"
        ) from exc


def _count_occurrences(haystack: str, needle: str) -> int:
    if needle == "":
        return 0
    count = 0
    index = haystack.find(needle)
    while index != -1:
        count += 1
        index = haystack.find(needle, index + len(needle))
    return count


def _canonical_json(value: Any) -> str:
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False)


def _revision_fingerprint(revision: PreparedRevision) -> str:
    content = cast(RevisionContent, revision["content"])
    return _canonical_json(
        {
            "base": revision["base_revision_id"],
            "hash": revision["content_hash"],
            "integrity": revision["integrity_status"],
            "mime": revision["mime_type"],
            "operation": revision["operation"],
            "ownership": revision["content_ownership"],
            "size": revision["size_bytes"],
            "status": revision["status"],
            "storage": content["storage"],
        }
    )


def _write_at_path_fingerprint(
    path: str, revision: PreparedRevision, workspace: str
) -> str:
    return _canonical_json(
        {
            "operation": "write_at_path",
            "path": path,
            "revision": _revision_fingerprint(revision),
            "workspace": workspace,
        }
    )


def _edit_fingerprint(path: str, old_text: str, new_text: str, workspace: str) -> str:
    return _canonical_json(
        {
            "new": new_text,
            "old": old_text,
            "operation": "edit",
            "path": path,
            "workspace": workspace,
        }
    )


def _operation_context(
    actor: str,
    idempotency_key: str | None = None,
    semantic_fingerprint: str | None = None,
) -> dict[str, Any]:
    context: dict[str, Any] = {"actor": actor}
    if idempotency_key is not None:
        context["idempotency_key"] = idempotency_key
    if semantic_fingerprint is not None:
        context["semantic_fingerprint"] = semantic_fingerprint
    return context


def _internal_error(message: str) -> HoltFsError:
    return HoltFsError(
        FsErrorFields(
            code="internal",
            message=message,
            hint=None,
            path=None,
            constraint="kernel_response",
            retryable=False,
        )
    )


def _not_found(path: str) -> HoltFsError:
    return HoltFsError(
        FsErrorFields(
            code="not_found",
            message=f"path not found: {path}",
            hint="list the parent directory, then retry with the correct path",
            path=path,
            constraint="workspace_path",
            retryable=False,
        )
    )


def _wrong_kind(message: str) -> HoltFsError:
    return HoltFsError(
        FsErrorFields(
            code="wrong_kind",
            message=message,
            hint="stat the path and use the matching operation",
            path=None,
            constraint="node_kind",
            retryable=False,
        )
    )


def _content_facts(current: CurrentContent) -> dict[str, Any]:
    return {
        "content": current["content"],
        "size_bytes": current["size_bytes"],
        "mime_type": current["mime_type"],
        "integrity_status": current["integrity_status"],
        "content_ownership": current["content_ownership"],
    }


def _locator_for_content(content_key: str, ownership: ContentOwnership) -> ObjectLocator:
    if ownership == "managed":
        return ManagedLocator(content_key)
    return BorrowedLocator(content_key)


def _positive_limit(value: object, constraint: str) -> int:
    return _bounded_int(
        value,
        minimum=1,
        message=f"{constraint} must be a positive integer",
        constraint=constraint,
    )


def _bounded_int(value: object, *, minimum: int, message: str, constraint: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < minimum:
        raise invalid_input(message, constraint)
    return value


class StagingOps(Protocol):
    async def staging_write(
        self, session_id: str, path: str, data: bytes, options: WriteOptions | None = None
    ) -> StagedOpRecord: ...

    async def staging_edit(
        self,
        session_id: str,
        path: str,
        old_text: str,
        new_text: str,
        options: WriteOptions | None = None,
    ) -> StagedOpRecord: ...

    async def staging_mkdir(
        self, session_id: str, path: str, parents: bool = False
    ) -> StagedOpRecord: ...

    async def staging_move(
        self, session_id: str, source: str, destination: str
    ) -> StagedOpRecord: ...

    async def staging_remove(
        self, session_id: str, path: str, recursive: bool = False
    ) -> StagedOpRecord: ...

    async def staging_restore(self, session_id: str, path: str) -> StagedOpRecord: ...

    async def staging_info(self, session_id: str) -> StagingSessionInfo: ...

    async def staging_commit(
        self, session_id: str, options: WriteOptions | None = None
    ) -> StagedCommit: ...

    async def staging_abort(self, session_id: str) -> None: ...


class WriteOptions:
    """Per-write options (CAS base, MIME type, idempotency key)."""

    __slots__ = ("base_revision_id", "mime_type", "idempotency_key")

    def __init__(
        self,
        *,
        base_revision_id: str | None = None,
        mime_type: str | None = None,
        idempotency_key: str | None = None,
    ) -> None:
        self.base_revision_id = base_revision_id
        self.mime_type = mime_type
        self.idempotency_key = idempotency_key


class HoltFsPgClient:
    """The L1 semantic client."""

    def __init__(
        self,
        executor: Any,
        counter: SavepointCounter,
        workspace: str,
        actor: str,
        schema_name: str,
        storage: StorageBackend,
        inline_threshold: int,
        limits: Limits,
        capabilities: Capabilities,
    ) -> None:
        self._executor: PgExecutor = wrap_executor(
            executor, host_transaction=bool(getattr(executor, "host_transaction", False))
        )
        self._counter = counter
        self._workspace = workspace
        self._actor = actor
        self._schema_name = schema_name
        self._schema_q = quote_pg_ident(schema_name)
        self._storage = storage
        self._inline_threshold = inline_threshold
        self._limits = limits
        self._capabilities = capabilities
        self._owned_staging: set[str] = set()

    @classmethod
    async def open(
        cls,
        executor: Any,
        *,
        workspace_id: str,
        actor: str,
        schema: str = "holtfs",
        storage: StorageBackend | None = None,
        inline_threshold: int = 65536,
        limits: Limits | None = None,
    ) -> HoltFsPgClient:
        """Open a client, performing the read-only ``capabilities()`` handshake."""

        workspace = validate_uuid(workspace_id, "workspace_id")
        identity = validate_actor(actor)
        schema_name = validate_schema_name(schema)
        backend = storage if storage is not None else MemoryStorage()
        resolved_inline = _bounded_int(
            inline_threshold,
            minimum=0,
            message="inline_threshold must be a non-negative integer",
            constraint="inline_threshold",
        )
        resolved = limits if limits is not None else Limits()
        probe = cls(
            executor,
            SavepointCounter(),
            workspace,
            identity,
            schema_name,
            backend,
            resolved_inline,
            resolved,
            _placeholder_capabilities(backend),
        )
        capabilities = await probe._handshake()
        return cls(
            executor,
            probe._counter,
            workspace,
            identity,
            schema_name,
            backend,
            resolved_inline,
            resolved,
            capabilities,
        )

    # ------------------------------------------------------------------
    # Identity / capabilities
    # ------------------------------------------------------------------

    def capabilities(self) -> Capabilities:
        return self._capabilities

    @property
    def workspace_id(self) -> str:
        return self._workspace

    @property
    def actor(self) -> str:
        return self._actor

    def with_tx(self, tx_conn: Any) -> HoltFsPgClient:
        """Bind a host transaction; every kernel call runs in a SAVEPOINT."""

        return HoltFsPgClient(
            wrap_executor(tx_conn, host_transaction=True),
            self._counter,
            self._workspace,
            self._actor,
            self._schema_name,
            self._storage,
            self._inline_threshold,
            self._limits,
            self._capabilities,
        )

    # ------------------------------------------------------------------
    # Reads
    # ------------------------------------------------------------------

    async def stat(self, path: str) -> NodeStat:
        normalized = validate_workspace_path(path)
        if normalized == "/":
            raise HoltFsError(
                FsErrorFields(
                    code="invalid_path",
                    message="the workspace root has no node; list it instead",
                    hint="call list(`/`) to enumerate root children",
                    path=normalized,
                    constraint="workspace_path",
                    retryable=False,
                )
            )
        node = await self._resolve_node(normalized)
        if node["kind"] == "directory":
            return {
                "node": node,
                "path": normalized,
                "size_bytes": 0,
                "mime_type": "",
                "current_revision_id": None,
                "integrity_status": None,
                "content_ownership": None,
            }
        current = await self._read_current(node["id"])
        snapshot = _content_facts(current)
        return {
            "node": node,
            "path": normalized,
            "size_bytes": snapshot["size_bytes"],
            "mime_type": snapshot["mime_type"],
            "current_revision_id": (
                current["id"] if current["versioning"] == "versioned" else None
            ),
            "integrity_status": snapshot["integrity_status"],
            "content_ownership": snapshot["content_ownership"],
        }

    async def list(self, path: str = "/") -> list[NodeEntry]:
        normalized = validate_workspace_path(path)
        parent: str | None = None
        if normalized != "/":
            node = await self._resolve_node(normalized)
            if node["kind"] != "directory":
                raise _wrong_kind(f"{normalized} is not a directory")
            parent = node["id"]
        entries = await self._json(
            "list_children", "op_list_children", "$1, $2", [self._workspace, parent]
        )
        return cast(list[NodeEntry], entries)

    async def read(self, path: str) -> FileContent:
        normalized = validate_workspace_path(path)
        if normalized == "/":
            raise HoltFsError(
                FsErrorFields(
                    code="is_directory",
                    message="the workspace root is a directory",
                    hint="use list(`/`) instead of read",
                    path=normalized,
                    constraint="node_kind",
                    retryable=False,
                )
            )
        node = await self._resolve_node(normalized)
        return await self._read_node(node)

    async def _read_node(self, node: Node) -> FileContent:
        if node["kind"] != "file":
            raise HoltFsError(
                FsErrorFields(
                    code="is_directory",
                    message=f"{node['name']} is a directory",
                    hint="use list() instead of read()",
                    path=None,
                    constraint="node_kind",
                    retryable=False,
                )
            )
        current = await self._read_current(node["id"])
        return await self._materialize_content(current)

    async def _materialize_content(self, current: CurrentContent) -> FileContent:
        facts = _content_facts(current)
        content = cast(RevisionContent, facts["content"])
        mime_type = cast(str, facts["mime_type"])
        ownership = cast(ContentOwnership, facts["content_ownership"])
        if content["storage"] == "inline":
            return FileContent(
                data=content["text"].encode("utf-8"), mime_type=mime_type, inline=True
            )
        if not self._storage.capabilities().get:
            raise unsupported("storage_get", "this storage backend cannot read objects")
        data = await self._storage.get(
            _locator_for_content(content["content_key"], ownership)
        )
        return FileContent(data=data, mime_type=mime_type, inline=False)

    async def find(
        self, under: str = "/", glob: str = "*", *, limit: int | None = None
    ) -> list[NodeEntry]:
        path = validate_workspace_path(under)
        pattern = validate_name_glob(glob)
        resolved_limit = _positive_limit(
            self._limits.max_find_results if limit is None else limit,
            "max_find_results",
        )
        parent: str | None = None
        if path != "/":
            parent = (await self._resolve_node(path))["id"]
        result = await self._json(
            "find", "op_find", "$1, $2, $3, $4", [self._workspace, parent, pattern, resolved_limit]
        )
        return cast(list[NodeEntry], result)

    async def grep(
        self,
        pattern: str,
        under: str = "/",
        *,
        ignore_case: bool = False,
        limit: int | None = None,
        max_output_bytes: int | None = None,
    ) -> list[GrepHit]:
        needle = validate_grep_pattern(pattern)
        path = validate_workspace_path(under)
        resolved_limit = _positive_limit(
            self._limits.max_grep_results if limit is None else limit,
            "max_grep_results",
        )
        output_budget = (
            self._limits.max_output_bytes if max_output_bytes is None else max_output_bytes
        )
        parent: str | None = None
        if path != "/":
            parent = (await self._resolve_node(path))["id"]
        result = await self._json(
            "grep",
            "op_grep",
            "$1, $2, $3, $4, $5, $6",
            [self._workspace, parent, needle, ignore_case, resolved_limit, output_budget],
        )
        return cast(list[GrepHit], result)

    async def log(self, path: str | None = None, *, last: int | None = None) -> list[OpEntry]:
        resolved_limit = _positive_limit(100 if last is None else last, "log_limit")
        payload: dict[str, Any] = {"limit": resolved_limit}
        if path is not None:
            node = await self._resolve_node(validate_workspace_path(path))
            payload["node_id"] = node["id"]
        result = await self._json(
            "query_ops", "op_query_ops", "$1, $2::jsonb", [self._workspace, payload]
        )
        return cast(list[OpEntry], result)

    async def read_revision(self, revision_id: str) -> Revision:
        if self._capabilities["revision_chain"] == "current_only":
            raise unsupported(
                "revision_chain",
                "read_revision is not available: this workspace has no revision chain",
            )
        validate_uuid(revision_id, "revision_id")
        revision = cast(
            Revision,
            await self._json("read_revision", "op_read_revision", "$1", [revision_id]),
        )
        # The kernel function is keyed only by revision id; enforce workspace
        # ownership here so a leaked UUID cannot read another workspace's history.
        await self._assert_node_in_workspace(revision["node_id"])
        return revision

    async def read_revision_content(self, revision_id: str) -> bytes:
        revision = await self.read_revision(revision_id)
        content = revision["content"]
        if content["storage"] == "inline":
            return content["text"].encode("utf-8")
        if not self._storage.capabilities().get:
            raise unsupported("storage_get", "this storage backend cannot read objects")
        return await self._storage.get(
            _locator_for_content(content["content_key"], revision["content_ownership"])
        )

    # ------------------------------------------------------------------
    # Writes
    # ------------------------------------------------------------------

    async def write(
        self,
        path: str,
        data: bytes,
        *,
        base_revision_id: str | None = None,
        mime_type: str | None = None,
        idempotency_key: str | None = None,
    ) -> Node:
        normalized = validate_workspace_path(path)
        if normalized == "/":
            raise HoltFsError(
                FsErrorFields(
                    code="invalid_path",
                    message="the workspace root cannot be written as a file",
                    hint="write below a directory, e.g. `/notes/a.md`",
                    path=normalized,
                    constraint="workspace_path",
                    retryable=False,
                )
            )
        if base_revision_id is not None:
            validate_uuid(base_revision_id, "base_revision_id")
        self._reject_current_only_base(base_revision_id, "write")
        revision = self._prepare_revision(normalized, data, mime_type, base_revision_id)
        semantic = (
            None
            if idempotency_key is None
            else _write_at_path_fingerprint(normalized, revision, self._workspace)
        )
        if self._capabilities["revision_chain"] == "current_only" and idempotency_key is not None:
            replayed = await self._lookup_write_result(idempotency_key, semantic or "")
            if replayed is not None:
                return replayed
        target = await self._resolve_write_target(normalized)
        return await self._apply_revision(
            target, revision, data, idempotency_key, semantic
        )

    async def edit(
        self,
        path: str,
        old_text: str,
        new_text: str,
        *,
        base_revision_id: str | None = None,
        idempotency_key: str | None = None,
    ) -> Node:
        normalized = validate_workspace_path(path)
        if old_text == "":
            raise invalid_input("edit pattern must not be empty", "edit_pattern")
        if base_revision_id is not None:
            validate_uuid(base_revision_id, "base_revision_id")
        self._reject_current_only_base(base_revision_id, "edit")
        node = await self._resolve_node(normalized)
        if node["kind"] != "file":
            raise HoltFsError(
                FsErrorFields(
                    code="wrong_kind",
                    message=f"{normalized} is not a file",
                    hint="edit only files",
                    path=normalized,
                    constraint="node_kind",
                    retryable=False,
                )
            )
        current = await self._read_current(node["id"])
        facts = _content_facts(current)
        content = cast(RevisionContent, facts["content"])
        if content["storage"] == "inline":
            semantic = (
                None
                if idempotency_key is None
                else _edit_fingerprint(normalized, old_text, new_text, self._workspace)
            )
            if idempotency_key is not None and semantic is not None:
                replay = await self._replay_edit(idempotency_key, semantic, normalized)
                if replay is not None:
                    return replay
            context = _operation_context(self._actor, idempotency_key, semantic)
            if base_revision_id is not None:
                base: str | None = base_revision_id
            elif self._capabilities["revision_chain"] == "full":
                base = node["current_revision_id"]
            else:
                base = None
            result = cast(
                dict[str, Any],
                await self._json(
                    "edit",
                    "op_edit_text",
                    "$1, $2, $3, $4, $5::jsonb, $6",
                    [node["id"], old_text, new_text, base, context, self._limits.max_file_size],
                ),
            )
            if result.get("versioning") == "unversioned":
                return cast(Node, result)
            updated = dict(node)
            updated["current_revision_id"] = result["id"]
            return cast(Node, updated)
        materialized = await self._materialize_content(current)
        text = _decode_utf8(materialized.data, normalized)
        matches = _count_occurrences(text, old_text)
        if matches == 0:
            raise _not_found(normalized)
        if matches > 1:
            raise HoltFsError(
                FsErrorFields(
                    code="conflict",
                    message=f"pattern is not unique in {normalized} ({matches} matches)",
                    hint="include more surrounding context to disambiguate",
                    path=normalized,
                    constraint="edit_pattern",
                    retryable=False,
                )
            )
        updated_text = text.replace(old_text, new_text, 1)
        base = base_revision_id
        if base is None and current["versioning"] == "versioned":
            base = current["id"]
        return await self.write(
            normalized,
            updated_text.encode("utf-8"),
            mime_type=materialized.mime_type,
            base_revision_id=base,
            idempotency_key=idempotency_key,
        )

    async def mkdir(
        self,
        path: str,
        *,
        parents: bool = False,
        idempotency_key: str | None = None,
    ) -> Node:
        normalized = validate_workspace_path(path)
        if normalized == "/":
            raise HoltFsError(
                FsErrorFields(
                    code="invalid_path",
                    message="the workspace root already exists implicitly",
                    hint="create a directory below `/`",
                    path=normalized,
                    constraint="workspace_path",
                    retryable=False,
                )
            )
        segments = normalized.split("/")[1:]
        parent_id: str | None = None
        current_path = "/"
        last_node: Node | None = None
        for index, segment in enumerate(segments):
            current_path = join_path(current_path, segment)
            is_last = index == len(segments) - 1
            existing: Node | None = None
            try:
                existing = await self._resolve_node(current_path)
            except HoltFsError as exc:
                if exc.code != "not_found":
                    raise
            if existing is not None:
                if existing["kind"] != "directory":
                    raise _wrong_kind(f"{current_path} exists and is not a directory")
                if is_last and not parents:
                    raise HoltFsError(
                        FsErrorFields(
                            code="already_exists",
                            message=f"{current_path} already exists",
                            hint=(
                                "pick another name, or use `parents=True` for idempotent mkdir"
                            ),
                            path=current_path,
                            constraint="sibling_name",
                            retryable=False,
                        )
                    )
                last_node = existing
                parent_id = existing["id"]
                continue
            if not parents and not is_last:
                raise _not_found(current_path)
            key = idempotency_key if is_last else None
            created = await self._create_node(
                parent_id,
                segment,
                "directory",
                None,
                key,
            )
            last_node = created
            parent_id = created["id"]
        if last_node is None:
            raise _internal_error("mkdir produced no node")
        return last_node

    async def move(
        self,
        source: str,
        destination: str,
        *,
        idempotency_key: str | None = None,
    ) -> Node:
        from_path = validate_workspace_path(source)
        to_path = validate_workspace_path(destination)
        if from_path == "/" or to_path == "/":
            raise HoltFsError(
                FsErrorFields(
                    code="invalid_path",
                    message="cannot move or replace the workspace root",
                    hint="move a node below the root",
                    path=from_path if from_path == "/" else to_path,
                    constraint="workspace_path",
                    retryable=False,
                )
            )
        node = await self._resolve_node(from_path)
        parent_id, parent_node = await self._resolve_parent_for_write(to_path)
        if parent_node is not None and parent_node["kind"] != "directory":
            raise _wrong_kind(f"{parent_path(to_path)} is not a directory")
        context = _operation_context(self._actor, idempotency_key)
        return cast(
            Node,
            await self._json(
                "move",
                "op_move_node",
                "$1, $2, $3, $4::jsonb",
                [node["id"], parent_id, base_name(to_path), context],
            ),
        )

    async def remove(
        self,
        path: str,
        *,
        recursive: bool = False,
        idempotency_key: str | None = None,
    ) -> int:
        normalized = validate_workspace_path(path)
        if normalized == "/":
            raise HoltFsError(
                FsErrorFields(
                    code="invalid_path",
                    message="cannot delete the workspace root",
                    hint="delete a node below the root",
                    path=normalized,
                    constraint="workspace_path",
                    retryable=False,
                )
            )
        node = await self._resolve_node(normalized)
        context = _operation_context(self._actor, idempotency_key)
        affected = await self._json(
            "soft_delete",
            "op_soft_delete",
            "$1, $2, $3::jsonb",
            [node["id"], recursive, context],
        )
        return int(affected)

    async def restore(
        self, path: str, *, idempotency_key: str | None = None
    ) -> None:
        normalized = validate_workspace_path(path)
        node = await self._resolve_node(normalized, include_deleted=True)
        if node["deleted_at"] is None:
            raise invalid_input(
                f"{normalized} is not deleted; nothing to restore", "restore_target"
            )
        context = _operation_context(self._actor, idempotency_key)
        await self._void("restore", "op_restore", "$1, $2::jsonb", [node["id"], context])

    async def undo(
        self,
        path: str,
        to_revision_id: str,
        *,
        idempotency_key: str | None = None,
    ) -> Revision:
        if self._capabilities["revision_chain"] == "current_only":
            raise unsupported("revision_chain", "undo is not available without a revision chain")
        normalized = validate_workspace_path(path)
        validate_uuid(to_revision_id, "to_revision_id")
        node = await self._resolve_node(normalized)
        if node["kind"] != "file":
            raise HoltFsError(
                FsErrorFields(
                    code="is_directory",
                    message=f"{normalized} is a directory",
                    hint="undo applies to files only",
                    path=normalized,
                    constraint="node_kind",
                    retryable=False,
                )
            )
        context = _operation_context(self._actor, idempotency_key)
        return cast(
            Revision,
            await self._json(
                "undo_node",
                "op_undo_node",
                "$1, $2, $3::jsonb",
                [node["id"], to_revision_id, context],
            ),
        )

    async def savepoint(self) -> Savepoint:
        if self._capabilities["revision_chain"] == "current_only":
            raise unsupported(
                "revision_chain", "savepoint is not available without a revision chain"
            )
        entries = cast(
            list[OpEntry],
            await self._json(
                "query_ops", "op_query_ops", "$1, $2::jsonb", [self._workspace, {"limit": 1}]
            ),
        )
        watermark = entries[0]["log_id"] if entries else NIL_UUID
        return {
            "workspace": self._workspace,
            "watermark": watermark,
            "created_at": _now_iso(),
        }

    async def undo_to(
        self,
        savepoint: Savepoint,
        *,
        on_conflict: ConflictPolicy = "skip",
        idempotency_key: str | None = None,
    ) -> UndoReport:
        if self._capabilities["revision_chain"] == "current_only":
            raise unsupported("revision_chain", "undo_to is not available without a revision chain")
        validate_uuid(savepoint["workspace"], "savepoint_workspace")
        validate_uuid(savepoint["watermark"], "savepoint_watermark")
        if savepoint["workspace"] != self._workspace:
            raise invalid_input(
                "savepoint belongs to a different workspace", "savepoint_workspace"
            )
        if on_conflict not in {"skip", "abort"}:
            raise invalid_input("on_conflict must be skip or abort", "undo_conflict_policy")
        context = _operation_context(self._actor, idempotency_key)
        return cast(
            UndoReport,
            await self._json(
                "undo_to",
                "op_undo_to",
                "$1, $2, $3, $4::jsonb",
                [self._workspace, savepoint["watermark"], on_conflict, context],
            ),
        )

    # ------------------------------------------------------------------
    # Staging
    # ------------------------------------------------------------------

    async def stage(
        self, *, ttl_ms: int = 30 * 60 * 1000, idempotency_key: str | None = None
    ) -> StagingSession:
        resolved_ttl = _bounded_int(
            ttl_ms,
            minimum=1,
            message="staging TTL must be a positive number of milliseconds",
            constraint="staging_ttl",
        )
        ttl_secs = resolved_ttl // 1000
        ttl_nanos = (resolved_ttl - ttl_secs * 1000) * 1_000_000
        context = _operation_context(self._actor, idempotency_key)
        info = cast(
            StagingSessionInfo,
            await self._json(
                "begin_staging",
                "op_begin_staging",
                "$1, $2, $3, $4::jsonb",
                [self._workspace, ttl_secs, ttl_nanos, context],
            ),
        )
        self._owned_staging.add(info["id"])
        return StagingSession(self, info)

    async def staging_write(
        self,
        session_id: str,
        path: str,
        data: bytes,
        options: WriteOptions | None = None,
    ) -> StagedOpRecord:
        await self._assert_staging_owned(session_id)
        opts = options or WriteOptions()
        normalized = validate_workspace_path(path)
        self._reject_current_only_base(opts.base_revision_id, "staged write")
        revision = self._prepare_revision(
            normalized, data, opts.mime_type, opts.base_revision_id
        )
        return await self._append_staged_write(session_id, normalized, revision, data)

    async def staging_edit(
        self,
        session_id: str,
        path: str,
        old_text: str,
        new_text: str,
        options: WriteOptions | None = None,
    ) -> StagedOpRecord:
        await self._assert_staging_owned(session_id)
        opts = options or WriteOptions()
        normalized = validate_workspace_path(path)
        if old_text == "":
            raise invalid_input("edit pattern must not be empty", "edit_pattern")
        self._reject_current_only_base(opts.base_revision_id, "staged edit")
        node = await self._resolve_node(normalized)
        if node["kind"] != "file":
            raise _wrong_kind(f"{normalized} is not a file")
        materialized = await self._read_node(node)
        text = _decode_utf8(materialized.data, normalized)
        matches = _count_occurrences(text, old_text)
        if matches == 0:
            raise _not_found(normalized)
        if matches > 1:
            raise HoltFsError(
                FsErrorFields(
                    code="conflict",
                    message=f"pattern is not unique in {normalized} ({matches} matches)",
                    hint="include more surrounding context to disambiguate",
                    path=normalized,
                    constraint="edit_pattern",
                    retryable=False,
                )
            )
        updated = text.replace(old_text, new_text, 1).encode("utf-8")
        if self._capabilities["revision_chain"] == "full":
            base = (
                opts.base_revision_id
                if opts.base_revision_id is not None
                else node["current_revision_id"]
            )
        else:
            base = None
        revision = self._prepare_revision(normalized, updated, materialized.mime_type, base)
        return await self._append_staged_write(session_id, normalized, revision, updated)

    async def staging_mkdir(
        self, session_id: str, path: str, parents: bool = False
    ) -> StagedOpRecord:
        await self._assert_staging_owned(session_id)
        normalized = validate_workspace_path(path)
        return await self._append_staged(
            session_id, {"op": "mkdir", "path": normalized, "parents": parents}
        )

    async def staging_move(
        self, session_id: str, source: str, destination: str
    ) -> StagedOpRecord:
        await self._assert_staging_owned(session_id)
        return await self._append_staged(
            session_id,
            {
                "op": "move",
                "source": validate_workspace_path(source),
                "destination": validate_workspace_path(destination),
            },
        )

    async def staging_remove(
        self, session_id: str, path: str, recursive: bool = False
    ) -> StagedOpRecord:
        await self._assert_staging_owned(session_id)
        return await self._append_staged(
            session_id,
            {"op": "delete", "path": validate_workspace_path(path), "recursive": recursive},
        )

    async def staging_restore(self, session_id: str, path: str) -> StagedOpRecord:
        await self._assert_staging_owned(session_id)
        return await self._append_staged(
            session_id, {"op": "restore", "path": validate_workspace_path(path)}
        )

    async def staging_info(self, session_id: str) -> StagingSessionInfo:
        return await self._staging_info_checked(session_id)

    async def staging_commit(
        self, session_id: str, options: WriteOptions | None = None
    ) -> StagedCommit:
        await self._assert_staging_owned(session_id)
        opts = options or WriteOptions()
        context = _operation_context(self._actor, opts.idempotency_key)
        return cast(
            StagedCommit,
            await self._json(
                "commit_staged",
                "op_commit_staged",
                "$1, $2::jsonb, $3",
                [session_id, context, self._limits.max_nodes_per_workspace],
            ),
        )

    async def staging_abort(self, session_id: str) -> None:
        await self._assert_staging_owned(session_id)
        context = _operation_context(self._actor)
        await self._void(
            "abort_staged", "op_abort_staged", "$1, $2, $3::jsonb", [session_id, None, context]
        )

    async def _append_staged(
        self, session_id: str, operation: StagedOperation
    ) -> StagedOpRecord:
        context = _operation_context(self._actor)
        return cast(
            StagedOpRecord,
            await self._json(
                "append_staged",
                "op_append_staged",
                "$1, $2, $3::jsonb, $4::jsonb",
                [session_id, _new_uuid(), operation, context],
            ),
        )

    async def _append_staged_write(
        self,
        session_id: str,
        path: str,
        revision: PreparedRevision,
        data: bytes,
    ) -> StagedOpRecord:
        lease_id = (
            await self._put_external(revision, data, 60 * 60 * 1000)
            if cast(RevisionContent, revision["content"])["storage"] == "external"
            else None
        )
        operation: StagedOperation = {"op": "write", "path": path, "revision": revision}
        try:
            result = await self._append_staged(session_id, operation)
        except BaseException:
            if lease_id is not None:
                try:
                    await self._release_lease(lease_id)
                except Exception:  # noqa: BLE001 - preserve the original failure
                    pass
            raise
        if lease_id is not None:
            await self._release_lease(lease_id)
        return result

    # ------------------------------------------------------------------
    # Uploads, adopt, GC
    # ------------------------------------------------------------------

    async def request_upload(
        self,
        path: str,
        *,
        expected_sha256: str,
        expected_size: int,
        mime_type: str,
        ttl_ms: int,
        base_revision_id: str | None = None,
        idempotency_key: str | None = None,
    ) -> UploadTicket:
        normalized = validate_workspace_path(path)
        self._reject_current_only_base(base_revision_id, "request_upload")
        if not self._capabilities["presign"]["put"]:
            raise unsupported(
                "presign_put", "this storage backend cannot presign PUT requests"
            )
        if ttl_ms <= 0:
            raise invalid_input("upload TTL must be positive", "upload_ttl")
        if expected_size > self._limits.max_file_size:
            raise HoltFsError(
                FsErrorFields(
                    code="quota_exceeded",
                    message=(
                        f"expected upload size {expected_size} exceeds max_file_size"
                    ),
                    hint="raise max_file_size or upload a smaller object",
                    path=normalized,
                    constraint="max_file_size",
                    retryable=False,
                )
            )
        upload_id = _new_uuid()
        staging_key = f"staging/{self._workspace}/{upload_id}"
        expires_at = (_utcnow() + timedelta(milliseconds=ttl_ms)).isoformat()
        payload = {
            "id": upload_id,
            "workspace_id": self._workspace,
            "path": normalized,
            "staging_key": staging_key,
            "expected_hash": expected_sha256,
            "expected_size": expected_size,
            "mime_type": mime_type,
            "base_revision_id": base_revision_id,
            "expires_at": expires_at,
        }
        context = _operation_context(self._actor, idempotency_key)
        request = cast(
            UploadRequest,
            await self._json(
                "create_upload", "op_create_upload", "$1::jsonb, $2::jsonb", [payload, context]
            ),
        )
        url = await self._storage.presign_put(
            ManagedLocator(request["staging_key"]),
            max(1, (ttl_ms + 999) // 1000),
            mime_type,
        )
        return {
            "upload_id": request["id"],
            "url": url,
            "headers": {},
            "expires_at": request["expires_at"],
        }

    async def finalize_upload(
        self, upload_id: str, *, idempotency_key: str | None = None
    ) -> Node:
        validate_uuid(upload_id, "upload_id")
        request = cast(
            UploadRequest,
            await self._json("get_upload", "op_get_upload", "$1", [upload_id]),
        )
        if request["workspace_id"] != self._workspace:
            raise _not_found(f"upload request {upload_id}")
        if request["status"] == "committed":
            replay = request["result"]
            if replay is None:
                raise _internal_error("committed upload request has no persisted result")
            result = cast(StoredUploadResult, replay)
            current_only = result.get("current_only_result")
            if current_only is not None:
                return current_only["node"]
            committed_node_id = result.get("node_id")
            if not isinstance(committed_node_id, str):
                raise _internal_error("upload commit result is missing node_id")
            return await self._get_node_by_id(committed_node_id)
        if request["status"] == "aborted":
            raise HoltFsError(
                FsErrorFields(
                    code="conflict",
                    message=f"upload request {upload_id} is aborted",
                    hint="request a fresh upload",
                    path=None,
                    constraint="upload_status",
                    retryable=False,
                )
            )
        expires_at = datetime.fromisoformat(request["expires_at"].replace("Z", "+00:00"))
        if expires_at.tzinfo is None:
            expires_at = expires_at.replace(tzinfo=timezone.utc)
        if expires_at <= _utcnow():
            await self._void(
                "expire_upload",
                "op_abort_upload",
                "$1, $2, $3::jsonb",
                [upload_id, _utcnow(), _operation_context(self._actor)],
            )
            raise HoltFsError(
                FsErrorFields(
                    code="conflict",
                    message=f"upload request {upload_id} has expired",
                    hint="request a fresh upload",
                    path=None,
                    constraint="upload_expiry",
                    retryable=False,
                )
            )
        staging = ManagedLocator(request["staging_key"])
        head = await self._storage.head(staging)
        if head.size_bytes != request["expected_size"]:
            raise HoltFsError(
                FsErrorFields(
                    code="conflict",
                    message=(
                        f"uploaded object size {head.size_bytes} does not match expected "
                        f"{request['expected_size']}"
                    ),
                    hint="re-upload the complete object",
                    path=request["path"],
                    constraint="expected_size",
                    retryable=False,
                )
            )
        data = await self._storage.get(staging)
        if _sha256_hex(data) != request["expected_hash"]:
            raise HoltFsError(
                FsErrorFields(
                    code="conflict",
                    message="uploaded object sha256 does not match the declared digest",
                    hint="re-upload the complete object",
                    path=request["path"],
                    constraint="expected_sha256",
                    retryable=False,
                )
            )
        content_key = f"content/{request['expected_hash']}"
        destination = ManagedLocator(content_key)
        lease_id = _new_uuid()
        await self._acquire_lease(
            lease_id, content_key, _utcnow() + timedelta(milliseconds=OBJECT_LEASE_MS)
        )
        try:
            await self._storage.copy(staging, destination)
            revision: PreparedRevision = {
                "base_revision_id": request["base_revision_id"],
                "content": {"storage": "external", "content_key": content_key},
                "content_hash": request["expected_hash"],
                "size_bytes": request["expected_size"],
                "mime_type": request["mime_type"],
                "integrity_status": "verified",
                "content_ownership": "managed",
                "status": "committed",
                "operation": "write",
            }
            context = _operation_context(self._actor, idempotency_key)
            result = cast(
                StoredUploadResult,
                await self._json(
                    "commit_upload",
                    "op_commit_upload",
                    "$1, $2::jsonb, $3::jsonb",
                    [upload_id, revision, context],
                ),
            )
            await self._release_lease(lease_id)
            try:
                await self._storage.delete(staging)
            except Exception:  # noqa: BLE001 - cleanup is best effort
                pass
            current_only = result.get("current_only_result")
            if current_only is not None:
                return current_only["node"]
            committed_node_id = result.get("node_id")
            if not isinstance(committed_node_id, str):
                raise _internal_error("upload commit result is missing node_id")
            return await self._get_node_by_id(committed_node_id)
        except BaseException:
            try:
                await self._release_lease(lease_id)
            except Exception:  # noqa: BLE001 - preserve the original failure
                pass
            raise

    async def read_url(self, path: str, *, ttl_sec: int = 3600) -> str:
        resolved_ttl = _bounded_int(
            ttl_sec,
            minimum=1,
            message="read_url TTL must be a positive integer of seconds",
            constraint="read_url_ttl",
        )
        normalized = validate_workspace_path(path)
        node = await self._resolve_node(normalized)
        if node["kind"] != "file":
            raise HoltFsError(
                FsErrorFields(
                    code="is_directory",
                    message=f"{normalized} is a directory",
                    hint="use read_url on files only",
                    path=normalized,
                    constraint="node_kind",
                    retryable=False,
                )
            )
        if not self._capabilities["presign"]["get"]:
            raise unsupported(
                "presign_get", "this storage backend cannot presign GET requests"
            )
        current = await self._read_current(node["id"])
        facts = _content_facts(current)
        content = cast(RevisionContent, facts["content"])
        if content["storage"] == "inline":
            raise invalid_input(
                f"{normalized} is inline; use read() instead of read_url()", "content_storage"
            )
        locator = _locator_for_content(
            content["content_key"], cast(ContentOwnership, facts["content_ownership"])
        )
        return await self._storage.presign_get(locator, resolved_ttl)

    async def adopt(
        self,
        path: str,
        object_key: str,
        policy: AdoptPolicy,
        *,
        base_revision_id: str | None = None,
        mime_type: str | None = None,
        idempotency_key: str | None = None,
    ) -> Node:
        normalized = validate_workspace_path(path)
        if base_revision_id is not None:
            validate_uuid(base_revision_id, "base_revision_id")
        self._reject_current_only_base(base_revision_id, "adopt")
        key = validate_adopted_object_key(object_key)
        borrowed = BorrowedLocator(key)
        head = await self._storage.head(borrowed)
        if head.size_bytes > self._limits.max_file_size:
            raise HoltFsError(
                FsErrorFields(
                    code="quota_exceeded",
                    message=(
                        f"adopted object size {head.size_bytes} exceeds max_file_size"
                    ),
                    hint="raise max_file_size or adopt a smaller object",
                    path=normalized,
                    constraint="max_file_size",
                    retryable=False,
                )
            )
        if policy.mode == "verify":
            data = await self._storage.get(borrowed)
            if len(data) != head.size_bytes:
                raise HoltFsError(
                    FsErrorFields(
                        code="conflict",
                        message="adopted object size changed during verification",
                        hint="retry the adopt",
                        path=normalized,
                        constraint="adopt_size",
                        retryable=True,
                    )
                )
            content_hash = _sha256_hex(data)
            integrity = "verified"
            size = len(data)
        else:
            if policy.sha256 is None or policy.size_bytes is None:
                raise invalid_input(
                    "declare policy requires sha256 and size_bytes", "adopt_policy"
                )
            if head.size_bytes != policy.size_bytes:
                raise HoltFsError(
                    FsErrorFields(
                        code="conflict",
                        message=(
                            f"adopted object size {head.size_bytes} does not match declared "
                            f"{policy.size_bytes}"
                        ),
                        hint="re-declare the object size",
                        path=normalized,
                        constraint="adopt_size",
                        retryable=False,
                    )
                )
            content_hash = policy.sha256
            integrity = "declared"
            size = head.size_bytes
        revision: PreparedRevision = {
            "base_revision_id": base_revision_id,
            "content": {"storage": "external", "content_key": key},
            "content_hash": content_hash,
            "size_bytes": size,
            "mime_type": mime_type if mime_type is not None else _guess_mime(normalized),
            "integrity_status": integrity,
            "content_ownership": "borrowed",
            "status": "committed",
            "operation": "write",
        }
        semantic = (
            None
            if idempotency_key is None
            else _write_at_path_fingerprint(normalized, revision, self._workspace)
        )
        if self._capabilities["revision_chain"] == "current_only" and idempotency_key is not None:
            replayed = await self._lookup_write_result(idempotency_key, semantic or "")
            if replayed is not None:
                return replayed
        target = await self._resolve_write_target(normalized)
        return await self._apply_revision(
            target, revision, None, idempotency_key, semantic
        )

    async def gc_orphans(
        self,
        *,
        grace_period_ms: int,
        batch_size: int = 100,
        dry_run: bool = False,
    ) -> GcReport:
        if not self._storage.capabilities().list:
            raise unsupported("gc_orphans", "this storage backend cannot list objects")
        resolved_grace = _bounded_int(
            grace_period_ms,
            minimum=0,
            message="GC grace period must be non-negative",
            constraint="orphan_grace",
        )
        effective_batch = min(_positive_limit(batch_size, "gc_batch_size"), MAX_REFERENCE_KEY_BATCH)
        cutoff = _utcnow() - timedelta(milliseconds=resolved_grace)
        now = _utcnow()
        scanned = 0
        eligible = 0
        protected = 0
        deleted: list[str] = []
        would_delete: list[str] = []
        failures: list[GcFailure] = []
        pending: list[str] = []

        async def flush() -> None:
            nonlocal protected
            if not pending:
                return
            keys = pending[:]
            pending.clear()
            live = cast(
                list[str],
                await self._json(
                    "referenced_object_keys",
                    "op_referenced_object_keys",
                    "$1, $2",
                    [keys, now],
                ),
            )
            live_set = set(live)
            for key in keys:
                if key in live_set:
                    protected += 1
                elif dry_run:
                    would_delete.append(key)
                else:
                    try:
                        await self._storage.delete(ManagedLocator(key))
                        deleted.append(key)
                    except Exception as exc:  # noqa: BLE001 - reported per key
                        failures.append(GcFailure(key=key, error=exc))

        for prefix in ("content/", "staging/"):
            objects = await self._storage.list_objects(prefix)
            for obj in objects:
                if not obj.key.startswith(prefix):
                    raise HoltFsError(
                        FsErrorFields(
                            code="backend",
                            message=(
                                f"storage listing for {prefix} returned an out-of-prefix key"
                            ),
                            hint=None,
                            path=None,
                            constraint="storage_listing",
                            retryable=False,
                        )
                    )
                scanned += 1
                if obj.last_modified <= cutoff:
                    eligible += 1
                    pending.append(obj.key)
                    if len(pending) >= effective_batch:
                        await flush()
        await flush()
        return GcReport(
            scanned_objects=scanned,
            eligible_objects=eligible,
            protected_objects=protected,
            deleted_keys=deleted,
            would_delete_keys=would_delete,
            failures=failures,
        )

    # ------------------------------------------------------------------
    # Internals
    # ------------------------------------------------------------------

    async def _handshake(self) -> Capabilities:
        sql = f"SELECT {self._schema_q}.{quote_pg_ident('capabilities')}() AS result"
        try:
            snapshot = await run_in_savepoint(
                self._executor,
                self._counter,
                lambda: self._executor.fetch_val(sql),
            )
        except Exception as exc:
            raise map_kernel_probe_error("capabilities", exc) from exc
        if not isinstance(snapshot, dict):
            raise _internal_error("capabilities() returned a malformed JSON snapshot")
        fields = cast(dict[str, Any], snapshot)
        if fields.get("kernel_contract_version") != 1:
            raise HoltFsError(
                FsErrorFields(
                    code="schema_version_too_old",
                    message=(
                        "PostgreSQL kernel contract version "
                        f"{fields.get('kernel_contract_version')!s} is not supported "
                        "(expected 1)"
                    ),
                    hint="run `holtfs migrate up` with a matching runtime",
                    path=None,
                    constraint="pg_kernel",
                    retryable=False,
                )
            )
        revision_chain = fields.get("revision_chain")
        if revision_chain not in {"full", "current_only"}:
            raise _internal_error("capabilities() returned an unknown revision_chain")
        layout_mode = fields.get("layout_mode")
        if layout_mode not in {"managed", "bound"}:
            raise _internal_error("capabilities() returned an unknown layout_mode")
        presign = self._storage.capabilities()
        return {
            "revision_chain": revision_chain,
            "presign": {"get": presign.presign_get, "put": presign.presign_put},
            "kernel_version": str(fields.get("kernel_version") or ""),
            "kernel_contract_version": 1,
            "layout_mode": layout_mode,
            "layout_contract_version": int(fields.get("layout_contract_version") or 0),
            "layout_fingerprint": str(fields.get("layout_fingerprint") or ""),
            "schema_version": int(fields.get("schema_version") or 0),
        }

    async def _run_value(self, op: str, sql: str, values: list[Any]) -> Any:
        try:
            return await run_in_savepoint(
                self._executor,
                self._counter,
                lambda: self._executor.fetch_val(sql, values),
            )
        except Exception as exc:
            mapped = map_pg_error(op, exc)
            if mapped is exc:
                raise
            raise mapped from exc

    async def _run_void(self, op: str, sql: str, values: list[Any]) -> None:
        try:
            await run_in_savepoint(
                self._executor,
                self._counter,
                lambda: self._executor.execute(sql, values),
            )
        except Exception as exc:
            mapped = map_pg_error(op, exc)
            if mapped is exc:
                raise
            raise mapped from exc

    async def _json(
        self, op: str, fn: str, placeholders: str, values: list[Any]
    ) -> Any:
        sql = f"SELECT {self._schema_q}.{quote_pg_ident(fn)}({placeholders}) AS result"
        return await self._run_value(op, sql, values)

    async def _void(
        self, op: str, fn: str, placeholders: str, values: list[Any]
    ) -> None:
        sql = f"SELECT {self._schema_q}.{quote_pg_ident(fn)}({placeholders})"
        await self._run_void(op, sql, values)

    async def _resolve_node(self, path: str, include_deleted: bool = False) -> Node:
        return cast(
            Node,
            await self._json(
                "resolve_path",
                "op_resolve_path",
                "$1, $2, $3",
                [self._workspace, path, include_deleted],
            ),
        )

    async def _get_node_by_id(self, node_id: str, include_deleted: bool = False) -> Node:
        return cast(
            Node,
            await self._json(
                "get_node",
                "op_get_node",
                "$1, $2, $3",
                [self._workspace, node_id, include_deleted],
            ),
        )

    async def _assert_node_in_workspace(self, node_id: str) -> None:
        try:
            await self._get_node_by_id(node_id, True)
        except HoltFsError as exc:
            if exc.code == "not_found":
                raise _not_found(f"node {node_id}") from exc
            raise

    async def _staging_info_checked(self, session_id: str) -> StagingSessionInfo:
        validate_uuid(session_id, "staging_session_id")
        info = cast(
            StagingSessionInfo,
            await self._json("get_staging", "op_get_staging", "$1", [session_id]),
        )
        if info["workspace_id"] != self._workspace:
            raise _not_found(f"staging session {session_id}")
        return info

    async def _assert_staging_owned(self, session_id: str) -> None:
        if session_id in self._owned_staging:
            return
        await self._staging_info_checked(session_id)
        self._owned_staging.add(session_id)

    async def _read_current(self, node_id: str) -> CurrentContent:
        return cast(
            CurrentContent,
            await self._json("read_current", "op_read_current", "$1", [node_id]),
        )

    def _prepare_revision(
        self,
        path: str,
        data: bytes,
        mime_type: str | None,
        base_revision_id: str | None,
    ) -> PreparedRevision:
        if len(data) > self._limits.max_file_size:
            raise HoltFsError(
                FsErrorFields(
                    code="quota_exceeded",
                    message=(
                        f"content size {len(data)} exceeds the "
                        f"{self._limits.max_file_size}-byte max_file_size limit"
                    ),
                    hint="raise max_file_size or write a smaller file",
                    path=path,
                    constraint="max_file_size",
                    retryable=False,
                )
            )
        mime = mime_type if mime_type is not None else _guess_mime(path)
        digest = _sha256_hex(data)
        inline = _is_text_mime(mime) and len(data) <= self._inline_threshold
        if inline:
            content: RevisionContent = {
                "storage": "inline",
                "text": _decode_utf8(data, path),
            }
        else:
            content = {"storage": "external", "content_key": f"content/{digest}"}
        return {
            "base_revision_id": base_revision_id,
            "content": content,
            "content_hash": digest,
            "size_bytes": len(data),
            "mime_type": mime,
            "integrity_status": "verified",
            "content_ownership": "managed",
            "status": "committed",
            "operation": "write",
        }

    async def _resolve_write_target(self, path: str) -> WriteTarget:
        try:
            node = await self._resolve_node(path)
            if node["kind"] != "file":
                raise _wrong_kind(f"{path} is a directory")
            return {"kind": "existing", "node": node}
        except HoltFsError as exc:
            if exc.code != "not_found":
                raise
        parent_id, parent_node = await self._resolve_parent_for_write(path)
        if parent_node is not None and parent_node["kind"] != "directory":
            raise _wrong_kind(f"{parent_path(path)} is not a directory")
        return {"kind": "new", "parent": parent_id, "name": base_name(path)}

    async def _resolve_parent_for_write(self, path: str) -> tuple[str | None, Node | None]:
        parent = parent_path(path)
        if parent == "/":
            return None, None
        node = await self._resolve_node(parent)
        return node["id"], node

    async def _apply_revision(
        self,
        target: WriteTarget,
        revision: PreparedRevision,
        data: bytes | None,
        idempotency_key: str | None,
        semantic_fingerprint: str | None,
    ) -> Node:
        context = _operation_context(self._actor, idempotency_key, semantic_fingerprint)
        lease_id: str | None = None
        if cast(RevisionContent, revision["content"])["storage"] == "external" and data is not None:
            lease_id = await self._put_external(revision, data, OBJECT_LEASE_MS)
        try:
            if target["kind"] == "new":
                # A create has no prior revision to compare against; never persist
                # a caller-supplied CAS base on the initial revision.
                created_revision = revision
                if revision["base_revision_id"] is not None:
                    created_revision = dict(revision)
                    created_revision["base_revision_id"] = None
                return await self._create_node(
                    target["parent"],
                    target["name"],
                    "file",
                    created_revision,
                    idempotency_key,
                    semantic_fingerprint,
                )
            result = cast(
                dict[str, Any],
                await self._json(
                    "write_content",
                    "op_write_content",
                    "$1, $2::jsonb, $3::jsonb",
                    [cast(Node, target["node"])["id"], revision, context],
                ),
            )
            if result.get("versioning") == "versioned":
                versioned = cast(VersionedRevision, result)
                updated = dict(cast(Node, target["node"]))
                updated["current_revision_id"] = versioned["id"]
                return cast(Node, updated)
            return cast(Node, result)
        finally:
            if lease_id is not None:
                try:
                    await self._release_lease(lease_id)
                except Exception:  # noqa: BLE001 - cleanup is best effort
                    pass

    async def _create_node(
        self,
        parent: str | None,
        name: str,
        kind: str,
        revision: PreparedRevision | None,
        idempotency_key: str | None,
        semantic_fingerprint: str | None = None,
    ) -> Node:
        context = _operation_context(self._actor, idempotency_key, semantic_fingerprint)
        return cast(
            Node,
            await self._json(
                "create_node",
                "op_create_node",
                "$1, $2, $3, $4, $5::jsonb, $6::jsonb, $7",
                [
                    self._workspace,
                    parent,
                    name,
                    kind,
                    revision,
                    context,
                    self._limits.max_nodes_per_workspace,
                ],
            ),
        )

    async def _put_external(
        self, revision: PreparedRevision, data: bytes, lease_ms: int
    ) -> str:
        content = cast(RevisionContent, revision["content"])
        if content["storage"] != "external":
            raise _internal_error("expected external content")
        content_key = content["content_key"]
        lease_id = _new_uuid()
        await self._acquire_lease(
            lease_id, content_key, _utcnow() + timedelta(milliseconds=lease_ms)
        )
        try:
            await self._storage.put(
                ManagedLocator(content_key),
                data,
                cast(str, revision["mime_type"]),
            )
            return lease_id
        except BaseException:
            try:
                await self._release_lease(lease_id)
            except Exception:  # noqa: BLE001 - preserve the original failure
                pass
            raise

    async def _acquire_lease(
        self, lease_id: str, content_key: str, expires_at: datetime
    ) -> None:
        payload = {
            "id": lease_id,
            "workspace_id": self._workspace,
            "content_key": content_key,
            "expires_at": expires_at.isoformat(),
            "created_at": _now_iso(),
        }
        await self._void(
            "acquire_lease",
            "op_acquire_lease",
            "$1::jsonb, $2::jsonb",
            [payload, _operation_context(self._actor)],
        )

    async def _release_lease(self, lease_id: str) -> None:
        await self._void(
            "release_lease",
            "op_release_lease",
            "$1, $2::jsonb",
            [lease_id, _operation_context(self._actor)],
        )

    async def _replay_edit(
        self, idempotency_key: str, fingerprint: str, path: str
    ) -> Node | None:
        entries = cast(
            list[OpEntry],
            await self._json(
                "query_ops",
                "op_query_ops",
                "$1, $2::jsonb",
                [self._workspace, {"idempotency_key": idempotency_key, "limit": 1}],
            ),
        )
        if not entries:
            return None
        detail = entries[0]["detail"]
        if not isinstance(detail, dict):
            raise _internal_error("edit operation detail is malformed")
        detail_map = cast(dict[str, Any], detail)
        stored = detail_map.get("request_fingerprint")
        if stored != fingerprint:
            raise HoltFsError(
                FsErrorFields(
                    code="idempotency_conflict",
                    message="idempotency key reused with a different edit request",
                    hint="use a fresh idempotency key, or replay the exact same edit",
                    path=path,
                    constraint="idempotency_key",
                    retryable=False,
                )
            )
        receipt = detail_map.get("current_only_result")
        if isinstance(receipt, dict):
            node = cast(dict[str, Any], receipt).get("node")
            if isinstance(node, dict):
                return cast(Node, node)
        return await self._resolve_node(path)

    async def _lookup_write_result(self, key: str, fingerprint: str) -> Node | None:
        result = await self._json(
            "lookup_write_result",
            "op_lookup_write_result",
            "$1, $2, $3",
            [self._workspace, key, fingerprint],
        )
        return cast(Node | None, result)

    def _reject_current_only_base(
        self, base: str | None, operation: str
    ) -> None:
        if base is not None and self._capabilities["revision_chain"] == "current_only":
            raise unsupported(
                "revision_base",
                f"{operation} with base_revision_id is not available on current_only layouts",
            )


class StagingSession:
    """A persisted staging session scoped to the client that opened it."""

    def __init__(self, ops: StagingOps, info: StagingSessionInfo) -> None:
        self._ops = ops
        self._info = info
        self.id = info["id"]
        self.expires_at = info["expires_at"]

    async def info(self) -> StagingSessionInfo:
        return await self._ops.staging_info(self.id)

    async def write(
        self, path: str, data: bytes, options: WriteOptions | None = None
    ) -> StagedOpRecord:
        return await self._ops.staging_write(self.id, path, data, options)

    async def edit(
        self,
        path: str,
        old_text: str,
        new_text: str,
        options: WriteOptions | None = None,
    ) -> StagedOpRecord:
        return await self._ops.staging_edit(self.id, path, old_text, new_text, options)

    async def mkdir(self, path: str, parents: bool = False) -> StagedOpRecord:
        return await self._ops.staging_mkdir(self.id, path, parents)

    async def move(self, source: str, destination: str) -> StagedOpRecord:
        return await self._ops.staging_move(self.id, source, destination)

    async def remove(self, path: str, recursive: bool = False) -> StagedOpRecord:
        return await self._ops.staging_remove(self.id, path, recursive)

    async def restore(self, path: str) -> StagedOpRecord:
        return await self._ops.staging_restore(self.id, path)

    async def commit(self, options: WriteOptions | None = None) -> StagedCommit:
        return await self._ops.staging_commit(self.id, options)

    async def abort(self) -> None:
        await self._ops.staging_abort(self.id)

    @property
    def snapshot(self) -> StagingSessionInfo:
        return self._info


def _placeholder_capabilities(storage: StorageBackend) -> Capabilities:
    caps = storage.capabilities()
    return {
        "revision_chain": "full",
        "presign": {"get": caps.presign_get, "put": caps.presign_put},
        "kernel_version": "",
        "kernel_contract_version": 0,
        "layout_mode": "managed",
        "layout_contract_version": 0,
        "layout_fingerprint": "",
        "schema_version": 0,
    }


__all__ = [
    "HoltFsPgClient",
    "StagingOps",
    "StagingSession",
    "WriteOptions",
]
