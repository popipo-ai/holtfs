//! Upload, adopt, object-lease, and orphan-GC domain types (schema contract v2).

use std::{collections::BTreeMap, fmt, num::NonZeroUsize, time::Duration};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use typed_builder::TypedBuilder;
use uuid::Uuid;

use super::{Actor, is_sha256_hex};
use crate::{ErrorCode, FsError, WorkspacePath};

/// Maximum candidate keys accepted by one parameterized DB reference query.
///
/// Keeping this bound in the core contract prevents GC callers and adapter implementations from
/// drifting to different parameter limits.
pub const MAX_REFERENCE_KEY_BATCH: usize = 256;

/// How strongly HoltFS verified a revision's content digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrityStatus {
    /// HoltFS streamed the bytes and calculated the digest itself.
    Verified,
    /// The adopt caller declared the digest; HoltFS only checked object size.
    Declared,
}

impl IntegrityStatus {
    /// Stable schema representation.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Declared => "declared",
        }
    }
}

impl TryFrom<&str> for IntegrityStatus {
    type Error = FsError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "verified" => Ok(Self::Verified),
            "declared" => Ok(Self::Declared),
            other => Err(FsError::new(
                ErrorCode::Internal,
                format!("unknown integrity status from database: {other:?}"),
            )),
        }
    }
}

impl fmt::Display for IntegrityStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether HoltFS owns an external object and may garbage-collect it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentOwnership {
    /// HoltFS created the object under a reserved managed prefix.
    Managed,
    /// The caller owns the object; HoltFS must never delete it.
    Borrowed,
}

impl ContentOwnership {
    /// Stable schema representation.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::Borrowed => "borrowed",
        }
    }
}

impl TryFrom<&str> for ContentOwnership {
    type Error = FsError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "managed" => Ok(Self::Managed),
            "borrowed" => Ok(Self::Borrowed),
            other => Err(FsError::new(
                ErrorCode::Internal,
                format!("unknown content ownership from database: {other:?}"),
            )),
        }
    }
}

impl fmt::Display for ContentOwnership {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Verification policy for registering an existing external object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AdoptMode {
    /// Stream the entire object and calculate its SHA-256 digest.
    Verify,
    /// Trust a caller-declared digest after checking object size with HEAD.
    Declare {
        /// Caller-declared lowercase SHA-256 digest.
        sha256: String,
        /// Expected object size.
        size_bytes: u64,
    },
}

impl AdoptMode {
    /// Validate caller-declared values at the API boundary.
    pub fn validate(&self) -> Result<(), FsError> {
        if let Self::Declare { sha256, .. } = self {
            if !is_sha256_hex(sha256) {
                return Err(FsError::new(
                    ErrorCode::InvalidInput,
                    "adopt sha256 must be a lowercase 64-character hex digest",
                ));
            }
        }
        Ok(())
    }
}

/// Persisted browser-upload request state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadStatus {
    /// The staging object may be uploaded and finalized.
    Pending,
    /// Finalization committed a revision.
    Committed,
    /// The request was explicitly aborted or expired.
    Aborted,
}

impl UploadStatus {
    /// Stable schema representation.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Committed => "committed",
            Self::Aborted => "aborted",
        }
    }

    /// Enforce the upload state machine while allowing idempotent replay.
    pub fn ensure_transition(self, next: Self) -> Result<(), FsError> {
        if self == next
            || matches!(
                (self, next),
                (Self::Pending, Self::Committed | Self::Aborted)
            )
        {
            return Ok(());
        }
        Err(FsError::new(
            ErrorCode::Conflict,
            format!(
                "invalid upload transition from {} to {}",
                self.as_str(),
                next.as_str()
            ),
        )
        .with_hint("terminal upload requests are immutable"))
    }
}

impl TryFrom<&str> for UploadStatus {
    type Error = FsError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "pending" => Ok(Self::Pending),
            "committed" => Ok(Self::Committed),
            "aborted" => Ok(Self::Aborted),
            other => Err(FsError::new(
                ErrorCode::Internal,
                format!("unknown upload status from database: {other:?}"),
            )),
        }
    }
}

impl fmt::Display for UploadStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validated input used to persist a pending browser-upload request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct NewUpload {
    /// Upload request id.
    pub id: Uuid,
    /// Target workspace.
    pub workspace_id: Uuid,
    /// Target file path.
    pub path: WorkspacePath,
    /// Reserved staging object key.
    pub staging_key: String,
    /// Expected lowercase SHA-256 digest.
    pub expected_hash: String,
    /// Expected byte length.
    pub expected_size: u64,
    /// Expected MIME type.
    pub mime_type: String,
    /// Optional CAS base revision.
    #[builder(default, setter(strip_option))]
    pub base_revision_id: Option<Uuid>,
    /// Finalization deadline.
    pub expires_at: DateTime<Utc>,
}

