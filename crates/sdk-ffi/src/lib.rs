//! Private UniFFI mechanism layer for the Go SDK.
//!
//! This crate owns only foreign-runtime concerns: DTO conversion, a managed Tokio runtime,
//! cancellation registration, structured error transport, and opaque-handle lifecycle. Filesystem
//! policy and behavior stay in the `holtfs` facade and core crates.

#![forbid(unsafe_code)]
#![allow(
    clippy::result_large_err,
    reason = "the stable UniFFI error record must own all six public fields across the ABI"
)]

use std::{
    future::Future,
    num::NonZeroUsize,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use dashmap::{DashMap, mapref::entry::Entry};
use holtfs::{
    Actor, AdoptMode, ConflictPolicy, DbConfig, DbLayout, ErrorCode, FsConfig, FsError, GcOptions,
    Limits, NodeStat, OssAddressingStyle, OssConfig, S3Config, Savepoint, Shell, StagingSession,
    StorageBackend, StorageConfig, UndoOpts, WorkspaceFs, WorkspacePath, WriteOpts,
};
use serde::{Deserialize, Serialize};
use tokio::{runtime::Runtime, sync::Notify, task::JoinError};
use tokio_util::sync::CancellationToken;
use typed_builder::TypedBuilder;
use uuid::Uuid;

fn default_oss_managed_prefix() -> String {
    "holtfs".to_string()
}

fn default_oss_addressing_style() -> String {
    "virtual".to_string()
}

/// Flat configuration DTO consumed only by generated bindings.
#[derive(Clone, Deserialize, TypedBuilder)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct FfiConfig {
    /// Database connection URL.
    pub database_url: String,
    /// PostgreSQL schema name; ignored by SQLite queries.
    pub database_schema: String,
    /// Database connection pool size.
    pub database_pool_size: u32,
    /// Optional `DbLayout` document as JSON (spec 0014：managed/bound)。
    ///
    /// 跨 FFI 以 JSON 字符串传输（嵌套文档不铺平为扁平字段，保持 Rust core 的
    /// serde schema 为唯一事实源）；缺省即 canonical managed。
    #[builder(default, setter(strip_option))]
    pub database_layout: Option<String>,
    /// Storage discriminator: `memory`, `local`, or `s3`.
    pub storage_kind: String,
    /// Local storage root when `storage_kind` is `local`.
    pub local_root: Option<String>,
    /// S3-compatible endpoint.
    pub s3_endpoint: Option<String>,
    /// S3 region.
    pub s3_region: Option<String>,
    /// S3 bucket.
    pub s3_bucket: Option<String>,
    /// S3 access key id.
    pub s3_access_key_id: Option<String>,
    /// S3 secret access key.
    pub s3_secret_access_key: Option<String>,
    /// Whether S3 requests use path-style addressing.
    pub s3_path_style: bool,
    /// Prefix applied to managed object keys.
    pub s3_prefix: String,
    /// OSS endpoint for server-side requests (required when `storage_kind` is `oss`).
    #[serde(default)]
    #[builder(default, setter(strip_option))]
    pub oss_endpoint: Option<String>,
    /// OSS endpoint used to mint presigned URLs; falls back to `oss_endpoint`.
    #[serde(default)]
    #[builder(default, setter(strip_option))]
    pub oss_presign_endpoint: Option<String>,
    /// OSS bucket (required when `storage_kind` is `oss`).
    #[serde(default)]
    #[builder(default, setter(strip_option))]
    pub oss_bucket: Option<String>,
    /// OSS access key id (required when `storage_kind` is `oss`).
    #[serde(default)]
    #[builder(default, setter(strip_option))]
    pub oss_access_key_id: Option<String>,
    /// OSS access key secret (required when `storage_kind` is `oss`; Debug 脱敏).
    #[serde(default)]
    #[builder(default, setter(strip_option))]
    pub oss_access_key_secret: Option<String>,
    /// Optional STS security token (Debug 脱敏).
    #[serde(default)]
    #[builder(default, setter(strip_option))]
    pub oss_security_token: Option<String>,
    /// Physical prefix for managed objects (default `holtfs`).
    #[serde(default = "default_oss_managed_prefix")]
    #[builder(default = default_oss_managed_prefix())]
    pub oss_managed_prefix: String,
    /// Addressing style: `virtual` (default), `path`, or `cname`.
    #[serde(default = "default_oss_addressing_style")]
    #[builder(default = default_oss_addressing_style())]
    pub oss_addressing_style: String,
    /// Presign addressing style; falls back to `oss_addressing_style`.
    #[serde(default)]
    #[builder(default, setter(strip_option))]
    pub oss_presign_addressing_style: Option<String>,
    /// Inline content threshold in bytes.
    pub inline_threshold: u64,
    /// Maximum whole-file size.
    #[builder(default = 256 * 1024 * 1024)]
    pub max_file_size: u64,
    /// Maximum persisted nodes per workspace.
    #[builder(default = 1_000_000)]
    pub max_nodes_per_workspace: u64,
    /// Grep deadline in nanoseconds.
    #[builder(default = 30_000_000_000)]
    pub grep_timeout_nanos: u64,
    /// Maximum find results.
    #[builder(default = 10_000)]
    pub max_find_results: u64,
    /// Maximum grep results.
    #[builder(default = 10_000)]
    pub max_grep_results: u64,
    /// Maximum shell output bytes.
    #[builder(default = 16 * 1024 * 1024)]
    pub max_output_bytes: u64,
    /// Maximum shell source bytes.
    #[builder(default = 64 * 1024)]
    pub max_source_bytes: u64,
    /// Maximum pipeline stages.
    #[builder(default = 16)]
    pub max_pipe_stages: u64,
    /// Maximum commands in one shell source.
    #[builder(default = 64)]
    pub max_command_count: u64,
    /// General operation deadline in nanoseconds.
    #[builder(default = 30_000_000_000)]
    pub operation_timeout_nanos: u64,
    /// Maximum staging TTL in nanoseconds.
    #[builder(default = 3_600_000_000_000)]
    pub staging_ttl_nanos: u64,
    /// Maximum browser-upload TTL in nanoseconds.
    #[builder(default = 900_000_000_000)]
    pub upload_ttl_nanos: u64,
    /// Minimum orphan age in nanoseconds.
    #[builder(default = 3_600_000_000_000)]
    pub orphan_grace_nanos: u64,
    /// Maximum object reference query batch.
    #[builder(default = 256)]
    pub gc_batch_size: u64,
    /// Whether open explicitly provisions the schema through `holtfs-schema`.
    pub migrate: bool,
}

impl std::fmt::Debug for FfiConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FfiConfig")
            .field("database_url", &"<redacted>")
            .field("database_schema", &self.database_schema)
            .field("database_pool_size", &self.database_pool_size)
            .field(
                "database_layout",
                &self.database_layout.as_ref().map(|_| "<set>"),
            )
            .field("storage_kind", &self.storage_kind)
            .field("local_root", &self.local_root)
            .field("s3_endpoint", &self.s3_endpoint)
            .field("s3_region", &self.s3_region)
            .field("s3_bucket", &self.s3_bucket)
            .field(
                "s3_access_key_id",
                &self.s3_access_key_id.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "s3_secret_access_key",
                &self.s3_secret_access_key.as_ref().map(|_| "<redacted>"),
            )
            .field("s3_path_style", &self.s3_path_style)
            .field("s3_prefix", &self.s3_prefix)
            .field("oss_endpoint", &self.oss_endpoint)
            .field("oss_presign_endpoint", &self.oss_presign_endpoint)
            .field("oss_bucket", &self.oss_bucket)
            .field(
                "oss_access_key_id",
                &self.oss_access_key_id.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "oss_access_key_secret",
                &self.oss_access_key_secret.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "oss_security_token",
                &self.oss_security_token.as_ref().map(|_| "<redacted>"),
            )
            .field("oss_managed_prefix", &self.oss_managed_prefix)
            .field("oss_addressing_style", &self.oss_addressing_style)
            .field(
                "oss_presign_addressing_style",
                &self.oss_presign_addressing_style,
            )
            .field("inline_threshold", &self.inline_threshold)
            .field("max_file_size", &self.max_file_size)
            .field("max_nodes_per_workspace", &self.max_nodes_per_workspace)
            .field("grep_timeout_nanos", &self.grep_timeout_nanos)
            .field("max_find_results", &self.max_find_results)
            .field("max_grep_results", &self.max_grep_results)
            .field("max_output_bytes", &self.max_output_bytes)
            .field("max_source_bytes", &self.max_source_bytes)
            .field("max_pipe_stages", &self.max_pipe_stages)
            .field("max_command_count", &self.max_command_count)
            .field("operation_timeout_nanos", &self.operation_timeout_nanos)
            .field("staging_ttl_nanos", &self.staging_ttl_nanos)
            .field("upload_ttl_nanos", &self.upload_ttl_nanos)
            .field("orphan_grace_nanos", &self.orphan_grace_nanos)
            .field("gc_batch_size", &self.gc_batch_size)
            .field("migrate", &self.migrate)
            .finish()
    }
}

impl FfiConfig {
    /// Decode the private cross-runtime configuration transport.
    ///
    /// # Errors
    ///
    /// Returns a stable structured error without echoing input when the JSON shape is invalid.
    pub fn from_json(json: &str) -> Result<Self, FfiError> {
        serde_json::from_str(json)
            .map_err(|_| FfiError::invalid_input("SDK configuration JSON is invalid", "sdk_config"))
    }

