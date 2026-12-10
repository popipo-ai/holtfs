"""Domain types shared by the zero-FFI PostgreSQL client.

The kernel returns JSON payloads; the typed dictionaries below mirror those
shapes exactly.  Only client-local concepts (file bytes, savepoints, adopt
policies) use dataclasses.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any, Literal, TypedDict

NodeKind = Literal["file", "directory"]
RevisionChain = Literal["full", "current_only"]
StorageKind = Literal["inline", "external"]
ContentOwnership = Literal["managed", "borrowed"]
IntegrityStatus = Literal["verified", "declared"]
ConflictPolicy = Literal["skip", "abort"]
WriteMode = Literal["direct", "staging", "readonly"]


class Node(TypedDict):
    """A workspace node (mirrors the kernel ``_node_json`` payload)."""

    id: str
    workspace_id: str
    parent_id: str | None
    name: str
    kind: NodeKind
    current_revision_id: str | None
    deleted_at: str | None
    created_at: str
    modified_at: str


class InlineContent(TypedDict):
    storage: Literal["inline"]
    text: str


class ExternalContent(TypedDict):
    storage: Literal["external"]
    content_key: str


RevisionContent = InlineContent | ExternalContent


class Revision(TypedDict):
    """A committed revision (full revision-chain profile)."""

    id: str
    node_id: str
    base_revision_id: str | None
    content: RevisionContent
    content_hash: str
    size_bytes: int
    mime_type: str
    integrity_status: IntegrityStatus
    content_ownership: ContentOwnership
    status: str
    actor: str | None
    created_at: str


class ContentSnapshot(TypedDict):
    """The current content snapshot on a ``current_only`` workspace."""

    node_id: str
    content: RevisionContent
    content_hash: str
    size_bytes: int
    mime_type: str
    integrity_status: IntegrityStatus
    content_ownership: ContentOwnership
    actor: str | None


class VersionedCurrent(Revision):
    versioning: Literal["versioned"]


class UnversionedCurrent(ContentSnapshot):
    versioning: Literal["unversioned"]


CurrentContent = VersionedCurrent | UnversionedCurrent

VersionedRevision = Revision


class UnversionedNode(Node):
    versioning: Literal["unversioned"]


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
    integrity_status: IntegrityStatus | None
    content_ownership: ContentOwnership | None


class OpEntry(TypedDict):
    log_id: str
    workspace_id: str
    node_id: str | None
    op: str
    actor: str | None
    idempotency_key: str | None
    from_revision_id: str | None
    to_revision_id: str | None
    detail: Any
    created_at: str


class Actor(TypedDict):
    id: str


class StagedRevision(TypedDict):
    base_revision_id: str | None
    content: RevisionContent
    content_hash: str
    size_bytes: int
    mime_type: str
    integrity_status: IntegrityStatus
    content_ownership: ContentOwnership
    status: str
    operation: str


StagedOperation = dict[str, Any]


class StagedOpRecord(TypedDict):
    op_id: str
    session_id: str
    ordinal: int
    operation: Any
    content_key: str | None
    request_fingerprint: str
    created_at: str


class StagedOpResult(TypedDict):
    op_id: str
    ordinal: int
    node_id: str | None
    revision_id: str | None
    affected_nodes: int


class StagedCommit(TypedDict):
    session_id: str
    operations: list[StagedOpResult]
    committed_at: str


class StagingSessionInfo(TypedDict):
    id: str
    workspace_id: str
    status: Literal["open", "committed", "aborted"]
    actor: Actor | None
    idempotency_key: str | None
    request_fingerprint: str
    expires_at: str
    result: Any
    created_at: str
    finalized_at: str | None


class UploadRequest(TypedDict):
    id: str
    workspace_id: str
    path: str
    staging_key: str
    expected_hash: str
    expected_size: int
    mime_type: str
    base_revision_id: str | None
    status: Literal["pending", "committed", "aborted"]
    actor: Actor | None
    idempotency_key: str | None
    request_fingerprint: str
    expires_at: str
    result: Any
    created_at: str
    finalized_at: str | None


class UploadCommit(TypedDict):
    upload_id: str
    node_id: str
    revision_id: str | None
    committed_at: str


class CurrentOnlyWriteReceipt(TypedDict):
    version: int
    node: Node


class StoredUploadResult(TypedDict, total=False):
    upload_id: str
    node_id: str
    revision_id: str | None
    committed_at: str
    current_only_result: CurrentOnlyWriteReceipt


class UploadTicket(TypedDict):
    upload_id: str
    url: str
    headers: dict[str, str]
    expires_at: str


class Savepoint(TypedDict):
    workspace: str
    watermark: str
    created_at: str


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
    reverted: list[RevertedOp]
    conflicts: list[UndoConflict]
    completed: bool


class Capabilities(TypedDict):
    revision_chain: RevisionChain
    presign: dict[str, bool]
    kernel_version: str
    kernel_contract_version: int
    layout_mode: Literal["managed", "bound"]
    layout_contract_version: int
    layout_fingerprint: str
    schema_version: int


@dataclass(frozen=True, slots=True)
class FileContent:
    """Materialized file bytes plus their declared MIME type."""

    data: bytes
    mime_type: str
    inline: bool


@dataclass(frozen=True, slots=True)
class AdoptPolicy:
    """How ``HoltFsPgClient.adopt`` should validate a borrowed object."""

    mode: Literal["verify", "declare"]
    sha256: str | None = None
    size_bytes: int | None = None

    @classmethod
    def verify(cls) -> AdoptPolicy:
        return cls(mode="verify")

    @classmethod
    def declare(cls, *, sha256: str, size_bytes: int) -> AdoptPolicy:
        return cls(mode="declare", sha256=sha256, size_bytes=size_bytes)


@dataclass(frozen=True, slots=True)
class Limits:
    """Runtime limits mirrored from ``holtfs_core::Limits`` defaults."""

    max_file_size: int = 256 * 1024 * 1024
    max_nodes_per_workspace: int = 1_000_000
    max_find_results: int = 10_000
    max_grep_results: int = 10_000
    max_output_bytes: int = 16 * 1024 * 1024


@dataclass(frozen=True, slots=True)
class GcFailure:
    key: str
    error: BaseException


@dataclass(frozen=True, slots=True)
class GcReport:
    scanned_objects: int
    eligible_objects: int
    protected_objects: int
    deleted_keys: list[str]
    would_delete_keys: list[str]
    failures: list[GcFailure]
