//! L1 语义接口：`WorkspaceFs` —— agent 与应用的主力 API（anchor spec §8）。
//!
//! 组合 `DbAdapter` + `StorageAdapter` 两个 port，对外暴露语义化方法
//! （read/write/mkdir/move/remove/restore/list/find/grep/stat/read_url/log/undo），
//! 内部经 [`crate::ops`] 编排 inline/external 分流、hash 先行写一致性、
//! 幂等与审计。
//!
//! `with_tx` 是「同事务域」（§1 差异化第 1 条）的门面：返回的 [`ScopedFs`]
//! 与 `WorkspaceFs` 同形，所有写 op 落在宿主事务里。

use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use uuid::Uuid;

use crate::{
    error::{ErrorCode, FsError},
    ops,
    path::WorkspacePath,
    ports::{DbAdapter, StorageAdapter},
    types::{Actor, GrepHit, Node, NodeEntry, OpCtx, OpEntry, Revision},
};

/// 写选项。
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct WriteOpts {
    /// CAS 边界：声明基于的当前版本；`None` 表示不检查（新建/强制覆盖）。
    pub base_revision_id: Option<uuid::Uuid>,
    /// MIME 类型（缺省 `application/octet-stream`）。
    pub mime_type: Option<String>,
    /// 幂等键；同键重放返回首次结果、异指纹报 `idempotency_conflict`。
    pub idempotency_key: Option<String>,
}

impl WriteOpts {
    /// 空选项。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置 CAS 边界。
    #[must_use]
    pub fn with_base_revision(mut self, id: Uuid) -> Self {
        self.base_revision_id = Some(id);
        self
    }

    /// 设置 MIME 类型。
    #[must_use]
    pub fn with_mime_type(mut self, mime: impl Into<String>) -> Self {
        self.mime_type = Some(mime.into());
        self
    }

    /// 设置幂等键。
    #[must_use]
    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }
}

/// 文件内容（读操作的返回）。
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileContent {
    /// 内容字节。
    pub data: Bytes,
    /// MIME 类型。
    pub mime_type: String,
    /// 是否内联（inline=true 表示内容来自 DB；false 来自对象存储）。
    pub inline: bool,
}

/// 节点元信息（`stat` 的返回）。
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct NodeStat {
    /// 节点。
    pub node: Node,
    /// 路径。
    pub path: WorkspacePath,
    /// 当前 revision 的 size_bytes（文件；目录为 0）。
    pub size_bytes: i64,
    /// 当前 revision 的 mime_type（文件；目录为空串）。
    pub mime_type: String,
    /// 当前 revision 的 id（CAS 用；目录为 None）。
    pub current_revision_id: Option<Uuid>,
}

/// workspace 文件系统（L1 主力 API）。
///
/// 构造见 [`WorkspaceFs::new`]；所有方法全异步、错误结构化（[`FsError`]）。
pub struct WorkspaceFs {
    pub(crate) db: Arc<dyn DbAdapter>,
    pub(crate) storage: Arc<dyn StorageAdapter>,
    pub(crate) ws: Uuid,
    pub(crate) actor: Actor,
    pub(crate) inline_threshold: u64,
}

impl std::fmt::Debug for WorkspaceFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceFs")
            .field("ws", &self.ws)
            .field("actor", &self.actor)
            .field("inline_threshold", &self.inline_threshold)
            .finish_non_exhaustive()
    }
}

impl WorkspaceFs {
    /// 组装 L1。`db`/`storage` 由 facade 或调用方注入（依赖方向见 §4）。
    #[must_use]
    pub fn new(
        db: Arc<dyn DbAdapter>,
        storage: Arc<dyn StorageAdapter>,
        workspace_id: Uuid,
        actor: Actor,
        inline_threshold: u64,
    ) -> Self {
        Self {
            db,
            storage,
            ws: workspace_id,
            actor,
            inline_threshold,
        }
    }

    /// 加入宿主事务（同事务域，§1 差异化第 1 条）。
    ///
    /// `tx` 是解引用后的方言连接（`&mut *tx`），返回的 [`ScopedFs`] 与
    /// `WorkspaceFs` 同形，所有写 op 落在宿主事务——宿主回滚则 HoltFS 写入消失。
    pub fn with_tx<'t>(&'t self, tx: &'t mut (dyn std::any::Any + Send)) -> ScopedFs<'t> {
        ScopedFs { fs: self, tx }
    }

