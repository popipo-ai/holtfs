use holtfs_core::{ErrorCode, FsError, NewRevision, NodeKind, OpKind};

/// Validate the kind/revision pairing for `create_node` before opening a write tx.
pub(crate) fn validate_create_node(
    kind: NodeKind,
    rev: Option<&NewRevision>,
) -> Result<(), FsError> {
    match (kind, rev) {
        (NodeKind::Directory, None) => Ok(()),
        (NodeKind::File, Some(revision)) => {
            revision.validate_committed()?;
            if revision.operation != OpKind::Write {
                return Err(FsError::new(
                    ErrorCode::InvalidInput,
                    "a file's initial revision operation must be write",
                ));
            }
            if revision.base_revision_id.is_some() {
                return Err(FsError::new(
                    ErrorCode::InvalidInput,
                    "a file's initial revision must not declare base_revision_id",
                ));
            }
            Ok(())
        }
        (NodeKind::Directory, Some(_)) => Err(FsError::new(
            ErrorCode::WrongKind,
            "directories cannot have revisions",
        )),
        (NodeKind::File, None) => Err(FsError::new(
            ErrorCode::InvalidInput,
            "files require an initial committed revision",
        )),
    }
}

/// Reject upload tickets whose expiry is already in the past.
pub(crate) fn ensure_upload_expiry_in_future(
    expires_at: chrono::DateTime<chrono::Utc>,
) -> Result<(), FsError> {
    if expires_at <= chrono::Utc::now() {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "upload expiry must be in the future",
        ));
    }
    Ok(())
}

/// current_only 档位的结构化 `unsupported`（D-impl-1 兜底与 base/undo 类拒绝）。
///
/// hint 指名「无 revision 链」并指向 `capabilities()`（0019 §4 的错误语义约定）。
pub(crate) fn current_only_unsupported(what: &str) -> FsError {
    FsError::new(
        ErrorCode::Unsupported,
        format!("{what} is not available: this workspace has no revision chain"),
    )
    .with_hint(
        "the layout's revision_chain is current_only; check capabilities() and use \
         current-content operations (write without base_revision_id) instead",
    )
}