impl NewUpload {
    /// Canonical managed staging key for an upload id.
    #[must_use]
    pub fn canonical_staging_key(workspace_id: Uuid, id: Uuid) -> String {
        format!("staging/{workspace_id}/{id}")
    }

    /// Validate all caller-controlled values before DB or object-store access.
    pub fn validate(&self) -> Result<(), FsError> {
        validate_upload_fields(
            self.id,
            self.workspace_id,
            &self.path,
            &self.staging_key,
            &self.expected_hash,
            self.expected_size,
            &self.mime_type,
        )
    }

    /// Stable request representation for idempotency conflict detection.
    #[must_use]
    pub fn request_fingerprint(&self) -> String {
        upload_request_fingerprint(
            self.workspace_id,
            &self.path,
            &self.expected_hash,
            self.expected_size,
            &self.mime_type,
            self.base_revision_id,
        )
    }
}

fn validate_upload_fields(
    id: Uuid,
    workspace_id: Uuid,
    path: &WorkspacePath,
    staging_key: &str,
    expected_hash: &str,
    expected_size: u64,
    mime_type: &str,
) -> Result<(), FsError> {
    if path.is_root() {
        return Err(FsError::new(
            ErrorCode::InvalidPath,
            "cannot upload to the workspace root",
        )
        .with_path(path.as_str()));
    }
    if staging_key != NewUpload::canonical_staging_key(workspace_id, id) {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "upload staging_key does not match its workspace and id",
        ));
    }
    if !is_sha256_hex(expected_hash) {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "upload sha256 must be a lowercase 64-character hex digest",
        ));
    }
    if expected_size > i64::MAX.cast_unsigned() {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "upload size exceeds the supported i64 range",
        ));
    }
    if mime_type.is_empty() || mime_type.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "upload mime_type must be non-empty and contain no control characters",
        ));
    }
    Ok(())
}

fn upload_request_fingerprint(
    workspace_id: Uuid,
    path: &WorkspacePath,
    expected_hash: &str,
    expected_size: u64,
    mime_type: &str,
    base_revision_id: Option<Uuid>,
) -> String {
    serde_json::json!({
        "base": base_revision_id,
        "hash": expected_hash,
        "mime": mime_type,
        "path": path,
        "size": expected_size,
        "workspace": workspace_id,
    })
    .to_string()
}

/// Stable result stored when an upload finalization commits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UploadCommit {
    /// Upload request id.
    pub upload_id: Uuid,
    /// Created or updated node id.
    pub node_id: Uuid,
    /// Committed revision id.
    pub revision_id: Uuid,
    /// Database commit time.
    pub committed_at: DateTime<Utc>,
}

impl UploadCommit {
    /// Construct a committed upload result.
    #[must_use]
    pub fn new(
        upload_id: Uuid,
        node_id: Uuid,
        revision_id: Uuid,
        committed_at: DateTime<Utc>,
    ) -> Self {
        Self {
            upload_id,
            node_id,
            revision_id,
            committed_at,
        }
    }
}

/// Persisted browser-upload request snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct UploadRequest {
    /// Upload request id.
    pub id: Uuid,
    /// Target workspace.
    pub workspace_id: Uuid,
    /// Target file path.
    pub path: WorkspacePath,
    /// Reserved staging object key.
    pub staging_key: String,
    /// Expected lowercase SHA-256 digest.
    pub expected_hash: String,
    /// Expected byte length.
    pub expected_size: u64,
    /// Expected MIME type.
    pub mime_type: String,
    /// Optional CAS base revision.
    #[builder(default, setter(strip_option))]
    pub base_revision_id: Option<Uuid>,
    /// Current state.
    pub status: UploadStatus,
    /// Request creator.
    #[builder(default, setter(strip_option))]
    pub actor: Option<Actor>,
    /// Caller-supplied idempotency key.
    #[builder(default, setter(strip_option))]
    pub idempotency_key: Option<String>,
    /// Stable request fingerprint.
    pub request_fingerprint: String,
    /// Finalization deadline.
    pub expires_at: DateTime<Utc>,
    /// Stable committed result for replay.
    #[builder(default, setter(strip_option))]
    pub result: Option<UploadCommit>,
    /// Database creation time.
    pub created_at: DateTime<Utc>,
    /// Terminal transition time.
    #[builder(default, setter(strip_option))]
    pub finalized_at: Option<DateTime<Utc>>,
}

