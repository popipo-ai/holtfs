//! L0 op 原语：组合 `DbAdapter` + `StorageAdapter` 的编排逻辑。
//!
//! 职责：
//! - **inline/external 分流**：文本且 ≤ inline_threshold 走 inline（grep 可下推）；
//!   其余走对象存储。
//! - **hash 先行写一致性**（评审修订）：先算 sha256，字节写内容寻址终态 key
//!   （`content/<sha256>`，对象级原子 put），再在单 DB 事务提交 revision + op log。 DB
//!   提交失败的孤儿对象由 P2 sweeper 回收；不存在「committed revision 指向 被移走的暂态
//!   key」的窗口。
//! - 审计：每次写经 op log（actor/幂等键/from-to revision）。

use std::num::NonZeroU64;

use bytes::Bytes;
use futures::StreamExt as _;
use uuid::Uuid;

use super::fs::{FileContent, NodeStat, WriteOpts};
use crate::{
    capabilities::RevisionChain,
    error::{ErrorCode, FsError},
    path::WorkspacePath,
    ports::{ByteStream, DbAdapter, StorageAdapter},
    types::{
        Actor, ContentDigest, ContentOwnership, ContentWriteResult, CurrentContent, DbReadCtx,
        GrepHit, NewRevision, Node, NodeEntry, NodeKind, ObjectLease, ObjectLocator, OpCtx,
        OpEntry, OpFilter, Revision, RevisionContent, RevisionStatus, SemanticFingerprint,
    },
};

pub(crate) const DEFAULT_OBJECT_LEASE_TTL: std::time::Duration = std::time::Duration::from_mins(5);

/// sha256 hex（内容寻址 key 的来源）。
fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    h.update(data);
    h.finalize().iter().fold(String::new(), |mut acc, b| {
        use std::fmt::Write as _;
        let _ = write!(acc, "{b:02x}");
        acc
    })
}

/// Consume a byte stream while calculating SHA-256 and enforcing an allocation-independent
/// file-size limit. The function stops polling as soon as the next chunk would exceed the limit.
pub async fn digest_stream(
    mut stream: ByteStream,
    max_file_size: NonZeroU64,
) -> Result<ContentDigest, FsError> {
    use sha2::Digest as _;

    let mut hasher = sha2::Sha256::new();
    let mut size_bytes = 0_u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let chunk_size = u64::try_from(chunk.len()).map_err(|_| {
            FsError::new(
                ErrorCode::QuotaExceeded,
                "stream chunk size exceeds the supported u64 range",
            )
            .with_constraint("max_file_size")
        })?;
        let next_size = size_bytes.checked_add(chunk_size).ok_or_else(|| {
            FsError::new(
                ErrorCode::QuotaExceeded,
                "stream size exceeds the supported u64 range",
            )
            .with_constraint("max_file_size")
        })?;
        if next_size > max_file_size.get() {
            return Err(FsError::new(
                ErrorCode::QuotaExceeded,
                format!(
                    "stream exceeds the {}-byte max_file_size limit",
                    max_file_size.get()
                ),
            )
            .with_constraint("max_file_size"));
        }
        hasher.update(&chunk);
        size_bytes = next_size;
    }
    let sha256 = hasher
        .finalize()
        .iter()
        .fold(String::new(), |mut out, byte| {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
            out
        });
    Ok(ContentDigest::new(sha256, size_bytes))
}

pub(crate) enum WriteTarget {
    Existing(Node),
    New { parent: Option<Uuid>, name: String },
}

pub(crate) async fn resolve_write_target(
    db: &dyn DbAdapter,
    ws: Uuid,
    path: &WorkspacePath,
    ctx: &mut OpCtx<'_>,
) -> Result<WriteTarget, FsError> {
    match db.resolve_path(ws, path, read_ctx_for(ctx)).await {
        Ok(node) => {
            if node.kind != NodeKind::File {
                return Err(
                    FsError::new(ErrorCode::IsDirectory, format!("{path} is a directory"))
                        .with_path(path.as_str()),
                );
            }
            Ok(WriteTarget::Existing(node))
        }
        Err(error) if error.code == ErrorCode::NotFound => {
            let parent_path = path.parent().unwrap_or_else(WorkspacePath::root);
            let parent_node = if parent_path.is_root() {
                None
            } else {
                Some(db.resolve_path(ws, &parent_path, read_ctx_for(ctx)).await?)
            };
            if parent_node
                .as_ref()
                .is_some_and(|parent| parent.kind != NodeKind::Directory)
            {
                return Err(FsError::new(
                    ErrorCode::WrongKind,
                    format!("parent {parent_path} is not a directory"),
                )
                .with_path(parent_path.as_str()));
            }
            let name = path.name().ok_or_else(|| {
                FsError::new(ErrorCode::Internal, "validated non-root path has no name")
            })?;
            Ok(WriteTarget::New {
                parent: parent_node.map(|node| node.id),
                name: name.to_string(),
            })
        }
        Err(error) => Err(error),
    }
}

