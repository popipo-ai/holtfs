"""Public configuration types and private validated transport."""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from datetime import timedelta

from .errors import invalid_input


@dataclass(frozen=True, slots=True)
class NodeColumns:
    """Column mapping for the logical `nodes` table (all fields required)."""

    id: str
    workspace_id: str
    parent_id: str
    name: str
    kind: str
    current_revision_id: str
    deleted_at: str
    created_at: str
    modified_at: str


@dataclass(frozen=True, slots=True)
class RevisionColumns:
    """Column mapping for the logical `revisions` table (all fields required)."""

    id: str
    node_id: str
    base_revision_id: str
    storage: str
    content_text: str
    content_key: str
    content_hash: str
    size_bytes: str
    mime_type: str
    status: str
    actor: str
    created_at: str


@dataclass(frozen=True, slots=True)
class MetadataColumns:
    """Column mapping for the logical `revision_metadata` table (all fields required)."""

    revision_id: str
    integrity_status: str
    content_ownership: str
    created_at: str


@dataclass(frozen=True, slots=True)
class NodeTableBinding:
    table: str
    columns: NodeColumns


@dataclass(frozen=True, slots=True)
class RevisionTableBinding:
    table: str
    columns: RevisionColumns


@dataclass(frozen=True, slots=True)
class MetadataTableBinding:
    table: str
    columns: MetadataColumns


@dataclass(frozen=True, slots=True)
class FileGraphBinding:
    """The full profile's `file_graph` closure: three tables bound together (ADR-0011)."""

    nodes: NodeTableBinding
    revisions: RevisionTableBinding
    revision_metadata: MetadataTableBinding


@dataclass(frozen=True, slots=True)
class CurrentOnlyNodeColumns:
    """Column mapping for the current_only `nodes` table: 9 tree + 8 content columns
    (schema/0005 §2; all fields required)."""

    id: str
    workspace_id: str
    parent_id: str
    name: str
    kind: str
    current_revision_id: str
    deleted_at: str
    created_at: str
    modified_at: str
    content_text: str
    content_key: str
    content_hash: str
    size_bytes: str
    mime_type: str
    actor: str
    integrity_status: str
    content_ownership: str


@dataclass(frozen=True, slots=True)
class CurrentOnlyNodeTableBinding:
    table: str
    columns: CurrentOnlyNodeColumns


@dataclass(frozen=True, slots=True)
class CurrentOnlyFileGraphBinding:
    """The current_only profile's `file_graph`: only `nodes`, with content columns."""

    nodes: CurrentOnlyNodeTableBinding


@dataclass(frozen=True, slots=True)
class DatabaseLayout:
    """DbLayout document (spec 0014); `None` on DatabaseConfig keeps managed.

    `revision_chain` defaults to `full`; `current_only` requires
    `contract_version=2` explicitly and the single-table binding (schema/0005 §1).
    """

    mode: str = "managed"
    contract_version: int = 1
    revision_chain: str = "full"
    file_graph: FileGraphBinding | CurrentOnlyFileGraphBinding | None = None


@dataclass(frozen=True, slots=True, repr=False)
class DatabaseConfig:
    url: str
    schema: str = "holtfs"
    pool_size: int = 10
    layout: DatabaseLayout | None = None

    def __repr__(self) -> str:
        return (
            "DatabaseConfig("
            "url=<redacted>, "
            f"schema={self.schema!r}, pool_size={self.pool_size!r}, "
            f"layout={'<set>' if self.layout is not None else None})"
        )


@dataclass(frozen=True, slots=True)
class MemoryStorage:
    kind: str = field(default="memory", init=False)


@dataclass(frozen=True, slots=True)
class LocalStorage:
    root: str
    kind: str = field(default="local", init=False)


@dataclass(frozen=True, slots=True, repr=False)
class S3Storage:
    endpoint: str
    region: str
    bucket: str
    access_key_id: str
    secret_access_key: str
    path_style: bool = True
    prefix: str = ""
    kind: str = field(default="s3", init=False)

    def __repr__(self) -> str:
        return (
            "S3Storage("
            f"endpoint={self.endpoint!r}, region={self.region!r}, bucket={self.bucket!r}, "
            "access_key_id=<redacted>, secret_access_key=<redacted>, "
            f"path_style={self.path_style!r}, prefix={self.prefix!r})"
        )


