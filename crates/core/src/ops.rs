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

use bytes::Bytes;
use uuid::Uuid;

use super::fs::{FileContent, NodeStat, WriteOpts};
use crate::{
    error::{ErrorCode, FsError},
    path::WorkspacePath,
    ports::{DbAdapter, StorageAdapter},
    types::{
        Actor, GrepHit, NewRevision, Node, NodeEntry, NodeKind, OpCtx, OpEntry, OpFilter, Revision,
        RevisionContent, RevisionStatus,
    },
};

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

/// 从节点读当前 revision 的内容（inline 直给；external 经 storage 取字节）。
pub async fn read_content(
    db: &dyn DbAdapter,
    storage: &dyn StorageAdapter,
    node: &Node,
) -> Result<FileContent, FsError> {
    let rev = db.read_current(node.id).await?;
    match &rev.content {
        RevisionContent::Inline { text } => Ok(FileContent {
            data: Bytes::copy_from_slice(text.as_bytes()),
            mime_type: rev.mime_type.clone(),
            inline: true,
        }),
        RevisionContent::External { content_key } => {
            let data = storage.get(content_key, None).await?;
            Ok(FileContent {
                data,
                mime_type: rev.mime_type.clone(),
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
) -> Result<String, FsError> {
    let rev = db.read_current(node.id).await?;
    match &rev.content {
        RevisionContent::Inline { .. } => Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("{} is inline; use `read` instead of `read_url`", node.name),
        )
        .with_hint("inline content lives in the DB; call `read`")),
        RevisionContent::External { content_key } => storage.presign_get(content_key, ttl).await,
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
    host_tx: Option<OpCtx<'_>>,
) -> Result<Node, FsError> {
    let hash = sha256_hex(&content);
    let mime = opts.mime_type.clone().unwrap_or_else(|| guess_mime(path));
    let size = i64::try_from(content.len()).unwrap_or(i64::MAX);

    // inline/external 分流
    let is_text =
        mime.starts_with("text/") || mime == "application/json" || mime == "application/xml";
    let rev_content = if is_text && (content.len() as u64) <= inline_threshold {
        RevisionContent::Inline {
            text: String::from_utf8(content.to_vec()).map_err(|_| {
                FsError::new(
                    ErrorCode::InvalidInput,
                    format!("{path} is not valid UTF-8"),
                )
            })?,
        }
    } else {
        // hash 先行：先写终态 key（对象级原子、重复写幂等），再提交 DB。
        let key = format!("content/{hash}");
        storage.put(&key, content.clone(), &mime).await?;
        RevisionContent::External { content_key: key }
    };

    let ctx = host_tx.unwrap_or_else(|| {
        let mut c = OpCtx::autonomous(actor.clone());
        if let Some(k) = opts.idempotency_key.clone() {
            c = c.with_idempotency_key(k);
        }
        c
    });

    // 已存在 → write_revision（CAS）；不存在 → create_node
    match db.resolve_path(ws, path).await {
        Ok(node) => {
            let rev = NewRevision::new(
                opts.base_revision_id,
                rev_content,
                hash,
                size,
                mime,
                RevisionStatus::Committed,
            );
            db.write_revision(node.id, rev, ctx).await?;
            Ok(node)
        }
        Err(e) if e.code == ErrorCode::NotFound => {
            // 新建：父目录必须存在
            let parent_path = path.parent().unwrap_or_else(WorkspacePath::root);
            let parent_node = if parent_path.is_root() {
                None
            } else {
                Some(db.resolve_path(ws, &parent_path).await?)
            };
            let rev = NewRevision::new(
                None,
                rev_content,
                hash,
                size,
                mime,
                RevisionStatus::Committed,
            );
            db.create_node(
                ws,
                parent_node.map(|n| n.id),
                path.name().unwrap_or_default(),
                NodeKind::File,
                Some(rev),
                ctx,
            )
            .await
        }
        Err(e) => Err(e),
    }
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
    let ctx = host_tx.unwrap_or_else(|| OpCtx::autonomous(actor.clone()));
    if parents {
        // 逐段确保存在（mkdir -p 语义）
        let mut cur: Option<Uuid> = None;
        let mut last_node: Option<Node> = None;
        for seg in path.segments() {
            let existing = match cur {
                None => db
                    .resolve_path(ws, &WorkspacePath::new(&format!("/{seg}"))?)
                    .await
                    .ok(),
                Some(p) => {
                    let children = db.list_children(ws, Some(p)).await?;
                    children
                        .into_iter()
                        .find(|e| e.node.name == seg)
                        .map(|e| e.node)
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
                    db.create_node(ws, cur, seg, NodeKind::Directory, None, ctx_for(&ctx))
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
        Some(db.resolve_path(ws, &parent_path).await?)
    };
    db.create_node(
        ws,
        parent_node.map(|n| n.id),
        path.name().unwrap_or_default(),
        NodeKind::Directory,
        None,
        ctx,
    )
    .await
}

/// 从 &OpCtx 重借一个 OpCtx（mkdir -p 逐段调用需要多次持有）。
fn ctx_for<'a>(ctx: &'a OpCtx<'a>) -> OpCtx<'a> {
    OpCtx {
        actor: ctx.actor.clone(),
        idempotency_key: ctx.idempotency_key.clone(),
        tx: None, // 逐段调用各自自治；mkdir -p 的多段提交不是原子（每段一次）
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
    let ctx = host_tx.unwrap_or_else(|| OpCtx::autonomous(actor.clone()));
    let src_node = db.resolve_path(ws, src).await?;
    // 目标父目录必须存在
    let dst_parent_path = dst.parent().unwrap_or_else(WorkspacePath::root);
    let dst_parent = if dst_parent_path.is_root() {
        None
    } else {
        Some(db.resolve_path(ws, &dst_parent_path).await?)
    };
    db.move_node(
        src_node.id,
        dst_parent.map(|n| n.id),
        dst.name().unwrap_or_default(),
        ctx,
    )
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
    let ctx = host_tx.unwrap_or_else(|| OpCtx::autonomous(actor.clone()));
    let node = db.resolve_path(ws, path).await?;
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
    let ctx = host_tx.unwrap_or_else(|| OpCtx::autonomous(actor.clone()));
    let node = db.resolve_path_any(ws, path).await?;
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
) -> Result<Vec<NodeEntry>, FsError> {
    let parent_id = if path.is_root() {
        None
    } else {
        Some(db.resolve_path(ws, path).await?.id)
    };
    db.list_children(ws, parent_id).await
}

/// 子树 glob 检索。
pub async fn find(
    db: &dyn DbAdapter,
    ws: Uuid,
    path: &WorkspacePath,
    glob: &str,
) -> Result<Vec<NodeEntry>, FsError> {
    let under = if path.is_root() {
        None
    } else {
        Some(db.resolve_path(ws, path).await?.id)
    };
    db.find(ws, under, glob).await
}

/// 内容检索。
pub async fn grep(
    db: &dyn DbAdapter,
    ws: Uuid,
    path: &WorkspacePath,
    pattern: &str,
    ignore_case: bool,
) -> Result<Vec<GrepHit>, FsError> {
    let under = if path.is_root() {
        None
    } else {
        Some(db.resolve_path(ws, path).await?.id)
    };
    db.grep(ws, under, pattern, ignore_case).await
}

/// 节点元信息。
pub async fn stat(db: &dyn DbAdapter, ws: Uuid, path: &WorkspacePath) -> Result<NodeStat, FsError> {
    let node = db.resolve_path(ws, path).await?;
    let (size, mime, rev_id) = if node.kind == NodeKind::File {
        match db.read_current(node.id).await {
            Ok(r) => (r.size_bytes, r.mime_type.clone(), Some(r.id)),
            Err(_) => (0, String::new(), None),
        }
    } else {
        (0, String::new(), None)
    };
    Ok(NodeStat {
        node,
        path: path.clone(),
        size_bytes: size,
        mime_type: mime,
        current_revision_id: rev_id,
    })
}

/// 操作日志查询。
pub async fn log(
    db: &dyn DbAdapter,
    ws: Uuid,
    path: Option<&WorkspacePath>,
    last: u32,
) -> Result<Vec<OpEntry>, FsError> {
    let mut filter = OpFilter::new().with_limit(last);
    if let Some(p) = path {
        let node = db.resolve_path(ws, p).await?;
        filter = filter.with_node(node.id);
    }
    db.query_ops(ws, filter).await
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
    let node = db.resolve_path(ws, path).await?;
    let cur = db.read_current(node.id).await?;
    // 读目标历史版本（不论 status）
    let target = db.read_revision(to_revision).await?;
    if target.node_id != node.id {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("revision {to_revision} does not belong to {path}"),
        ));
    }
    // 追加新 revision：内容 = 目标旧版本的内容，base = 当前版本
    let ctx = host_tx.unwrap_or_else(|| OpCtx::autonomous(actor.clone()));
    let new_rev = NewRevision::new(
        Some(cur.id),
        target.content.clone(),
        target.content_hash.clone(),
        target.size_bytes,
        target.mime_type.clone(),
        RevisionStatus::Committed,
    );
    db.write_revision(node.id, new_rev, ctx).await
}

/// 猜测 MIME（按扩展名的最小表）。
fn guess_mime(path: &WorkspacePath) -> String {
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