/// Build a validated committed revision without performing storage or database I/O.
///
/// Keeping content classification in one helper makes direct writes and staged writes share the
/// exact same inline/external, digest, MIME, and size semantics.
pub(crate) fn prepare_write_revision(
    path: &WorkspacePath,
    content: &Bytes,
    opts: &WriteOpts,
    inline_threshold: u64,
    max_file_size: NonZeroU64,
) -> Result<NewRevision, FsError> {
    if path.is_root() {
        return Err(FsError::new(
            ErrorCode::InvalidPath,
            "the workspace root cannot be written as a file",
        )
        .with_path(path.as_str()));
    }
    let content_size = u64::try_from(content.len()).map_err(|_| {
        FsError::new(
            ErrorCode::QuotaExceeded,
            "content size exceeds the u64 range",
        )
        .with_constraint("max_file_size")
    })?;
    if content_size > max_file_size.get() {
        return Err(FsError::new(
            ErrorCode::QuotaExceeded,
            format!(
                "content size {content_size} exceeds the {}-byte max_file_size limit",
                max_file_size.get()
            ),
        )
        .with_path(path.as_str())
        .with_constraint("max_file_size"));
    }
    let size = i64::try_from(content_size).map_err(|_| {
        FsError::new(
            ErrorCode::QuotaExceeded,
            "content size exceeds the supported database range",
        )
        .with_constraint("max_file_size")
    })?;
    let hash = sha256_hex(content);
    let mime = opts.mime_type.clone().unwrap_or_else(|| guess_mime(path));
    let is_text =
        mime.starts_with("text/") || mime == "application/json" || mime == "application/xml";
    let revision_content = if is_text && content_size <= inline_threshold {
        RevisionContent::Inline {
            text: String::from_utf8(content.to_vec()).map_err(|_| {
                FsError::new(
                    ErrorCode::InvalidInput,
                    format!("{path} is not valid UTF-8"),
                )
            })?,
        }
    } else {
        RevisionContent::External {
            content_key: format!("content/{hash}"),
        }
    };
    let revision = NewRevision::new(
        opts.base_revision_id,
        revision_content,
        hash,
        size,
        mime,
        RevisionStatus::Committed,
    );
    revision.validate_committed()?;
    Ok(revision)
}

/// Persist a prepared revision at a previously resolved file target.
pub(crate) async fn apply_write_target(
    db: &dyn DbAdapter,
    ws: Uuid,
    target: WriteTarget,
    mut revision: NewRevision,
    ctx: OpCtx<'_>,
) -> Result<Node, FsError> {
    match target {
        WriteTarget::Existing(mut node) => {
            let committed = db.write_content(node.id, revision, ctx).await?;
            // 两态解包（0022 D-impl-5）：full 档携带真实 revision；current_only 档是
            // 首次覆写完成后的节点快照（current_revision_id 恒 None）。
            match committed {
                ContentWriteResult::Versioned(committed) => {
                    node.current_revision_id = Some(committed.id);
                    Ok(node)
                }
                ContentWriteResult::Unversioned(snapshot) => Ok(snapshot),
            }
        }
        WriteTarget::New { parent, name } => {
            revision.base_revision_id = None;
            db.create_node(ws, parent, &name, NodeKind::File, Some(revision), ctx)
                .await
        }
    }
}

/// full 编排路径上的防御：两态 port 的 `Unversioned` 分支在档位分流落地前不可达。
pub(crate) fn unexpected_unversioned(operation: &'static str) -> FsError {
    FsError::new(
        ErrorCode::Internal,
        format!("{operation} returned an unversioned result on a full revision chain"),
    )
}

/// Give an L1 file write one identity even when the first call creates a node and a replay sees an
/// existing node and dispatches to `write_content`.
pub(crate) fn configure_file_write_idempotency(
    ctx: &mut OpCtx<'_>,
    ws: Uuid,
    path: &WorkspacePath,
    revision: &NewRevision,
) {
    if ctx.idempotency_key.is_some() && ctx.semantic_fingerprint.is_none() {
        ctx.semantic_fingerprint = Some(crate::types::SemanticFingerprint::new(
            serde_json::json!({
                "operation": "write_at_path",
                "path": path,
                "revision": revision.request_fingerprint(),
                "workspace": ws,
            })
            .to_string(),
        ));
    }
}

