//! Shared state-machine operation application for both SQL dialects.
//!
//! The dialect adapters own locking and terminal-state persistence. This module only translates
//! one validated staged operation into the existing P1 semantic write methods while reusing the
//! adapter's outer transaction through `OpCtx.tx`.

use std::{any::Any, time::Duration};

use holtfs_core::{
    Actor, ContentWriteResult, DbAdapter, DbReadCtx, ErrorCode, FsError, NewRevision, Node,
    NodeKind, OpCtx, OpKind, RevisionChain, RevisionContent, StagedOp, StagedOpRecord,
    StagedOpResult, UploadRequest, WorkspacePath,
};
use uuid::Uuid;

pub(crate) fn staging_window(
    workspace_id: Uuid,
    ttl: Duration,
) -> Result<
    (
        chrono::DateTime<chrono::Utc>,
        chrono::DateTime<chrono::Utc>,
        String,
    ),
    FsError,
> {
    if ttl.is_zero() {
        return Err(
            FsError::new(ErrorCode::InvalidInput, "staging TTL must be non-zero")
                .with_constraint("staging_ttl"),
        );
    }
    let delta = chrono::TimeDelta::from_std(ttl).map_err(|_| {
        FsError::new(
            ErrorCode::InvalidInput,
            "staging TTL exceeds the supported timestamp range",
        )
        .with_constraint("staging_ttl")
    })?;
    let created_at = chrono::Utc::now();
    let expires_at = created_at.checked_add_signed(delta).ok_or_else(|| {
        FsError::new(
            ErrorCode::InvalidInput,
            "staging TTL overflows the supported timestamp range",
        )
        .with_constraint("staging_ttl")
    })?;
    let request_fingerprint = serde_json::json!({
        "ttl_nanos": ttl.subsec_nanos(),
        "ttl_secs": ttl.as_secs(),
        "workspace": workspace_id,
    })
    .to_string();
    Ok((created_at, expires_at, request_fingerprint))
}

pub(crate) fn same_database_timestamp(
    left: chrono::DateTime<chrono::Utc>,
    right: chrono::DateTime<chrono::Utc>,
) -> bool {
    left.timestamp_micros() == right.timestamp_micros()
}

pub(crate) fn validate_upload_revision(
    request: &UploadRequest,
    revision: &NewRevision,
) -> Result<(), FsError> {
    revision.validate_committed()?;
    if revision.operation != OpKind::Write {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "an uploaded revision operation must be write",
        ));
    }
    if revision.base_revision_id != request.base_revision_id {
        return Err(FsError::conflict(
            request.path.as_str(),
            "upload base_revision_id differs from the pending request",
        ));
    }
    if revision.content_hash != request.expected_hash
        || revision.size_bytes.cast_unsigned() != request.expected_size
        || revision.mime_type != request.mime_type
    {
        return Err(FsError::new(
            ErrorCode::Conflict,
            "verified upload metadata differs from the pending request",
        )
        .with_path(request.path.as_str())
        .with_hint("verify the staging object hash, size, and MIME type before finalizing"));
    }
    let expected_key = format!("content/{}", request.expected_hash);
    if !matches!(
        &revision.content,
        RevisionContent::External { content_key } if content_key == &expected_key
    ) {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "uploaded revision must reference its canonical managed content key",
        ));
    }
    Ok(())
}

fn internal_ctx<'a>(actor: &Actor, key: String, tx: &'a mut (dyn Any + Send)) -> OpCtx<'a> {
    OpCtx::in_host_tx(actor.clone(), tx).with_idempotency_key(key)
}

fn limited_internal_ctx<'a>(
    actor: &Actor,
    key: String,
    max_nodes_per_workspace: Option<std::num::NonZeroU64>,
    tx: &'a mut (dyn Any + Send),
) -> OpCtx<'a> {
    let context = internal_ctx(actor, key, tx);
    match max_nodes_per_workspace {
        Some(limit) => context.with_max_nodes_per_workspace(limit),
        None => context,
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ApplyPolicy<'a> {
    actor: &'a Actor,
    max_nodes_per_workspace: Option<std::num::NonZeroU64>,
}

impl<'a> ApplyPolicy<'a> {
    pub(crate) const fn new(
        actor: &'a Actor,
        max_nodes_per_workspace: Option<std::num::NonZeroU64>,
    ) -> Self {
        Self {
            actor,
            max_nodes_per_workspace,
        }
    }
}

