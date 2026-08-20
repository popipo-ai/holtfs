//! Persisted staging-session domain types (schema contract v2).

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use typed_builder::TypedBuilder;
use uuid::Uuid;

use super::{Actor, NewRevision, OpKind};
use crate::{ErrorCode, FsError, WorkspacePath};

/// Persisted staging-session state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StagingStatus {
    /// The session accepts more operations and may be committed or aborted.
    Open,
    /// All staged operations were committed atomically.
    Committed,
    /// The session was explicitly aborted or expired.
    Aborted,
}

impl StagingStatus {
    /// Stable schema representation.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Committed => "committed",
            Self::Aborted => "aborted",
        }
    }

    /// Enforce the contract state machine while allowing idempotent replay.
    pub fn ensure_transition(self, next: Self) -> Result<(), FsError> {
        if self == next || matches!((self, next), (Self::Open, Self::Committed | Self::Aborted)) {
            return Ok(());
        }
        Err(FsError::new(
            ErrorCode::Conflict,
            format!(
                "invalid staging transition from {} to {}",
                self.as_str(),
                next.as_str()
            ),
        )
        .with_hint("terminal staging sessions are immutable"))
    }
}

impl TryFrom<&str> for StagingStatus {
    type Error = FsError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "open" => Ok(Self::Open),
            "committed" => Ok(Self::Committed),
            "aborted" => Ok(Self::Aborted),
            other => Err(FsError::new(
                ErrorCode::Internal,
                format!("unknown staging status from database: {other:?}"),
            )),
        }
    }
}

impl fmt::Display for StagingStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A restricted operation persisted outside the official tree until commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StagedOp {
    /// Create or fully overwrite a file.
    Write {
        /// Absolute workspace path.
        path: WorkspacePath,
        /// Revision to commit; a base revision makes the operation a CAS write.
        revision: NewRevision,
    },
    /// Create a directory.
    Mkdir {
        /// Absolute workspace path.
        path: WorkspacePath,
        /// Create missing parents when true.
        parents: bool,
    },
    /// Move or rename a node.
    Move {
        /// Existing source path.
        source: WorkspacePath,
        /// Full destination path.
        destination: WorkspacePath,
    },
    /// Soft-delete a node.
    Delete {
        /// Existing path.
        path: WorkspacePath,
        /// Recursively delete a directory tree when true.
        recursive: bool,
    },
    /// Restore a soft-deleted node.
    Restore {
        /// Deleted path to restore.
        path: WorkspacePath,
    },
}

impl StagedOp {
    /// Schema operation discriminator.
    #[must_use]
    pub fn kind(&self) -> OpKind {
        match self {
            Self::Write { .. } => OpKind::Write,
            Self::Mkdir { .. } => OpKind::Mkdir,
            Self::Move { .. } => OpKind::Move,
            Self::Delete { .. } => OpKind::Delete,
            Self::Restore { .. } => OpKind::Restore,
        }
    }

    /// Redundant external content key used by parameterized GC reference checks.
    #[must_use]
    pub fn content_key(&self) -> Option<&str> {
        match self {
            Self::Write { revision, .. } => match &revision.content {
                super::RevisionContent::External { content_key } => Some(content_key),
                super::RevisionContent::Inline { .. } => None,
            },
            Self::Mkdir { .. } | Self::Move { .. } | Self::Delete { .. } | Self::Restore { .. } => {
                None
            }
        }
    }

    /// Validate operation-local invariants before serialization or persistence.
    pub fn validate(&self) -> Result<(), FsError> {
        let reject_root = |path: &WorkspacePath, operation: &str| {
            if path.is_root() {
                Err(FsError::new(
                    ErrorCode::InvalidPath,
                    format!("cannot {operation} the workspace root"),
                )
                .with_path(path.as_str()))
            } else {
                Ok(())
            }
        };
        match self {
            Self::Write { path, revision } => {
                reject_root(path, "write")?;
                revision.validate_committed()?;
                if revision.operation != OpKind::Write {
                    return Err(FsError::new(
                        ErrorCode::InvalidInput,
                        "a staged write revision operation must be write",
                    ));
                }
                Ok(())
            }
            Self::Mkdir { path, .. } => reject_root(path, "create"),
            Self::Move {
                source,
                destination,
            } => {
                reject_root(source, "move")?;
                reject_root(destination, "replace")
            }
            Self::Delete { path, .. } => reject_root(path, "delete"),
            Self::Restore { path } => reject_root(path, "restore"),
        }
    }