/// 从节点读当前 revision 的内容（inline 直给；external 经 storage 取字节）。
pub async fn read_content(
    db: &dyn DbAdapter,
    storage: &dyn StorageAdapter,
    node: &Node,
    read_ctx: DbReadCtx<'_>,
) -> Result<FileContent, FsError> {
    if node.kind != NodeKind::File {
        return Err(FsError::new(
            ErrorCode::IsDirectory,
            format!("{} is a directory", node.name),
        ));
    }
    let current = db.read_current(node.id, read_ctx).await?;
    // 两态（0019 §3.2）：full 档是真实 revision；current_only 档是当前内容快照。
    // ownership 随每次读取返回，locator 重建无需新增查询（0015 §2.1）。
    match &current {
        CurrentContent::Versioned(rev) => {
            read_stored_content(
                storage,
                &rev.content,
                rev.size_bytes,
                &rev.mime_type,
                rev.content_ownership,
                Some(node.id),
            )
            .await
        }
        CurrentContent::Unversioned(snapshot) => {
            read_stored_content(
                storage,
                &snapshot.content,
                snapshot.size_bytes,
                &snapshot.mime_type,
                snapshot.content_ownership,
                Some(node.id),
            )
            .await
        }
    }
}

/// Materialize a stored content reference, whether inline text or an external object.
///
/// Shared by current-content reads and historical revision reads so both paths apply the same
/// managed/borrowed locator rule and the same size bound.
pub(crate) async fn read_stored_content(
    storage: &dyn StorageAdapter,
    content: &RevisionContent,
    size_bytes: i64,
    mime_type: &str,
    ownership: ContentOwnership,
    node_id: Option<Uuid>,
) -> Result<FileContent, FsError> {
    match content {
        RevisionContent::Inline { text } => Ok(FileContent {
            data: Bytes::copy_from_slice(text.as_bytes()),
            mime_type: mime_type.to_string(),
            inline: true,
        }),
        RevisionContent::External { content_key } => {
            let revision_size = u64::try_from(size_bytes).map_err(|_| {
                FsError::new(
                    ErrorCode::Internal,
                    match node_id {
                        Some(node_id) => format!("content of {node_id} has a negative size"),
                        None => "revision content has a negative size".to_string(),
                    },
                )
            })?;
            let max_bytes = NonZeroU64::new(revision_size.max(1)).ok_or_else(|| {
                FsError::new(
                    ErrorCode::Internal,
                    "failed to construct a non-zero revision read limit",
                )
            })?;
            let locator = ObjectLocator::for_revision_content(content_key, ownership)?;
            let data = storage.get(&locator, None, max_bytes).await?;
            Ok(FileContent {
                data,
                mime_type: mime_type.to_string(),
                inline: false,
            })
        }
    }
}

/// 读 external 文件的 presigned URL。
pub async fn read_url(
    db: &dyn DbAdapter,
    storage: &dyn StorageAdapter,
    node: &Node,
    ttl: std::time::Duration,
    read_ctx: DbReadCtx<'_>,
) -> Result<String, FsError> {
    if node.kind != NodeKind::File {
        return Err(FsError::new(
            ErrorCode::IsDirectory,
            format!("{} is a directory", node.name),
        ));
    }
    // 两态（0019 §3.2）：external 内容引用取当前态（revision 或内容快照）——
    // 两态都携带 content_ownership，locator 重建无需新增查询（0015 §2.1）。
    let current = db.read_current(node.id, read_ctx).await?;
    let (content, ownership) = match &current {
        CurrentContent::Versioned(rev) => (&rev.content, rev.content_ownership),
        CurrentContent::Unversioned(snapshot) => (&snapshot.content, snapshot.content_ownership),
    };
    match content {
        RevisionContent::Inline { .. } => Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("{} is inline; use `read` instead of `read_url`", node.name),
        )
        .with_hint("inline content lives in the DB; call `read`")),
        RevisionContent::External { content_key } => {
            if !storage.capabilities().presign_get {
                return Err(FsError::unsupported(
                    "read_url (presign GET)",
                    "current storage backend",
                ));
            }
            let locator = ObjectLocator::for_revision_content(content_key, ownership)?;
            storage.presign_get(&locator, ttl).await
        }
    }
}