@dataclass(frozen=True, slots=True, repr=False)
class OssStorage:
    endpoint: str
    bucket: str
    access_key_id: str
    access_key_secret: str
    presign_endpoint: str | None = None
    security_token: str | None = None
    managed_prefix: str = "holtfs"
    addressing_style: str = "virtual"
    presign_addressing_style: str | None = None
    kind: str = field(default="oss", init=False)

    def __repr__(self) -> str:
        return (
            "OssStorage("
            f"endpoint={self.endpoint!r}, bucket={self.bucket!r}, "
            "access_key_id=<redacted>, access_key_secret=<redacted>, "
            f"presign_endpoint={self.presign_endpoint!r}, security_token=<redacted>, "
            f"managed_prefix={self.managed_prefix!r}, addressing_style={self.addressing_style!r}, "
            f"presign_addressing_style={self.presign_addressing_style!r})"
        )


StorageConfig = MemoryStorage | LocalStorage | S3Storage | OssStorage


@dataclass(frozen=True, slots=True)
class Limits:
    max_file_size: int = 256 * 1024 * 1024
    max_nodes_per_workspace: int = 1_000_000
    grep_timeout: timedelta = timedelta(seconds=30)
    max_find_results: int = 10_000
    max_grep_results: int = 10_000
    max_output_bytes: int = 16 * 1024 * 1024
    max_source_bytes: int = 64 * 1024
    max_pipe_stages: int = 16
    max_command_count: int = 64
    operation_timeout: timedelta = timedelta(seconds=30)
    staging_ttl: timedelta = timedelta(hours=1)
    upload_ttl: timedelta = timedelta(minutes=15)
    orphan_grace: timedelta = timedelta(hours=1)
    gc_batch_size: int = 256


@dataclass(frozen=True, slots=True, repr=False)
class Config:
    database: DatabaseConfig
    storage: StorageConfig = field(default_factory=MemoryStorage)
    inline_threshold: int = 64 * 1024
    limits: Limits = field(default_factory=Limits)
    migrate: bool = False

    def __repr__(self) -> str:
        return (
            "Config(database=DatabaseConfig(url=<redacted>, "
            f"schema={self.database.schema!r}, pool_size={self.database.pool_size!r}), "
            f"storage={self.storage!r}, inline_threshold={self.inline_threshold!r}, "
            f"limits={self.limits!r}, migrate={self.migrate!r})"
        )