async fn resolve_optional(
    db: &dyn DbAdapter,
    workspace_id: Uuid,
    path: &WorkspacePath,
    tx: &mut (dyn Any + Send),
) -> Result<Option<Node>, FsError> {
    match db
        .resolve_path(workspace_id, path, DbReadCtx::in_host_tx(tx))
        .await
    {
        Ok(node) => Ok(Some(node)),
        Err(error) if error.code == ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

async fn resolve_parent(
    db: &dyn DbAdapter,
    workspace_id: Uuid,
    path: &WorkspacePath,
    tx: &mut (dyn Any + Send),
) -> Result<Option<Node>, FsError> {
    let parent_path = path.parent().unwrap_or_else(WorkspacePath::root);
    if parent_path.is_root() {
        return Ok(None);
    }
    let parent = db
        .resolve_path(workspace_id, &parent_path, DbReadCtx::in_host_tx(tx))
        .await?;
    if parent.kind != NodeKind::Directory {
        return Err(FsError::new(
            ErrorCode::WrongKind,
            format!("parent {parent_path} is not a directory"),
        )
        .with_path(parent_path.as_str()));
    }
    Ok(Some(parent))
}

/// 一次 staged/upload 写入的应用结果（0022 Phase 3 / D-impl-5）。
///
/// `revision_id` 在 full 档是真实 revision；current_only 档为 `None`（无 revision
/// 身份，schema/0005 §3.3）。`node` 是写入完成后的节点快照：current_only 的回执
/// 必须来自它（禁止从当前行重新组装）。
#[derive(Clone, Debug)]
pub(crate) struct AppliedWrite {
    pub(crate) node: Node,
    pub(crate) revision_id: Option<Uuid>,
}

pub(crate) async fn apply_write(
    db: &dyn DbAdapter,
    workspace_id: Uuid,
    policy: &ApplyPolicy<'_>,
    path: &WorkspacePath,
    revision: NewRevision,
    internal_key: String,
    tx: &mut (dyn Any + Send),
) -> Result<AppliedWrite, FsError> {
    revision.validate_committed()?;
    if revision.operation != OpKind::Write {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "a staged or uploaded revision operation must be write",
        ));
    }
    if let Some(node) = resolve_optional(db, workspace_id, path, tx).await? {
        let committed = db
            .write_content(
                node.id,
                revision,
                limited_internal_ctx(
                    policy.actor,
                    internal_key,
                    policy.max_nodes_per_workspace,
                    tx,
                ),
            )
            .await?;
        // 两态解包（0022 D-impl-5）：full 档携带真实 revision；current_only 档是
        // 首次写入完成后的节点快照。
        return match committed {
            ContentWriteResult::Versioned(committed) => {
                let revision_id = committed.id;
                let mut node = node;
                node.current_revision_id = Some(revision_id);
                Ok(AppliedWrite {
                    node,
                    revision_id: Some(revision_id),
                })
            }
            ContentWriteResult::Unversioned(node) => Ok(AppliedWrite {
                node,
                revision_id: None,
            }),
        };
    }

    if revision.base_revision_id.is_some() {
        return Err(FsError::conflict(
            path.as_str(),
            "a base_revision_id was supplied but the target file does not exist",
        ));
    }
    let parent = resolve_parent(db, workspace_id, path, tx).await?;
    let name = path.name().ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "validated non-root write path has no name",
        )
    })?;
    let node = db
        .create_node(
            workspace_id,
            parent.map(|node| node.id),
            name,
            NodeKind::File,
            Some(revision),
            limited_internal_ctx(
                policy.actor,
                internal_key,
                policy.max_nodes_per_workspace,
                tx,
            ),
        )
        .await?;
    let revision_id = node.current_revision_id;
    // full 档不变量：新建文件必有当前 revision（current_only 恒 None）。
    if db.revision_chain() == RevisionChain::Full && revision_id.is_none() {
        return Err(FsError::new(
            ErrorCode::Internal,
            "new staged file is missing its current revision",
        ));
    }
    Ok(AppliedWrite { node, revision_id })
}

async fn apply_mkdir(
    db: &dyn DbAdapter,
    workspace_id: Uuid,
    policy: &ApplyPolicy<'_>,
    path: &WorkspacePath,
    parents: bool,
    internal_key: &str,
    tx: &mut (dyn Any + Send),
) -> Result<(Uuid, u64), FsError> {
    if !parents {
        let parent = resolve_parent(db, workspace_id, path, tx).await?;
        let name = path.name().ok_or_else(|| {
            FsError::new(
                ErrorCode::Internal,
                "validated non-root directory path has no name",
            )
        })?;
        let node = db
            .create_node(
                workspace_id,
                parent.map(|node| node.id),
                name,
                NodeKind::Directory,
                None,
                limited_internal_ctx(
                    policy.actor,
                    internal_key.to_string(),
                    policy.max_nodes_per_workspace,
                    tx,
                ),
            )
            .await?;
        return Ok((node.id, 1));
    }

    let mut current_parent = None;
    let mut current_path = WorkspacePath::root();
    let mut final_node = None;
    let mut created = 0_u64;
    for segment in path.segments() {
        current_path = current_path.join(segment)?;
        let node = if let Some(node) = resolve_optional(db, workspace_id, &current_path, tx).await?
        {
            if node.kind != NodeKind::Directory {
                return Err(FsError::new(
                    ErrorCode::WrongKind,
                    format!("{current_path} exists and is not a directory"),
                )
                .with_path(current_path.as_str()));
            }
            node
        } else {
            let key = format!("{internal_key}:{}", current_path.as_str());
            let node = db
                .create_node(
                    workspace_id,
                    current_parent,
                    segment,
                    NodeKind::Directory,
                    None,
                    limited_internal_ctx(policy.actor, key, policy.max_nodes_per_workspace, tx),
                )
                .await?;
            created = created.checked_add(1).ok_or_else(|| {
                FsError::new(ErrorCode::Internal, "staged mkdir affected count overflow")
            })?;
            node
        };
        current_parent = Some(node.id);
        final_node = Some(node);
    }
    let final_node = final_node.ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "validated staged mkdir has no path segments",
        )
    })?;
    Ok((final_node.id, created))
}