/// 整体覆写/新建（单 op 原子）。
///
/// inline/external 分流 + hash 先行 + 单事务 DB 提交。`host_tx` 为 Some 时
/// 加入宿主事务（ScopedFs 路径）。
#[allow(clippy::too_many_arguments)]
pub async fn write(
    db: &dyn DbAdapter,
    storage: &dyn StorageAdapter,
    ws: Uuid,
    actor: &Actor,
    path: &WorkspacePath,
    content: Bytes,
    opts: WriteOpts,
    inline_threshold: u64,
    max_file_size: NonZeroU64,
    host_tx: Option<OpCtx<'_>>,
) -> Result<Node, FsError> {
    let joins_host_transaction = host_tx.as_ref().is_some_and(|context| context.tx.is_some());
    let mut ctx = host_tx.unwrap_or_else(|| {
        let mut c = OpCtx::autonomous(actor.clone());
        if let Some(k) = opts.idempotency_key.clone() {
            c = c.with_idempotency_key(k);
        }
        c
    });
    if ctx.idempotency_key.is_none() {
        ctx.idempotency_key.clone_from(&opts.idempotency_key);
    }

    let revision = prepare_write_revision(path, &content, &opts, inline_threshold, max_file_size)?;
    configure_file_write_idempotency(&mut ctx, ws, path, &revision);

    // D-impl-10：current_only 的有键请求在任何目标路径解析/对象写入之前预查首次
    // 回执——命中即返回首次快照（首次写入后路径被移动或软删除，不得阻止重放）。
    if db.revision_chain() == RevisionChain::CurrentOnly {
        // 字段级拆解让 key/fingerprint 的不可变借用与 tx 的可变借用不相交
        //（能借则不拷；ScopedFs 的 host-tx 预查须在同一连接上读）。
        let OpCtx {
            idempotency_key,
            semantic_fingerprint,
            tx,
            ..
        } = &mut ctx;
        let keyed = idempotency_key.as_deref().zip(
            semantic_fingerprint
                .as_ref()
                .map(SemanticFingerprint::as_str),
        );
        if let Some((key, fingerprint)) = keyed
            && let Some(node) = db
                .lookup_write_result(
                    ws,
                    key,
                    fingerprint,
                    DbReadCtx {
                        tx: tx.as_deref_mut(),
                    },
                )
                .await?
        {
            return Ok(node);
        }
    }

    // 先完成纯 DB 边界校验，避免目标路径本身非法时仍向外部存储写入孤儿对象。
    let target = resolve_write_target(db, ws, path, &mut ctx).await?;

    let lease_id = if let RevisionContent::External { content_key } = &revision.content {
        let lease_id = Uuid::new_v4();
        let created_at = chrono::Utc::now();
        let expires_at = object_lease_deadline(created_at)?;
        let lease = ObjectLease::new(lease_id, ws, content_key.clone(), expires_at, created_at);
        let lease_context = match ctx.tx.as_deref_mut() {
            Some(tx) => OpCtx::in_host_tx(actor.clone(), tx),
            None => OpCtx::autonomous(actor.clone()),
        };
        db.acquire_object_lease(lease, lease_context).await?;
        // hash 先行：先写终态 key（对象级原子、重复写幂等），再提交 DB。
        let locator = ObjectLocator::managed(content_key.clone())?;
        storage.put(&locator, content, &revision.mime_type).await?;
        Some(lease_id)
    } else {
        None
    };
    let result = apply_write_target(db, ws, target, revision, ctx).await;
    if result.is_ok() && !joins_host_transaction {
        if let Some(lease_id) = lease_id {
            if let Err(error) = db
                .release_object_lease(lease_id, OpCtx::autonomous(actor.clone()))
                .await
            {
                tracing::warn!(
                    lease_id = %lease_id,
                    error_code = %error.code,
                    "failed to release committed write lease; expiry will converge it"
                );
            }
        }
    }
    result
}

pub(crate) fn object_lease_deadline(
    created_at: chrono::DateTime<chrono::Utc>,
) -> Result<chrono::DateTime<chrono::Utc>, FsError> {
    let delta = chrono::TimeDelta::from_std(DEFAULT_OBJECT_LEASE_TTL).map_err(|_| {
        FsError::new(
            ErrorCode::Internal,
            "default object lease TTL exceeds the supported timestamp range",
        )
    })?;
    created_at.checked_add_signed(delta).ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "default object lease TTL overflows the supported timestamp range",
        )
    })
}