impl UploadRequest {
    /// Validate state-dependent fields and the canonical staging key.
    pub fn validate(&self) -> Result<(), FsError> {
        validate_upload_fields(
            self.id,
            self.workspace_id,
            &self.path,
            &self.staging_key,
            &self.expected_hash,
            self.expected_size,
            &self.mime_type,
        )?;
        if self.expires_at <= self.created_at {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "upload expiry must be later than creation time",
            ));
        }
        let expected_fingerprint = upload_request_fingerprint(
            self.workspace_id,
            &self.path,
            &self.expected_hash,
            self.expected_size,
            &self.mime_type,
            self.base_revision_id,
        );
        if self.request_fingerprint != expected_fingerprint {
            return Err(FsError::new(
                ErrorCode::Internal,
                "upload request fingerprint does not match its fields",
            ));
        }
        let state_fields_are_valid = match self.status {
            UploadStatus::Pending => self.result.is_none() && self.finalized_at.is_none(),
            UploadStatus::Committed => self.result.is_some() && self.finalized_at.is_some(),
            UploadStatus::Aborted => self.result.is_none() && self.finalized_at.is_some(),
        };
        if !state_fields_are_valid {
            return Err(FsError::new(
                ErrorCode::Internal,
                "upload result/finalized_at fields do not match request status",
            ));
        }
        if self
            .result
            .as_ref()
            .is_some_and(|result| result.upload_id != self.id)
        {
            return Err(FsError::new(
                ErrorCode::Internal,
                "upload result belongs to a different request",
            ));
        }
        Ok(())
    }
}

/// Presigned browser-upload authorization.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UploadTicket {
    /// Upload request id to pass to finalize.
    pub upload_id: Uuid,
    /// Presigned PUT URL.
    pub url: String,
    /// Required request headers.
    pub headers: BTreeMap<String, String>,
    /// Authorization expiry.
    pub expires_at: DateTime<Utc>,
}

impl UploadTicket {
    /// Construct a presigned PUT ticket.
    #[must_use]
    pub fn new(
        upload_id: Uuid,
        url: String,
        headers: BTreeMap<String, String>,
        expires_at: DateTime<Utc>,
    ) -> Self {
        Self {
            upload_id,
            url,
            headers,
            expires_at,
        }
    }
}

impl fmt::Debug for UploadTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadTicket")
            .field("upload_id", &self.upload_id)
            .field("url", &"<redacted presigned URL>")
            .field("headers", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Object metadata returned by storage HEAD/list streams.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ObjectInfo {
    /// Logical object key with any backend prefix removed.
    pub key: String,
    /// Object byte length.
    pub size_bytes: u64,
    /// Backend last-modified timestamp.
    pub last_modified: DateTime<Utc>,
    /// Optional backend entity tag.
    pub e_tag: Option<String>,
}

impl ObjectInfo {
    /// Construct storage object metadata.
    #[must_use]
    pub fn new(
        key: String,
        size_bytes: u64,
        last_modified: DateTime<Utc>,
        e_tag: Option<String>,
    ) -> Self {
        Self {
            key,
            size_bytes,
            last_modified,
            e_tag,
        }
    }
}

/// Digest and byte count calculated while consuming an object byte stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ContentDigest {
    /// Lowercase hexadecimal SHA-256 digest.
    pub sha256: String,
    /// Number of streamed bytes included in the digest.
    pub size_bytes: u64,
}

impl ContentDigest {
    /// Construct a stream digest result.
    #[must_use]
    pub fn new(sha256: String, size_bytes: u64) -> Self {
        Self { sha256, size_bytes }
    }
}

/// Temporary protection for a managed content object before DB commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ObjectLease {
    /// Lease id.
    pub id: Uuid,
    /// Workspace performing the write.
    pub workspace_id: Uuid,
    /// Managed `content/<sha256>` key.
    pub content_key: String,
    /// Protection deadline.
    pub expires_at: DateTime<Utc>,
    /// Database creation time.
    pub created_at: DateTime<Utc>,
}

impl ObjectLease {
    /// Construct an object lease; call [`Self::validate`] at the persistence boundary.
    #[must_use]
    pub fn new(
        id: Uuid,
        workspace_id: Uuid,
        content_key: String,
        expires_at: DateTime<Utc>,
        created_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id,
            workspace_id,
            content_key,
            expires_at,
            created_at,
        }
    }

    /// Validate the managed key and positive lifetime.
    pub fn validate(&self) -> Result<(), FsError> {
        let digest = self.content_key.strip_prefix("content/").ok_or_else(|| {
            FsError::new(
                ErrorCode::InvalidInput,
                "object lease key must use the managed content/ prefix",
            )
        })?;
        if !is_sha256_hex(digest) {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "object lease content key must end in a lowercase SHA-256 digest",
            ));
        }
        if self.expires_at <= self.created_at {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "object lease expiry must be later than creation time",
            ));
        }
        Ok(())
    }
}