def encode_config(config: object) -> tuple[str, int]:
    if not isinstance(config, Config):
        raise invalid_input("configuration must be a Config instance", "sdk_config")
    database = _database_config(config.database)
    database_url = _nonempty_string(database.url, "database_url", "database URL must not be empty")
    database_schema = _string(database.schema, "database_schema")
    layout_json = _encode_layout(database.layout)
    storage = _storage_config(config.storage)
    limits = _limits(config.limits)
    migrate = _boolean(config.migrate, "migrate")
    payload: dict[str, object] = {
        "databaseUrl": database_url,
        "databaseSchema": database_schema,
        "databasePoolSize": _positive_int(database.pool_size, "database_pool_size"),
        "databaseLayout": layout_json,
        "storageKind": storage.kind,
        "localRoot": None,
        "s3Endpoint": None,
        "s3Region": None,
        "s3Bucket": None,
        "s3AccessKeyId": None,
        "s3SecretAccessKey": None,
        "s3PathStyle": True,
        "s3Prefix": "",
        "ossEndpoint": None,
        "ossPresignEndpoint": None,
        "ossBucket": None,
        "ossAccessKeyId": None,
        "ossAccessKeySecret": None,
        "ossSecurityToken": None,
        "ossManagedPrefix": "holtfs",
        "ossAddressingStyle": "virtual",
        "ossPresignAddressingStyle": None,
        "inlineThreshold": _positive_int(config.inline_threshold, "inline_threshold"),
        "maxFileSize": _positive_int(limits.max_file_size, "max_file_size"),
        "maxNodesPerWorkspace": _positive_int(limits.max_nodes_per_workspace, "max_nodes_per_workspace"),
        "grepTimeoutNanos": _duration_nanos(limits.grep_timeout, "grep_timeout"),
        "maxFindResults": _positive_int(limits.max_find_results, "max_find_results"),
        "maxGrepResults": _positive_int(limits.max_grep_results, "max_grep_results"),
        "maxOutputBytes": _positive_int(limits.max_output_bytes, "max_output_bytes"),
        "maxSourceBytes": _positive_int(limits.max_source_bytes, "max_source_bytes"),
        "maxPipeStages": _positive_int(limits.max_pipe_stages, "max_pipe_stages"),
        "maxCommandCount": _positive_int(limits.max_command_count, "max_command_count"),
        "operationTimeoutNanos": _duration_nanos(limits.operation_timeout, "operation_timeout"),
        "stagingTtlNanos": _duration_nanos(limits.staging_ttl, "staging_ttl"),
        "uploadTtlNanos": _duration_nanos(limits.upload_ttl, "upload_ttl"),
        "orphanGraceNanos": _duration_nanos(limits.orphan_grace, "orphan_grace"),
        "gcBatchSize": _positive_int(limits.gc_batch_size, "gc_batch_size"),
        "migrate": migrate,
    }
    if isinstance(storage, LocalStorage):
        payload["localRoot"] = _nonempty_string(
            storage.root, "local_root", "local storage root must not be empty"
        )
    elif isinstance(storage, S3Storage):
        required = {
            "s3_endpoint": storage.endpoint,
            "s3_region": storage.region,
            "s3_bucket": storage.bucket,
            "s3_access_key_id": storage.access_key_id,
            "s3_secret_access_key": storage.secret_access_key,
        }
        validated = {
            constraint: _nonempty_string(value, constraint, "required S3 configuration is empty")
            for constraint, value in required.items()
        }
        payload.update(
            {
                "s3Endpoint": validated["s3_endpoint"],
                "s3Region": validated["s3_region"],
                "s3Bucket": validated["s3_bucket"],
                "s3AccessKeyId": validated["s3_access_key_id"],
                "s3SecretAccessKey": validated["s3_secret_access_key"],
                "s3PathStyle": _boolean(storage.path_style, "s3_path_style"),
                "s3Prefix": _string(storage.prefix, "s3_prefix"),
            }
        )
    elif isinstance(storage, OssStorage):
        required = {
            "oss_endpoint": storage.endpoint,
            "oss_bucket": storage.bucket,
            "oss_access_key_id": storage.access_key_id,
            "oss_access_key_secret": storage.access_key_secret,
        }
        validated = {
            constraint: _nonempty_string(value, constraint, "required OSS configuration is empty")
            for constraint, value in required.items()
        }
        addressing_style = _nonempty_string(
            storage.addressing_style, "oss_addressing_style", "addressing style must not be empty"
        )
        payload.update(
            {
                "ossEndpoint": validated["oss_endpoint"],
                "ossPresignEndpoint": _optional_string(
                    storage.presign_endpoint, "oss_presign_endpoint"
                ),
                "ossBucket": validated["oss_bucket"],
                "ossAccessKeyId": validated["oss_access_key_id"],
                "ossAccessKeySecret": validated["oss_access_key_secret"],
                "ossSecurityToken": _optional_string(storage.security_token, "oss_security_token"),
                "ossManagedPrefix": _nonempty_string(
                    storage.managed_prefix, "oss_managed_prefix", "managed prefix must not be empty"
                ),
                "ossAddressingStyle": addressing_style,
                "ossPresignAddressingStyle": _optional_string(
                    storage.presign_addressing_style, "oss_presign_addressing_style"
                ),
            }
        )
    return json.dumps(payload, separators=(",", ":")), limits.max_file_size


def _encode_layout(layout: DatabaseLayout | None) -> str | None:
    """Render the DbLayout JSON document in holtfs-core's serde shape."""
    if layout is None:
        return None
    mode = layout.mode
    if mode not in ("managed", "bound"):
        raise invalid_input("layout mode must be managed or bound", "database_layout")
    revision_chain = layout.revision_chain
    if revision_chain not in ("full", "current_only"):
        raise invalid_input(
            "layout revision_chain must be full or current_only", "database_layout"
        )
    if mode == "bound" and layout.file_graph is None:
        raise invalid_input(
            "bound layout requires a complete file_graph binding", "database_layout"
        )
    if mode == "managed" and layout.file_graph is not None:
        raise invalid_input(
            "managed layout must not declare file_graph bindings", "database_layout"
        )

    # schema/0005 §1：current_only 必须显式 contract v2 且只绑 nodes 单表。
    if revision_chain == "current_only":
        if mode != "bound":
            raise invalid_input(
                "revision_chain current_only is only valid with mode bound", "database_layout"
            )
        if layout.contract_version != 2:
            raise invalid_input(
                "revision_chain current_only requires an explicit contract_version 2",
                "database_layout",
            )
        graph = layout.file_graph
        if not isinstance(graph, CurrentOnlyFileGraphBinding):
            raise invalid_input(
                "revision_chain current_only binds only the nodes table (with content columns)",
                "database_layout",
            )
        document: dict[str, object] = {
            "mode": mode,
            "contract_version": 2,
            "revision_chain": "current_only",
            "file_graph": {
                "nodes": _table_document(graph.nodes, "nodes", _CURRENT_ONLY_NODE_FIELDS),
            },
        }
        return json.dumps(document, separators=(",", ":"))

    if layout.contract_version != 1:
        raise invalid_input("unsupported layout contract version", "database_layout")
    document = {
        "mode": mode,
        "contract_version": layout.contract_version,
    }
    if layout.file_graph is not None:
        graph = layout.file_graph
        if not isinstance(graph, FileGraphBinding):
            raise invalid_input(
                'a nodes-only file_graph binding requires revision_chain "current_only"',
                "database_layout",
            )
        document["file_graph"] = {
            "nodes": _table_document(graph.nodes, "nodes", _NODE_FIELDS),
            "revisions": _table_document(graph.revisions, "revisions", _REVISION_FIELDS),
            "revision_metadata": _table_document(
                graph.revision_metadata, "revision_metadata", _METADATA_FIELDS
            ),
        }
    return json.dumps(document, separators=(",", ":"))