/// 建目录。`parents=false` 且父不存在返回 not_found。
pub async fn mkdir(
    db: &dyn DbAdapter,
    ws: Uuid,
    actor: &Actor,
    path: &WorkspacePath,
    parents: bool,
    host_tx: Option<OpCtx<'_>>,
) -> Result<Node, FsError> {
    if path.is_root() {
        return Err(FsError::new(
            ErrorCode::InvalidPath,
            "the workspace root already exists implicitly",
        )
        .with_path(path.as_str()));
    }
    let mut ctx = host_tx.unwrap_or_else(|| OpCtx::autonomous(actor.clone()));
    if parents {
        // 先沿已提交树读取最长既有前缀；遇到首个缺失段后只在同一写上下文中
        // 连续创建。这样宿主事务写入首段后不会再经 adapter 连接池读取未提交状态。
        let mut cur: Option<Uuid> = None;
        let mut last_node: Option<Node> = None;
        let mut current_path = WorkspacePath::root();
        let mut creating = false;
        for seg in path.segments() {
            current_path = current_path.join(seg)?;
            let existing = if creating {
                None
            } else {
                match db
                    .resolve_path(ws, &current_path, read_ctx_for(&mut ctx))
                    .await
                {
                    Ok(node) => Some(node),
                    Err(error) if error.code == ErrorCode::NotFound => {
                        creating = true;
                        None
                    }
                    Err(error) => return Err(error),
                }
            };
            let node = match existing {
                Some(n) => {
                    if n.kind != NodeKind::Directory {
                        return Err(FsError::new(
                            ErrorCode::WrongKind,
                            format!("{seg} exists and is not a directory"),
                        ));
                    }
                    n
                }
                None => {
                    db.create_node(ws, cur, seg, NodeKind::Directory, None, ctx_for(&mut ctx))
                        .await?
                }
            };
            cur = Some(node.id);
            last_node = Some(node);
        }
        return last_node
            .ok_or_else(|| FsError::new(ErrorCode::InvalidInput, "mkdir with no segments"));
    }
    // 非递归：父必须存在
    let parent_path = path.parent().unwrap_or_else(WorkspacePath::root);
    let parent_node = if parent_path.is_root() {
        None
    } else {
        Some(
            db.resolve_path(ws, &parent_path, read_ctx_for(&mut ctx))
                .await?,
        )
    };
    if parent_node
        .as_ref()
        .is_some_and(|parent| parent.kind != NodeKind::Directory)
    {
        return Err(FsError::new(
            ErrorCode::WrongKind,
            format!("parent {parent_path} is not a directory"),
        )
        .with_path(parent_path.as_str()));
    }
    let name = path
        .name()
        .ok_or_else(|| FsError::new(ErrorCode::Internal, "validated non-root path has no name"))?;
    db.create_node(
        ws,
        parent_node.map(|n| n.id),
        name,
        NodeKind::Directory,
        None,
        ctx,
    )
    .await
}

/// 从 `OpCtx` 重借一个短生命周期上下文（`mkdir -p` 逐段复用同一宿主事务）。
fn ctx_for<'a>(ctx: &'a mut OpCtx<'_>) -> OpCtx<'a> {
    OpCtx {
        actor: ctx.actor.clone(),
        idempotency_key: ctx.idempotency_key.clone(),
        semantic_fingerprint: ctx.semantic_fingerprint.clone(),
        max_nodes_per_workspace: ctx.max_nodes_per_workspace,
        tx: ctx.tx.as_deref_mut(),
    }
}

/// 从写上下文重借同一宿主连接用于事务内读取。
fn read_ctx_for<'a>(ctx: &'a mut OpCtx<'_>) -> DbReadCtx<'a> {
    DbReadCtx {
        tx: ctx.tx.as_deref_mut(),
    }
}

/// 移动/重命名。
pub async fn r#move(
    db: &dyn DbAdapter,
    ws: Uuid,
    actor: &Actor,
    src: &WorkspacePath,
    dst: &WorkspacePath,
    host_tx: Option<OpCtx<'_>>,
) -> Result<Node, FsError> {
    if src.is_root() {
        return Err(
            FsError::new(ErrorCode::InvalidPath, "cannot move the workspace root")
                .with_path(src.as_str()),
        );
    }
    if dst.is_root() {
        return Err(
            FsError::new(ErrorCode::InvalidPath, "cannot replace the workspace root")
                .with_path(dst.as_str()),
        );
    }
    let mut ctx = host_tx.unwrap_or_else(|| OpCtx::autonomous(actor.clone()));
    let src_node = db.resolve_path(ws, src, read_ctx_for(&mut ctx)).await?;
    // 目标父目录必须存在
    let dst_parent_path = dst.parent().unwrap_or_else(WorkspacePath::root);
    let dst_parent = if dst_parent_path.is_root() {
        None
    } else {
        Some(
            db.resolve_path(ws, &dst_parent_path, read_ctx_for(&mut ctx))
                .await?,
        )
    };
    if dst_parent
        .as_ref()
        .is_some_and(|parent| parent.kind != NodeKind::Directory)
    {
        return Err(FsError::new(
            ErrorCode::WrongKind,
            format!("destination parent {dst_parent_path} is not a directory"),
        )
        .with_path(dst_parent_path.as_str()));
    }
    let name = dst.name().ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "validated non-root destination has no name",
        )
    })?;
    db.move_node(src_node.id, dst_parent.map(|n| n.id), name, ctx)
        .await
}

