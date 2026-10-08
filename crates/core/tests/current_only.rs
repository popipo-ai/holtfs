//! 0022 Phase 4：current_only 档位的 L1 降级矩阵、两态消费与回执预查测试。
//!
//! 驱动方式是内存 fake adapter（`revision_chain() == CurrentOnly`）+ 内存 fake
//! storage——真实 PG bound 后端的契约验收在 Phase 5（fixture 变体 + 矩阵第四档），
//! 本文件钉住的是 L1 门禁/分流/回执编排的行为契约。

use std::{
    collections::{BTreeMap, HashMap},
    num::{NonZeroU64, NonZeroUsize},
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use holtfs_core::{
    Actor, AdoptMode, ByteStream, Capabilities, ContentSnapshot, ContentWriteResult,
    CurrentContent, DbAdapter, DbReadCtx, Dialect, ErrorCode, FsError, GcOptions, NewRevision,
    NewUpload, Node, NodeEntry, NodeKind, ObjectInfo, ObjectInfoStream, ObjectLease, OpCtx,
    OpEntry, OpFilter, PresignSupport, Revision, RevisionChain, RevisionContent, RuntimeOptions,
    StagedCommit, StagedOp, StagedOpRecord, StagingSessionInfo, StorageAdapter, StoredUploadResult,
    UploadRequest, WorkspaceFs, WorkspacePath, WriteOpts,
};
use uuid::Uuid;

// ---------- fake storage（内存对象仓；presign 无能力，计数用于零副作用断言） ----------

#[derive(Default)]
struct FakeStorage {
    objects: Mutex<BTreeMap<String, (Bytes, DateTime<Utc>)>>,
    /// 是否宣称 presign 能力（upload 正面路径需要 presign PUT）。
    presign: Mutex<bool>,
    puts: AtomicUsize,
    presign_puts: AtomicUsize,
    heads: AtomicUsize,
}

#[async_trait]
impl StorageAdapter for FakeStorage {
    fn capabilities(&self) -> holtfs_core::StorageCaps {
        if *self.presign.lock().expect("presign lock") {
            holtfs_core::StorageCaps::full()
        } else {
            holtfs_core::StorageCaps::local()
        }
    }

    async fn put(
        &self,
        key: &holtfs_core::ObjectLocator,
        data: Bytes,
        _mime: &str,
    ) -> Result<(), FsError> {
        self.puts.fetch_add(1, Ordering::Relaxed);
        self.objects
            .lock()
            .expect("storage lock")
            .insert(key.key().to_string(), (data, Utc::now()));
        Ok(())
    }

    async fn get(
        &self,
        key: &holtfs_core::ObjectLocator,
        _range: Option<Range<u64>>,
        _max_bytes: NonZeroU64,
    ) -> Result<Bytes, FsError> {
        self.objects
            .lock()
            .expect("storage lock")
            .get(key.key())
            .map(|(data, _)| data.clone())
            .ok_or_else(|| {
                FsError::new(
                    ErrorCode::NotFound,
                    format!("object {} is missing", key.key()),
                )
            })
    }

    async fn head(&self, key: &holtfs_core::ObjectLocator) -> Result<ObjectInfo, FsError> {
        self.heads.fetch_add(1, Ordering::Relaxed);
        let objects = self.objects.lock().expect("storage lock");
        let Some((data, last_modified)) = objects.get(key.key()) else {
            return Err(FsError::new(
                ErrorCode::NotFound,
                format!("object {} is missing", key.key()),
            ));
        };
        Ok(ObjectInfo::new(
            key.key().to_string(),
            data.len() as u64,
            *last_modified,
            None,
        ))
    }

    async fn get_stream(&self, key: &holtfs_core::ObjectLocator) -> Result<ByteStream, FsError> {
        let data = self.get(key, None, NonZeroU64::MAX).await?;
        Ok(Box::pin(futures::stream::once(async move { Ok(data) })))
    }

    fn list_stream(&self, prefix: &str) -> ObjectInfoStream {
        let items: Vec<Result<ObjectInfo, FsError>> = self
            .objects
            .lock()
            .expect("storage lock")
            .range(prefix.to_string()..)
            .take_while(|(key, _)| key.starts_with(prefix))
            .map(|(key, (data, last_modified))| {
                Ok(ObjectInfo::new(
                    key.clone(),
                    data.len() as u64,
                    *last_modified,
                    None,
                ))
            })
            .collect();
        Box::pin(futures::stream::iter(items))
    }

    async fn copy(
        &self,
        from: &holtfs_core::ObjectLocator,
        to: &holtfs_core::ObjectLocator,
    ) -> Result<(), FsError> {
        let data = self.get(from, None, NonZeroU64::MAX).await?;
        self.put(to, data, "application/octet-stream").await
    }

    async fn presign_get(
        &self,
        key: &holtfs_core::ObjectLocator,
        _ttl: Duration,
    ) -> Result<String, FsError> {
        Err(FsError::unsupported(
            format!("presign_get for {}", key.key()),
            "fake storage",
        ))
    }

    async fn presign_put(
        &self,
        key: &holtfs_core::ObjectLocator,
        _ttl: Duration,
    ) -> Result<String, FsError> {
        self.presign_puts.fetch_add(1, Ordering::Relaxed);
        if !*self.presign.lock().expect("presign lock") {
            return Err(FsError::unsupported(
                format!("presign_put for {}", key.key()),
                "fake storage",
            ));
        }
        Ok(format!("fake://presign-put/{}", key.key()))
    }

    async fn delete(&self, key: &holtfs_core::ObjectLocator) -> Result<(), FsError> {
        self.objects.lock().expect("storage lock").remove(key.key());
        Ok(())
    }
}

// ---------- fake db（current_only 单表语义：节点行直接承载内容 + 首次回执） ----------

#[derive(Default)]
struct FakeState {
    nodes: Vec<Node>,
    content: HashMap<Uuid, ContentSnapshot>,
    ops: Vec<OpEntry>,
    /// (workspace, 幂等键) →（语义指纹，首次快照）——current_only_result 的 fake 承载。
    receipts: HashMap<(Uuid, String), (String, Node)>,
    uploads: HashMap<Uuid, UploadRequest>,
    sessions: HashMap<Uuid, (StagingSessionInfo, Vec<StagedOpRecord>)>,
}

#[derive(Default)]
struct FakeDb {
    state: Mutex<FakeState>,
    /// 写类方法调用计数（「显式 base 拒绝后零新增副作用」的断言依据）。
    create_node_calls: AtomicUsize,
    write_content_calls: AtomicUsize,
    create_upload_calls: AtomicUsize,
    append_staged_calls: AtomicUsize,
    log_operation_calls: AtomicUsize,
}

impl FakeDb {
    fn write_calls(&self) -> usize {
        self.create_node_calls.load(Ordering::Relaxed)
            + self.write_content_calls.load(Ordering::Relaxed)
            + self.create_upload_calls.load(Ordering::Relaxed)
            + self.log_operation_calls.load(Ordering::Relaxed)
    }

    fn append_staged_calls(&self) -> usize {
        self.append_staged_calls.load(Ordering::Relaxed)
    }

    fn get_node_unlocked(state: &FakeState, ws: Uuid, id: Uuid) -> Result<Node, FsError> {
        state
            .nodes
            .iter()
            .find(|node| node.workspace_id == ws && node.id == id && node.deleted_at.is_none())
            .cloned()
            .ok_or_else(|| FsError::not_found(format!("node {id}")))
    }

    fn resolve_unlocked(
        state: &FakeState,
        ws: Uuid,
        path: &WorkspacePath,
        include_deleted: bool,
    ) -> Result<Node, FsError> {
        let mut parent: Option<Uuid> = None;
        let mut found: Option<Node> = None;
        for segment in path.segments() {
            let node = state
                .nodes
                .iter()
                .find(|node| {
                    node.workspace_id == ws
                        && node.parent_id == parent
                        && node.name == segment
                        && (include_deleted || node.deleted_at.is_none())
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

    /// 同键重放：同指纹返回首次快照，异指纹 idempotency_conflict；缺键继续正常写。
    fn replay_unlocked(
        state: &FakeState,
        ws: Uuid,
        ctx: &OpCtx<'_>,
        fingerprint: &str,
    ) -> Result<Option<Node>, FsError> {
        let Some(key) = ctx.idempotency_key.as_deref() else {
            return Ok(None);
        };
        let Some((stored_fingerprint, snapshot)) = state.receipts.get(&(ws, key.to_string()))
        else {
            return Ok(None);
        };
        if stored_fingerprint != fingerprint {
            return Err(FsError::idempotency_conflict(key));
        }
        Ok(Some(snapshot.clone()))
    }

    fn put_content(state: &mut FakeState, node_id: Uuid, revision: &NewRevision, actor: &Actor) {
        let content = match &revision.content {
            RevisionContent::Inline { text } => RevisionContent::Inline { text: text.clone() },
            RevisionContent::External { content_key } => RevisionContent::External {
                content_key: content_key.clone(),
            },
        };
        state.content.insert(
            node_id,
            ContentSnapshot::new(
                node_id,
                content,
                revision.content_hash.clone(),
                revision.size_bytes,
                revision.mime_type.clone(),
                revision.integrity_status,
                revision.content_ownership,
                Some(actor.as_str().to_string()),
            ),
        );
    }

    /// 由父链重建 workspace 绝对路径（fake 内部辅助）。
    fn path_of(state: &FakeState, node: &Node) -> WorkspacePath {
        let mut lineage = vec![node.name.clone()];
        let mut cursor = node.parent_id;
        while let Some(id) = cursor {
            let Some(parent_node) = state.nodes.iter().find(|n| n.id == id) else {
                break;
            };
            lineage.push(parent_node.name.clone());
            cursor = parent_node.parent_id;
        }
        lineage.reverse();
        let mut path = WorkspacePath::root();
        for segment in lineage {
            path = path.join(&segment).expect("fake path segment");
        }
        path
    }

    fn write_content_unlocked(
        &self,
        node_id: Uuid,
        revision: &NewRevision,
        ctx: &OpCtx<'_>,
    ) -> Result<ContentWriteResult, FsError> {
        let mut state = self.state.lock().expect("db lock");
        let (ws, kind) = {
            let Some(node) = state.nodes.iter().find(|node| node.id == node_id) else {
                return Err(FsError::not_found(format!("node {node_id}")));
            };
            (node.workspace_id, node.kind)
        };
        let fingerprint = ctx
            .semantic_fingerprint()
            .map_or_else(|| revision.request_fingerprint(), str::to_string);
        if let Some(snapshot) = Self::replay_unlocked(&state, ws, ctx, &fingerprint)? {
            return Ok(ContentWriteResult::Unversioned(snapshot));
        }
        if kind != NodeKind::File {
            return Err(FsError::new(
                ErrorCode::WrongKind,
                format!("node {node_id} is not a file"),
            ));
        }
        Self::put_content(&mut state, node_id, revision, &ctx.actor);
        let Some(node) = state.nodes.iter_mut().find(|node| node.id == node_id) else {
            return Err(FsError::not_found(format!("node {node_id}")));
        };
        node.modified_at = Utc::now();
        let snapshot = node.clone();
        if let Some(key) = ctx.idempotency_key.as_deref() {
            state
                .receipts
                .insert((ws, key.to_string()), (fingerprint, snapshot.clone()));
        }
        Ok(ContentWriteResult::Unversioned(snapshot))
    }

    fn write_content_for_path(
        &self,
        record: &StagedOpRecord,
        path: &WorkspacePath,
        revision: &NewRevision,
    ) -> holtfs_core::StagedOpResult {
        let mut state = self.state.lock().expect("db lock");
        let (info, _) = state.sessions.get(&record.session_id).expect("session");
        let ws = info.workspace_id;
        let node_id = if let Ok(node) = Self::resolve_unlocked(&state, ws, path, false) {
            node.id
        } else {
            let now = Utc::now();
            let node = Node::new(
                Uuid::new_v4(),
                ws,
                None,
                path.name().expect("non-root").to_string(),
                NodeKind::File,
                None,
                None,
                now,
                now,
            );
            state.nodes.push(node.clone());
            node.id
        };
        Self::put_content(&mut state, node_id, revision, &Actor::system());
        holtfs_core::StagedOpResult::new(record.op_id, record.ordinal, Some(node_id), None, 1)
    }
}

#[async_trait]
impl DbAdapter for FakeDb {
    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn revision_chain(&self) -> RevisionChain {
        RevisionChain::CurrentOnly
    }

    async fn lookup_write_result(
        &self,
        ws: Uuid,
        key: &str,
        fingerprint: &str,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Option<Node>, FsError> {
        let state = self.state.lock().expect("db lock");
        let Some((stored_fingerprint, snapshot)) = state.receipts.get(&(ws, key.to_string()))
        else {
            return Ok(None);
        };
        if stored_fingerprint != fingerprint {
            return Err(FsError::idempotency_conflict(key));
        }
        Ok(Some(snapshot.clone()))
    }

    async fn resolve_path(
        &self,
        ws: Uuid,
        path: &WorkspacePath,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Node, FsError> {
        Self::resolve_unlocked(&self.state.lock().expect("db lock"), ws, path, false)
    }

    async fn resolve_path_any(
        &self,
        ws: Uuid,
        path: &WorkspacePath,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Node, FsError> {
        Self::resolve_unlocked(&self.state.lock().expect("db lock"), ws, path, true)
    }

    async fn get_node(&self, ws: Uuid, id: Uuid, _ctx: DbReadCtx<'_>) -> Result<Node, FsError> {
        Self::get_node_unlocked(&self.state.lock().expect("db lock"), ws, id)
    }

    async fn get_node_any(&self, ws: Uuid, id: Uuid, _ctx: DbReadCtx<'_>) -> Result<Node, FsError> {
        let state = self.state.lock().expect("db lock");
        state
            .nodes
            .iter()
            .find(|node| node.workspace_id == ws && node.id == id)
            .cloned()
            .ok_or_else(|| FsError::not_found(format!("node {id}")))
    }

    async fn list_children(
        &self,
        ws: Uuid,
        parent: Option<Uuid>,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Vec<NodeEntry>, FsError> {
        let state = self.state.lock().expect("db lock");
        Ok(state
            .nodes
            .iter()
            .filter(|node| {
                node.workspace_id == ws && node.parent_id == parent && node.deleted_at.is_none()
            })
            .map(|node| NodeEntry::new(node.clone(), Self::path_of(&state, node)))
            .collect())
    }

    async fn read_current(
        &self,
        node: Uuid,
        _ctx: DbReadCtx<'_>,
    ) -> Result<CurrentContent, FsError> {
        let state = self.state.lock().expect("db lock");
        state
            .content
            .get(&node)
            .cloned()
            .map(CurrentContent::Unversioned)
            .ok_or_else(|| FsError::not_found(format!("current content of {node}")))
    }

    async fn read_revision(&self, id: Uuid, _ctx: DbReadCtx<'_>) -> Result<Revision, FsError> {
        let _ = id;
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
        self.create_node_calls.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state.lock().expect("db lock");
        let fingerprint = ctx
            .semantic_fingerprint()
            .map_or_else(|| "create".to_string(), str::to_string);
        if let Some(snapshot) = Self::replay_unlocked(&state, ws, &ctx, &fingerprint)? {
            return Ok(snapshot);
        }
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
        state.nodes.push(node.clone());
        if let Some(revision) = &rev {
            let content = match &revision.content {
                RevisionContent::Inline { text } => RevisionContent::Inline { text: text.clone() },
                RevisionContent::External { content_key } => RevisionContent::External {
                    content_key: content_key.clone(),
                },
            };
            state.content.insert(
                node.id,
                ContentSnapshot::new(
                    node.id,
                    content,
                    revision.content_hash.clone(),
                    revision.size_bytes,
                    revision.mime_type.clone(),
                    revision.integrity_status,
                    revision.content_ownership,
                    Some(ctx.actor.as_str().to_string()),
                ),
            );
        }
        if let Some(key) = ctx.idempotency_key.as_deref() {
            state
                .receipts
                .insert((ws, key.to_string()), (fingerprint, node.clone()));
        }
        Ok(node)
    }

    async fn write_content(
        &self,
        node: Uuid,
        rev: NewRevision,
        ctx: OpCtx<'_>,
    ) -> Result<ContentWriteResult, FsError> {
        self.write_content_calls.fetch_add(1, Ordering::Relaxed);
        self.write_content_unlocked(node, &rev, &ctx)
    }

    async fn move_node(
        &self,
        node: Uuid,
        new_parent: Option<Uuid>,
        new_name: &str,
        _ctx: OpCtx<'_>,
    ) -> Result<Node, FsError> {
        let mut state = self.state.lock().expect("db lock");
        let Some(existing) = state.nodes.iter_mut().find(|n| n.id == node) else {
            return Err(FsError::not_found(format!("node {node}")));
        };
        existing.parent_id = new_parent;
        existing.name = new_name.to_string();
        existing.modified_at = Utc::now();
        Ok(existing.clone())
    }

    async fn soft_delete(
        &self,
        node: Uuid,
        _recursive: bool,
        _ctx: OpCtx<'_>,
    ) -> Result<u64, FsError> {
        let mut state = self.state.lock().expect("db lock");
        let mut affected = 0_u64;
        for existing in &mut state.nodes {
            if existing.id == node && existing.deleted_at.is_none() {
                existing.deleted_at = Some(Utc::now());
                affected += 1;
            }
        }
        Ok(affected)
    }

    async fn restore(&self, node: Uuid, _ctx: OpCtx<'_>) -> Result<(), FsError> {
        let mut state = self.state.lock().expect("db lock");
        for existing in &mut state.nodes {
            if existing.id == node {
                existing.deleted_at = None;
            }
        }
        Ok(())
    }

    async fn begin_staging(
        &self,
        ws: Uuid,
        ttl: Duration,
        ctx: OpCtx<'_>,
    ) -> Result<StagingSessionInfo, FsError> {
        let mut state = self.state.lock().expect("db lock");
        let id = Uuid::now_v7();
        let now = Utc::now();
        let expires = now + chrono::Duration::from_std(ttl).expect("ttl");
        let info = StagingSessionInfo::builder()
            .id(id)
            .workspace_id(ws)
            .status(holtfs_core::StagingStatus::Open)
            .actor(ctx.actor.clone())
            .request_fingerprint("fake".to_string())
            .expires_at(expires)
            .created_at(now)
            .build();
        state.sessions.insert(id, (info.clone(), Vec::new()));
        Ok(info)
    }

    async fn get_staging(
        &self,
        session: Uuid,
        _ctx: DbReadCtx<'_>,
    ) -> Result<StagingSessionInfo, FsError> {
        let state = self.state.lock().expect("db lock");
        state
            .sessions
            .get(&session)
            .map(|(info, _)| info.clone())
            .ok_or_else(|| FsError::not_found(format!("staging session {session}")))
    }

    async fn append_staged(
        &self,
        session: Uuid,
        op_id: Uuid,
        operation: StagedOp,
        _ctx: OpCtx<'_>,
    ) -> Result<StagedOpRecord, FsError> {
        self.append_staged_calls.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state.lock().expect("db lock");
        let Some((info, ops)) = state.sessions.get_mut(&session) else {
            return Err(FsError::not_found(format!("staging session {session}")));
        };
        let record = StagedOpRecord::builder()
            .op_id(op_id)
            .session_id(session)
            .ordinal(ops.len() as u64)
            .operation(operation)
            .request_fingerprint("fake".to_string())
            .created_at(Utc::now())
            .build();
        let _ = info;
        ops.push(record.clone());
        Ok(record)
    }

    async fn commit_staged(&self, session: Uuid, ctx: OpCtx<'_>) -> Result<StagedCommit, FsError> {
        let ops = {
            let state = self.state.lock().expect("db lock");
            let Some((info, ops)) = state.sessions.get(&session) else {
                return Err(FsError::not_found(format!("staging session {session}")));
            };
            if let Some(result) = &info.result {
                return Ok(result.clone());
            }
            let _ = ctx;
            ops.clone()
        };
        let mut results = Vec::new();
        for record in &ops {
            if let StagedOp::Write { path, revision } = &record.operation {
                let written = self.write_content_for_path(record, path, revision);
                results.push(written);
            }
        }
        let committed = StagedCommit::new(session, results, Utc::now());
        let mut state = self.state.lock().expect("db lock");
        let Some((info, _)) = state.sessions.get_mut(&session) else {
            return Err(FsError::not_found(format!("staging session {session}")));
        };
        info.status = holtfs_core::StagingStatus::Committed;
        info.result = Some(committed.clone());
        info.finalized_at = Some(Utc::now());
        Ok(committed)
    }

    async fn abort_staged(&self, session: Uuid, _ctx: OpCtx<'_>) -> Result<(), FsError> {
        let mut state = self.state.lock().expect("db lock");
        if let Some((info, _)) = state.sessions.get_mut(&session) {
            info.status = holtfs_core::StagingStatus::Aborted;
            info.finalized_at = Some(Utc::now());
        }
        Ok(())
    }

    async fn expire_staging(
        &self,
        _session: Uuid,
        _now: DateTime<Utc>,
        _ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        Ok(())
    }

    async fn create_upload(
        &self,
        upload: NewUpload,
        ctx: OpCtx<'_>,
    ) -> Result<UploadRequest, FsError> {
        self.create_upload_calls.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state.lock().expect("db lock");
        let request = UploadRequest::builder()
            .id(upload.id)
            .workspace_id(upload.workspace_id)
            .path(upload.path.clone())
            .staging_key(upload.staging_key.clone())
            .expected_hash(upload.expected_hash.clone())
            .expected_size(upload.expected_size)
            .mime_type(upload.mime_type.clone())
            .status(holtfs_core::UploadStatus::Pending)
            .actor(ctx.actor.clone())
            .request_fingerprint(upload.request_fingerprint())
            .expires_at(upload.expires_at)
            .created_at(Utc::now())
            .build();
        state.uploads.insert(upload.id, request.clone());
        Ok(request)
    }

    async fn get_upload(
        &self,
        upload: Uuid,
        _ctx: DbReadCtx<'_>,
    ) -> Result<UploadRequest, FsError> {
        let state = self.state.lock().expect("db lock");
        state
            .uploads
            .get(&upload)
            .cloned()
            .ok_or_else(|| FsError::not_found(format!("upload request {upload}")))
    }

    async fn commit_upload(
        &self,
        upload: Uuid,
        revision: NewRevision,
        ctx: OpCtx<'_>,
    ) -> Result<StoredUploadResult, FsError> {
        let mut state = self.state.lock().expect("db lock");
        let Some(request) = state.uploads.get(&upload).cloned() else {
            return Err(FsError::not_found(format!("upload request {upload}")));
        };
        if let Some(result) = &request.result {
            return Ok(result.clone());
        }
        // fake 的 finalize：应用内容到节点行并同事务落地 envelope（首次快照）。
        let node_id = if let Ok(node) =
            Self::resolve_unlocked(&state, request.workspace_id, &request.path, false)
        {
            let node_id = node.id;
            Self::put_content(&mut state, node_id, &revision, &ctx.actor);
            if let Some(node) = state.nodes.iter_mut().find(|node| node.id == node_id) {
                node.modified_at = Utc::now();
            }
            node_id
        } else {
            let now = Utc::now();
            let node = Node::new(
                Uuid::new_v4(),
                request.workspace_id,
                None,
                request.path.name().expect("non-root path").to_string(),
                NodeKind::File,
                None,
                None,
                now,
                now,
            );
            state.nodes.push(node.clone());
            Self::put_content(&mut state, node.id, &revision, &ctx.actor);
            node.id
        };
        let node = state
            .nodes
            .iter()
            .find(|node| node.id == node_id)
            .cloned()
            .expect("fake node just written");
        let result = StoredUploadResult::unversioned(
            holtfs_core::UploadCommit::new(upload, node_id, None, Utc::now()),
            holtfs_core::CurrentOnlyWriteReceipt::new(node),
        )
        .expect("fake unversioned upload result");
        let Some(stored) = state.uploads.get_mut(&upload) else {
            return Err(FsError::not_found(format!("upload request {upload}")));
        };
        stored.status = holtfs_core::UploadStatus::Committed;
        stored.result = Some(result.clone());
        stored.finalized_at = Some(Utc::now());
        Ok(result)
    }

    async fn abort_upload(&self, _upload: Uuid, _ctx: OpCtx<'_>) -> Result<(), FsError> {
        Ok(())
    }

    async fn expire_upload(
        &self,
        _upload: Uuid,
        _now: DateTime<Utc>,
        _ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        Ok(())
    }

    async fn acquire_object_lease(
        &self,
        _lease: ObjectLease,
        _ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        Ok(())
    }

    async fn release_object_lease(&self, _lease: Uuid, _ctx: OpCtx<'_>) -> Result<(), FsError> {
        Ok(())
    }

    async fn referenced_object_keys(
        &self,
        keys: &[String],
        _now: DateTime<Utc>,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Vec<String>, FsError> {
        let state = self.state.lock().expect("db lock");
        // current_only 的引用集：全部持久节点的 content_key（含 tombstone——fake 的
        // content 表不因软删除移除内容，天然覆盖）。
        let referenced: Vec<String> = state
            .content
            .values()
            .filter_map(|snapshot| match &snapshot.content {
                RevisionContent::External { content_key } => Some(content_key.clone()),
                RevisionContent::Inline { .. } => None,
            })
            .collect();
        Ok(keys
            .iter()
            .filter(|key| referenced.contains(key))
            .cloned()
            .collect())
    }

    async fn find(
        &self,
        ws: Uuid,
        _under: Option<Uuid>,
        glob: &str,
        _limit: NonZeroU64,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Vec<NodeEntry>, FsError> {
        let suffix = glob.strip_prefix('*').unwrap_or(glob);
        let state = self.state.lock().expect("db lock");
        Ok(state
            .nodes
            .iter()
            .filter(|node| {
                node.workspace_id == ws
                    && node.deleted_at.is_none()
                    && (glob == "*" || node.name.ends_with(suffix))
            })
            .map(|node| NodeEntry::new(node.clone(), Self::path_of(&state, node)))
            .collect())
    }

    async fn grep(
        &self,
        ws: Uuid,
        _under: Option<Uuid>,
        pattern: &str,
        _ignore_case: bool,
        _limit: NonZeroU64,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Vec<holtfs_core::GrepHit>, FsError> {
        let state = self.state.lock().expect("db lock");
        let mut hits = Vec::new();
        for node in &state.nodes {
            if node.workspace_id != ws || node.deleted_at.is_some() || node.kind != NodeKind::File {
                continue;
            }
            let Some(snapshot) = state.content.get(&node.id) else {
                continue;
            };
            if let RevisionContent::Inline { text } = &snapshot.content {
                for (index, line) in text.lines().enumerate() {
                    if line.contains(pattern) {
                        hits.push(holtfs_core::GrepHit::new(
                            node.clone(),
                            WorkspacePath::new(&format!("/{}", node.name)).expect("fake path"),
                            (index + 1) as u64,
                            line.to_string(),
                        ));
                    }
                }
            }
        }
        Ok(hits)
    }

    async fn query_ops(
        &self,
        ws: Uuid,
        _filter: OpFilter,
        _ctx: DbReadCtx<'_>,
    ) -> Result<Vec<OpEntry>, FsError> {
        let state = self.state.lock().expect("db lock");
        Ok(state
            .ops
            .iter()
            .filter(|entry| entry.workspace_id == ws)
            .cloned()
            .collect())
    }

    async fn begin_batch(&self) -> Result<Box<dyn std::any::Any + Send>, FsError> {
        Ok(Box::new(()))
    }

    async fn commit_batch(&self, _handle: Box<dyn std::any::Any + Send>) -> Result<(), FsError> {
        Ok(())
    }

    async fn rollback_batch(&self, _handle: Box<dyn std::any::Any + Send>) -> Result<(), FsError> {
        Ok(())
    }

    async fn log_operation(
        &self,
        _ws: Uuid,
        _record: holtfs_core::OpLogWrite,
        _ctx: OpCtx<'_>,
    ) -> Result<Uuid, FsError> {
        self.log_operation_calls.fetch_add(1, Ordering::Relaxed);
        Ok(Uuid::now_v7())
    }
}

// ---------- 测试 ----------

fn current_only_fs() -> (WorkspaceFs, Arc<FakeDb>, Arc<FakeStorage>) {
    current_only_fs_with_presign(false)
}

fn current_only_fs_with_presign(presign: bool) -> (WorkspaceFs, Arc<FakeDb>, Arc<FakeStorage>) {
    let db = Arc::new(FakeDb::default());
    let storage = Arc::new(FakeStorage {
        presign: Mutex::new(presign),
        ..FakeStorage::default()
    });
    let fs = WorkspaceFs::new(
        db.clone(),
        storage.clone(),
        Uuid::new_v4(),
        Actor::system(),
        RuntimeOptions::new(64 * 1024, holtfs_core::Limits::default()).expect("valid options"),
        Capabilities::new(
            RevisionChain::CurrentOnly,
            PresignSupport::from(storage.capabilities()),
        ),
    )
    .expect("current_only workspace");
    (fs, db, storage)
}

fn p(path: &str) -> WorkspacePath {
    WorkspacePath::new(path).expect("valid path")
}

/// 0019 §4 的错误语义：unsupported + hint 指名档位并指向 capabilities()。
fn assert_current_only_unsupported(error: &FsError, operation: &str) {
    assert_eq!(
        error.code,
        ErrorCode::Unsupported,
        "{operation} must be unsupported on current_only"
    );
    let hint = error.hint.as_deref().expect("hint must exist");
    assert!(
        hint.contains("current_only"),
        "{operation} hint must name the profile: {hint}"
    );
    assert!(
        hint.contains("capabilities()"),
        "{operation} hint must point at capabilities(): {hint}"
    );
}

#[tokio::test]
async fn capabilities_report_the_current_only_profile() {
    let (fs, _, _) = current_only_fs();
    let capabilities = fs.capabilities();
    assert_eq!(capabilities.revision_chain, RevisionChain::CurrentOnly);
    assert!(!capabilities.presign.get && !capabilities.presign.put);
}

/// 降级矩阵（0019 §4）的拒绝行：显式 base 的五个写入口 + undo/savepoint/undo_to，
/// 全部在任何副作用前返回结构化 unsupported。
#[tokio::test]
async fn explicit_base_is_rejected_before_any_side_effect() {
    let (fs, db, storage) = current_only_fs();
    let base = Uuid::new_v4();
    let opts = || WriteOpts::new().with_base_revision(base);

    let error = fs
        .write(&p("/a.txt"), Bytes::from_static(b"x"), opts())
        .await
        .expect_err("write with base");
    assert_current_only_unsupported(&error, "write");

    let error = fs
        .edit(&p("/a.txt"), "x", "y", opts())
        .await
        .expect_err("edit with base");
    assert_current_only_unsupported(&error, "edit");

    storage
        .put(
            &holtfs_core::ObjectLocator::borrowed("objects/one").expect("borrowed locator"),
            Bytes::from_static(b"blob"),
            "application/octet-stream",
        )
        .await
        .expect("seed adopt object");
    let puts_before = storage.puts.load(Ordering::Relaxed);
    let heads_before = storage.heads.load(Ordering::Relaxed);
    let error = fs
        .adopt(&p("/b.bin"), "objects/one", AdoptMode::Verify, opts())
        .await
        .expect_err("adopt with base");
    assert_current_only_unsupported(&error, "adopt");
    // adopt 门禁先于 storage.head 与一切写入。
    assert_eq!(
        storage.puts.load(Ordering::Relaxed),
        puts_before,
        "adopt rejection must not write objects"
    );
    assert_eq!(
        storage.heads.load(Ordering::Relaxed),
        heads_before,
        "adopt rejection must happen before storage.head"
    );

    let session = fs
        .stage(Duration::from_mins(5), None)
        .await
        .expect("begin staging");
    let staged_before = db.append_staged_calls();
    let error = session
        .write(&p("/c.txt"), Bytes::from_static(b"x"), opts())
        .await
        .expect_err("staged write with base");
    assert_current_only_unsupported(&error, "staged write");
    let error = session
        .edit(&p("/c.txt"), "x", "y", opts())
        .await
        .expect_err("staged edit with base");
    assert_current_only_unsupported(&error, "staged edit");
    // staged 门禁先于 staged_ops 追加（零新增）。
    assert_eq!(
        db.append_staged_calls(),
        staged_before,
        "staged base rejection must not append staged ops"
    );

    let error = fs
        .request_upload(
            &p("/u.bin"),
            &"a".repeat(64),
            1,
            "application/octet-stream",
            Duration::from_mins(5),
            opts(),
        )
        .await
        .expect_err("request_upload with base");
    assert_current_only_unsupported(&error, "request_upload");

    // 显式 base 拒绝后：DB 无写、op_log 无新增、无 pending 上传行、未签发 URL。
    assert_eq!(db.write_calls(), 0, "rejections must not write");
    assert_eq!(
        storage.presign_puts.load(Ordering::Relaxed),
        0,
        "request_upload rejection must not sign URLs"
    );
}

#[tokio::test]
async fn undo_savepoint_and_undo_to_are_unsupported() {
    let (fs, _, _) = current_only_fs();
    let error = fs
        .undo(&p("/a.txt"), Uuid::new_v4())
        .await
        .expect_err("undo");
    assert_current_only_unsupported(&error, "undo");
    let error = fs.savepoint().await.expect_err("savepoint");
    assert_current_only_unsupported(&error, "savepoint");
    // Savepoint 是 #[non_exhaustive]（外部不能字面构造）——经 serde 形状重建。
    let token: holtfs_core::Savepoint = serde_json::from_value(serde_json::json!({
        "workspace": fs.workspace_id(),
        "watermark": Uuid::now_v7(),
        "created_at": Utc::now(),
    }))
    .expect("savepoint token");
    let error = fs
        .undo_to(&token, holtfs_core::UndoOpts::new())
        .await
        .expect_err("undo_to");
    assert_current_only_unsupported(&error, "undo_to");
}

/// 降级矩阵的正常工作行：write/read/stat/list/find/grep/log/mkdir/move/remove/restore
/// 与 revision-free 的两态形状（revision 字段恒 None）。
#[tokio::test]
async fn current_content_paths_work_without_revision_identity() {
    let (fs, _, _) = current_only_fs();
    fs.mkdir(&p("/docs"), false).await.expect("mkdir");
    let node = fs
        .write(
            &p("/docs/a.md"),
            Bytes::from_static(b"hello\nworld"),
            WriteOpts::new(),
        )
        .await
        .expect("write");
    assert_eq!(node.current_revision_id, None);

    let stat = fs.stat(&p("/docs/a.md")).await.expect("stat");
    assert_eq!(stat.current_revision_id, None);
    assert_eq!(stat.size_bytes, 11);
    assert_eq!(stat.mime_type, "text/markdown");

    let content = fs.read(&p("/docs/a.md")).await.expect("read");
    assert_eq!(content.data.as_ref(), b"hello\nworld");

    let listed = fs.list(&p("/docs")).await.expect("list");
    assert_eq!(listed.len(), 1);
    let found = fs.find(&p("/"), "*.md").await.expect("find");
    assert_eq!(found.len(), 1);
    let hits = fs.grep(&p("/"), "world", false).await.expect("grep");
    assert_eq!(hits.len(), 1);
    let _ = fs.log(None, 10).await.expect("log");

    let moved = fs
        .r#move(&p("/docs/a.md"), &p("/docs/b.md"))
        .await
        .expect("move");
    assert_eq!(moved.name, "b.md");
    fs.remove(&p("/docs/b.md"), false).await.expect("remove");
    let missing = fs.stat(&p("/docs/b.md")).await;
    assert!(missing.is_err_and(|error| error.code == ErrorCode::NotFound));
    fs.restore(&p("/docs/b.md")).await.expect("restore");
    let restored = fs.read(&p("/docs/b.md")).await.expect("read restored");
    assert_eq!(restored.data.as_ref(), b"hello\nworld");
}

/// 0019 §4.1：edit/append 在 current_only 不注入 base——读当前快照 → 替换 → 覆写
///（last writer wins，不伪造 CAS）。
#[tokio::test]
async fn edit_and_append_do_not_inject_a_cas_base() {
    let (fs, db, _) = current_only_fs();
    fs.write(
        &p("/a.txt"),
        Bytes::from_static(b"hello world"),
        WriteOpts::new(),
    )
    .await
    .expect("write");
    let writes_before = db.write_content_calls.load(Ordering::Relaxed);
    fs.edit(&p("/a.txt"), "world", "there", WriteOpts::new())
        .await
        .expect("edit without base");
    assert_eq!(
        db.write_content_calls.load(Ordering::Relaxed),
        writes_before + 1,
        "edit must be one overwrite"
    );
    let content = fs.read(&p("/a.txt")).await.expect("read after edit");
    assert_eq!(content.data.as_ref(), b"hello there");

    // ScopedFs（宿主事务）同分流：不注入 base。
    let mut host_tx = ();
    let mut scoped = fs.with_tx(&mut host_tx);
    scoped
        .edit(&p("/a.txt"), "there", "all", WriteOpts::new())
        .await
        .expect("scoped edit without base");
    let content = fs.read(&p("/a.txt")).await.expect("read after scoped edit");
    assert_eq!(content.data.as_ref(), b"hello all");
}

/// D-impl-10：有键写请求在路径解析前命中首次回执——即使节点已被移动，重放仍返回
/// 首次快照且不再写入。
#[tokio::test]
async fn keyed_write_replays_the_first_snapshot_after_move() {
    let (fs, db, _) = current_only_fs();
    let first = fs
        .write(
            &p("/a.txt"),
            Bytes::from_static(b"first"),
            WriteOpts::new().with_idempotency_key("k-1"),
        )
        .await
        .expect("first write");
    fs.r#move(&p("/a.txt"), &p("/b.txt")).await.expect("move");
    let writes_before = db.write_calls();

    let replayed = fs
        .write(
            &p("/a.txt"),
            Bytes::from_static(b"first"),
            WriteOpts::new().with_idempotency_key("k-1"),
        )
        .await
        .expect("replay write");
    assert_eq!(replayed, first, "replay must return the first snapshot");
    assert_eq!(
        db.write_calls(),
        writes_before,
        "replay must not execute another write"
    );
    // 当前行未被覆写/复活：/b.txt 仍是首次内容，/a.txt 不存在。
    let current = fs.read(&p("/b.txt")).await.expect("read moved");
    assert_eq!(current.data.as_ref(), b"first");
    assert!(
        fs.stat(&p("/a.txt"))
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound)
    );
}

/// staging 无 base 写：追加时计算、commit 原子应用；commit 结果的 write 项
/// revision 为 null（schema/0005 §3.3）。
#[tokio::test]
async fn staged_write_without_base_commits_with_null_revision() {
    let (fs, _, _) = current_only_fs();
    let session = fs
        .stage(Duration::from_mins(5), None)
        .await
        .expect("begin staging");
    session
        .write(
            &p("/staged.txt"),
            Bytes::from_static(b"staged body"),
            WriteOpts::new(),
        )
        .await
        .expect("staged write");
    let hidden = fs.stat(&p("/staged.txt")).await;
    assert!(hidden.is_err_and(|error| error.code == ErrorCode::NotFound));
    let commit = session.commit().await.expect("commit staging");
    assert_eq!(commit.operations.len(), 1);
    assert_eq!(commit.operations[0].revision_id, None);
    let content = fs.read(&p("/staged.txt")).await.expect("read committed");
    assert_eq!(content.data.as_ref(), b"staged body");
}

/// gc_orphans 正常工作：引用扫描保护当前节点的 external 内容。
#[tokio::test]
async fn gc_orphans_runs_and_protects_referenced_content() {
    let (fs, _, storage) = current_only_fs();
    let body = vec![b'x'; 70 * 1024]; // 超过 inline 阈值 → external
    let sha256 = {
        use sha2::Digest as _;
        sha2::Sha256::digest(&body)
            .iter()
            .fold(String::new(), |mut acc, byte| {
                use std::fmt::Write as _;
                let _ = write!(acc, "{byte:02x}");
                acc
            })
    };
    fs.write(
        &p("/big.bin"),
        Bytes::from(body),
        WriteOpts::new().with_mime_type("application/octet-stream"),
    )
    .await
    .expect("write external file");
    assert!(
        storage
            .head(
                &holtfs_core::ObjectLocator::managed(format!("content/{sha256}"))
                    .expect("managed locator")
            )
            .await
            .is_ok()
    );
    // 越过 grace 使对象成为候选；引用扫描必须保护它（current_only 语义含 tombstone）。
    tokio::time::sleep(Duration::from_millis(2)).await;
    let report = fs
        .gc_orphans(
            GcOptions::new(
                Duration::from_millis(1),
                NonZeroUsize::new(16).expect("non-zero batch"),
                true,
            )
            .expect("valid gc options"),
        )
        .await
        .expect("gc dry run");
    assert!(
        !report
            .would_delete_keys
            .contains(&format!("content/{sha256}"))
    );
    assert!(report.protected_objects >= 1);
}

/// upload finalize：current_only 返回 envelope 中的首次快照；重放（含竞争恢复）
/// 返回同一快照，不回读当前行。
#[tokio::test]
async fn upload_finalize_replays_the_envelope_receipt() {
    let (fs, _, storage) = current_only_fs_with_presign(true);
    let body = b"uploaded bytes".as_slice();
    let sha256 = {
        use sha2::Digest as _;
        sha2::Sha256::digest(body)
            .iter()
            .fold(String::new(), |mut acc, byte| {
                use std::fmt::Write as _;
                let _ = write!(acc, "{byte:02x}");
                acc
            })
    };
    let ticket = fs
        .request_upload(
            &p("/upload.bin"),
            &sha256,
            body.len() as u64,
            "application/octet-stream",
            Duration::from_mins(5),
            WriteOpts::new(),
        )
        .await
        .expect("request upload without base");
    storage
        .put(
            &holtfs_core::ObjectLocator::managed(format!(
                "staging/{}/{}",
                fs.workspace_id(),
                ticket.upload_id
            ))
            .expect("managed locator"),
            Bytes::from_static(body),
            "application/octet-stream",
        )
        .await
        .expect("put staging object");
    let node = fs
        .finalize_upload(ticket.upload_id)
        .await
        .expect("finalize upload");
    assert_eq!(node.current_revision_id, None);
    // 覆写当前行后重放 finalize：仍返回首次快照（envelope 回执）。
    fs.write(
        &p("/upload.bin"),
        Bytes::from_static(b"overwritten"),
        WriteOpts::new(),
    )
    .await
    .expect("overwrite after finalize");
    let replayed = fs
        .finalize_upload(ticket.upload_id)
        .await
        .expect("replay finalize");
    assert_eq!(
        replayed, node,
        "finalize replay must return the first snapshot"
    );
}