async fn apply_move(
    db: &dyn DbAdapter,
    workspace_id: Uuid,
    actor: &Actor,
    record: &StagedOpRecord,
    source: &WorkspacePath,
    destination: &WorkspacePath,
    tx: &mut (dyn Any + Send),
) -> Result<StagedOpResult, FsError> {
    let source_node = db
        .resolve_path(workspace_id, source, DbReadCtx::in_host_tx(&mut *tx))
        .await?;
    let parent = resolve_parent(db, workspace_id, destination, tx).await?;
    let name = destination.name().ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "validated staged move destination has no name",
        )
    })?;
    let node = db
        .move_node(
            source_node.id,
            parent.map(|node| node.id),
            name,
            internal_ctx(
                actor,
                format!("staging:{}:{}", record.session_id, record.op_id),
                tx,
            ),
        )
        .await?;
    Ok(StagedOpResult::new(
        record.op_id,
        record.ordinal,
        Some(node.id),
        None,
        1,
    ))
}

async fn apply_delete(
    db: &dyn DbAdapter,
    workspace_id: Uuid,
    actor: &Actor,
    record: &StagedOpRecord,
    path: &WorkspacePath,
    recursive: bool,
    tx: &mut (dyn Any + Send),
) -> Result<StagedOpResult, FsError> {
    let node = db
        .resolve_path(workspace_id, path, DbReadCtx::in_host_tx(&mut *tx))
        .await?;
    let affected = db
        .soft_delete(
            node.id,
            recursive,
            internal_ctx(
                actor,
                format!("staging:{}:{}", record.session_id, record.op_id),
                tx,
            ),
        )
        .await?;
    Ok(StagedOpResult::new(
        record.op_id,
        record.ordinal,
        Some(node.id),
        None,
        affected,
    ))
}

async fn apply_restore(
    db: &dyn DbAdapter,
    workspace_id: Uuid,
    actor: &Actor,
    record: &StagedOpRecord,
    path: &WorkspacePath,
    tx: &mut (dyn Any + Send),
) -> Result<StagedOpResult, FsError> {
    let node = db
        .resolve_path_any(workspace_id, path, DbReadCtx::in_host_tx(&mut *tx))
        .await?;
    if !node.is_deleted() {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("{path} is not deleted; nothing to restore"),
        )
        .with_path(path.as_str()));
    }
    db.restore(
        node.id,
        internal_ctx(
            actor,
            format!("staging:{}:{}", record.session_id, record.op_id),
            tx,
        ),
    )
    .await?;
    Ok(StagedOpResult::new(
        record.op_id,
        record.ordinal,
        Some(node.id),
        None,
        1,
    ))
}

pub(crate) async fn apply_staged_operation(
    db: &dyn DbAdapter,
    workspace_id: Uuid,
    actor: &Actor,
    record: &StagedOpRecord,
    max_nodes_per_workspace: Option<std::num::NonZeroU64>,
    tx: &mut (dyn Any + Send),
) -> Result<StagedOpResult, FsError> {
    record.validate()?;
    let internal_key = format!("staging:{}:{}", record.session_id, record.op_id);
    let policy = ApplyPolicy::new(actor, max_nodes_per_workspace);
    match &record.operation {
        StagedOp::Write { path, revision } => {
            let applied = apply_write(
                db,
                workspace_id,
                &policy,
                path,
                revision.clone(),
                internal_key,
                tx,
            )
            .await?;
            // current_only 档的 write 项 revision 为 None（schema/0005 §3.3）。
            Ok(StagedOpResult::new(
                record.op_id,
                record.ordinal,
                Some(applied.node.id),
                applied.revision_id,
                1,
            ))
        }
        StagedOp::Mkdir { path, parents } => {
            let (node_id, affected) =
                apply_mkdir(db, workspace_id, &policy, path, *parents, &internal_key, tx).await?;
            Ok(StagedOpResult::new(
                record.op_id,
                record.ordinal,
                Some(node_id),
                None,
                affected,
            ))
        }
        StagedOp::Move {
            source,
            destination,
        } => apply_move(db, workspace_id, actor, record, source, destination, tx).await,
        StagedOp::Delete { path, recursive } => {
            apply_delete(db, workspace_id, actor, record, path, *recursive, tx).await
        }
        StagedOp::Restore { path } => {
            apply_restore(db, workspace_id, actor, record, path, tx).await
        }
        _ => Err(FsError::new(
            ErrorCode::Unsupported,
            "this database adapter does not support the staged operation variant",
        )),
    }
}
