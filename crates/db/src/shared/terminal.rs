use holtfs_core::{ErrorCode, FsError, StagingStatus, UploadStatus};

/// Whether a terminal staging/upload transition should mutate the row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TerminalAction {
    /// Already in the aborted terminal state — treat as success without writing.
    NoOp,
    /// Persist the abort/expiry transition.
    Apply,
}

/// Decide whether aborting a staging session should update the row.
pub(crate) fn staging_abort_action(status: StagingStatus) -> Result<TerminalAction, FsError> {
    match status {
        StagingStatus::Aborted => Ok(TerminalAction::NoOp),
        StagingStatus::Committed => Err(FsError::new(
            ErrorCode::Conflict,
            "a committed staging session cannot be aborted",
        )),
        StagingStatus::Open => Ok(TerminalAction::Apply),
    }
}

/// Decide whether expiring a staging session should update the row.
pub(crate) fn staging_expire_action(
    status: StagingStatus,
    expires_at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<TerminalAction, FsError> {
    match status {
        StagingStatus::Aborted => Ok(TerminalAction::NoOp),
        StagingStatus::Committed => Err(FsError::new(
            ErrorCode::Conflict,
            "a committed staging session cannot expire",
        )),
        StagingStatus::Open if expires_at > now => Err(FsError::new(
            ErrorCode::Conflict,
            "staging session has not reached its expiry deadline",
        )),
        StagingStatus::Open => Ok(TerminalAction::Apply),
    }
}

/// Decide whether aborting an upload request should update the row.
pub(crate) fn upload_abort_action(status: UploadStatus) -> Result<TerminalAction, FsError> {
    match status {
        UploadStatus::Aborted => Ok(TerminalAction::NoOp),
        UploadStatus::Committed => Err(FsError::new(
            ErrorCode::Conflict,
            "a committed upload request cannot be aborted",
        )),
        UploadStatus::Pending => Ok(TerminalAction::Apply),
    }
}

/// Decide whether expiring an upload request should update the row.
pub(crate) fn upload_expire_action(
    status: UploadStatus,
    expires_at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<TerminalAction, FsError> {
    match status {
        UploadStatus::Aborted => Ok(TerminalAction::NoOp),
        UploadStatus::Committed => Err(FsError::new(
            ErrorCode::Conflict,
            "a committed upload request cannot expire",
        )),
        UploadStatus::Pending if expires_at > now => Err(FsError::new(
            ErrorCode::Conflict,
            "upload request has not reached its expiry deadline",
        )),
        UploadStatus::Pending => Ok(TerminalAction::Apply),
    }
}