/// 软删除。
pub async fn remove(
    db: &dyn DbAdapter,
    ws: Uuid,
    actor: &Actor,
    path: &WorkspacePath,
    recursive: bool,
    host_tx: Option<OpCtx<'_>>,
) -> Result<u64, FsError> {
    if path.is_root() {
        return Err(
            FsError::new(ErrorCode::InvalidPath, "cannot delete the workspace root")
                .with_path(path.as_str()),
        );
    }
    let mut ctx = host_tx.unwrap_or_else(|| OpCtx::autonomous(actor.clone()));
    let node = db.resolve_path(ws, path, read_ctx_for(&mut ctx)).await?;
    db.soft_delete(node.id, recursive, ctx).await
}

/// 恢复软删除。软删除的节点 resolve 不到（deleted_at 过滤），用
/// `resolve_path_any`（含已删除）先定位。
pub async fn restore(
    db: &dyn DbAdapter,
    ws: Uuid,
    actor: &Actor,
    path: &WorkspacePath,
    host_tx: Option<OpCtx<'_>>,
) -> Result<(), FsError> {
    if path.is_root() {
        return Err(
            FsError::new(ErrorCode::InvalidPath, "cannot restore the workspace root")
                .with_path(path.as_str()),
        );
    }
    let mut ctx = host_tx.unwrap_or_else(|| OpCtx::autonomous(actor.clone()));
    let node = db
        .resolve_path_any(ws, path, read_ctx_for(&mut ctx))
        .await?;
    if !node.is_deleted() {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("{path} is not deleted; nothing to restore"),
        ));
    }
    db.restore(node.id, ctx).await
}

/// 列目录。
pub async fn list(
    db: &dyn DbAdapter,
    ws: Uuid,
    path: &WorkspacePath,
    mut read_ctx: DbReadCtx<'_>,
) -> Result<Vec<NodeEntry>, FsError> {
    let parent_id = if path.is_root() {
        None
    } else {
        let parent = db.resolve_path(ws, path, read_ctx.reborrow()).await?;
        if parent.kind != NodeKind::Directory {
            return Err(
                FsError::new(ErrorCode::WrongKind, format!("{path} is not a directory"))
                    .with_path(path.as_str()),
            );
        }
        Some(parent.id)
    };
    db.list_children(ws, parent_id, read_ctx).await
}

/// 子树 glob 检索。
///
/// 超过 `limit` 时返回 `quota_exceeded` 而非截断结果（INV-2，`specs/feat/0009`
/// §4.2）：agent 不能从一次成功响应里得出「全 workspace 只有这 N 个匹配」的假结论。
pub async fn find(
    db: &dyn DbAdapter,
    ws: Uuid,
    path: &WorkspacePath,
    glob: &str,
    limit: NonZeroU64,
    mut read_ctx: DbReadCtx<'_>,
) -> Result<Vec<NodeEntry>, FsError> {
    let under = if path.is_root() {
        None
    } else {
        Some(db.resolve_path(ws, path, read_ctx.reborrow()).await?.id)
    };
    let found = db
        .find(
            ws,
            under,
            glob,
            probe_limit(limit, "max_find_results")?,
            read_ctx,
        )
        .await?;
    ensure_within_result_limit(
        found,
        limit,
        "find",
        "entries",
        "max_find_results",
        "narrow the search: pass a more specific path or -name pattern",
    )
}

