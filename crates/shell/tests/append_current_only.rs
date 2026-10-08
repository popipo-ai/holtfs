//! L2 shell `>>` append 在 current_only 档位的分流测试（0019 §4.1 / 0022 Phase 4）：
//! append 的 base 只来自 `stat` 的真实 revision 指针——current_only 恒为 None，
//! 故 append 落为「读当前 → 拼接 → 整体覆写」，不注入 CAS base（last writer wins）。

use std::{
    collections::HashMap,
    num::NonZeroU64,
    ops::Range,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use holtfs_core::{
    Actor, ByteStream, Capabilities, ContentSnapshot, ContentWriteResult, CurrentContent,
    DbAdapter, DbReadCtx, Dialect, ErrorCode, FsError, GrepHit, NewRevision, NewUpload, Node,
    NodeEntry, NodeKind, ObjectInfo, ObjectInfoStream, ObjectLease, OpCtx, OpEntry, OpFilter,
    PresignSupport, Revision, RevisionChain, RuntimeOptions, StagedCommit, StagedOp,
    StagedOpRecord, StagingSessionInfo, StorageAdapter, StoredUploadResult, UploadRequest,
    WorkspaceFs, WorkspacePath,
};
use uuid::Uuid;

/// current_only 档位的最小内存 DbAdapter：只实现 append 链路触达的方法
///（resolve/stat 读树 + read_current 内容快照 + create_node/write_content 覆写），
/// 其余方法桩为 internal（本测试不触达）。
#[derive(Default)]
struct AppendFakeDb {
    nodes: Mutex<Vec<Node>>,
    content: Mutex<HashMap<Uuid, ContentSnapshot>>,
}

impl AppendFakeDb {
    fn internal(what: &str) -> FsError {
        FsError::new(
            ErrorCode::Internal,
            format!("append fake: unexpected {what}"),
        )
    }
}

#[async_trait]
impl DbAdapter for AppendFakeDb {
    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn revision_chain(&self) -> RevisionChain {
        RevisionChain::CurrentOnly
    }

    async fn lookup_write_result(
        &self,
        _ws: Uuid,
        _key: &str,
        _fingerprint: &str,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Option<Node>, FsError> {
        Ok(None)
    }

    async fn resolve_path(
        &self,
        ws: Uuid,
        path: &WorkspacePath,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Node, FsError> {
        let nodes = self.nodes.lock().expect("nodes lock");
        let mut parent: Option<Uuid> = None;
        let mut found: Option<Node> = None;
        for segment in path.segments() {
            let node = nodes
                .iter()
                .find(|node| {
                    node.workspace_id == ws
                        && node.parent_id == parent
                        && node.name == segment
                        && node.deleted_at.is_none()
                })
                .cloned();
            let Some(node) = node else {
                return Err(FsError::not_found(path.as_str()));
            };
            parent = Some(node.id);
            found = Some(node);
        }
        found.ok_or_else(|| FsError::not_found(path.as_str()))
    }

    async fn resolve_path_any(
        &self,
        _ws: Uuid,
        _path: &WorkspacePath,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Node, FsError> {
        Err(Self::internal("resolve_path_any"))
    }

    async fn get_node(&self, ws: Uuid, id: Uuid, _ctx: DbReadCtx<'_>) -> Result<Node, FsError> {
        self.nodes
            .lock()
            .expect("nodes lock")
            .iter()
            .find(|node| node.workspace_id == ws && node.id == id && node.deleted_at.is_none())
            .cloned()
            .ok_or_else(|| FsError::not_found(format!("node {id}")))
    }

    async fn get_node_any(&self, ws: Uuid, id: Uuid, ctx: DbReadCtx<'_>) -> Result<Node, FsError> {
        self.get_node(ws, id, ctx).await
    }

    async fn list_children(
        &self,
        _ws: Uuid,
        _parent: Option<Uuid>,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Vec<NodeEntry>, FsError> {
        Err(Self::internal("list_children"))
    }

    async fn read_current(
        &self,
        node: Uuid,
        _ctx: DbReadCtx<'_>,
    ) -> Result<CurrentContent, FsError> {
        self.content
            .lock()
            .expect("content lock")
            .get(&node)
            .cloned()
            .map(CurrentContent::Unversioned)
            .ok_or_else(|| FsError::not_found(format!("current content of {node}")))
    }

    async fn read_revision(&self, _id: Uuid, _ctx: DbReadCtx<'_>) -> Result<Revision, FsError> {
        Err(FsError::new(
            ErrorCode::Unsupported,
            "read_revision is not available: this workspace has no revision chain",
        ))
    }

    async fn create_node(
        &self,
        ws: Uuid,
        parent: Option<Uuid>,
        name: &str,
        kind: NodeKind,
        rev: Option<NewRevision>,
        ctx: OpCtx<'_>,
    ) -> Result<Node, FsError> {
        let now = Utc::now();
        let node = Node::new(
            Uuid::new_v4(),
            ws,
            parent,
            name.to_string(),
            kind,
            None,
            None,
            now,
            now,
        );
        if let Some(revision) = &rev {
            self.content
                .lock()
                .expect("content lock")
                .insert(node.id, snapshot_of(node.id, revision, &ctx.actor));
        }
        self.nodes.lock().expect("nodes lock").push(node.clone());
        Ok(node)
    }

    async fn write_content(
        &self,
        node: Uuid,
        rev: NewRevision,
        ctx: OpCtx<'_>,
    ) -> Result<ContentWriteResult, FsError> {
        self.content
            .lock()
            .expect("content lock")
            .insert(node, snapshot_of(node, &rev, &ctx.actor));
        let node = self
            .nodes
            .lock()
            .expect("nodes lock")
            .iter()
            .find(|existing| existing.id == node)
            .cloned()
            .ok_or_else(|| FsError::not_found(format!("node {node}")))?;
        Ok(ContentWriteResult::Unversioned(node))
    }

    async fn move_node(
        &self,
        _node: Uuid,
        _new_parent: Option<Uuid>,
        _new_name: &str,
        _ctx: OpCtx<'_>,
    ) -> Result<Node, FsError> {
        Err(Self::internal("move_node"))
    }

    async fn soft_delete(
        &self,
        _node: Uuid,
        _recursive: bool,
        _ctx: OpCtx<'_>,
    ) -> Result<u64, FsError> {
        Err(Self::internal("soft_delete"))
    }

    async fn restore(&self, _node: Uuid, _ctx: OpCtx<'_>) -> Result<(), FsError> {
        Err(Self::internal("restore"))
    }

    async fn begin_staging(
        &self,
        _ws: Uuid,
        _ttl: Duration,
        _ctx: OpCtx<'_>,
    ) -> Result<StagingSessionInfo, FsError> {
        Err(Self::internal("begin_staging"))
    }

    async fn get_staging(
        &self,
        _session: Uuid,
        _ctx: DbReadCtx<'_>,
    ) -> Result<StagingSessionInfo, FsError> {
        Err(Self::internal("get_staging"))
    }

    async fn append_staged(
        &self,
        _session: Uuid,
        _op_id: Uuid,
        _operation: StagedOp,
        _ctx: OpCtx<'_>,
    ) -> Result<StagedOpRecord, FsError> {
        Err(Self::internal("append_staged"))
    }

    async fn commit_staged(
        &self,
        _session: Uuid,
        _ctx: OpCtx<'_>,
    ) -> Result<StagedCommit, FsError> {
        Err(Self::internal("commit_staged"))
    }

    async fn abort_staged(&self, _session: Uuid, _ctx: OpCtx<'_>) -> Result<(), FsError> {
        Err(Self::internal("abort_staged"))
    }

    async fn expire_staging(
        &self,
        _session: Uuid,
        _now: DateTime<Utc>,
        _ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        Err(Self::internal("expire_staging"))
    }

    async fn create_upload(
        &self,
        _upload: NewUpload,
        _ctx: OpCtx<'_>,
    ) -> Result<UploadRequest, FsError> {
        Err(Self::internal("create_upload"))
    }

    async fn get_upload(
        &self,
        _upload: Uuid,
        _ctx: DbReadCtx<'_>,
    ) -> Result<UploadRequest, FsError> {
        Err(Self::internal("get_upload"))
    }

    async fn commit_upload(
        &self,
        _upload: Uuid,
        _revision: NewRevision,
        _ctx: OpCtx<'_>,
    ) -> Result<StoredUploadResult, FsError> {
        Err(Self::internal("commit_upload"))
    }

    async fn abort_upload(&self, _upload: Uuid, _ctx: OpCtx<'_>) -> Result<(), FsError> {
        Err(Self::internal("abort_upload"))
    }

    async fn expire_upload(
        &self,
        _upload: Uuid,
        _now: DateTime<Utc>,
        _ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        Err(Self::internal("expire_upload"))
    }

    async fn acquire_object_lease(
        &self,
        _lease: ObjectLease,
        _ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        Err(Self::internal("acquire_object_lease"))
    }

    async fn release_object_lease(&self, _lease: Uuid, _ctx: OpCtx<'_>) -> Result<(), FsError> {
        Err(Self::internal("release_object_lease"))
    }

    async fn referenced_object_keys(
        &self,
        _keys: &[String],
        _now: DateTime<Utc>,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Vec<String>, FsError> {
        Err(Self::internal("referenced_object_keys"))
    }

    async fn find(
        &self,
        _ws: Uuid,
        _under: Option<Uuid>,
        _glob: &str,
        _limit: NonZeroU64,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Vec<NodeEntry>, FsError> {
        Err(Self::internal("find"))
    }

    async fn grep(
        &self,
        _ws: Uuid,
        _under: Option<Uuid>,
        _pattern: &str,
        _ignore_case: bool,
        _limit: NonZeroU64,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Vec<GrepHit>, FsError> {
        Err(Self::internal("grep"))
    }

    async fn query_ops(
        &self,
        _ws: Uuid,
        _filter: OpFilter,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Vec<OpEntry>, FsError> {
        Err(Self::internal("query_ops"))
    }

    async fn begin_batch(&self) -> Result<Box<dyn std::any::Any + Send>, FsError> {
        Err(Self::internal("begin_batch"))
    }

    async fn commit_batch(&self, _handle: Box<dyn std::any::Any + Send>) -> Result<(), FsError> {
        Err(Self::internal("commit_batch"))
    }

    async fn rollback_batch(&self, _handle: Box<dyn std::any::Any + Send>) -> Result<(), FsError> {
        Err(Self::internal("rollback_batch"))
    }

    async fn log_operation(
        &self,
        _ws: Uuid,
        _record: holtfs_core::OpLogWrite,
        _ctx: OpCtx<'_>,
    ) -> Result<Uuid, FsError> {
        Err(Self::internal("log_operation"))
    }
}

fn snapshot_of(node: Uuid, revision: &NewRevision, actor: &Actor) -> ContentSnapshot {
    ContentSnapshot::new(
        node,
        revision.content.clone(),
        revision.content_hash.clone(),
        revision.size_bytes,
        revision.mime_type.clone(),
        revision.integrity_status,
        revision.content_ownership,
        Some(actor.as_str().to_string()),
    )
}

/// 仅 inline 的最小 storage（append 的内容都在 DB 内）。
#[derive(Default)]
struct InlineStorage;

#[async_trait]
impl StorageAdapter for InlineStorage {
    fn capabilities(&self) -> holtfs_core::StorageCaps {
        holtfs_core::StorageCaps::local()
    }

    async fn put(
        &self,
        _key: &holtfs_core::ObjectLocator,
        _data: Bytes,
        _mime: &str,
    ) -> Result<(), FsError> {
        Err(FsError::new(ErrorCode::Internal, "inline-only storage"))
    }

    async fn get(
        &self,
        _key: &holtfs_core::ObjectLocator,
        _range: Option<Range<u64>>,
        _max_bytes: NonZeroU64,
    ) -> Result<Bytes, FsError> {
        Err(FsError::new(ErrorCode::Internal, "inline-only storage"))
    }

    async fn head(&self, _key: &holtfs_core::ObjectLocator) -> Result<ObjectInfo, FsError> {
        Err(FsError::new(ErrorCode::Internal, "inline-only storage"))
    }

    async fn get_stream(&self, _key: &holtfs_core::ObjectLocator) -> Result<ByteStream, FsError> {
        Err(FsError::new(ErrorCode::Internal, "inline-only storage"))
    }

    fn list_stream(&self, _prefix: &str) -> ObjectInfoStream {
        Box::pin(futures::stream::empty())
    }

    async fn copy(
        &self,
        _from: &holtfs_core::ObjectLocator,
        _to: &holtfs_core::ObjectLocator,
    ) -> Result<(), FsError> {
        Err(FsError::new(ErrorCode::Internal, "inline-only storage"))
    }

    async fn presign_get(
        &self,
        _key: &holtfs_core::ObjectLocator,
        _ttl: Duration,
    ) -> Result<String, FsError> {
        Err(FsError::unsupported("presign_get", "inline-only storage"))
    }

    async fn presign_put(
        &self,
        _key: &holtfs_core::ObjectLocator,
        _ttl: Duration,
    ) -> Result<String, FsError> {
        Err(FsError::unsupported("presign_put", "inline-only storage"))
    }

    async fn delete(&self, _key: &holtfs_core::ObjectLocator) -> Result<(), FsError> {
        Err(FsError::new(ErrorCode::Internal, "inline-only storage"))
    }
}

fn current_only_shell() -> holtfs_shell::Shell {
    let db: Arc<dyn DbAdapter> = Arc::new(AppendFakeDb::default());
    let storage: Arc<dyn StorageAdapter> = Arc::new(InlineStorage);
    let capabilities = Capabilities::new(
        RevisionChain::CurrentOnly,
        PresignSupport::from(storage.capabilities()),
    );
    let fs = WorkspaceFs::new(
        db,
        storage,
        Uuid::new_v4(),
        Actor::system(),
        RuntimeOptions::new(64 * 1024, holtfs_core::Limits::default()).expect("valid options"),
        capabilities,
    )
    .expect("current_only workspace");
    holtfs_shell::Shell::new(fs)
}

#[tokio::test]
async fn append_on_current_only_overwrites_without_a_cas_base() {
    let shell = current_only_shell();
    let first = shell.exec("echo alpha > /log.txt").await;
    assert_eq!(first.status, 0, "initial write: {}", first.stderr);
    // append 读当前快照拼接后整体覆写；stat 无 revision 指针 → 不注入 base。
    let appended = shell.exec("echo beta >> /log.txt").await;
    assert_eq!(appended.status, 0, "append: {}", appended.stderr);
    let shown = shell.exec("cat /log.txt").await;
    assert_eq!(shown.status, 0, "cat: {}", shown.stderr);
    assert_eq!(shown.stdout.as_ref(), b"alpha\nbeta\n");
}