    /// `storage_kind == "oss"` 的 OssConfig 投影（必填缺失/非法枚举按字段 constraint 拒绝）。
    fn oss_backend(&self) -> Result<StorageBackend, FfiError> {
        let parse_style = |value: &str, constraint: &'static str| {
            value
                .parse::<OssAddressingStyle>()
                .map_err(|error| FfiError::invalid_input(error.message, constraint))
        };
        let mut oss = OssConfig::builder()
            .endpoint(required_config(self.oss_endpoint.as_ref(), "oss_endpoint")?)
            .bucket(required_config(self.oss_bucket.as_ref(), "oss_bucket")?)
            .access_key_id(required_config(
                self.oss_access_key_id.as_ref(),
                "oss_access_key_id",
            )?)
            .access_key_secret(required_config(
                self.oss_access_key_secret.as_ref(),
                "oss_access_key_secret",
            )?)
            .managed_prefix(self.oss_managed_prefix.clone())
            .addressing_style(parse_style(
                &self.oss_addressing_style,
                "oss_addressing_style",
            )?)
            .build();
        if let Some(value) = &self.oss_presign_endpoint {
            oss.presign_endpoint = Some(value.clone());
        }
        if let Some(value) = &self.oss_security_token {
            oss.security_token = Some(value.clone());
        }
        if let Some(value) = &self.oss_presign_addressing_style {
            oss.presign_addressing_style =
                Some(parse_style(value, "oss_presign_addressing_style")?);
        }
        Ok(StorageBackend::Oss(oss))
    }

    fn to_fs_config(&self) -> Result<FsConfig, FfiError> {
        let layout = match &self.database_layout {
            Some(json) => serde_json::from_str::<DbLayout>(json).map_err(|_| {
                FfiError::invalid_input("database layout JSON is invalid", "database_layout")
            })?,
            None => DbLayout::default(),
        };
        let db = DbConfig::builder()
            .url(self.database_url.clone())
            .schema(self.database_schema.clone())
            .pool_size(self.database_pool_size)
            .layout(layout)
            .build();
        let backend = match self.storage_kind.as_str() {
            "memory" => StorageBackend::Memory,
            "local" => StorageBackend::LocalFs {
                root: required_config(self.local_root.as_ref(), "local_root")?,
            },
            "s3" => StorageBackend::S3(
                S3Config::builder()
                    .endpoint(required_config(self.s3_endpoint.as_ref(), "s3_endpoint")?)
                    .region(required_config(self.s3_region.as_ref(), "s3_region")?)
                    .bucket(required_config(self.s3_bucket.as_ref(), "s3_bucket")?)
                    .access_key_id(required_config(
                        self.s3_access_key_id.as_ref(),
                        "s3_access_key_id",
                    )?)
                    .secret_access_key(required_config(
                        self.s3_secret_access_key.as_ref(),
                        "s3_secret_access_key",
                    )?)
                    .path_style(self.s3_path_style)
                    .prefix(self.s3_prefix.clone())
                    .build(),
            ),
            "oss" => self.oss_backend()?,
            _ => {
                return Err(FfiError::invalid_input(
                    "storage kind must be memory, local, s3, or oss",
                    "storage_kind",
                ));
            }
        };
        let storage = StorageConfig::builder().backend(backend).build();
        let gc_batch_size = usize::try_from(self.gc_batch_size)
            .map_err(|_| FfiError::invalid_input("GC batch size exceeds usize", "gc_batch_size"))?;
        let limits = Limits::builder()
            .max_file_size(self.max_file_size)
            .max_nodes_per_workspace(self.max_nodes_per_workspace)
            .grep_timeout(Duration::from_nanos(self.grep_timeout_nanos))
            .max_find_results(self.max_find_results)
            .max_grep_results(self.max_grep_results)
            .max_output_bytes(self.max_output_bytes)
            .max_source_bytes(self.max_source_bytes)
            .max_pipe_stages(self.max_pipe_stages)
            .max_command_count(self.max_command_count)
            .operation_timeout(Duration::from_nanos(self.operation_timeout_nanos))
            .staging_ttl(Duration::from_nanos(self.staging_ttl_nanos))
            .upload_ttl(Duration::from_nanos(self.upload_ttl_nanos))
            .orphan_grace(Duration::from_nanos(self.orphan_grace_nanos))
            .gc_batch_size(gc_batch_size)
            .build();
        let config = FsConfig::builder()
            .db(db)
            .storage(storage)
            .inline_threshold(self.inline_threshold)
            .limits(limits)
            .build();
        config.validate().map_err(FfiError::from)?;
        Ok(config)
    }
}

/// Stable six-field error DTO used by every foreign-language wrapper.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct FfiError {
    /// Stable machine-readable error code.
    pub code: String,
    /// Public human-readable message.
    pub message: String,
    /// Optional self-correction hint.
    pub hint: Option<String>,
    /// Optional workspace path.
    pub path: Option<String>,
    /// Optional violated constraint.
    pub constraint: Option<String>,
    /// Whether retrying may succeed.
    pub retryable: bool,
}

impl FfiError {
    fn invalid_input(message: impl Into<String>, constraint: impl Into<String>) -> Self {
        Self {
            code: ErrorCode::InvalidInput.as_str().to_string(),
            message: message.into(),
            hint: None,
            path: None,
            constraint: Some(constraint.into()),
            retryable: false,
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            code: ErrorCode::Internal.as_str().to_string(),
            message: message.into(),
            hint: Some("close the client and retry with a new instance".to_string()),
            path: None,
            constraint: None,
            retryable: false,
        }
    }

    fn closed() -> Self {
        Self::invalid_input("client is closing or closed", "client_lifecycle")
    }

    fn cancelled() -> Self {
        Self {
            code: ErrorCode::Timeout.as_str().to_string(),
            message: "operation was cancelled".to_string(),
            hint: Some("retry with a live context if the operation is still required".to_string()),
            path: None,
            constraint: Some("operation_cancelled".to_string()),
            retryable: false,
        }
    }
}

impl From<FsError> for FfiError {
    fn from(error: FsError) -> Self {
        if matches!(error.code, ErrorCode::Backend | ErrorCode::Internal) {
            return Self {
                code: error.code.as_str().to_string(),
                message: "SDK operation failed without exposing backend details".to_string(),
                hint: error
                    .retryable
                    .then(|| "retry after checking backend availability".to_string()),
                path: error.path,
                // Keep only stable, non-sensitive public constraint tokens so agents can
                // branch on integrity / quota failures without seeing driver text.
                constraint: public_backend_constraint(error.constraint.as_deref()),
                retryable: error.retryable,
            };
        }
        Self {
            code: error.code.as_str().to_string(),
            message: error.message,
            hint: error.hint,
            path: error.path,
            constraint: error.constraint,
            retryable: error.retryable,
        }
    }
}

/// Constraint names that are safe to cross the FFI for `backend` / `internal` errors.
///
/// Raw database constraint names (table/column identifiers) are excluded.
fn public_backend_constraint(constraint: Option<&str>) -> Option<String> {
    match constraint {
        Some(
            name @ ("storage_integrity"
            | "expected_size"
            | "expected_sha256"
            | "adopt_size"
            | "max_file_size"
            | "storage_get_max_bytes"
            | "storage_list_limit"
            | "staging_ttl"
            | "upload_ttl"
            | "orphan_grace"
            | "gc_batch_size"
            | "operation_cancelled"),
        ) => Some(name.to_string()),
        _ => None,
    }
}

/// Outcome for an operation with no payload.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[non_exhaustive]
pub struct FfiVoidOutcome {
    /// Structured failure, or `None` on success.
    pub error: Option<FfiError>,
}

impl FfiVoidOutcome {
    const fn success() -> Self {
        Self { error: None }
    }

    fn failure(error: FfiError) -> Self {
        Self { error: Some(error) }
    }
}

/// Private whole-file write options transported by generated bindings.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[non_exhaustive]
pub struct FfiWriteOptions {
    /// Optional CAS base revision UUID.
    pub base_revision_id: Option<String>,
    /// Optional MIME type override.
    pub mime_type: Option<String>,
    /// Optional idempotency key.
    pub idempotency_key: Option<String>,
}

impl FfiWriteOptions {
    /// Construct private write options without exposing generated builder types.
    #[must_use]
    pub const fn new(
        base_revision_id: Option<String>,
        mime_type: Option<String>,
        idempotency_key: Option<String>,
    ) -> Self {
        Self {
            base_revision_id,
            mime_type,
            idempotency_key,
        }
    }
}

impl TryFrom<FfiWriteOptions> for WriteOpts {
    type Error = FfiError;

    fn try_from(options: FfiWriteOptions) -> Result<Self, Self::Error> {
        let mut write_options = WriteOpts::new();
        if let Some(base_revision_id) = options.base_revision_id {
            write_options = write_options
                .with_base_revision(parse_uuid(&base_revision_id, "base_revision_id")?);
        }
        if let Some(mime_type) = options.mime_type {
            write_options = write_options.with_mime_type(mime_type);
        }
        if let Some(idempotency_key) = options.idempotency_key {
            write_options = write_options.with_idempotency_key(idempotency_key);
        }
        Ok(write_options)
    }
}

/// Private session-undo options transported by generated bindings (0013).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[non_exhaustive]
pub struct FfiUndoOptions {
    /// Optional batch idempotency key; replay returns the first report.
    pub idempotency_key: Option<String>,
    /// Conflict policy: `skip` (default) or `abort`.
    pub on_conflict: Option<String>,
}

