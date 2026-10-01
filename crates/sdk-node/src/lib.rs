//! Private napi-rs transport for the public TypeScript SDK.
//!
//! Domain behavior and lifecycle state live in `holtfs-sdk-ffi`'s private native bridge. This
//! crate converts only JavaScript-owned strings and buffers at the Node-API boundary.

#![deny(unsafe_code)]
#![allow(
    clippy::result_large_err,
    reason = "napi errors own their JavaScript-facing diagnostic string"
)]

use std::sync::Arc;

use holtfs_sdk_ffi::{
    FfiConfig, FfiError, FfiJsonOutcome, FfiReadOutcome, FfiShellOutcome, FfiStringOutcome,
    FfiU64Outcome, FfiUndoOptions, FfiVoidOutcome, FfiWriteOptions, HoltFsBridge,
};
use napi::{
    Status,
    bindgen_prelude::{Buffer, Error, Result},
};
use napi_derive::napi;
use serde::Deserialize;

const ERROR_PREFIX: &str = "HOLTFS_STRUCTURED_ERROR:";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NativeWriteOptions {
    #[serde(default)]
    base_revision_id: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

impl From<NativeWriteOptions> for FfiWriteOptions {
    fn from(options: NativeWriteOptions) -> Self {
        Self::new(
            options.base_revision_id,
            options.mime_type,
            options.idempotency_key,
        )
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NativeUndoOptions {
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default)]
    on_conflict: Option<String>,
}

impl From<NativeUndoOptions> for FfiUndoOptions {
    fn from(options: NativeUndoOptions) -> Self {
        Self::new(options.idempotency_key, options.on_conflict)
    }
}

/// Owned binary result crossing from Rust to JavaScript.
#[napi(object)]
pub struct NativeReadResult {
    /// Owned bytes.
    pub data: Buffer,
    /// MIME type.
    pub mime_type: String,
    /// Whether content was stored inline.
    pub inline: bool,
}

impl std::fmt::Debug for NativeReadResult {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeReadResult")
            .field("data_len", &self.data.len())
            .field("mime_type", &self.mime_type)
            .field("inline", &self.inline)
            .finish()
    }
}

/// Restricted shell result crossing from Rust to JavaScript.
#[napi(object)]
pub struct NativeShellResult {
    /// Shell status.
    pub status: u32,
    /// Owned stdout bytes.
    pub stdout: Buffer,
    /// Structured shell stderr JSON line, when present.
    pub stderr: String,
}

impl std::fmt::Debug for NativeShellResult {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeShellResult")
            .field("status", &self.status)
            .field("stdout_len", &self.stdout.len())
            .field("stderr", &self.stderr)
            .finish()
    }
}

/// Private native client. The TypeScript wrapper owns public validation and lifecycle ergonomics.
#[derive(Debug)]
#[napi]
pub struct NativeClient {
    bridge: Arc<HoltFsBridge>,
}