/// 内容检索。
///
/// 超限语义同 [`find`]；pattern 的退化形态（空、含控制字符）在任何 DB 往返之前
/// 拒绝（INV-3，`specs/feat/0009` §4.3）。
pub async fn grep(
    db: &dyn DbAdapter,
    ws: Uuid,
    path: &WorkspacePath,
    pattern: &str,
    ignore_case: bool,
    limit: NonZeroU64,
    mut read_ctx: DbReadCtx<'_>,
) -> Result<Vec<GrepHit>, FsError> {
    validate_grep_pattern(pattern)?;
    let under = if path.is_root() {
        None
    } else {
        Some(db.resolve_path(ws, path, read_ctx.reborrow()).await?.id)
    };
    let hits = db
        .grep(
            ws,
            under,
            pattern,
            ignore_case,
            probe_limit(limit, "max_grep_results")?,
            read_ctx,
        )
        .await?;
    ensure_within_result_limit(
        hits,
        limit,
        "grep",
        "matches",
        "max_grep_results",
        "narrow the search: pass a more specific path or a longer pattern",
    )
}

/// 校验 grep pattern：非空且无控制字符。
///
/// 空 pattern 匹配一切（退化为「返回全部内容」），含 `\n` 的 pattern 在行导向
/// 匹配下永不命中——两者都会让 agent 误读结果，故在边界拒绝。
fn validate_grep_pattern(pattern: &str) -> Result<(), FsError> {
    if pattern.is_empty() {
        return Err(
            FsError::new(ErrorCode::InvalidInput, "grep pattern must not be empty")
                .with_hint("pass a non-empty substring to search for")
                .with_constraint("grep_pattern"),
        );
    }
    if pattern.chars().any(char::is_control) {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "grep pattern must not contain control characters",
        )
        .with_hint(
            "grep matches within a single line; a pattern with control characters can never match",
        )
        .with_constraint("grep_pattern"));
    }
    Ok(())
}

/// 有界检索的探测上限：多取一行，用来判定实际结果是否溢出配置上限。
///
/// 判定放在 core 而非 adapter（`specs/feat/0009` D4）：port trait 签名不变，且
/// 截断语义只有一处实现，双方言不可能分歧。
fn probe_limit(limit: NonZeroU64, constraint: &'static str) -> Result<NonZeroU64, FsError> {
    limit.checked_add(1).ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "configured result limit leaves no room for the overflow probe",
        )
        .with_constraint(constraint)
    })
}

/// 探测行命中即判超限：返回结构化失败，绝不交出部分结果。
fn ensure_within_result_limit<T>(
    results: Vec<T>,
    limit: NonZeroU64,
    operation: &'static str,
    noun: &'static str,
    constraint: &'static str,
    hint: &'static str,
) -> Result<Vec<T>, FsError> {
    let found = u64::try_from(results.len()).unwrap_or(u64::MAX);
    if found > limit.get() {
        return Err(FsError::new(
            ErrorCode::QuotaExceeded,
            format!("{operation} matched more than {} {noun}", limit.get()),
        )
        .with_hint(hint)
        .with_constraint(constraint));
    }
    Ok(results)
}

/// 节点元信息。
pub async fn stat(
    db: &dyn DbAdapter,
    ws: Uuid,
    path: &WorkspacePath,
    mut read_ctx: DbReadCtx<'_>,
) -> Result<NodeStat, FsError> {
    let node = db.resolve_path(ws, path, read_ctx.reborrow()).await?;
    let (size, mime, rev_id, integrity, ownership) = if node.kind == NodeKind::File {
        // 两态（0019 §3.2）：current_only 档的 stat 不携带 revision 身份
        //（current_revision_id 为 None，schema/0005 §3.1）。
        match db.read_current(node.id, read_ctx).await? {
            CurrentContent::Versioned(revision) => (
                revision.size_bytes,
                revision.mime_type.clone(),
                Some(revision.id),
                Some(revision.integrity_status),
                Some(revision.content_ownership),
            ),
            CurrentContent::Unversioned(snapshot) => (
                snapshot.size_bytes,
                snapshot.mime_type.clone(),
                None,
                Some(snapshot.integrity_status),
                Some(snapshot.content_ownership),
            ),
        }
    } else {
        (0, String::new(), None, None, None)
    };
    Ok(NodeStat {
        node,
        path: path.clone(),
        size_bytes: size,
        mime_type: mime,
        current_revision_id: rev_id,
        integrity_status: integrity,
        content_ownership: ownership,
    })
}

/// 操作日志查询。
pub async fn log(
    db: &dyn DbAdapter,
    ws: Uuid,
    path: Option<&WorkspacePath>,
    last: u32,
    mut read_ctx: DbReadCtx<'_>,
) -> Result<Vec<OpEntry>, FsError> {
    let mut filter = OpFilter::new().with_limit(last);
    if let Some(p) = path {
        let node = db.resolve_path(ws, p, read_ctx.reborrow()).await?;
        filter = filter.with_node(node.id);
    }
    db.query_ops(ws, filter, read_ctx).await
}