impl FfiUndoOptions {
    /// Construct private undo options without exposing generated builder types.
    #[must_use]
    pub const fn new(idempotency_key: Option<String>, on_conflict: Option<String>) -> Self {
        Self {
            idempotency_key,
            on_conflict,
        }
    }
}

impl TryFrom<FfiUndoOptions> for UndoOpts {
    type Error = FfiError;

    fn try_from(options: FfiUndoOptions) -> Result<Self, Self::Error> {
        let mut undo_options = UndoOpts::new();
        if let Some(idempotency_key) = options.idempotency_key {
            undo_options = undo_options.with_idempotency_key(idempotency_key);
        }
        if let Some(on_conflict) = options.on_conflict {
            let policy = match on_conflict.as_str() {
                "skip" => ConflictPolicy::Skip,
                "abort" => ConflictPolicy::Abort,
                _ => {
                    return Err(FfiError::invalid_input(
                        "conflict policy must be skip or abort",
                        "on_conflict",
                    ));
                }
            };
            undo_options = undo_options.with_conflict_policy(policy);
        }
        Ok(undo_options)
    }
}

/// Decode a persisted savepoint token back into its domain value (0013：宿主可持久化后
/// 跨进程重建；serde JSON 是唯一事实源，解析失败不回显输入)。
fn parse_savepoint(json: &str) -> Result<Savepoint, FfiError> {
    serde_json::from_str(json)
        .map_err(|_| FfiError::invalid_input("savepoint token JSON is invalid", "savepoint"))
}

/// JSON payload outcome for private generated bindings.
///
/// JSON is deliberately confined to the generated/private mechanism. Public SDKs decode it into
/// native language types, keeping Rust and generator DTOs out of their signatures.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[non_exhaustive]
pub struct FfiJsonOutcome {
    /// Serialized domain value; empty when `error` is present.
    pub json: String,
    /// Structured failure, or `None` on success.
    pub error: Option<FfiError>,
}

impl FfiJsonOutcome {
    fn success<T: Serialize>(value: &T) -> Self {
        match serde_json::to_string(value) {
            Ok(json) => Self { json, error: None },
            Err(_) => Self::failure(FfiError::internal("failed to encode SDK operation result")),
        }
    }

    fn failure(error: FfiError) -> Self {
        Self {
            json: String::new(),
            error: Some(error),
        }
    }
}

/// String payload outcome for private generated bindings.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[non_exhaustive]
pub struct FfiStringOutcome {
    /// Owned string value; empty when `error` is present.
    pub value: String,
    /// Structured failure, or `None` on success.
    pub error: Option<FfiError>,
}

impl FfiStringOutcome {
    fn success(value: String) -> Self {
        Self { value, error: None }
    }

    fn failure(error: FfiError) -> Self {
        Self {
            value: String::new(),
            error: Some(error),
        }
    }
}

/// Unsigned integer payload outcome for private generated bindings.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[non_exhaustive]
pub struct FfiU64Outcome {
    /// Integer value; zero when `error` is present.
    pub value: u64,
    /// Structured failure, or `None` on success.
    pub error: Option<FfiError>,
}

impl FfiU64Outcome {
    const fn success(value: u64) -> Self {
        Self { value, error: None }
    }

    fn failure(error: FfiError) -> Self {
        Self {
            value: 0,
            error: Some(error),
        }
    }
}

#[derive(Serialize)]
struct SerializableNodeStat<'a> {
    node: &'a holtfs::Node,
    path: &'a str,
    size_bytes: i64,
    mime_type: &'a str,
    current_revision_id: Option<Uuid>,
    integrity_status: Option<holtfs::IntegrityStatus>,
    content_ownership: Option<holtfs::ContentOwnership>,
}

impl<'a> From<&'a NodeStat> for SerializableNodeStat<'a> {
    fn from(stat: &'a NodeStat) -> Self {
        Self {
            node: &stat.node,
            path: stat.path.as_str(),
            size_bytes: stat.size_bytes,
            mime_type: &stat.mime_type,
            current_revision_id: stat.current_revision_id,
            integrity_status: stat.integrity_status,
            content_ownership: stat.content_ownership,
        }
    }
}

/// Outcome for a binary file read.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[non_exhaustive]
pub struct FfiReadOutcome {
    /// Owned file bytes; empty when `error` is present.
    pub data: Vec<u8>,
    /// MIME type; empty when `error` is present.
    pub mime_type: String,
    /// Whether bytes came from the database inline representation.
    pub inline: bool,
    /// Structured failure, or `None` on success.
    pub error: Option<FfiError>,
}

impl FfiReadOutcome {
    fn failure(error: FfiError) -> Self {
        Self {
            data: Vec::new(),
            mime_type: String::new(),
            inline: false,
            error: Some(error),
        }
    }
}

/// Outcome for one restricted shell source.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[non_exhaustive]
pub struct FfiShellOutcome {
    /// Shell exit status.
    pub status: u8,
    /// Owned raw stdout bytes.
    pub stdout: Vec<u8>,
    /// Empty on success/status results; otherwise one `FsError` JSON line.
    pub stderr: String,
    /// Bridge failure before shell execution, or `None` when the shell produced a result.
    pub error: Option<FfiError>,
}

impl FfiShellOutcome {
    fn failure(error: FfiError) -> Self {
        Self {
            status: 70,
            stdout: Vec::new(),
            stderr: String::new(),
            error: Some(error),
        }
    }
}

#[derive(Debug)]
struct OperationLease {
    operation_id: u64,
    active: Arc<DashMap<u64, CancellationToken>>,
    changed: Arc<Notify>,
}

impl Drop for OperationLease {
    fn drop(&mut self) {
        let _ = self.active.remove(&self.operation_id);
        self.changed.notify_waiters();
    }
}

/// Private object retained by generated Go bindings.
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Object))]
pub struct HoltFsBridge {
    config: FfiConfig,
    workspace: Result<Uuid, FfiError>,
    actor: Result<Actor, FfiError>,
    runtime: RwLock<Result<Option<Arc<Runtime>>, FfiError>>,
    filesystem: Arc<tokio::sync::RwLock<Option<WorkspaceFs>>>,
    staging: Arc<DashMap<Uuid, StagingSession>>,
    active: Arc<DashMap<u64, CancellationToken>>,
    changed: Arc<Notify>,
    lifecycle_gate: RwLock<()>,
    closing: AtomicBool,
    closed: AtomicBool,
    /// 首次 `close()` 的失败原因。close 之后 client 处于半关闭状态，重试若一律
    /// 返回 success 会把该事实永久掩盖，故保留并在后续 close 中继续返回。
    close_error: RwLock<Option<FfiError>>,
}