_NODE_FIELDS = (
    "id",
    "workspace_id",
    "parent_id",
    "name",
    "kind",
    "current_revision_id",
    "deleted_at",
    "created_at",
    "modified_at",
)

_REVISION_FIELDS = (
    "id",
    "node_id",
    "base_revision_id",
    "storage",
    "content_text",
    "content_key",
    "content_hash",
    "size_bytes",
    "mime_type",
    "status",
    "actor",
    "created_at",
)

_METADATA_FIELDS = (
    "revision_id",
    "integrity_status",
    "content_ownership",
    "created_at",
)

_CURRENT_ONLY_NODE_FIELDS = (
    *_NODE_FIELDS,
    "content_text",
    "content_key",
    "content_hash",
    "size_bytes",
    "mime_type",
    "actor",
    "integrity_status",
    "content_ownership",
)


def _table_document(
    binding: object, label: str, fields: tuple[str, ...]
) -> dict[str, object]:
    table = getattr(binding, "table", None)
    if not isinstance(table, str) or not table.strip():
        raise invalid_input(
            f"layout file_graph.{label}.table must be a non-empty string", "database_layout"
        )
    columns = getattr(binding, "columns", None)
    if columns is None:
        raise invalid_input(f"layout file_graph.{label}.columns is required", "database_layout")
    mapped: dict[str, str] = {}
    for field_name in fields:
        value = getattr(columns, field_name, None)
        if not isinstance(value, str) or not value.strip():
            raise invalid_input(
                f"layout file_graph.{label}.columns.{field_name} must be a non-empty string",
                "database_layout",
            )
        mapped[field_name] = value
    return {"table": table, "columns": mapped}


def duration_nanos(value: timedelta, constraint: str) -> int:
    return _duration_nanos(value, constraint)


def positive_int(value: int, constraint: str) -> int:
    return _positive_int(value, constraint)


def nonnegative_int(value: int, constraint: str) -> int:
    return _nonnegative_int(value, constraint)


def _nonnegative_int(value: object, constraint: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0 or value > 2**63 - 1:
        raise invalid_input(f"{constraint} must be a non-negative 63-bit integer", constraint)
    return value


def _positive_int(value: object, constraint: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0 or value > 2**63 - 1:
        raise invalid_input(f"{constraint} must be a positive 63-bit integer", constraint)
    return value


def _duration_nanos(value: object, constraint: str) -> int:
    if not isinstance(value, timedelta) or value <= timedelta(0):
        raise invalid_input(f"{constraint} must be a positive timedelta", constraint)
    nanos = (value.days * 86_400 + value.seconds) * 1_000_000_000 + value.microseconds * 1_000
    if nanos > 2**63 - 1:
        raise invalid_input(f"{constraint} exceeds the native duration range", constraint)
    return nanos


def _database_config(value: object) -> DatabaseConfig:
    if not isinstance(value, DatabaseConfig):
        raise invalid_input("database must be a DatabaseConfig instance", "database")
    return value


def _storage_config(value: object) -> StorageConfig:
    if not isinstance(value, (MemoryStorage, LocalStorage, S3Storage, OssStorage)):
        raise invalid_input("storage configuration type is unsupported", "storage")
    return value


def _limits(value: object) -> Limits:
    if not isinstance(value, Limits):
        raise invalid_input("limits must be a Limits instance", "limits")
    return value


def _string(value: object, constraint: str) -> str:
    if not isinstance(value, str):
        raise invalid_input(f"{constraint} must be a string", constraint)
    return value


def _nonempty_string(value: object, constraint: str, message: str) -> str:
    text = _string(value, constraint)
    if not text.strip():
        raise invalid_input(message, constraint)
    return text


def _optional_string(value: object, constraint: str) -> str | None:
    if value is None:
        return None
    return _string(value, constraint)


def _boolean(value: object, constraint: str) -> bool:
    if not isinstance(value, bool):
        raise invalid_input(f"{constraint} must be a boolean", constraint)
    return value