/// 撤销到历史版本（追加指向旧内容的新 revision——revision 链即历史，
/// undo 不删任何版本，只追加一个内容与目标旧版本一致的新 revision）。
pub async fn undo(
    db: &dyn DbAdapter,
    ws: Uuid,
    actor: &Actor,
    path: &WorkspacePath,
    to_revision: Uuid,
    host_tx: Option<OpCtx<'_>>,
) -> Result<Revision, FsError> {
    if path.is_root() {
        return Err(
            FsError::new(ErrorCode::InvalidPath, "cannot undo the workspace root")
                .with_path(path.as_str()),
        );
    }
    let mut ctx = host_tx.unwrap_or_else(|| OpCtx::autonomous(actor.clone()));
    let node = db.resolve_path(ws, path, read_ctx_for(&mut ctx)).await?;
    if node.kind != NodeKind::File {
        return Err(
            FsError::new(ErrorCode::IsDirectory, format!("{path} is a directory"))
                .with_path(path.as_str()),
        );
    }
    let cur = match db.read_current(node.id, read_ctx_for(&mut ctx)).await? {
        CurrentContent::Versioned(current) => current,
        // 0019 §4：undo 需要 revision 链；current_only 档位无历史可回。
        CurrentContent::Unversioned(_) => return Err(FsError::current_only_unsupported("undo")),
    };
    // 读目标历史版本（不论 status）
    let target = db
        .read_revision(to_revision, read_ctx_for(&mut ctx))
        .await?;
    if target.node_id != node.id {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("revision {to_revision} does not belong to {path}"),
        ));
    }
    if target.status != RevisionStatus::Committed {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("revision {to_revision} is not committed and cannot be an undo target"),
        ));
    }
    // 追加新 revision：内容 = 目标旧版本的内容，base = 当前版本
    let new_rev = NewRevision::new(
        Some(cur.id),
        target.content.clone(),
        target.content_hash.clone(),
        target.size_bytes,
        target.mime_type.clone(),
        RevisionStatus::Committed,
    )
    .with_operation(crate::types::OpKind::Undo);
    // full undo 的公开返回是真实 Revision（0019 §3.2）；Unversioned 分支在本路径不可达。
    match db.write_content(node.id, new_rev, ctx).await? {
        ContentWriteResult::Versioned(revision) => Ok(revision),
        ContentWriteResult::Unversioned(_) => Err(unexpected_unversioned("write_content")),
    }
}

/// 猜测 MIME（按扩展名的最小表）。
pub(crate) fn guess_mime(path: &WorkspacePath) -> String {
    match path.name().and_then(|n| n.rsplit('.').next()) {
        Some("md") => "text/markdown",
        Some("txt") => "text/plain",
        Some("json") => "application/json",
        Some("xml") => "application/xml",
        Some("html" | "htm") => "text/html",
        Some("csv") => "text/csv",
        Some("yaml" | "yml") => "text/yaml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("mp4") => "video/mp4",
        Some("mp3") => "audio/mpeg",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn digest_stream_hashes_multiple_chunks() {
        let stream: ByteStream = Box::pin(futures::stream::iter([
            Ok(Bytes::from_static(b"hello ")),
            Ok(Bytes::from_static(b"world")),
        ]));
        let digest = digest_stream(stream, NonZeroU64::new(11).unwrap_or(NonZeroU64::MIN))
            .await
            .expect("stream within the limit");
        assert_eq!(digest.size_bytes, 11);
        assert_eq!(
            digest.sha256,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }

    #[tokio::test]
    async fn digest_stream_stops_at_size_limit() {
        let stream: ByteStream = Box::pin(futures::stream::iter([
            Ok(Bytes::from_static(b"1234")),
            Ok(Bytes::from_static(b"5")),
        ]));
        let error = digest_stream(stream, NonZeroU64::new(4).unwrap_or(NonZeroU64::MIN))
            .await
            .expect_err("fifth byte must exceed the limit");
        assert_eq!(error.code, ErrorCode::QuotaExceeded);
        assert_eq!(error.constraint.as_deref(), Some("max_file_size"));
    }

    #[tokio::test]
    async fn digest_stream_preserves_structured_stream_errors() {
        let expected = FsError::new(ErrorCode::Backend, "injected stream failure");
        let stream: ByteStream = Box::pin(futures::stream::iter([Err(expected.clone())]));
        let actual = digest_stream(stream, NonZeroU64::MIN)
            .await
            .expect_err("stream failure must propagate");
        assert_eq!(actual, expected);
    }
}
