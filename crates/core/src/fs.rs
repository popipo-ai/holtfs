//! L1 语义接口：`WorkspaceFs` —— agent 与应用的主力 API（anchor spec §8）。
//!
//! 组合 `DbAdapter` + `StorageAdapter` 两个 port，对外暴露语义化方法
//! （read/write/mkdir/move/remove/restore/list/find/grep/stat/read_url/log/undo，以及 P2 的
//! staging/upload/adopt/GC lifecycle），
//! 内部经 [`crate::ops`] 编排 inline/external 分流、hash 先行写一致性、
//! 幂等与审计。
//!
//! `with_tx` 是「同事务域」（§1 差异化第 1 条）的单 op 门面：返回的 [`ScopedFs`]
//! 把树与 revision 写入宿主事务；跨多次 DB/object-store 步骤的 lifecycle API 只由
//! `WorkspaceFs` 提供。

use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use uuid::Uuid;

use crate::{
    capabilities::{Capabilities, RevisionChain},
    config::{Limits, RuntimeOptions},
    error::{ErrorCode, FsError},
    ops,
    path::WorkspacePath,
    ports::{DbAdapter, StorageAdapter},
    types::{
        Actor, ContentOwnership, DbReadCtx, GrepHit, IntegrityStatus, Node, NodeEntry, OpCtx,
        OpEntry, Revision, Savepoint, UndoOpts, UndoReport,
    },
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
    /// 当前 revision 的完整性证明级别（目录为 None）。
    pub integrity_status: Option<IntegrityStatus>,
    /// 当前 revision 的对象所有权（目录为 None）。
    pub content_ownership: Option<ContentOwnership>,
}

/// workspace 文件系统（L1 主力 API）。
///
/// 构造见 [`WorkspaceFs::new`]；所有方法全异步、错误结构化（[`FsError`]）。
#[derive(Clone)]
pub struct WorkspaceFs {
    pub(crate) db: Arc<dyn DbAdapter>,
    pub(crate) storage: Arc<dyn StorageAdapter>,
    pub(crate) ws: Uuid,
    pub(crate) actor: Actor,
    pub(crate) options: RuntimeOptions,
    pub(crate) capabilities: Capabilities,
}

impl std::fmt::Debug for WorkspaceFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceFs")
            .field("ws", &self.ws)
            .field("actor", &self.actor)
            .field("options", &self.options)
            .field("capabilities", &self.capabilities)
            .finish_non_exhaustive()
    }
}

impl WorkspaceFs {
    /// 组装 L1。`db`/`storage` 由 facade 或调用方注入（依赖方向见 §4）；
    /// `capabilities` 由 open 期按 `ValidatedLayout` + storage 能力合成（0022 D-impl-6）。
    /// Returns an error when the supplied runtime limits are invalid.
    pub fn new(
        db: Arc<dyn DbAdapter>,
        storage: Arc<dyn StorageAdapter>,
        workspace_id: Uuid,
        actor: Actor,
        options: RuntimeOptions,
        capabilities: Capabilities,
    ) -> Result<Self, FsError> {
        options.limits().validate()?;
        Ok(Self {
            db,
            storage,
            ws: workspace_id,
            actor,
            options,
            capabilities,
        })
    }

    /// Workspace boundary enforced by every operation on this facade.
    #[must_use]
    pub fn workspace_id(&self) -> Uuid {
        self.ws
    }

    /// Validated runtime policy applied by this workspace facade.
    #[must_use]
    pub const fn options(&self) -> &RuntimeOptions {
        &self.options
    }

    /// Validated resource limits shared by the core and shell layers.
    #[must_use]
    pub const fn limits(&self) -> &Limits {
        self.options.limits()
    }

    /// 本 workspace 的能力声明（0019 §6；open 期合成，热路径直读）。
    #[must_use]
    pub fn capabilities(&self) -> Capabilities {
        self.capabilities.clone()
    }

    /// T2 门禁（0019 §4）：current_only 档位的显式 CAS base 在任何副作用前拒绝。
    pub(crate) fn reject_explicit_base(&self, opts: &WriteOpts) -> Result<(), FsError> {
        if self.capabilities.revision_chain == RevisionChain::CurrentOnly
            && opts.base_revision_id.is_some()
        {
            return Err(FsError::current_only_unsupported(
                "writes with base_revision_id (CAS)",
            ));
        }
        Ok(())
    }