    /// Stable request representation that excludes inline body bytes.
    #[must_use]
    pub fn request_fingerprint(&self) -> String {
        match self {
            Self::Write { path, revision } => serde_json::json!({
                "op": "write",
                "path": path,
                "revision": revision.request_fingerprint(),
            }),
            Self::Mkdir { path, parents } => serde_json::json!({
                "op": "mkdir",
                "parents": parents,
                "path": path,
            }),
            Self::Move {
                source,
                destination,
            } => serde_json::json!({
                "destination": destination,
                "op": "move",
                "source": source,
            }),
            Self::Delete { path, recursive } => serde_json::json!({
                "op": "delete",
                "path": path,
                "recursive": recursive,
            }),
            Self::Restore { path } => serde_json::json!({
                "op": "restore",
                "path": path,
            }),
        }
        .to_string()
    }
}

/// One persisted operation in a staging session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct StagedOpRecord {
    /// Stable globally unique operation id.
    pub op_id: Uuid,
    /// Owning session id.
    pub session_id: Uuid,
    /// Zero-based order within the session.
    pub ordinal: u64,
    /// Restricted operation payload.
    pub operation: StagedOp,
    /// Redundant external content key.
    #[builder(default, setter(strip_option))]
    pub content_key: Option<String>,
    /// Stable payload fingerprint used for idempotent append.
    pub request_fingerprint: String,
    /// Database creation time.
    pub created_at: DateTime<Utc>,
}

impl StagedOpRecord {
    /// Validate redundant columns against the canonical operation payload.
    pub fn validate(&self) -> Result<(), FsError> {
        self.operation.validate()?;
        if self.request_fingerprint != self.operation.request_fingerprint() {
            return Err(FsError::new(
                ErrorCode::Internal,
                "staged operation fingerprint does not match its payload",
            ));
        }
        if self.content_key.as_deref() != self.operation.content_key() {
            return Err(FsError::new(
                ErrorCode::Internal,
                "staged operation content_key does not match its payload",
            ));
        }
        Ok(())
    }
}

/// Result of applying one staged operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StagedOpResult {
    /// Source staged operation id.
    pub op_id: Uuid,
    /// Source ordinal.
    pub ordinal: u64,
    /// Created or modified node, if any.
    pub node_id: Option<Uuid>,
    /// Created revision, if any.
    pub revision_id: Option<Uuid>,
    /// Number of affected nodes (notably recursive delete).
    pub affected_nodes: u64,
}

impl StagedOpResult {
    /// Construct a per-operation commit result.
    #[must_use]
    pub fn new(
        op_id: Uuid,
        ordinal: u64,
        node_id: Option<Uuid>,
        revision_id: Option<Uuid>,
        affected_nodes: u64,
    ) -> Self {
        Self {
            op_id,
            ordinal,
            node_id,
            revision_id,
            affected_nodes,
        }
    }
}

/// Stable, replayable result of an atomic staging commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StagedCommit {
    /// Committed session id.
    pub session_id: Uuid,
    /// Per-operation results in ordinal order.
    pub operations: Vec<StagedOpResult>,
    /// Database commit timestamp.
    pub committed_at: DateTime<Utc>,
}

impl StagedCommit {
    /// Construct a stable staging commit result.
    #[must_use]
    pub fn new(
        session_id: Uuid,
        operations: Vec<StagedOpResult>,
        committed_at: DateTime<Utc>,
    ) -> Self {
        Self {
            session_id,
            operations,
            committed_at,
        }
    }
}