#[napi]
impl NativeClient {
    /// Construct the native handle without I/O.
    #[napi(constructor)]
    #[allow(
        clippy::needless_pass_by_value,
        reason = "napi-rs owns JavaScript strings at the native boundary"
    )]
    pub fn new(config_json: String, workspace: String, actor: String) -> Result<Self> {
        let config = FfiConfig::from_json(&config_json).map_err(native_error)?;
        Ok(Self {
            bridge: HoltFsBridge::new(config, workspace, actor),
        })
    }

    /// Register an operation before the Promise-producing native call starts.
    #[napi]
    pub fn begin_operation(&self, operation_id: i64) -> Result<()> {
        void_outcome(self.bridge.begin_operation(to_operation_id(operation_id)?))
    }

    /// Signal cancellation; the Promise remains pending until the native future settles.
    #[napi]
    #[must_use]
    pub fn cancel_operation(&self, operation_id: i64) -> bool {
        // 负值不可能注册过（注册已拒绝），按「未知操作」处理。
        let Ok(operation_id) = u64::try_from(operation_id) else {
            return false;
        };
        self.bridge.cancel_operation(operation_id)
    }

    /// Release an operation whose native Promise could not be constructed.
    #[napi]
    #[must_use]
    pub fn abandon_operation(&self, operation_id: i64) -> bool {
        let Ok(operation_id) = u64::try_from(operation_id) else {
            return false;
        };
        self.bridge.abandon_operation(operation_id)
    }

    /// Open the facade.
    #[napi]
    pub async fn open(&self, operation_id: i64) -> Result<()> {
        void_outcome(self.bridge.open(to_operation_id(operation_id)?).await)
    }

    /// Create a directory.
    #[napi]
    pub async fn mkdir(&self, operation_id: i64, path: String, parents: bool) -> Result<String> {
        json_outcome(
            self.bridge
                .mkdir(to_operation_id(operation_id)?, path, parents)
                .await,
        )
    }

    /// Whole-file write.
    #[napi]
    pub async fn write(
        &self,
        operation_id: i64,
        path: String,
        content: Buffer,
        options_json: String,
    ) -> Result<String> {
        let options = write_options(&options_json)?;
        json_outcome(
            self.bridge
                .write(
                    to_operation_id(operation_id)?,
                    path,
                    content.as_ref().to_vec(),
                    options,
                )
                .await,
        )
    }

    /// Read owned bytes.
    #[napi]
    pub async fn read(&self, operation_id: i64, path: String) -> Result<NativeReadResult> {
        read_outcome(self.bridge.read(to_operation_id(operation_id)?, path).await)
    }

    /// Return a presigned read URL.
    #[napi]
    pub async fn read_url(
        &self,
        operation_id: i64,
        path: String,
        ttl_nanos: i64,
    ) -> Result<String> {
        let ttl_nanos = positive_u64(ttl_nanos, "read_url_ttl")?;
        string_outcome(
            self.bridge
                .read_url(to_operation_id(operation_id)?, path, ttl_nanos)
                .await,
        )
    }

    /// Replace one unambiguous UTF-8 occurrence.
    #[napi]
    pub async fn edit(
        &self,
        operation_id: i64,
        path: String,
        old: String,
        replacement: String,
        options_json: String,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .edit(
                    to_operation_id(operation_id)?,
                    path,
                    old,
                    replacement,
                    write_options(&options_json)?,
                )
                .await,
        )
    }

    /// Move or rename a node.
    #[napi]
    pub async fn move_path(
        &self,
        operation_id: i64,
        source: String,
        destination: String,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .move_path(to_operation_id(operation_id)?, source, destination)
                .await,
        )
    }

    /// Soft-delete a node.
    #[napi]
    pub async fn remove(&self, operation_id: i64, path: String, recursive: bool) -> Result<i64> {
        i64_outcome(
            self.bridge
                .remove(to_operation_id(operation_id)?, path, recursive)
                .await,
        )
    }

    /// Restore a soft-deleted node.
    #[napi]
    pub async fn restore(&self, operation_id: i64, path: String) -> Result<()> {
        void_outcome(
            self.bridge
                .restore(to_operation_id(operation_id)?, path)
                .await,
        )
    }

    /// List direct children.
    #[napi]
    pub async fn list(&self, operation_id: i64, path: String) -> Result<String> {
        json_outcome(self.bridge.list(to_operation_id(operation_id)?, path).await)
    }

    /// Find nodes by basename glob.
    #[napi]
    pub async fn find(&self, operation_id: i64, path: String, glob: String) -> Result<String> {
        json_outcome(
            self.bridge
                .find(to_operation_id(operation_id)?, path, glob)
                .await,
        )
    }

    /// Search inline text.
    #[napi]
    pub async fn grep(
        &self,
        operation_id: i64,
        path: String,
        pattern: String,
        ignore_case: bool,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .grep(to_operation_id(operation_id)?, path, pattern, ignore_case)
                .await,
        )
    }

    /// Return node metadata.
    #[napi]
    pub async fn stat(&self, operation_id: i64, path: String) -> Result<String> {
        json_outcome(self.bridge.stat(to_operation_id(operation_id)?, path).await)
    }

    /// Query the operation log.
    #[napi]
    pub async fn log(&self, operation_id: i64, path: Option<String>, last: u32) -> Result<String> {
        json_outcome(
            self.bridge
                .log(to_operation_id(operation_id)?, path, last)
                .await,
        )
    }

    /// Restore historical content as a new revision.
    #[napi]
    pub async fn undo(
        &self,
        operation_id: i64,
        path: String,
        revision_id: String,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .undo(to_operation_id(operation_id)?, path, revision_id)
                .await,
        )
    }

    /// Read the current op-log watermark as a savepoint token.
    #[napi]
    pub async fn savepoint(&self, operation_id: i64) -> Result<String> {
        json_outcome(self.bridge.savepoint(to_operation_id(operation_id)?).await)
    }

    /// Report the workspace capability declaration (0019 §6；类型本体在 core，
    /// 本层只透传 JSON)。
    #[napi]
    pub async fn capabilities(&self, operation_id: i64) -> Result<String> {
        json_outcome(
            self.bridge
                .capabilities(to_operation_id(operation_id)?)
                .await,
        )
    }

    /// Session-level undo: compensate every write after the watermark.
    #[napi]
    pub async fn undo_to(
        &self,
        operation_id: i64,
        savepoint_json: String,
        options_json: String,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .undo_to(
                    to_operation_id(operation_id)?,
                    savepoint_json,
                    undo_options(&options_json)?,
                )
                .await,
        )
    }

    /// Create a staging session.
    #[napi]
    pub async fn stage(
        &self,
        operation_id: i64,
        ttl_nanos: i64,
        idempotency_key: Option<String>,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .stage(
                    to_operation_id(operation_id)?,
                    positive_u64(ttl_nanos, "staging_ttl")?,
                    idempotency_key,
                )
                .await,
        )
    }

    /// Return staging metadata.
    #[napi]
    pub async fn staging_info(&self, operation_id: i64, session_id: String) -> Result<String> {
        json_outcome(
            self.bridge
                .staging_info(to_operation_id(operation_id)?, session_id)
                .await,
        )
    }

    /// Stage a whole-file write.
    #[napi]
    pub async fn staging_write(
        &self,
        operation_id: i64,
        session_id: String,
        path: String,
        content: Buffer,
        options_json: String,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .staging_write(
                    to_operation_id(operation_id)?,
                    session_id,
                    path,
                    content.as_ref().to_vec(),
                    write_options(&options_json)?,
                )
                .await,
        )
    }

    /// Stage an edit.
    #[napi]
    #[allow(clippy::too_many_arguments)]
    pub async fn staging_edit(
        &self,
        operation_id: i64,
        session_id: String,
        path: String,
        old: String,
        replacement: String,
        options_json: String,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .staging_edit(
                    to_operation_id(operation_id)?,
                    session_id,
                    path,
                    old,
                    replacement,
                    write_options(&options_json)?,
                )
                .await,
        )
    }

    /// Stage a directory creation.
    #[napi]
    pub async fn staging_mkdir(
        &self,
        operation_id: i64,
        session_id: String,
        path: String,
        parents: bool,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .staging_mkdir(to_operation_id(operation_id)?, session_id, path, parents)
                .await,
        )
    }

    /// Stage a move.
    #[napi]
    pub async fn staging_move(
        &self,
        operation_id: i64,
        session_id: String,
        source: String,
        destination: String,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .staging_move(
                    to_operation_id(operation_id)?,
                    session_id,
                    source,
                    destination,
                )
                .await,
        )
    }

    /// Stage a soft delete.
    #[napi]
    pub async fn staging_remove(
        &self,
        operation_id: i64,
        session_id: String,
        path: String,
        recursive: bool,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .staging_remove(to_operation_id(operation_id)?, session_id, path, recursive)
                .await,
        )
    }

    /// Stage a restore.
    #[napi]
    pub async fn staging_restore(
        &self,
        operation_id: i64,
        session_id: String,
        path: String,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .staging_restore(to_operation_id(operation_id)?, session_id, path)
                .await,
        )
    }

    /// Commit a staging session.
    #[napi]
    pub async fn staging_commit(&self, operation_id: i64, session_id: String) -> Result<String> {
        json_outcome(
            self.bridge
                .staging_commit(to_operation_id(operation_id)?, session_id)
                .await,
        )
    }

    /// Abort a staging session.
    #[napi]
    pub async fn staging_abort(&self, operation_id: i64, session_id: String) -> Result<()> {
        void_outcome(
            self.bridge
                .staging_abort(to_operation_id(operation_id)?, session_id)
                .await,
        )
    }

    /// Request a direct-upload ticket.
    #[napi]
    #[allow(clippy::too_many_arguments)]
    pub async fn request_upload(
        &self,
        operation_id: i64,
        path: String,
        expected_sha256: String,
        expected_size: i64,
        mime_type: String,
        ttl_nanos: i64,
        options_json: String,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .request_upload(
                    to_operation_id(operation_id)?,
                    path,
                    expected_sha256,
                    nonnegative_u64(expected_size, "expected_size")?,
                    mime_type,
                    positive_u64(ttl_nanos, "upload_ttl")?,
                    write_options(&options_json)?,
                )
                .await,
        )
    }

    /// Finalize a direct upload.
    #[napi]
    pub async fn finalize_upload(&self, operation_id: i64, upload_id: String) -> Result<String> {
        json_outcome(
            self.bridge
                .finalize_upload(to_operation_id(operation_id)?, upload_id)
                .await,
        )
    }

    /// Register caller-owned content without copying it.
    #[napi]
    #[allow(clippy::too_many_arguments)]
    pub async fn adopt(
        &self,
        operation_id: i64,
        path: String,
        key: String,
        mode: String,
        declared_sha256: Option<String>,
        declared_size: Option<i64>,
        options_json: String,
    ) -> Result<String> {
        let declared_size = declared_size
            .map(|value| nonnegative_u64(value, "declared_size"))
            .transpose()?;
        json_outcome(
            self.bridge
                .adopt(
                    to_operation_id(operation_id)?,
                    path,
                    key,
                    mode,
                    declared_sha256,
                    declared_size,
                    write_options(&options_json)?,
                )
                .await,
        )
    }

    /// Scan and optionally delete managed orphan objects.
    #[napi]
    pub async fn gc_orphans(
        &self,
        operation_id: i64,
        grace_nanos: i64,
        batch_size: u32,
        dry_run: bool,
    ) -> Result<String> {
        json_outcome(
            self.bridge
                .gc_orphans(
                    to_operation_id(operation_id)?,
                    positive_u64(grace_nanos, "gc_grace_period")?,
                    u64::from(batch_size),
                    dry_run,
                )
                .await,
        )
    }

    /// Execute the restricted shell.
    #[napi]
    pub async fn exec(&self, operation_id: i64, source: String) -> Result<NativeShellResult> {
        shell_outcome(
            self.bridge
                .exec(to_operation_id(operation_id)?, source)
                .await,
        )
    }

    /// Cancel active work and release the facade.
    #[napi]
    pub async fn close(&self) -> Result<()> {
        void_outcome(self.bridge.close().await)
    }
}