/// Orphan collector behavior for one scan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct GcOptions {
    /// Objects newer than this age are never candidates.
    pub grace_period: Duration,
    /// Maximum keys in one parameterized DB reference query.
    pub batch_size: NonZeroUsize,
    /// Report candidates without deleting objects.
    pub dry_run: bool,
}

impl GcOptions {
    /// Construct validated GC options.
    pub fn new(
        grace_period: Duration,
        batch_size: NonZeroUsize,
        dry_run: bool,
    ) -> Result<Self, FsError> {
        let options = Self {
            grace_period,
            batch_size,
            dry_run,
        };
        options.validate()?;
        Ok(options)
    }

    /// Revalidate deserialized or otherwise reconstructed options at the operation boundary.
    pub fn validate(&self) -> Result<(), FsError> {
        if self.grace_period.is_zero() {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "GC grace period must be non-zero",
            ));
        }
        if self.batch_size.get() > MAX_REFERENCE_KEY_BATCH {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                format!("GC batch_size must not exceed {MAX_REFERENCE_KEY_BATCH} keys"),
            )
            .with_constraint("gc_batch_size"));
        }
        Ok(())
    }
}

/// One object deletion failure; collection continues after recording it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct GcFailure {
    /// Logical object key.
    pub key: String,
    /// Structured storage error.
    pub error: FsError,
}

impl GcFailure {
    /// Construct a per-key collection failure.
    #[must_use]
    pub fn new(key: String, error: FsError) -> Self {
        Self { key, error }
    }
}

/// Exact report from an orphan collection pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct GcReport {
    /// Objects observed under the two managed prefixes.
    pub scanned_objects: u64,
    /// Old-enough objects checked against DB references.
    pub eligible_objects: u64,
    /// Eligible objects protected by a live DB reference.
    pub protected_objects: u64,
    /// Objects deleted during an execute pass.
    #[builder(default)]
    pub deleted_keys: Vec<String>,
    /// Candidates reported during a dry run.
    #[builder(default)]
    pub would_delete_keys: Vec<String>,
    /// Per-key deletion failures.
    #[builder(default)]
    pub failures: Vec<GcFailure>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_upload_states_are_immutable() {
        assert!(
            UploadStatus::Pending
                .ensure_transition(UploadStatus::Committed)
                .is_ok()
        );
        assert!(
            UploadStatus::Committed
                .ensure_transition(UploadStatus::Aborted)
                .is_err()
        );
    }

    #[test]
    fn new_upload_enforces_canonical_key_and_digest() {
        let workspace_id = Uuid::new_v4();
        let id = Uuid::new_v4();
        let upload = NewUpload::builder()
            .id(id)
            .workspace_id(workspace_id)
            .path(WorkspacePath::new("/asset.bin").expect("valid path"))
            .staging_key(NewUpload::canonical_staging_key(workspace_id, id))
            .expected_hash("a".repeat(64))
            .expected_size(7)
            .mime_type("application/octet-stream".to_string())
            .expires_at(Utc::now() + chrono::Duration::minutes(5))
            .build();
        upload.validate().expect("valid upload");

        let mut invalid = upload;
        invalid.staging_key = "staging/wrong".to_string();
        assert_eq!(
            invalid.validate().expect_err("validation must fail").code,
            ErrorCode::InvalidInput
        );
    }

    #[test]
    fn presigned_ticket_debug_is_redacted() {
        let ticket = UploadTicket {
            upload_id: Uuid::new_v4(),
            url: "https://storage.invalid/key?X-Amz-Signature=secret".to_string(),
            headers: BTreeMap::from([("authorization".to_string(), "secret".to_string())]),
            expires_at: Utc::now(),
        };
        let debug = format!("{ticket:?}");
        assert!(!debug.contains("X-Amz-Signature"));
        assert!(!debug.contains("secret"));
        assert!(debug.contains("redacted"));
    }

    #[test]
    fn adopt_declare_rejects_noncanonical_digest() {
        let mode = AdoptMode::Declare {
            sha256: "ABC".to_string(),
            size_bytes: 3,
        };
        assert_eq!(
            mode.validate().expect_err("invalid digest").code,
            ErrorCode::InvalidInput
        );
    }

    #[test]
    fn gc_options_enforce_the_db_reference_batch_contract() {
        let too_large = NonZeroUsize::new(MAX_REFERENCE_KEY_BATCH + 1).unwrap_or(NonZeroUsize::MIN);
        let error = GcOptions::new(Duration::from_secs(1), too_large, false)
            .expect_err("oversized DB reference batches must fail");
        assert_eq!(error.code, ErrorCode::InvalidInput);
        assert_eq!(error.constraint.as_deref(), Some("gc_batch_size"));
    }
}