/// Persisted staging-session snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct StagingSessionInfo {
    /// Session id.
    pub id: Uuid,
    /// Workspace whose tree will be mutated at commit.
    pub workspace_id: Uuid,
    /// Current state.
    pub status: StagingStatus,
    /// Session creator.
    #[builder(default, setter(strip_option))]
    pub actor: Option<Actor>,
    /// Caller-supplied idempotency key.
    #[builder(default, setter(strip_option))]
    pub idempotency_key: Option<String>,
    /// Fingerprint for begin-session idempotency.
    pub request_fingerprint: String,
    /// Commit deadline.
    pub expires_at: DateTime<Utc>,
    /// Stable result for committed-session replay.
    #[builder(default, setter(strip_option))]
    pub result: Option<StagedCommit>,
    /// Database creation time.
    pub created_at: DateTime<Utc>,
    /// Terminal transition time.
    #[builder(default, setter(strip_option))]
    pub finalized_at: Option<DateTime<Utc>>,
}

impl StagingSessionInfo {
    /// Validate the state-dependent result and timestamp fields.
    pub fn validate(&self) -> Result<(), FsError> {
        if self.expires_at <= self.created_at {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "staging expiry must be later than creation time",
            ));
        }
        if self.request_fingerprint.is_empty() {
            return Err(FsError::new(
                ErrorCode::Internal,
                "staging request fingerprint must not be empty",
            ));
        }
        let state_fields_are_valid = match self.status {
            StagingStatus::Open => self.result.is_none() && self.finalized_at.is_none(),
            StagingStatus::Committed => self.result.is_some() && self.finalized_at.is_some(),
            StagingStatus::Aborted => self.result.is_none() && self.finalized_at.is_some(),
        };
        if !state_fields_are_valid {
            return Err(FsError::new(
                ErrorCode::Internal,
                "staging result/finalized_at fields do not match session status",
            ));
        }
        if self
            .result
            .as_ref()
            .is_some_and(|result| result.session_id != self.id)
        {
            return Err(FsError::new(
                ErrorCode::Internal,
                "staging result belongs to a different session",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn terminal_staging_states_are_immutable() {
        assert!(
            StagingStatus::Open
                .ensure_transition(StagingStatus::Committed)
                .is_ok()
        );
        assert!(
            StagingStatus::Committed
                .ensure_transition(StagingStatus::Committed)
                .is_ok()
        );
        assert!(
            StagingStatus::Committed
                .ensure_transition(StagingStatus::Aborted)
                .is_err()
        );
    }

    #[test]
    fn all_staged_variants_roundtrip_as_tagged_json() {
        let from = WorkspacePath::new("/from").expect("valid source");
        let to = WorkspacePath::new("/to").expect("valid destination");
        let variants = [
            StagedOp::Write {
                path: from.clone(),
                revision: NewRevision::inline_text("body", "text/plain"),
            },
            StagedOp::Mkdir {
                path: from.clone(),
                parents: true,
            },
            StagedOp::Move {
                source: from.clone(),
                destination: to,
            },
            StagedOp::Delete {
                path: from.clone(),
                recursive: true,
            },
            StagedOp::Restore { path: from },
        ];
        for operation in variants {
            operation.validate().expect("valid staged operation");
            let json = serde_json::to_string(&operation).expect("serialize staged operation");
            let decoded: StagedOp =
                serde_json::from_str(&json).expect("deserialize staged operation");
            assert_eq!(decoded, operation);
            assert_eq!(
                decoded.request_fingerprint(),
                operation.request_fingerprint()
            );
        }
    }

    proptest! {
        #[test]
        fn staged_write_json_roundtrips_for_arbitrary_safe_text(
            segment in "[a-z][a-z0-9_]{0,31}",
            text in "[ -~]{0,256}",
        ) {
            let raw_path = format!("/{segment}");
            let path = WorkspacePath::new(&raw_path)
                .expect("generated path is valid");
            let operation = StagedOp::Write {
                path,
                revision: NewRevision::inline_text(text, "text/plain"),
            };
            let json = serde_json::to_string(&operation).expect("serialize");
            let decoded: StagedOp = serde_json::from_str(&json).expect("deserialize");
            prop_assert_eq!(decoded, operation);
        }
    }
}