fn write_options(json: &str) -> Result<FfiWriteOptions> {
    serde_json::from_str::<NativeWriteOptions>(json)
        .map(FfiWriteOptions::from)
        .map_err(|_| invalid_transport("write options JSON is invalid"))
}

fn undo_options(json: &str) -> Result<FfiUndoOptions> {
    serde_json::from_str::<NativeUndoOptions>(json)
        .map(FfiUndoOptions::from)
        .map_err(|_| invalid_transport("undo options JSON is invalid"))
}

fn positive_u64(value: i64, constraint: &str) -> Result<u64> {
    let value = u64::try_from(value)
        .map_err(|_| invalid_transport(&format!("{constraint} must be positive")))?;
    if value == 0 {
        return Err(invalid_transport(&format!("{constraint} must be positive")));
    }
    Ok(value)
}

fn nonnegative_u64(value: i64, constraint: &str) -> Result<u64> {
    u64::try_from(value)
        .map_err(|_| invalid_transport(&format!("{constraint} must be non-negative")))
}

fn void_outcome(outcome: FfiVoidOutcome) -> Result<()> {
    match outcome.error {
        None => Ok(()),
        Some(error) => Err(native_error(error)),
    }
}

fn json_outcome(outcome: FfiJsonOutcome) -> Result<String> {
    match outcome.error {
        None => Ok(outcome.json),
        Some(error) => Err(native_error(error)),
    }
}