impl std::fmt::Debug for HoltFsBridge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let runtime_ready = self
            .runtime
            .read()
            .is_ok_and(|state| matches!(&*state, Ok(Some(_))));
        formatter
            .debug_struct("HoltFsBridge")
            .field("config", &self.config)
            .field("workspace", &self.workspace)
            .field("actor", &self.actor)
            .field("runtime_ready", &runtime_ready)
            .field("active_operations", &self.active.len())
            .field("staging_sessions", &self.staging.len())
            .field("closing", &self.closing.load(Ordering::Acquire))
            .field("closed", &self.closed.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

#[cfg_attr(feature = "uniffi-bindings", uniffi::export)]
impl HoltFsBridge {
    /// Construct a bridge without performing I/O; [`Self::open`] performs the fallible work.
    #[must_use]
    #[cfg_attr(feature = "uniffi-bindings", uniffi::constructor)]
    #[allow(
        clippy::needless_pass_by_value,
        reason = "UniFFI constructors receive owned strings at the ABI boundary"
    )]
    pub fn new(config: FfiConfig, workspace: String, actor: String) -> Arc<Self> {
        let workspace = Uuid::parse_str(&workspace)
            .map_err(|_| FfiError::invalid_input("workspace must be a UUID", "workspace_id"));
        // `Actor::raw` 是验证型构造器：拒绝空文本与控制字符（INV-1b），错误以
        // 结构化六字段跨边界，不在此处降级为字符串。
        let actor = Actor::raw(actor).map_err(FfiError::from);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("holtfs-sdk")
            .build()
            .map(Arc::new)
            .map_err(|_| FfiError::internal("failed to initialize SDK async runtime"));
        Arc::new(Self {
            config,
            workspace,
            actor,
            runtime: RwLock::new(runtime.map(Some)),
            filesystem: Arc::new(tokio::sync::RwLock::new(None)),
            staging: Arc::new(DashMap::new()),
            active: Arc::new(DashMap::new()),
            changed: Arc::new(Notify::new()),
            lifecycle_gate: RwLock::new(()),
            closing: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            close_error: RwLock::new(None),
        })
    }

    /// Register cancellation state before a generated async binding starts waiting.
    pub fn begin_operation(&self, operation_id: u64) -> FfiVoidOutcome {
        let Ok(_gate) = self.lifecycle_gate.read() else {
            return FfiVoidOutcome::failure(FfiError::internal(
                "client lifecycle lock is unavailable",
            ));
        };
        if self.closing.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire) {
            return FfiVoidOutcome::failure(FfiError::closed());
        }
        match self.active.entry(operation_id) {
            Entry::Vacant(entry) => {
                entry.insert(CancellationToken::new());
            }
            Entry::Occupied(_) => {
                return FfiVoidOutcome::failure(FfiError::invalid_input(
                    "operation id is already active",
                    "operation_id",
                ));
            }
        }
        FfiVoidOutcome::success()
    }

    /// Cancel a registered operation. Completion still owns removal of its token.
    pub fn cancel_operation(&self, operation_id: u64) -> bool {
        let Some(token) = self.active.get(&operation_id) else {
            return false;
        };
        token.cancel();
        true
    }

    /// Release a registration when foreign argument conversion fails before an async call starts.
    pub fn abandon_operation(&self, operation_id: u64) -> bool {
        let removed = self.active.remove(&operation_id).is_some();
        if removed {
            self.changed.notify_waiters();
        }
        removed
    }

    /// Open and optionally provision the configured workspace facade.
    pub async fn open(&self, operation_id: u64) -> FfiVoidOutcome {
        let config = match self.config.to_fs_config() {
            Ok(config) => config,
            Err(error) => return self.finish_early(operation_id, error),
        };
        let workspace = match self.workspace.clone() {
            Ok(workspace) => workspace,
            Err(error) => return self.finish_early(operation_id, error),
        };
        let actor = match self.actor.clone() {
            Ok(actor) => actor,
            Err(error) => return self.finish_early(operation_id, error),
        };
        let filesystem = Arc::clone(&self.filesystem);
        let migrate = self.config.migrate;
        let result = self
            .run_operation(operation_id, async move {
                let opened = if migrate {
                    holtfs::open_with_migration(config, workspace, actor).await
                } else {
                    holtfs::open(config, workspace, actor).await
                }
                .map_err(FfiError::from)?;
                let mut state = filesystem.write().await;
                if state.is_some() {
                    return Err(FfiError::invalid_input(
                        "client is already open",
                        "client_lifecycle",
                    ));
                }
                *state = Some(opened);
                Ok(())
            })
            .await;
        match result {
            Ok(()) => FfiVoidOutcome::success(),
            Err(error) => FfiVoidOutcome::failure(error),
        }
    }

    /// Create a directory through the Rust facade.
    pub async fn mkdir(&self, operation_id: u64, path: String, parents: bool) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.mkdir(&path, parents).await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(node) => FfiJsonOutcome::success(&node),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Whole-file write through the Rust facade.
    pub async fn write(
        &self,
        operation_id: u64,
        path: String,
        content: Vec<u8>,
        options: FfiWriteOptions,
    ) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let options = WriteOpts::try_from(options)?;
                let fs = opened_filesystem(&filesystem).await?;
                let node = fs
                    .write(&path, Bytes::from(content), options)
                    .await
                    .map_err(FfiError::from)?;
                Ok(node)
            })
            .await;
        match result {
            Ok(node) => FfiJsonOutcome::success(&node),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Read owned file bytes through the Rust facade.
    pub async fn read(&self, operation_id: u64, path: String) -> FfiReadOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let fs = opened_filesystem(&filesystem).await?;
                let content = fs.read(&path).await.map_err(FfiError::from)?;
                Ok(FfiReadOutcome {
                    data: content.data.to_vec(),
                    mime_type: content.mime_type,
                    inline: content.inline,
                    error: None,
                })
            })
            .await;
        match result {
            Ok(outcome) => outcome,
            Err(error) => FfiReadOutcome::failure(error),
        }
    }

    /// Return a presigned URL for external content.
    pub async fn read_url(
        &self,
        operation_id: u64,
        path: String,
        ttl_nanos: u64,
    ) -> FfiStringOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.read_url(&path, Duration::from_nanos(ttl_nanos))
                    .await
                    .map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(url) => FfiStringOutcome::success(url),
            Err(error) => FfiStringOutcome::failure(error),
        }
    }

    /// Replace one unambiguous UTF-8 text occurrence.
    pub async fn edit(
        &self,
        operation_id: u64,
        path: String,
        old: String,
        new: String,
        options: FfiWriteOptions,
    ) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let options = WriteOpts::try_from(options)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.edit(&path, &old, &new, options)
                    .await
                    .map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(node) => FfiJsonOutcome::success(&node),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Move or rename a node.
    pub async fn move_path(
        &self,
        operation_id: u64,
        source: String,
        destination: String,
    ) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let source = WorkspacePath::new(&source).map_err(FfiError::from)?;
                let destination = WorkspacePath::new(&destination).map_err(FfiError::from)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.r#move(&source, &destination)
                    .await
                    .map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(node) => FfiJsonOutcome::success(&node),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Soft-delete a node or subtree.
    pub async fn remove(&self, operation_id: u64, path: String, recursive: bool) -> FfiU64Outcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.remove(&path, recursive).await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(affected) => FfiU64Outcome::success(affected),
            Err(error) => FfiU64Outcome::failure(error),
        }
    }

    /// Restore a soft-deleted node.
    pub async fn restore(&self, operation_id: u64, path: String) -> FfiVoidOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.restore(&path).await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(()) => FfiVoidOutcome::success(),
            Err(error) => FfiVoidOutcome::failure(error),
        }
    }

    /// List direct children.
    pub async fn list(&self, operation_id: u64, path: String) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.list(&path).await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(entries) => FfiJsonOutcome::success(&entries),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Find nodes recursively by basename glob.
    pub async fn find(&self, operation_id: u64, path: String, glob: String) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.find(&path, &glob).await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(entries) => FfiJsonOutcome::success(&entries),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Search inline text content by substring.
    pub async fn grep(
        &self,
        operation_id: u64,
        path: String,
        pattern: String,
        ignore_case: bool,
    ) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.grep(&path, &pattern, ignore_case)
                    .await
                    .map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(hits) => FfiJsonOutcome::success(&hits),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Return node and current revision metadata.
    pub async fn stat(&self, operation_id: u64, path: String) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.stat(&path).await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(stat) => FfiJsonOutcome::success(&SerializableNodeStat::from(&stat)),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Query the append-only operation log.
    pub async fn log(&self, operation_id: u64, path: Option<String>, last: u32) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = path
                    .as_deref()
                    .map(WorkspacePath::new)
                    .transpose()
                    .map_err(FfiError::from)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.log(path.as_ref(), last).await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(entries) => FfiJsonOutcome::success(&entries),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Append a revision restoring historical content.
    pub async fn undo(
        &self,
        operation_id: u64,
        path: String,
        to_revision_id: String,
    ) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let revision_id = parse_uuid(&to_revision_id, "to_revision_id")?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.undo(&path, revision_id).await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(revision) => FfiJsonOutcome::success(&revision),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Read the current op-log watermark as a serializable savepoint token (0013).
    pub async fn savepoint(&self, operation_id: u64) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let fs = opened_filesystem(&filesystem).await?;
                fs.savepoint().await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(savepoint) => FfiJsonOutcome::success(&savepoint),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Report the workspace capability declaration (0019 §6；0022 D-impl-6)。
    ///
    /// 类型本体在 core（`holtfs::Capabilities`，open 期合成）；FFI 只透传 JSON，
    /// 不重建字段。
    pub async fn capabilities(&self, operation_id: u64) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let fs = opened_filesystem(&filesystem).await?;
                Ok(fs.capabilities())
            })
            .await;
        match result {
            Ok(capabilities) => FfiJsonOutcome::success(&capabilities),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Session-level undo: forward-compensate every write after the watermark (0013).
    pub async fn undo_to(
        &self,
        operation_id: u64,
        savepoint_json: String,
        options: FfiUndoOptions,
    ) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let savepoint = parse_savepoint(&savepoint_json)?;
                let options = UndoOpts::try_from(options)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.undo_to(&savepoint, options)
                    .await
                    .map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(report) => FfiJsonOutcome::success(&report),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Create a persistent multi-operation staging session.
    pub async fn stage(
        &self,
        operation_id: u64,
        ttl_nanos: u64,
        idempotency_key: Option<String>,
    ) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let staging = Arc::clone(&self.staging);
        let result = self
            .run_operation(operation_id, async move {
                let fs = opened_filesystem(&filesystem).await?;
                let session = fs
                    .stage(Duration::from_nanos(ttl_nanos), idempotency_key.as_deref())
                    .await
                    .map_err(FfiError::from)?;
                let info = session.info().await.map_err(FfiError::from)?;
                staging.insert(session.id(), session);
                Ok(info)
            })
            .await;
        match result {
            Ok(info) => FfiJsonOutcome::success(&info),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Read a persisted staging session snapshot.
    pub async fn staging_info(&self, operation_id: u64, session_id: String) -> FfiJsonOutcome {
        let staging = Arc::clone(&self.staging);
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let session = staging_session(&staging, &filesystem, &session_id).await?;
                session.info().await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(info) => FfiJsonOutcome::success(&info),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Stage a whole-file write.
    pub async fn staging_write(
        &self,
        operation_id: u64,
        session_id: String,
        path: String,
        content: Vec<u8>,
        options: FfiWriteOptions,
    ) -> FfiJsonOutcome {
        let staging = Arc::clone(&self.staging);
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let session = staging_session(&staging, &filesystem, &session_id).await?;
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let options = WriteOpts::try_from(options)?;
                session
                    .write(&path, Bytes::from(content), options)
                    .await
                    .map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(record) => FfiJsonOutcome::success(&record),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Stage an unambiguous text replacement.
    #[allow(clippy::too_many_arguments)]
    pub async fn staging_edit(
        &self,
        operation_id: u64,
        session_id: String,
        path: String,
        old: String,
        new: String,
        options: FfiWriteOptions,
    ) -> FfiJsonOutcome {
        let staging = Arc::clone(&self.staging);
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let session = staging_session(&staging, &filesystem, &session_id).await?;
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let options = WriteOpts::try_from(options)?;
                session
                    .edit(&path, &old, &new, options)
                    .await
                    .map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(record) => FfiJsonOutcome::success(&record),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Stage a directory creation.
    pub async fn staging_mkdir(
        &self,
        operation_id: u64,
        session_id: String,
        path: String,
        parents: bool,
    ) -> FfiJsonOutcome {
        let staging = Arc::clone(&self.staging);
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let session = staging_session(&staging, &filesystem, &session_id).await?;
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                session.mkdir(&path, parents).await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(record) => FfiJsonOutcome::success(&record),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Stage a move or rename.
    pub async fn staging_move(
        &self,
        operation_id: u64,
        session_id: String,
        source: String,
        destination: String,
    ) -> FfiJsonOutcome {
        let staging = Arc::clone(&self.staging);
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let session = staging_session(&staging, &filesystem, &session_id).await?;
                let source = WorkspacePath::new(&source).map_err(FfiError::from)?;
                let destination = WorkspacePath::new(&destination).map_err(FfiError::from)?;
                session
                    .r#move(&source, &destination)
                    .await
                    .map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(record) => FfiJsonOutcome::success(&record),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Stage a soft delete.
    pub async fn staging_remove(
        &self,
        operation_id: u64,
        session_id: String,
        path: String,
        recursive: bool,
    ) -> FfiJsonOutcome {
        let staging = Arc::clone(&self.staging);
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let session = staging_session(&staging, &filesystem, &session_id).await?;
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                session
                    .remove(&path, recursive)
                    .await
                    .map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(record) => FfiJsonOutcome::success(&record),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Stage restoration of a soft-deleted node.
    pub async fn staging_restore(
        &self,
        operation_id: u64,
        session_id: String,
        path: String,
    ) -> FfiJsonOutcome {
        let staging = Arc::clone(&self.staging);
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let session = staging_session(&staging, &filesystem, &session_id).await?;
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                session.restore(&path).await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(record) => FfiJsonOutcome::success(&record),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Atomically publish a staging session.
    ///
    /// The bridge-side handle is dropped once the session reaches its terminal state; the
    /// session itself remains readable through the database, so nothing is lost by evicting it.
    pub async fn staging_commit(&self, operation_id: u64, session_id: String) -> FfiJsonOutcome {
        let staging = Arc::clone(&self.staging);
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let session = staging_session(&staging, &filesystem, &session_id).await?;
                let commit = session.commit().await.map_err(FfiError::from)?;
                staging.remove(&session.id());
                Ok(commit)
            })
            .await;
        match result {
            Ok(commit) => FfiJsonOutcome::success(&commit),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Abort a staging session.
    pub async fn staging_abort(&self, operation_id: u64, session_id: String) -> FfiVoidOutcome {
        let staging = Arc::clone(&self.staging);
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let session = staging_session(&staging, &filesystem, &session_id).await?;
                session.abort().await.map_err(FfiError::from)?;
                staging.remove(&session.id());
                Ok(())
            })
            .await;
        match result {
            Ok(()) => FfiVoidOutcome::success(),
            Err(error) => FfiVoidOutcome::failure(error),
        }
    }

    /// Request a presigned browser-upload ticket.
    #[allow(clippy::too_many_arguments)]
    pub async fn request_upload(
        &self,
        operation_id: u64,
        path: String,
        expected_sha256: String,
        expected_size: u64,
        mime_type: String,
        ttl_nanos: u64,
        options: FfiWriteOptions,
    ) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let options = WriteOpts::try_from(options)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.request_upload(
                    &path,
                    &expected_sha256,
                    expected_size,
                    &mime_type,
                    Duration::from_nanos(ttl_nanos),
                    options,
                )
                .await
                .map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(ticket) => FfiJsonOutcome::success(&ticket),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Verify and atomically publish a browser upload.
    pub async fn finalize_upload(&self, operation_id: u64, upload_id: String) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let upload_id = parse_uuid(&upload_id, "upload_id")?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.finalize_upload(upload_id).await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(node) => FfiJsonOutcome::success(&node),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Register caller-owned external content without copying it.
    #[allow(clippy::too_many_arguments)]
    pub async fn adopt(
        &self,
        operation_id: u64,
        path: String,
        key: String,
        mode: String,
        declared_sha256: Option<String>,
        declared_size: Option<u64>,
        options: FfiWriteOptions,
    ) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let path = WorkspacePath::new(&path).map_err(FfiError::from)?;
                let mode = adopt_mode(&mode, declared_sha256, declared_size)?;
                let options = WriteOpts::try_from(options)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.adopt(&path, &key, mode, options)
                    .await
                    .map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(node) => FfiJsonOutcome::success(&node),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Scan and optionally collect managed orphan objects.
    pub async fn gc_orphans(
        &self,
        operation_id: u64,
        grace_nanos: u64,
        batch_size: u64,
        dry_run: bool,
    ) -> FfiJsonOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let batch_size = usize::try_from(batch_size).map_err(|_| {
                    FfiError::invalid_input("GC batch size exceeds usize", "gc_batch_size")
                })?;
                let batch_size = NonZeroUsize::new(batch_size).ok_or_else(|| {
                    FfiError::invalid_input("GC batch size must be non-zero", "gc_batch_size")
                })?;
                let options =
                    GcOptions::new(Duration::from_nanos(grace_nanos), batch_size, dry_run)
                        .map_err(FfiError::from)?;
                let fs = opened_filesystem(&filesystem).await?;
                fs.gc_orphans(options).await.map_err(FfiError::from)
            })
            .await;
        match result {
            Ok(report) => FfiJsonOutcome::success(&report),
            Err(error) => FfiJsonOutcome::failure(error),
        }
    }

    /// Execute the restricted Rust shell for vertical-gate parity.
    pub async fn exec(&self, operation_id: u64, source: String) -> FfiShellOutcome {
        let filesystem = Arc::clone(&self.filesystem);
        let result = self
            .run_operation(operation_id, async move {
                let fs = opened_filesystem(&filesystem).await?;
                let execution = Shell::new(fs).exec(&source).await;
                Ok(FfiShellOutcome {
                    status: execution.status,
                    stdout: execution.stdout.to_vec(),
                    stderr: execution.stderr,
                    error: None,
                })
            })
            .await;
        match result {
            Ok(outcome) => outcome,
            Err(error) => FfiShellOutcome::failure(error),
        }
    }

    /// Cancel active operations, wait for them to settle, and release the facade.
    pub async fn close(&self) -> FfiVoidOutcome {
        let is_close_leader = {
            let Ok(_gate) = self.lifecycle_gate.write() else {
                return FfiVoidOutcome::failure(FfiError::internal(
                    "client lifecycle lock is unavailable",
                ));
            };
            if self.closed.load(Ordering::Acquire) {
                return self.recorded_close_outcome();
            }
            if self.closing.swap(true, Ordering::AcqRel) {
                false
            } else {
                for entry in self.active.iter() {
                    entry.value().cancel();
                }
                true
            }
        };
        if !is_close_leader {
            self.wait_for_close().await;
            return self.recorded_close_outcome();
        }

        let result = self.close_inner().await;
        if let Err(error) = &result {
            if let Ok(mut slot) = self.close_error.write() {
                *slot = Some(error.clone());
            }
        }
        self.closed.store(true, Ordering::Release);
        self.changed.notify_waiters();
        match result {
            Ok(()) => FfiVoidOutcome::success(),
            Err(error) => FfiVoidOutcome::failure(error),
        }
    }

    /// 重放已完成的 close 结果：成功就是成功，失败必须继续报同一个失败。
    fn recorded_close_outcome(&self) -> FfiVoidOutcome {
        match self.close_error.read() {
            Ok(slot) => match slot.clone() {
                Some(error) => FfiVoidOutcome::failure(error),
                None => FfiVoidOutcome::success(),
            },
            Err(_) => {
                FfiVoidOutcome::failure(FfiError::internal("client lifecycle lock is unavailable"))
            }
        }
    }
}

impl HoltFsBridge {
    async fn close_inner(&self) -> Result<(), FfiError> {
        self.wait_for_operations().await;
        self.staging.clear();

        let runtime = self.runtime()?;
        let filesystem = Arc::clone(&self.filesystem);
        let release = runtime
            .spawn(async move {
                let mut state = filesystem.write().await;
                let _ = state.take();
            })
            .await
            .map_err(|error| join_error(&error));
        drop(runtime);
        let shutdown = self.shutdown_runtime();
        release?;
        shutdown
    }

    async fn run_operation<T, F>(&self, operation_id: u64, operation: F) -> Result<T, FfiError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, FfiError>> + Send + 'static,
    {
        let (token, lease) = self.operation(operation_id)?;
        let runtime = self.runtime()?;
        runtime
            .spawn(async move {
                let _lease = lease;
                tokio::select! {
                    biased;
                    () = token.cancelled() => Err(FfiError::cancelled()),
                    result = operation => result,
                }
            })
            .await
            .map_err(|error| join_error(&error))?
    }

    fn operation(
        &self,
        operation_id: u64,
    ) -> Result<(CancellationToken, OperationLease), FfiError> {
        let token = self
            .active
            .get(&operation_id)
            .map(|entry| entry.value().clone())
            .ok_or_else(|| {
                FfiError::invalid_input("operation was not registered", "operation_id")
            })?;
        Ok((
            token,
            OperationLease {
                operation_id,
                active: Arc::clone(&self.active),
                changed: Arc::clone(&self.changed),
            },
        ))
    }

    fn finish_early(&self, operation_id: u64, error: FfiError) -> FfiVoidOutcome {
        if self.active.remove(&operation_id).is_some() {
            self.changed.notify_waiters();
        }
        FfiVoidOutcome::failure(error)
    }

    async fn wait_for_operations(&self) {
        loop {
            let changed = self.changed.notified();
            if self.active.is_empty() {
                return;
            }
            changed.await;
        }
    }

    async fn wait_for_close(&self) {
        loop {
            let changed = self.changed.notified();
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            changed.await;
        }
    }

    fn runtime(&self) -> Result<Arc<Runtime>, FfiError> {
        let state = self
            .runtime
            .read()
            .map_err(|_| FfiError::internal("SDK runtime lock is unavailable"))?;
        match &*state {
            Ok(Some(runtime)) => Ok(Arc::clone(runtime)),
            Ok(None) => Err(FfiError::closed()),
            Err(error) => Err(error.clone()),
        }
    }

    fn shutdown_runtime(&self) -> Result<(), FfiError> {
        let runtime = {
            let mut state = self
                .runtime
                .write()
                .map_err(|_| FfiError::internal("SDK runtime lock is unavailable"))?;
            match &mut *state {
                Ok(runtime) => runtime.take(),
                Err(error) => return Err(error.clone()),
            }
        };
        let Some(runtime) = runtime else {
            return Ok(());
        };
        let runtime = Arc::try_unwrap(runtime).map_err(|_| {
            FfiError::internal("SDK runtime still has owners after operations settled")
        })?;
        runtime.shutdown_background();
        Ok(())
    }
}

async fn opened_filesystem(
    filesystem: &tokio::sync::RwLock<Option<WorkspaceFs>>,
) -> Result<WorkspaceFs, FfiError> {
    filesystem
        .read()
        .await
        .clone()
        .ok_or_else(|| FfiError::invalid_input("client is not open", "client_lifecycle"))
}

fn parse_uuid(value: &str, constraint: &'static str) -> Result<Uuid, FfiError> {
    Uuid::parse_str(value)
        .map_err(|_| FfiError::invalid_input(format!("{constraint} must be a UUID"), constraint))
}

/// Resolve a session handle, rebuilding it from the database when it is not cached.
///
/// Terminal sessions are evicted from the cache to bound its growth, but `commit` / `abort` stay
/// replayable and `info` stays readable, so a cache miss must fall back to the database rather
/// than fail. The workspace check lives in [`WorkspaceFs::attach_staging`].
async fn staging_session(
    sessions: &DashMap<Uuid, StagingSession>,
    filesystem: &tokio::sync::RwLock<Option<WorkspaceFs>>,
    session_id: &str,
) -> Result<StagingSession, FfiError> {
    let session_id = parse_uuid(session_id, "session_id")?;
    if let Some(entry) = sessions.get(&session_id) {
        return Ok(entry.value().clone());
    }
    let filesystem = opened_filesystem(filesystem).await?;
    filesystem
        .attach_staging(session_id)
        .await
        .map_err(FfiError::from)
}

fn adopt_mode(
    mode: &str,
    declared_sha256: Option<String>,
    declared_size: Option<u64>,
) -> Result<AdoptMode, FfiError> {
    match (mode, declared_sha256, declared_size) {
        ("verify", None, None) => Ok(AdoptMode::Verify),
        ("declare", Some(sha256), Some(size_bytes)) => {
            Ok(AdoptMode::Declare { sha256, size_bytes })
        }
        ("verify", _, _) => Err(FfiError::invalid_input(
            "verify adopt mode must not include declared hash or size",
            "adopt_mode",
        )),
        ("declare", _, _) => Err(FfiError::invalid_input(
            "declare adopt mode requires both hash and size",
            "adopt_mode",
        )),
        _ => Err(FfiError::invalid_input(
            "adopt mode must be verify or declare",
            "adopt_mode",
        )),
    }
}

fn required_config(value: Option<&String>, constraint: &'static str) -> Result<String, FfiError> {
    value
        .filter(|value| !value.trim().is_empty())
        .cloned()
        .ok_or_else(|| {
            FfiError::invalid_input(
                format!("{constraint} is required for the selected storage backend"),
                constraint,
            )
        })
}

fn join_error(error: &JoinError) -> FfiError {
    if error.is_cancelled() {
        FfiError::cancelled()
    } else {
        FfiError::internal("SDK async task terminated unexpectedly")
    }
}

#[cfg(feature = "uniffi-bindings")]
uniffi::setup_scaffolding!();

#[cfg(test)]
mod tests {
    use super::*;

    fn memory_config(database_url: String) -> FfiConfig {
        FfiConfig::builder()
            .database_url(database_url)
            .database_schema("holtfs".to_string())
            .database_pool_size(2)
            .storage_kind("memory".to_string())
            .local_root(None)
            .s3_endpoint(None)
            .s3_region(None)
            .s3_bucket(None)
            .s3_access_key_id(None)
            .s3_secret_access_key(None)
            .s3_path_style(true)
            .s3_prefix(String::new())
            .inline_threshold(64 * 1024)
            .migrate(true)
            .build()
    }

    fn bound_layout_json() -> String {
        serde_json::json!({
            "mode": "bound",
            "file_graph": {
                "nodes": {
                    "table": "public.workspace_files",
                    "columns": {
                        "id": "id", "workspace_id": "workspace_id",
                        "parent_id": "parent_file_id", "name": "basename",
                        "kind": "node_kind", "current_revision_id": "current_revision_id",
                        "deleted_at": "deleted_at", "created_at": "created_at",
                        "modified_at": "updated_at"
                    }
                },
                "revisions": {
                    "table": "public.workspace_revisions",
                    "columns": {
                        "id": "id", "node_id": "file_id",
                        "base_revision_id": "base_revision_id", "storage": "storage",
                        "content_text": "content", "content_key": "object_key",
                        "content_hash": "content_hash", "size_bytes": "size",
                        "mime_type": "mime", "status": "commit_status",
                        "actor": "actor", "created_at": "created_at"
                    }
                },
                "revision_metadata": {
                    "table": "public.workspace_revision_provenance",
                    "columns": {
                        "revision_id": "revision_id",
                        "integrity_status": "integrity_status",
                        "content_ownership": "content_ownership",
                        "created_at": "created_at"
                    }
                }
            }
        })
        .to_string()
    }

    #[test]
    fn layout_json_reaches_fs_config() -> Result<(), Box<dyn std::error::Error>> {
        let mut config = memory_config("postgres://localhost/holtfs".to_string());
        config.database_layout = Some(bound_layout_json());
        let fs_config = config.to_fs_config().map_err(|e| format!("{e:?}"))?;
        assert_eq!(fs_config.db.layout.mode, holtfs::LayoutMode::Bound);
        let graph = fs_config.db.layout.file_graph.as_ref().expect("file_graph");
        let holtfs::FileGraphBinding::Full { nodes, .. } = graph else {
            panic!("bound_layout_json is the full closure");
        };
        assert_eq!(nodes.columns.name, "basename");
        Ok(())
    }

    #[test]
    fn invalid_layout_json_is_stable_error_without_echo() {
        let mut config = memory_config("postgres://localhost/holtfs".to_string());
        config.database_layout = Some("{\"mode\":\"bound\",\"surprise\":1}".to_string());
        let error = config.to_fs_config().expect_err("unknown key must fail");
        assert_eq!(error.constraint.as_deref(), Some("database_layout"));
        assert!(!error.message.contains("surprise"));
        // 布局合法但 identifier 非法：layout_invalid 与 constraint 路径穿透 FFI。
        config.database_layout = Some(bound_layout_json().replace("basename", "has space"));
        let error = config.to_fs_config().expect_err("bad identifier must fail");
        assert_eq!(error.code, holtfs::ErrorCode::LayoutInvalid.as_str());
    }

    #[test]
    fn undo_options_validate_conflict_policy() -> Result<(), Box<dyn std::error::Error>> {
        let default =
            UndoOpts::try_from(FfiUndoOptions::new(None, None)).map_err(|e| format!("{e:?}"))?;
        assert_eq!(default.on_conflict, ConflictPolicy::Skip);
        let abort = UndoOpts::try_from(FfiUndoOptions::new(
            Some("batch-1".to_string()),
            Some("abort".to_string()),
        ))
        .map_err(|e| format!("{e:?}"))?;
        assert_eq!(abort.on_conflict, ConflictPolicy::Abort);
        assert_eq!(abort.idempotency_key.as_deref(), Some("batch-1"));
        let error = UndoOpts::try_from(FfiUndoOptions::new(None, Some("merge".to_string())))
            .expect_err("unknown conflict policy must fail");
        assert_eq!(error.constraint.as_deref(), Some("on_conflict"));
        assert!(!error.message.contains("merge"));
        Ok(())
    }

    #[test]
    fn savepoint_token_round_trips_and_rejects_invalid_json()
    -> Result<(), Box<dyn std::error::Error>> {
        let token: Savepoint = serde_json::from_value(serde_json::json!({
            "workspace": Uuid::new_v4(),
            "watermark": Uuid::new_v7(uuid::Timestamp::now(uuid::NoContext)),
            "created_at": chrono::Utc::now(),
        }))?;
        let encoded = serde_json::to_string(&token)?;
        let decoded = parse_savepoint(&encoded).map_err(|e| format!("{e:?}"))?;
        assert_eq!(decoded, token);
        // 0022 Phase 7：公开构造器与 serde 形状互逆（持久化重建的两条入口）。
        let rebuilt = Savepoint::new(token.workspace, token.watermark, token.created_at);
        assert_eq!(rebuilt, token);

        for invalid in ["not-json", "{\"workspace\":1}", "{\"watermark\":\"x\"}"] {
            let error = parse_savepoint(invalid).expect_err("invalid token must fail");
            assert_eq!(error.code, ErrorCode::InvalidInput.as_str());
            assert_eq!(error.constraint.as_deref(), Some("savepoint"));
        }
        Ok(())
    }

    /// 0022 Phase 7：capabilities 是 open 期合成值的 JSON 透传（D-impl-6）——
    /// 未 open 的 client 报 client_lifecycle；open 后 managed/full 的默认值逐字段可见。
    #[tokio::test]
    async fn capabilities_passthrough_reports_the_open_profile()
    -> Result<(), Box<dyn std::error::Error>> {
        let bridge = HoltFsBridge::new(
            memory_config(format!(
                "sqlite:file:ffi_caps_{}?mode=memory&cache=shared",
                Uuid::new_v4().simple()
            )),
            Uuid::new_v4().to_string(),
            "system".to_string(),
        );
        if bridge.begin_operation(7).error.is_some() {
            return Err("pre-open operation registration failed".into());
        }
        let unopened = bridge.capabilities(7).await;
        let Some(error) = unopened.error else {
            return Err("capabilities on a closed client must fail".into());
        };
        if error.constraint.as_deref() != Some("client_lifecycle") {
            return Err(format!("unexpected pre-open error: {error:?}").into());
        }

        if bridge.begin_operation(1).error.is_some() {
            return Err("operation registration failed".into());
        }
        if bridge.begin_operation(2).error.is_some() {
            return Err("second operation registration failed".into());
        }
        let opened = bridge.open(1).await;
        if let Some(error) = opened.error {
            return Err(format!("open failed: {error:?}").into());
        }
        let outcome = bridge.capabilities(2).await;
        if let Some(error) = outcome.error {
            return Err(format!("capabilities failed: {error:?}").into());
        }
        let decoded: holtfs::Capabilities = serde_json::from_str(&outcome.json)?;
        assert_eq!(decoded.revision_chain, holtfs::RevisionChain::Full);
        assert!(!decoded.presign.get && !decoded.presign.put);
        bridge.close().await;
        Ok(())
    }

    #[test]
    fn debug_redacts_database_and_storage_secrets() -> Result<(), Box<dyn std::error::Error>> {
        let mut config = memory_config("postgres://user:database-secret@localhost/db".to_string());
        config.s3_access_key_id = Some("storage-access-key".to_string());
        config.s3_secret_access_key = Some("storage-secret".to_string());
        let debug = format!("{config:?}");
        if debug.contains("database-secret")
            || debug.contains("storage-access-key")
            || debug.contains("storage-secret")
        {
            return Err("FFI config Debug leaked a secret".into());
        }
        Ok(())
    }

    /// 共享 fixture 的 oss 块（0023 D-impl-9：与 Go/Node/Python 同一事实源）。
    fn fixture_oss_block(key: &str) -> String {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../sdk-contract/fixture-v1.json"))
                .expect("valid shared SDK contract fixture");
        fixture["oss_config"][key]
            .as_str()
            .unwrap_or_else(|| panic!("fixture oss_config.{key} must be a string"))
            .to_string()
    }

    fn oss_ffi_config(database_url: String) -> FfiConfig {
        let mut config = memory_config(database_url);
        config.storage_kind = "oss".to_string();
        config.oss_endpoint = Some(fixture_oss_block("endpoint"));
        config.oss_bucket = Some(fixture_oss_block("bucket"));
        config.oss_access_key_id = Some(fixture_oss_block("access_key_id"));
        config.oss_access_key_secret = Some(fixture_oss_block("access_key_secret"));
        config
    }

    #[test]
    fn oss_config_builds_backend_with_endpoint_and_style_fallbacks()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut config = oss_ffi_config("sqlite::memory:".to_string());
        config.oss_presign_endpoint = Some(fixture_oss_block("presign_endpoint"));
        config.oss_security_token = Some(fixture_oss_block("security_token"));
        config.oss_managed_prefix = fixture_oss_block("managed_prefix");
        config.oss_addressing_style = fixture_oss_block("addressing_style");
        config.oss_presign_addressing_style = Some(fixture_oss_block("presign_addressing_style"));
        let fs_config = config.to_fs_config().map_err(|error| error.message)?;
        let StorageBackend::Oss(oss) = &fs_config.storage.backend else {
            return Err("oss storage_kind did not select the Oss backend".into());
        };
        assert_eq!(oss.endpoint, fixture_oss_block("endpoint"));
        assert_eq!(
            oss.presign_endpoint_or_default(),
            fixture_oss_block("presign_endpoint")
        );
        assert_eq!(oss.bucket, fixture_oss_block("bucket"));
        assert_eq!(oss.access_key_id, fixture_oss_block("access_key_id"));
        assert_eq!(
            oss.access_key_secret,
            fixture_oss_block("access_key_secret")
        );
        assert_eq!(
            oss.security_token.as_deref(),
            Some(fixture_oss_block("security_token").as_str())
        );
        assert_eq!(oss.managed_prefix, fixture_oss_block("managed_prefix"));
        assert_eq!(oss.addressing_style, holtfs::OssAddressingStyle::Path);
        assert_eq!(
            oss.presign_addressing_style_or_default(),
            holtfs::OssAddressingStyle::Cname
        );
        // 缺省回落（fixture 全字段显式给出，回落路径由缺省用例覆盖）。
        let fallback = oss_ffi_config("sqlite::memory:".to_string())
            .to_fs_config()
            .map_err(|error| error.message)?;
        let StorageBackend::Oss(oss) = &fallback.storage.backend else {
            return Err("oss storage_kind did not select the Oss backend".into());
        };
        assert_eq!(oss.presign_endpoint_or_default(), oss.endpoint);
        assert_eq!(oss.managed_prefix, "holtfs");
        assert_eq!(oss.addressing_style, holtfs::OssAddressingStyle::Virtual);
        Ok(())
    }

    #[test]
    fn oss_config_rejects_missing_required_and_unknown_style() {
        // 必填缺失：constraint 指向具体 oss_* 字段。
        for (index, constraint) in [
            (0_usize, "oss_endpoint"),
            (1, "oss_bucket"),
            (2, "oss_access_key_id"),
            (3, "oss_access_key_secret"),
        ] {
            let mut config = oss_ffi_config("sqlite::memory:".to_string());
            match index {
                0 => config.oss_endpoint = None,
                1 => config.oss_bucket = None,
                2 => config.oss_access_key_id = None,
                _ => config.oss_access_key_secret = None,
            }
            let error = config
                .to_fs_config()
                .expect_err("missing required oss field must fail");
            assert_eq!(
                error.constraint.as_deref(),
                Some(constraint),
                "field {index}"
            );
        }
        // 非法寻址枚举：constraint 指向 oss_addressing_style。
        let mut config = oss_ffi_config("sqlite::memory:".to_string());
        config.oss_addressing_style = "dns".to_string();
        let error = config
            .to_fs_config()
            .expect_err("unknown addressing style must fail");
        assert_eq!(error.constraint.as_deref(), Some("oss_addressing_style"));
    }

    #[test]
    fn legacy_payload_without_oss_keys_decodes_with_defaults()
    -> Result<(), Box<dyn std::error::Error>> {
        // D-impl-10：旧 payload（全部既有键、无 oss_* 键）必须可解码（serde default）。
        let json = serde_json::json!({
            "databaseUrl": "sqlite::memory:",
            "databaseSchema": "holtfs",
            "databasePoolSize": 2,
            "databaseLayout": null,
            "storageKind": "memory",
            "localRoot": null,
            "s3Endpoint": null,
            "s3Region": null,
            "s3Bucket": null,
            "s3AccessKeyId": null,
            "s3SecretAccessKey": null,
            "s3PathStyle": true,
            "s3Prefix": "",
            "inlineThreshold": 65536,
            "maxFileSize": 268_435_456,
            "maxNodesPerWorkspace": 1_000_000,
            "grepTimeoutNanos": 30_000_000_000_u64,
            "maxFindResults": 10000,
            "maxGrepResults": 10000,
            "maxOutputBytes": 16_777_216,
            "maxSourceBytes": 65536,
            "maxPipeStages": 16,
            "maxCommandCount": 64,
            "operationTimeoutNanos": 30_000_000_000_u64,
            "stagingTtlNanos": 3_600_000_000_000_u64,
            "uploadTtlNanos": 900_000_000_000_u64,
            "orphanGraceNanos": 3_600_000_000_000_u64,
            "gcBatchSize": 256,
            "migrate": false
        });
        let config = FfiConfig::from_json(&json.to_string()).map_err(|error| error.message)?;
        assert_eq!(config.oss_managed_prefix, "holtfs");
        assert_eq!(config.oss_addressing_style, "virtual");
        assert!(config.oss_endpoint.is_none() && config.oss_security_token.is_none());
        Ok(())
    }

    #[test]
    fn debug_redacts_oss_secrets() {
        let mut config = oss_ffi_config("postgres://user:database-secret@localhost/db".to_string());
        config.oss_security_token = Some("sts-secret-value".to_string());
        let debug = format!("{config:?}");
        for secret in [
            "fixture-secret",
            "fixture-akid",
            "sts-secret-value",
            "database-secret",
        ] {
            assert!(
                !debug.contains(secret),
                "FFI Debug leaked {secret}: {debug}"
            );
        }
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn backend_errors_cross_the_ffi_as_public_diagnostics() -> Result<(), Box<dyn std::error::Error>>
    {
        let private = FsError::new(
            ErrorCode::Backend,
            "postgres://user:database-secret@private.invalid/db SELECT confidential",
        )
        .with_constraint("private_table_constraint")
        .with_retryable(true);
        let public = FfiError::from(private);
        let encoded = serde_json::to_string(&public)?;
        if encoded.contains("database-secret")
            || encoded.contains("SELECT")
            || encoded.contains("private_table_constraint")
        {
            return Err("FFI backend error exposed private diagnostics".into());
        }
        if public.code != ErrorCode::Backend.as_str() || !public.retryable {
            return Err(format!("FFI backend classification changed: {public:?}").into());
        }
        if public.constraint.is_some() {
            return Err("private DB constraint names must not cross the FFI".into());
        }

        let integrity = FfiError::from(
            FsError::new(
                ErrorCode::Backend,
                "storage probe content hash or size mismatch",
            )
            .with_constraint("storage_integrity"),
        );
        if integrity.constraint.as_deref() != Some("storage_integrity") {
            return Err("public storage_integrity constraint must survive FFI redaction".into());
        }
        if integrity
            .message
            .contains("storage probe content hash or size mismatch")
        {
            return Err("backend message body must stay redacted".into());
        }
        Ok(())
    }

    #[test]
    fn internal_dns_s3_configuration_builds_the_facade_adapter()
    -> Result<(), Box<dyn std::error::Error>> {
        let config = FfiConfig::builder()
            .database_url("postgres://postgres:postgres@postgres:5432/postgres".to_string())
            .database_schema("holtfs_sdk_go_contract".to_string())
            .database_pool_size(4)
            .storage_kind("s3".to_string())
            .local_root(None)
            .s3_endpoint(Some("http://minio:9000".to_string()))
            .s3_region(Some("us-east-1".to_string()))
            .s3_bucket(Some("holtfs-sdk-go-contract".to_string()))
            .s3_access_key_id(Some("minioadmin".to_string()))
            .s3_secret_access_key(Some("minioadmin".to_string()))
            .s3_path_style(true)
            .s3_prefix("sdk-go-contract/0123456789abcdef".to_string())
            .inline_threshold(8)
            .migrate(true)
            .build();
        let fs_config = config
            .to_fs_config()
            .map_err(|error| format!("FFI config conversion failed: {error:?}"))?;
        holtfs::build_storage(&fs_config.storage)
            .map_err(|error| format!("S3 adapter config failed: {error:?}"))?;
        Ok(())
    }

    /// INV-1b 跨 FFI 边界：actor 的控制字符拒绝必须以结构化六字段抵达调用方，
    /// 不得在边界上降级成普通字符串异常。
    #[test]
    fn control_character_actor_is_rejected_with_a_structured_error()
    -> Result<(), Box<dyn std::error::Error>> {
        for actor in ["agent:a\nb/c", "agent:a\tb/c", "", "   \u{7f}"] {
            let bridge = HoltFsBridge::new(
                memory_config("sqlite://unused.db".to_string()),
                Uuid::new_v4().to_string(),
                actor.to_string(),
            );
            let error = bridge
                .actor
                .clone()
                .err()
                .ok_or_else(|| format!("actor {actor:?} must be rejected"))?;
            if error.code != ErrorCode::InvalidInput.as_str() {
                return Err(format!("actor {actor:?} produced code {}", error.code).into());
            }
            if error.constraint.as_deref() != Some("actor") {
                return Err(format!("actor {actor:?} lost its constraint token").into());
            }
            if error.retryable {
                return Err("actor validation failures must not be retryable".into());
            }
        }

        // 合法 actor 必须仍然通过——校验不得过度收紧。
        let ok = HoltFsBridge::new(
            memory_config("sqlite://unused.db".to_string()),
            Uuid::new_v4().to_string(),
            "agent:session/turn".to_string(),
        );
        if ok.actor.is_err() {
            return Err("ordinary actor text must be accepted".into());
        }
        Ok(())
    }

    /// staging 句柄在终态后必须从 registry 移除：长生命周期 client 反复
    /// stage/commit 时，registry 不得无界增长。
    #[test]
    fn terminal_staging_sessions_do_not_accumulate() -> Result<(), Box<dyn std::error::Error>> {
        let bridge = HoltFsBridge::new(
            memory_config("sqlite://unused.db".to_string()),
            Uuid::new_v4().to_string(),
            "system".to_string(),
        );
        let runtime = bridge.runtime().map_err(|error| error.message)?;
        // 未打开的 client 上 commit/abort 会失败，但失败路径同样不得留下句柄。
        let outcome = runtime.block_on(bridge.staging_commit(1, Uuid::new_v4().to_string()));
        if outcome.error.is_none() {
            return Err("commit against a detached session must fail".into());
        }
        if !bridge.staging.is_empty() {
            return Err("failed commit must not register a staging handle".into());
        }
        Ok(())
    }

    #[test]
    fn operation_registration_is_unique_and_cancellable() -> Result<(), Box<dyn std::error::Error>>
    {
        let bridge = HoltFsBridge::new(
            memory_config("sqlite://unused.db".to_string()),
            Uuid::new_v4().to_string(),
            "system".to_string(),
        );
        if bridge.begin_operation(7).error.is_some() {
            return Err("initial operation registration failed".into());
        }
        if bridge.begin_operation(7).error.is_none() {
            return Err("duplicate operation registration succeeded".into());
        }
        if !bridge.cancel_operation(7) {
            return Err("registered operation could not be cancelled".into());
        }
        let _ = bridge.active.remove(&7);
        Ok(())
    }

    #[test]
    fn cancellation_storm_settles_tasks_and_releases_operations()
    -> Result<(), Box<dyn std::error::Error>> {
        const OPERATIONS: usize = 64;
        let bridge = HoltFsBridge::new(
            memory_config("sqlite://unused.db".to_string()),
            Uuid::new_v4().to_string(),
            "system".to_string(),
        );
        let runtime = bridge.runtime().map_err(|error| error.message)?;
        let (sender, receiver) = std::sync::mpsc::sync_channel(OPERATIONS);
        for operation_index in 1..=OPERATIONS {
            let operation_id = u64::try_from(operation_index)?;
            if bridge.begin_operation(operation_id).error.is_some() {
                return Err(format!("operation {operation_id} registration failed").into());
            }
            let operation_bridge = Arc::clone(&bridge);
            let result_sender = sender.clone();
            let _task = runtime.spawn(async move {
                let result = operation_bridge
                    .run_operation::<(), _>(operation_id, std::future::pending())
                    .await;
                let _ = result_sender.send(result);
            });
        }
        drop(sender);
        for operation_index in 1..=OPERATIONS {
            let operation_id = u64::try_from(operation_index)?;
            if !bridge.cancel_operation(operation_id) {
                return Err(
                    format!("operation {operation_id} cancellation was not observed").into(),
                );
            }
        }
        for _ in 0..OPERATIONS {
            let result = receiver.recv_timeout(std::time::Duration::from_secs(5))?;
            let error = result
                .err()
                .ok_or("cancelled operation unexpectedly succeeded")?;
            if error.code != ErrorCode::Timeout.as_str()
                || error.constraint.as_deref() != Some("operation_cancelled")
            {
                return Err(format!("unexpected cancellation error: {error:?}").into());
            }
        }
        if !bridge.active.is_empty() {
            return Err("cancelled operation tokens were not released".into());
        }
        Ok(())
    }

    #[tokio::test]
    async fn close_releases_the_per_client_runtime() -> Result<(), Box<dyn std::error::Error>> {
        let bridge = HoltFsBridge::new(
            memory_config("sqlite://unused.db".to_string()),
            Uuid::new_v4().to_string(),
            "system".to_string(),
        );
        let (first, second) = tokio::join!(bridge.close(), bridge.close());
        for outcome in [first, second, bridge.close().await] {
            if let Some(error) = outcome.error {
                return Err(format!("close failed: {error:?}").into());
            }
        }
        let state = bridge
            .runtime
            .read()
            .map_err(|_| "SDK runtime lock was poisoned")?;
        if !matches!(&*state, Ok(None)) {
            return Err("close retained the per-client runtime".into());
        }
        Ok(())
    }

    #[tokio::test]
    async fn task_panic_maps_to_internal_without_unwinding_the_caller()
    -> Result<(), Box<dyn std::error::Error>> {
        let join_error = tokio::spawn(async {
            panic!("test-only bridge task panic");
        })
        .await
        .expect_err("panicking task must return JoinError");
        let error = super::join_error(&join_error);
        if error.code != ErrorCode::Internal.as_str()
            || error.message != "SDK async task terminated unexpectedly"
        {
            return Err(format!("panic mapped to unexpected error: {error:?}").into());
        }
        Ok(())
    }
}