    /// 读文件内容。inline 直给；external 从对象存储取字节。
    pub async fn read(&self, path: &WorkspacePath) -> Result<FileContent, FsError> {
        let node = self.db.resolve_path(self.ws, path).await?;
        ops::read_content(&*self.db, &*self.storage, &node).await
    }

    /// 读 external 文件的 presigned URL（含 TTL）。
    ///
    /// 检查顺序（信息量大者先报）：先判 inline（inline 内容该用 `read`，与后端
    /// 能力无关，报 `invalid_input`），再查后端 presign 能力（无能力报 `unsupported`）。
    pub async fn read_url(&self, path: &WorkspacePath, ttl: Duration) -> Result<String, FsError> {
        let node = self.db.resolve_path(self.ws, path).await?;
        let rev = self.db.read_current(node.id).await?;
        if matches!(rev.content, crate::types::RevisionContent::Inline { .. }) {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                format!("{} is inline; use `read` instead of `read_url`", node.name),
            )
            .with_hint("inline content lives in the DB; call `read`"));
        }
        if !self.storage.capabilities().presign_get {
            return Err(FsError::unsupported(
                "read_url (presign GET)",
                "current storage backend",
            ));
        }
        ops::read_url(&*self.db, &*self.storage, &node, ttl).await
    }

    /// 整体覆写/新建文件（单 op 原子）。inline/external 按内容大小与类型自动分流。
    pub async fn write(
        &self,
        path: &WorkspacePath,
        content: Bytes,
        opts: WriteOpts,
    ) -> Result<Node, FsError> {
        ops::write(
            &*self.db,
            &*self.storage,
            self.ws,
            &self.actor,
            path,
            content,
            opts,
            self.inline_threshold,
            None,
        )
        .await
    }

    /// 文本替换（`edit`）：读当前内容，把 `old` 替换为 `new`，写回（单 op）。
    /// 未找到 `old` 返回 `not_found`；多处命中返回 `conflict`（需消歧）。
    pub async fn edit(
        &self,
        path: &WorkspacePath,
        old: &str,
        new: &str,
        opts: WriteOpts,
    ) -> Result<Node, FsError> {
        let content = self.read(path).await?;
        let text = String::from_utf8(content.data.to_vec()).map_err(|_| {
            FsError::new(
                ErrorCode::InvalidInput,
                format!("{path} is not valid UTF-8 text"),
            )
        })?;
        let matches = text.matches(old).count();
        if matches == 0 {
            return Err(
                FsError::new(ErrorCode::NotFound, format!("pattern not found in {path}"))
                    .with_hint("re-read the file to see current content"),
            );
        }
        if matches > 1 {
            return Err(FsError::new(
                ErrorCode::Conflict,
                format!("pattern is not unique in {path} ({matches} matches)"),
            )
            .with_hint("include more surrounding context to disambiguate"));
        }
        let updated = text.replacen(old, new, 1);
        self.write(path, Bytes::from(updated.into_bytes()), opts)
            .await
    }

    /// 建目录。`parents=false` 且父目录不存在返回 `not_found`。
    pub async fn mkdir(&self, path: &WorkspacePath, parents: bool) -> Result<Node, FsError> {
        ops::mkdir(&*self.db, self.ws, &self.actor, path, parents, None).await
    }

    /// 移动/重命名（单行 UPDATE，子树跟随）。
    pub async fn r#move(&self, src: &WorkspacePath, dst: &WorkspacePath) -> Result<Node, FsError> {
        ops::r#move(&*self.db, self.ws, &self.actor, src, dst, None).await
    }

    /// 软删除（`recursive=false` 且目录非空返回 `not_empty`）。
    pub async fn remove(&self, path: &WorkspacePath, recursive: bool) -> Result<u64, FsError> {
        ops::remove(&*self.db, self.ws, &self.actor, path, recursive, None).await
    }

    /// 恢复软删除的节点。
    pub async fn restore(&self, path: &WorkspacePath) -> Result<(), FsError> {
        ops::restore(&*self.db, self.ws, &self.actor, path, None).await
    }

    /// 列目录（未软删除的直接子节点）。
    pub async fn list(&self, path: &WorkspacePath) -> Result<Vec<NodeEntry>, FsError> {
        ops::list(&*self.db, self.ws, path).await
    }

    /// 子树 glob 检索。
    pub async fn find(&self, path: &WorkspacePath, glob: &str) -> Result<Vec<NodeEntry>, FsError> {
        ops::find(&*self.db, self.ws, path, glob).await
    }

    /// 内容检索（大小写敏感子串；`-i` 用 `ignore_case=true`）。
    pub async fn grep(
        &self,
        path: &WorkspacePath,
        pattern: &str,
        ignore_case: bool,
    ) -> Result<Vec<GrepHit>, FsError> {
        ops::grep(&*self.db, self.ws, path, pattern, ignore_case).await
    }

    /// 节点元信息（stat）。
    pub async fn stat(&self, path: &WorkspacePath) -> Result<NodeStat, FsError> {
        ops::stat(&*self.db, self.ws, path).await
    }

    /// 操作日志查询。
    pub async fn log(
        &self,
        path: Option<&WorkspacePath>,
        last: u32,
    ) -> Result<Vec<OpEntry>, FsError> {
        ops::log(&*self.db, self.ws, path, last).await
    }

    /// 撤销到历史版本（追加指向旧内容的新 revision）。
    pub async fn undo(&self, path: &WorkspacePath, to_revision: Uuid) -> Result<Revision, FsError> {
        ops::undo(&*self.db, self.ws, &self.actor, path, to_revision, None).await
    }
}