fn string_outcome(outcome: FfiStringOutcome) -> Result<String> {
    match outcome.error {
        None => Ok(outcome.value),
        Some(error) => Err(native_error(error)),
    }
}

/// D-004（0022 D-impl-7）：napi 的 `operation_id` 是 i64（TS `number`）；负值是
/// 传输层违约，拒绝而不是截断为巨大正数。
fn to_operation_id(value: i64) -> Result<u64> {
    u64::try_from(value)
        .map_err(|_| invalid_transport("operation_id must be a non-negative safe integer"))
}

/// `remove()` 的受影响行数跨 ABI 为 i64（D-004：napi 的 u64 会落成 BigInt，
/// i64 让 TS 侧保持 `number`）。
fn i64_outcome(outcome: FfiU64Outcome) -> Result<i64> {
    match outcome.error {
        None => i64::try_from(outcome.value)
            .map_err(|_| invalid_transport("affected count exceeds the i64 transport range")),
        Some(error) => Err(native_error(error)),
    }
}

fn read_outcome(outcome: FfiReadOutcome) -> Result<NativeReadResult> {
    match outcome.error {
        None => Ok(NativeReadResult {
            data: outcome.data.into(),
            mime_type: outcome.mime_type,
            inline: outcome.inline,
        }),
        Some(error) => Err(native_error(error)),
    }
}

fn shell_outcome(outcome: FfiShellOutcome) -> Result<NativeShellResult> {
    match outcome.error {
        None => Ok(NativeShellResult {
            status: u32::from(outcome.status),
            stdout: outcome.stdout.into(),
            stderr: outcome.stderr,
        }),
        Some(error) => Err(native_error(error)),
    }
}

fn invalid_transport(message: &str) -> Error {
    Error::new(Status::InvalidArg, message.to_string())
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "native outcomes transfer their owned error into the Node exception"
)]
fn native_error(error: FfiError) -> Error {
    let encoded = serde_json::to_string(&error).unwrap_or_else(|_| {
        "{\"code\":\"internal\",\"message\":\"failed to encode structured \
         error\",\"hint\":null,\"path\":null,\"constraint\":null,\"retryable\":false}"
            .to_string()
    });
    Error::new(Status::GenericFailure, format!("{ERROR_PREFIX}{encoded}"))
}
