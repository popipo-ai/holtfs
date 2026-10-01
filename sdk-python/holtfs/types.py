"""Public SDK value types."""

from __future__ import annotations

from dataclasses import dataclass
from datetime import timedelta
from typing import Literal, TypedDict


class Node(TypedDict):
    id: str
    workspace_id: str
    parent_id: str | None
    name: str
    kind: Literal["file", "directory"]
    current_revision_id: str | None
    deleted_at: str | None
    created_at: str
    modified_at: str


class NodeEntry(TypedDict):
    node: Node
    path: str


class GrepHit(TypedDict):
    node: Node
    path: str
    line_number: int
    line: str


class NodeStat(TypedDict):
    node: Node
    path: str
    size_bytes: int
    mime_type: str
    current_revision_id: str | None
    integrity_status: Literal["verified", "declared"] | None
    content_ownership: Literal["managed", "borrowed"] | None


class Revision(TypedDict):
    id: str
    node_id: str
    base_revision_id: str | None
    content: dict[str, object]
    content_hash: str
    size_bytes: int
    mime_type: str
    integrity_status: Literal["verified", "declared"]
    content_ownership: Literal["managed", "borrowed"]
    status: str
    actor: str | None
    created_at: str


class OpEntry(TypedDict):
    log_id: str
    workspace_id: str
    node_id: str | None
    op: str
    actor: str | None
    idempotency_key: str | None
    from_revision_id: str | None
    to_revision_id: str | None
    detail: object
    created_at: str


class StagedOpRecord(TypedDict):
    op_id: str
    session_id: str
    ordinal: int
    operation: dict[str, object]
    content_key: str | None
    request_fingerprint: str
    created_at: str


class StagedCommit(TypedDict):
    session_id: str
    operations: list[dict[str, object]]
    committed_at: str


class StagingSessionInfo(TypedDict):
    id: str
    workspace_id: str
    status: str
    actor: dict[str, str] | None
    idempotency_key: str | None
    request_fingerprint: str
    expires_at: str
    result: StagedCommit | None
    created_at: str
    finalized_at: str | None


class UploadTicket(TypedDict):
    upload_id: str
    url: str
    headers: dict[str, str]
    expires_at: str


class GcReport(TypedDict):
    scanned_objects: int
    eligible_objects: int
    protected_objects: int
    deleted_keys: list[str]
    would_delete_keys: list[str]
    failures: list[dict[str, object]]


class Savepoint(TypedDict):
    """Serializable session watermark token (spec 0013); persistable across processes."""

    workspace: str
    watermark: str
    created_at: str


class PresignSupport(TypedDict):
    """The storage backend's presign capabilities."""

    get: bool
    put: bool


class Capabilities(TypedDict):
    """The workspace's capability declaration, synthesized once at open (spec 0019 §6).

    Consult it before relying on CAS, undo/history, or presigned uploads.
    """

    revision_chain: Literal["full", "current_only"]
    presign: PresignSupport


ConflictPolicy = Literal["skip", "abort"]


class RevertedOp(TypedDict):
    source_log_id: str
    op: str
    node_id: str | None
    compensation_idempotency_key: str | None


class UndoConflict(TypedDict):
    source_log_id: str
    op: str
    node_id: str | None
    expected: str
    actual: str


class UndoReport(TypedDict):
    """Exact outcome of one undo_to batch; completed is False when any conflict was hit."""

    reverted: list[RevertedOp]
    conflicts: list[UndoConflict]
    completed: bool


@dataclass(frozen=True, slots=True)
class WriteOptions:
    base_revision_id: str | None = None
    mime_type: str | None = None
    idempotency_key: str | None = None


@dataclass(frozen=True, slots=True)
class FileContent:
    data: bytes
    mime_type: str
    inline: bool


@dataclass(frozen=True, slots=True)
class ShellResult:
    status: int
    stdout: bytes
    stderr: str


@dataclass(frozen=True, slots=True)
class UploadOptions:
    expected_sha256: str
    expected_size: int
    mime_type: str
    ttl: timedelta
    write: WriteOptions = WriteOptions()


@dataclass(frozen=True, slots=True)
class GcOptions:
    grace_period: timedelta
    batch_size: int
    dry_run: bool = False


@dataclass(frozen=True, slots=True)
class UndoOptions:
    idempotency_key: str | None = None
    on_conflict: ConflictPolicy = "skip"


@dataclass(frozen=True, slots=True)
class VerifyAdopt:
    mode: str = "verify"


@dataclass(frozen=True, slots=True)
class DeclareAdopt:
    sha256: str
    size_bytes: int
    mode: str = "declare"


AdoptPolicy = VerifyAdopt | DeclareAdopt