/// 与 [`WorkspaceFs`] 同形但所有写 op 落在宿主事务的作用域视图。
///
/// 由 [`WorkspaceFs::with_tx`] 构造；生命周期绑定宿主事务的借用。
pub struct ScopedFs<'t> {
    fs: &'t WorkspaceFs,
    tx: &'t mut (dyn std::any::Any + Send),
}

impl std::fmt::Debug for ScopedFs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopedFs")
            .field("fs", &self.fs)
            .field("tx", &"<host tx>")
            .finish()
    }
}

impl ScopedFs<'_> {
    fn ctx(&mut self) -> OpCtx<'_> {
        OpCtx {
            actor: self.fs.actor.clone(),
            idempotency_key: None,
            tx: Some(&mut *self.tx),
        }
    }

    /// 读文件内容（读不依赖事务归属，直接代理）。
    pub async fn read(&self, path: &WorkspacePath) -> Result<FileContent, FsError> {
        self.fs.read(path).await
    }

    /// 整体覆写/新建（落在宿主事务）。
    pub async fn write(
        &mut self,
        path: &WorkspacePath,
        content: Bytes,
        opts: WriteOpts,
    ) -> Result<Node, FsError> {
        ops::write(
            &*self.fs.db,
            &*self.fs.storage,
            self.fs.ws,
            &self.fs.actor,
            path,
            content,
            opts,
            self.fs.inline_threshold,
            Some(self.ctx()),
        )
        .await
    }

    /// 建目录（落在宿主事务）。
    pub async fn mkdir(&mut self, path: &WorkspacePath, parents: bool) -> Result<Node, FsError> {
        ops::mkdir(
            &*self.fs.db,
            self.fs.ws,
            &self.fs.actor,
            path,
            parents,
            Some(self.ctx()),
        )
        .await
    }

    /// 移动/重命名（落在宿主事务）。
    pub async fn r#move(
        &mut self,
        src: &WorkspacePath,
        dst: &WorkspacePath,
    ) -> Result<Node, FsError> {
        ops::r#move(
            &*self.fs.db,
            self.fs.ws,
            &self.fs.actor,
            src,
            dst,
            Some(self.ctx()),
        )
        .await
    }

    /// 软删除（落在宿主事务）。
    pub async fn remove(&mut self, path: &WorkspacePath, recursive: bool) -> Result<u64, FsError> {
        ops::remove(
            &*self.fs.db,
            self.fs.ws,
            &self.fs.actor,
            path,
            recursive,
            Some(self.ctx()),
        )
        .await
    }

    /// 恢复软删除（落在宿主事务）。
    pub async fn restore(&mut self, path: &WorkspacePath) -> Result<(), FsError> {
        ops::restore(
            &*self.fs.db,
            self.fs.ws,
            &self.fs.actor,
            path,
            Some(self.ctx()),
        )
        .await
    }

    /// 撤销到历史版本（落在宿主事务）。
    pub async fn undo(
        &mut self,
        path: &WorkspacePath,
        to_revision: Uuid,
    ) -> Result<Revision, FsError> {
        ops::undo(
            &*self.fs.db,
            self.fs.ws,
            &self.fs.actor,
            path,
            to_revision,
            Some(self.ctx()),
        )
        .await
    }
}