    pub(crate) fn write_context(&self) -> OpCtx<'static> {
        OpCtx::autonomous(self.actor.clone())
            .with_max_nodes_per_workspace(self.options.max_nodes_per_workspace())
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
        let mut read_ctx = DbReadCtx::autonomous();
        let node = self
            .db
            .resolve_path(self.ws, path, read_ctx.reborrow())
            .await?;
        ops::read_content(&*self.db, &*self.storage, &node, read_ctx).await
    }

    /// 按 id 读取 revision 元信息，并校验其节点归属当前 workspace。
    ///
    /// 归属门禁（0024 §5）：按 id 寻址的读不携带 `p_ws`，因此这里必须校验归属。
    /// 越界一律折叠为携带**调用方输入**的 `not_found`——不暴露外部 workspace 的
    /// 节点 id、存在性或表名。软删除节点的历史仍可读取（`get_node_any`），审计与
    /// differencing 工具因此能看到删除前的版本。
    pub async fn revision(&self, revision_id: Uuid) -> Result<Revision, FsError> {
        let mut read_ctx = DbReadCtx::autonomous();
        let revision = self
            .db
            .read_revision(revision_id, read_ctx.reborrow())
            .await?;
        self.db
            .get_node_any(self.ws, revision.node_id, read_ctx)
            .await
            .map_err(|_| FsError::not_found(format!("revision {revision_id}")))?;
        Ok(revision)
    }

    /// 按 id 读取某个历史 revision 的内容（differencing 与审计工具用）。
    ///
    /// 归属门禁与软删除历史语义见 [`WorkspaceFs::revision`]。current_only 档位的
    /// adapter 对 `read_revision` 返回 `unsupported`。
    pub async fn read_revision(&self, revision_id: Uuid) -> Result<FileContent, FsError> {
        let revision = self.revision(revision_id).await?;
        ops::read_stored_content(
            &*self.storage,
            &revision.content,
            revision.size_bytes,
            &revision.mime_type,
            revision.content_ownership,
            Some(revision.node_id),
        )
        .await
    }

    /// 读 external 文件的 presigned URL（含 TTL）。
    ///
    /// 检查顺序（信息量大者先报）：先判 inline（inline 内容该用 `read`，与后端
    /// 能力无关，报 `invalid_input`），再查后端 presign 能力（无能力报 `unsupported`）。
    pub async fn read_url(&self, path: &WorkspacePath, ttl: Duration) -> Result<String, FsError> {
        let mut read_ctx = DbReadCtx::autonomous();
        let node = self
            .db
            .resolve_path(self.ws, path, read_ctx.reborrow())
            .await?;
        ops::read_url(&*self.db, &*self.storage, &node, ttl, read_ctx).await
    }

    /// 整体覆写/新建文件（单 op 原子）。inline/external 按内容大小与类型自动分流。
    ///
    /// current_only 档位：显式 `base_revision_id` 在任何副作用前返回 `unsupported`
    ///（0019 §4；无 revision 链即无 CAS）。
    pub async fn write(
        &self,
        path: &WorkspacePath,
        content: Bytes,
        opts: WriteOpts,
    ) -> Result<Node, FsError> {
        self.reject_explicit_base(&opts)?;
        ops::write(
            &*self.db,
            &*self.storage,
            self.ws,
            &self.actor,
            path,
            content,
            opts,
            self.options.inline_threshold(),
            self.options.max_file_size(),
            Some(self.write_context()),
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
        let (updated, opts) = self
            .prepare_edit(path, old, new, opts, DbReadCtx::autonomous())
            .await?;
        self.write(path, updated, opts).await
    }

    pub(crate) async fn prepare_edit(
        &self,
        path: &WorkspacePath,
        old: &str,
        new: &str,
        mut opts: WriteOpts,
        mut read_ctx: DbReadCtx<'_>,
    ) -> Result<(Bytes, WriteOpts), FsError> {
        if old.is_empty() {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "edit pattern must not be empty",
            ));
        }
        // T2 门禁（在任何副作用前）；T3 分流（0019 §4.1）：full 在读正文前钉住 CAS
        // base（并发写会在最终写入处冲突）；current_only 无 revision 可钉——读当前
        // 快照后整体覆写，并发为 last writer wins，不承诺防丢更新、不伪造 CAS。
        let base_revision = match self.capabilities.revision_chain {
            RevisionChain::Full => {
                let stat = ops::stat(&*self.db, self.ws, path, read_ctx.reborrow()).await?;
                Some(stat.current_revision_id.ok_or_else(|| {
                    FsError::new(
                        ErrorCode::Internal,
                        format!("file {path} has no committed revision"),
                    )
                })?)
            }
            RevisionChain::CurrentOnly => {
                self.reject_explicit_base(&opts)?;
                None
            }
        };
        let node = self
            .db
            .resolve_path(self.ws, path, read_ctx.reborrow())
            .await?;
        let content = ops::read_content(&*self.db, &*self.storage, &node, read_ctx).await?;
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
        if let Some(base_revision) = base_revision {
            if opts
                .base_revision_id
                .is_some_and(|requested| requested != base_revision)
            {
                return Err(FsError::conflict(
                    path.as_str(),
                    "requested edit base_revision_id is not the observed current revision",
                ));
            }
            opts.base_revision_id = Some(base_revision);
        }
        if opts.mime_type.is_none() {
            opts.mime_type = Some(content.mime_type);
        }
        Ok((Bytes::from(updated.into_bytes()), opts))
    }

    /// 建目录。`parents=false` 且父目录不存在返回 `not_found`。
    pub async fn mkdir(&self, path: &WorkspacePath, parents: bool) -> Result<Node, FsError> {
        ops::mkdir(
            &*self.db,
            self.ws,
            &self.actor,
            path,
            parents,
            Some(self.write_context()),
        )
        .await
    }

    /// 移动/重命名（单行 UPDATE，子树跟随）。
    pub async fn r#move(&self, src: &WorkspacePath, dst: &WorkspacePath) -> Result<Node, FsError> {
        ops::r#move(
            &*self.db,
            self.ws,
            &self.actor,
            src,
            dst,
            Some(self.write_context()),
        )
        .await
    }

    /// 软删除（`recursive=false` 且目录非空返回 `not_empty`）。
    pub async fn remove(&self, path: &WorkspacePath, recursive: bool) -> Result<u64, FsError> {
        ops::remove(
            &*self.db,
            self.ws,
            &self.actor,
            path,
            recursive,
            Some(self.write_context()),
        )
        .await
    }

    /// 恢复软删除的节点。
    pub async fn restore(&self, path: &WorkspacePath) -> Result<(), FsError> {
        ops::restore(
            &*self.db,
            self.ws,
            &self.actor,
            path,
            Some(self.write_context()),
        )
        .await
    }

    /// 列目录（未软删除的直接子节点）。
    pub async fn list(&self, path: &WorkspacePath) -> Result<Vec<NodeEntry>, FsError> {
        ops::list(&*self.db, self.ws, path, DbReadCtx::autonomous()).await
    }

    /// 子树 glob 检索。
    pub async fn find(&self, path: &WorkspacePath, glob: &str) -> Result<Vec<NodeEntry>, FsError> {
        within_configured_timeout(
            self.options.limits().operation_timeout,
            "find",
            "operation_timeout",
            ops::find(
                &*self.db,
                self.ws,
                path,
                glob,
                self.options.max_find_results(),
                DbReadCtx::autonomous(),
            ),
        )
        .await
    }

    /// 内容检索（大小写敏感子串；`-i` 用 `ignore_case=true`）。
    pub async fn grep(
        &self,
        path: &WorkspacePath,
        pattern: &str,
        ignore_case: bool,
    ) -> Result<Vec<GrepHit>, FsError> {
        let (timeout, constraint) = effective_grep_timeout(self.options.limits());
        within_configured_timeout(
            timeout,
            "grep",
            constraint,
            ops::grep(
                &*self.db,
                self.ws,
                path,
                pattern,
                ignore_case,
                self.options.max_grep_results(),
                DbReadCtx::autonomous(),
            ),
        )
        .await
    }

    /// 节点元信息（stat）。
    pub async fn stat(&self, path: &WorkspacePath) -> Result<NodeStat, FsError> {
        ops::stat(&*self.db, self.ws, path, DbReadCtx::autonomous()).await
    }

    /// 操作日志查询。
    pub async fn log(
        &self,
        path: Option<&WorkspacePath>,
        last: u32,
    ) -> Result<Vec<OpEntry>, FsError> {
        ops::log(&*self.db, self.ws, path, last, DbReadCtx::autonomous()).await
    }

    /// 撤销到历史版本（追加指向旧内容的新 revision）。current_only 档位返回
    /// `unsupported`（0019 §4：无历史可回）。
    pub async fn undo(&self, path: &WorkspacePath, to_revision: Uuid) -> Result<Revision, FsError> {
        if self.capabilities.revision_chain == RevisionChain::CurrentOnly {
            return Err(FsError::current_only_unsupported("undo"));
        }
        ops::undo(
            &*self.db,
            self.ws,
            &self.actor,
            path,
            to_revision,
            Some(self.write_context()),
        )
        .await
    }

    /// 读取当前 op_log 水位作为 savepoint token（0013：服务端零存储，可持久化）。
    /// current_only 档位返回 `unsupported`（内容无历史，补偿无从构造，0019 §4）。
    pub async fn savepoint(&self) -> Result<Savepoint, FsError> {
        if self.capabilities.revision_chain == RevisionChain::CurrentOnly {
            return Err(FsError::current_only_unsupported("savepoint"));
        }
        crate::undo::savepoint(&*self.db, self.ws).await
    }

    /// 会话级 undo：把水位之后的整批写操作前滚补偿倒回（0013）。冲突按策略
    /// 跳过入报告（Skip，默认）或整批回滚（Abort）；同幂等键重放返回首次报告。
    /// current_only 档位返回 `unsupported`（0019 §4）。
    pub async fn undo_to(
        &self,
        savepoint: &Savepoint,
        opts: UndoOpts,
    ) -> Result<UndoReport, FsError> {
        if self.capabilities.revision_chain == RevisionChain::CurrentOnly {
            return Err(FsError::current_only_unsupported("undo_to"));
        }
        crate::undo::undo_to(&*self.db, self.ws, &self.actor, savepoint, opts).await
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
            semantic_fingerprint: None,
            max_nodes_per_workspace: Some(self.fs.options.max_nodes_per_workspace()),
            tx: Some(&mut *self.tx),
        }
    }

    /// 读文件内容；可见同一宿主事务内尚未提交的写入。
    pub async fn read(&mut self, path: &WorkspacePath) -> Result<FileContent, FsError> {
        let fs = self.fs;
        let mut read_ctx = DbReadCtx::in_host_tx(&mut *self.tx);
        let node = fs.db.resolve_path(fs.ws, path, read_ctx.reborrow()).await?;
        ops::read_content(&*fs.db, &*fs.storage, &node, read_ctx).await
    }

    /// 读 external 文件的 presigned URL；元数据读取复用宿主事务连接。
    pub async fn read_url(
        &mut self,
        path: &WorkspacePath,
        ttl: Duration,
    ) -> Result<String, FsError> {
        let fs = self.fs;
        let mut read_ctx = DbReadCtx::in_host_tx(&mut *self.tx);
        let node = fs.db.resolve_path(fs.ws, path, read_ctx.reborrow()).await?;
        ops::read_url(&*fs.db, &*fs.storage, &node, ttl, read_ctx).await
    }

    /// 整体覆写/新建（落在宿主事务）。current_only 档位的显式 base 同 L1 门禁
    ///（在任何副作用前拒绝）。
    pub async fn write(
        &mut self,
        path: &WorkspacePath,
        content: Bytes,
        opts: WriteOpts,
    ) -> Result<Node, FsError> {
        self.fs.reject_explicit_base(&opts)?;
        ops::write(
            &*self.fs.db,
            &*self.fs.storage,
            self.fs.ws,
            &self.fs.actor,
            path,
            content,
            opts,
            self.fs.options.inline_threshold(),
            self.fs.options.max_file_size(),
            Some(self.ctx()),
        )
        .await
    }

    /// 文本替换（写入落在宿主事务，且自动携带读到版本的 CAS base）。
    pub async fn edit(
        &mut self,
        path: &WorkspacePath,
        old: &str,
        new: &str,
        opts: WriteOpts,
    ) -> Result<Node, FsError> {
        let fs = self.fs;
        let read_ctx = DbReadCtx::in_host_tx(&mut *self.tx);
        let (updated, opts) = fs.prepare_edit(path, old, new, opts, read_ctx).await?;
        self.write(path, updated, opts).await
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

    /// 列目录；可见同一宿主事务内尚未提交的写入。
    pub async fn list(&mut self, path: &WorkspacePath) -> Result<Vec<NodeEntry>, FsError> {
        let fs = self.fs;
        let read_ctx = DbReadCtx::in_host_tx(&mut *self.tx);
        ops::list(&*fs.db, fs.ws, path, read_ctx).await
    }

    /// 子树 glob 检索；可见同一宿主事务内尚未提交的写入。
    pub async fn find(
        &mut self,
        path: &WorkspacePath,
        glob: &str,
    ) -> Result<Vec<NodeEntry>, FsError> {
        let fs = self.fs;
        let read_ctx = DbReadCtx::in_host_tx(&mut *self.tx);
        within_configured_timeout(
            fs.options.limits().operation_timeout,
            "find",
            "operation_timeout",
            ops::find(
                &*fs.db,
                fs.ws,
                path,
                glob,
                fs.options.max_find_results(),
                read_ctx,
            ),
        )
        .await
    }

    /// 内容检索；可见同一宿主事务内尚未提交的写入。
    pub async fn grep(
        &mut self,
        path: &WorkspacePath,
        pattern: &str,
        ignore_case: bool,
    ) -> Result<Vec<GrepHit>, FsError> {
        let fs = self.fs;
        let read_ctx = DbReadCtx::in_host_tx(&mut *self.tx);
        let (timeout, constraint) = effective_grep_timeout(fs.options.limits());
        within_configured_timeout(
            timeout,
            "grep",
            constraint,
            ops::grep(
                &*fs.db,
                fs.ws,
                path,
                pattern,
                ignore_case,
                fs.options.max_grep_results(),
                read_ctx,
            ),
        )
        .await
    }

    /// 节点元信息；可见同一宿主事务内尚未提交的写入。
    pub async fn stat(&mut self, path: &WorkspacePath) -> Result<NodeStat, FsError> {
        let fs = self.fs;
        let read_ctx = DbReadCtx::in_host_tx(&mut *self.tx);
        ops::stat(&*fs.db, fs.ws, path, read_ctx).await
    }

    /// 操作日志查询；可见同一宿主事务内尚未提交的写入。
    pub async fn log(
        &mut self,
        path: Option<&WorkspacePath>,
        last: u32,
    ) -> Result<Vec<OpEntry>, FsError> {
        let fs = self.fs;
        let read_ctx = DbReadCtx::in_host_tx(&mut *self.tx);
        ops::log(&*fs.db, fs.ws, path, last, read_ctx).await
    }

    /// 撤销到历史版本（落在宿主事务）。current_only 档位返回 `unsupported`。
    pub async fn undo(
        &mut self,
        path: &WorkspacePath,
        to_revision: Uuid,
    ) -> Result<Revision, FsError> {
        if self.fs.capabilities.revision_chain == RevisionChain::CurrentOnly {
            return Err(FsError::current_only_unsupported("undo"));
        }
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

fn effective_grep_timeout(limits: &Limits) -> (Duration, &'static str) {
    if limits.grep_timeout <= limits.operation_timeout {
        (limits.grep_timeout, "grep_timeout")
    } else {
        (limits.operation_timeout, "operation_timeout")
    }
}

async fn within_configured_timeout<T>(
    timeout: Duration,
    operation: &'static str,
    constraint: &'static str,
    future: impl std::future::Future<Output = Result<T, FsError>>,
) -> Result<T, FsError> {
    tokio::time::timeout(timeout, future).await.map_err(|_| {
        FsError::new(
            ErrorCode::Timeout,
            format!("{operation} exceeded its configured timeout"),
        )
        .with_constraint(constraint)
        .with_retryable(true)
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    struct CancellationSignal(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for CancellationSignal {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn operation_timeout_is_structured_and_retryable() {
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let signal = CancellationSignal(cancelled.clone());
        let error = within_configured_timeout(
            Duration::from_millis(1),
            "find",
            "operation_timeout",
            async move {
                let _signal = signal;
                std::future::pending::<Result<(), FsError>>().await
            },
        )
        .await
        .expect_err("pending operation must time out");
        assert_eq!(error.code, ErrorCode::Timeout);
        assert_eq!(error.constraint.as_deref(), Some("operation_timeout"));
        assert!(error.retryable);
        assert!(cancelled.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(
            within_configured_timeout(
                Duration::from_secs(1),
                "find",
                "operation_timeout",
                std::future::ready(Ok::<_, FsError>(7)),
            )
            .await
            .expect("a later operation must remain usable"),
            7
        );
    }

    #[test]
    fn grep_timeout_uses_the_stricter_deadline() {
        let mut limits = Limits {
            operation_timeout: Duration::from_secs(10),
            grep_timeout: Duration::from_secs(2),
            ..Limits::default()
        };
        assert_eq!(
            effective_grep_timeout(&limits),
            (Duration::from_secs(2), "grep_timeout")
        );

        limits.operation_timeout = Duration::from_secs(1);
        assert_eq!(
            effective_grep_timeout(&limits),
            (Duration::from_secs(1), "operation_timeout")
        );
    }
}
