//! Port traits（hexagonal 架构的端口）。
//!
//! `DbAdapter` / `StorageAdapter` 与领域类型一同定义在 `holtfs-core`；实现
//! 位于 `holtfs-db` / `holtfs-storage`，依赖方向是 `db/storage → core`，
//! core 不依赖任何 adapter crate（AGENTS.md 规则 2）。
//!
//! **全异步红线**：两个 trait 一律 async（`async-trait` 仅因需要 `dyn` 对象安全），
//! 禁止同步阻塞方法，任何实现不得 `block_on`。
//!
//! **object-safety 不变量**（AGENTS.md 规则 8）：`Arc<dyn DbAdapter>` 是架构约束，
//! **禁止**在 trait 方法上引入任何泛型参数（实测触发 `E0038: not dyn compatible`；
//! 见 `docs/research/spike-external-transaction-handle.md`）。模块底部的
//! 编译期断言钉死这条不变量。

use std::{
    num::{NonZeroU64, NonZeroUsize},
    ops::Range,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::{Stream, StreamExt as _};
use uuid::Uuid;

use crate::{
    capabilities::RevisionChain,
    error::FsError,
    path::WorkspacePath,
    types::{
        ContentWriteResult, CurrentContent, DbReadCtx, Dialect, GrepHit, NewRevision, NewUpload,
        Node, NodeEntry, NodeKind, ObjectInfo, ObjectLease, ObjectLocator, OpEntry, OpFilter,
        Revision, StagedCommit, StagedOp, StagedOpRecord, StagingSessionInfo, StoredUploadResult,
        UploadRequest,
    },
};

/// Owned asynchronous byte stream returned by storage reads.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, FsError>> + Send + 'static>>;

/// Owned asynchronous object-metadata stream returned by storage listings.
pub type ObjectInfoStream =
    Pin<Box<dyn Stream<Item = Result<ObjectInfo, FsError>> + Send + 'static>>;

/// 数据库 adapter：文件树、revision、op log 的语义操作端口。
///
/// 实现约束（契约 §5）：
/// - 假设 schema 契约已满足；**永不执行 DDL**；
/// - 写方法（`create_node` / `write_content` / `move_node` / `soft_delete` /
///   `restore`）必须在**同一个 DB 事务**内完成：幂等指纹检查（同键同指纹→返回
///   首次结果；同键异指纹→`idempotency_conflict`）→ 数据变更 → op log 写入；
/// - 内容读写按 `revision_chain` 档位两态返回（0019 §3.2 / 0022 D-impl-5）：full 档 返回
///   `Versioned` 分支的真实 [`Revision`]；`current_only` 档返回 `Unversioned`
///   分支——任何路径都不得用 nil UUID 合成伪造的 revision 身份；
/// - `OpCtx.tx` 为 `Some` 时加入宿主事务（downcast 到本方言连接；方言不匹配返回
///   `dialect_mismatch`），为 `None` 时走自身连接池的自治事务。
#[async_trait]
pub trait DbAdapter: Send + Sync {
    /// 本实现的方言。
    fn dialect(&self) -> Dialect;

    /// 本适配器绑定的 revision 链档位（0019 §2）。SQLite 恒 `Full`（0014 D2）。
    fn revision_chain(&self) -> RevisionChain;

    /// 路径无关的写入回执预查（0022 Phase 3 / D-impl-10；**仅 current_only 档位**）。
    ///
    /// 同 workspace 内按幂等键 + 语义指纹查已提交的首次写入回执：
    /// 键不存在 → `Ok(None)`（调用方继续正常写入）；同键异指纹 →
    /// `idempotency_conflict`；回执缺失/损坏/版本未知 → `internal`（不得降级为
    /// 重新执行）。full 档位的适配器直接拒绝（profile 专用方法）。
    ///
    /// 语义边界：这是给 L1 的**预查**——实际写事务内仍做原子幂等检查，预查不是
    /// 并发仲裁。
    async fn lookup_write_result(
        &self,
        ws: Uuid,
        key: &str,
        fingerprint: &str,
        ctx: DbReadCtx<'_>,
    ) -> Result<Option<Node>, FsError>;

    /// 按 workspace 绝对路径解析到节点。找不到返回 `not_found`。
    async fn resolve_path(
        &self,
        ws: Uuid,
        path: &WorkspacePath,
        ctx: DbReadCtx<'_>,
    ) -> Result<Node, FsError>;

    /// 按路径解析，包含已软删除的节点（restore 用——软删除的节点
    /// resolve_path 查不到，restore 需要先定位到它）。
    async fn resolve_path_any(
        &self,
        ws: Uuid,
        path: &WorkspacePath,
        ctx: DbReadCtx<'_>,
    ) -> Result<Node, FsError>;

    /// 按 id 取节点。
    async fn get_node(&self, ws: Uuid, id: Uuid, ctx: DbReadCtx<'_>) -> Result<Node, FsError>;

    /// 按 id 取节点，包含已软删除（0013 undo_to 的 delete/restore 冲突检测需要看到
    /// 删除标记）。
    async fn get_node_any(&self, ws: Uuid, id: Uuid, ctx: DbReadCtx<'_>) -> Result<Node, FsError>;

    /// 列出某目录的直接子节点（未软删除）。`parent: None` 表示 workspace 根。
    async fn list_children(
        &self,
        ws: Uuid,
        parent: Option<Uuid>,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<NodeEntry>, FsError>;

    /// 读节点的当前内容（两态：full 档为当前 committed revision；`current_only` 档为
    /// 无版本身份的内容快照——0019 §3.2）。
    async fn read_current(&self, node: Uuid, ctx: DbReadCtx<'_>)
    -> Result<CurrentContent, FsError>;

    /// 按 id 读任意 revision（undo 用；不论 status）。
    async fn read_revision(&self, id: Uuid, ctx: DbReadCtx<'_>) -> Result<Revision, FsError>;

    /// 新建节点（文件带初始 revision；目录 `rev` 为 `None`）。单事务内完成
    /// 幂等检查 + 写入 + op log。同名同级冲突返回 `already_exists`。
    async fn create_node(
        &self,
        ws: Uuid,
        parent: Option<Uuid>,
        name: &str,
        kind: NodeKind,
        rev: Option<NewRevision>,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<Node, FsError>;

    /// 为既有节点写新内容（full 档的 CAS：`base` 与当前版本不一致返回 `conflict`）。
    /// 单事务内完成幂等检查 + 写入 + op log。两态返回（0022 D-impl-5）：full 档是
    /// 新 committed revision；`current_only` 档是首次写入完成后的节点快照。
    async fn write_content(
        &self,
        node: Uuid,
        rev: NewRevision,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<ContentWriteResult, FsError>;

    /// 移动/重命名节点（单行 UPDATE，子树跟随）。单事务内完成幂等检查 + 更新 + op log。
    async fn move_node(
        &self,
        node: Uuid,
        new_parent: Option<Uuid>,
        new_name: &str,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<Node, FsError>;

    /// 软删除（`recursive=false` 且目录非空返回 `not_empty`）。返回影响行数。
    async fn soft_delete(
        &self,
        node: Uuid,
        recursive: bool,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<u64, FsError>;

    /// 恢复软删除的节点。
    async fn restore(&self, node: Uuid, ctx: crate::types::OpCtx<'_>) -> Result<(), FsError>;

    /// Create an open staging session. A repeated workspace idempotency key replays the
    /// original session when the TTL fingerprint is identical; the first call fixes its absolute
    /// deadline.
    async fn begin_staging(
        &self,
        ws: Uuid,
        ttl: Duration,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<StagingSessionInfo, FsError>;

    /// Read a persisted staging session snapshot.
    async fn get_staging(
        &self,
        session: Uuid,
        ctx: DbReadCtx<'_>,
    ) -> Result<StagingSessionInfo, FsError>;

    /// Append one operation to an open session, assigning the next ordinal atomically.
    async fn append_staged(
        &self,
        session: Uuid,
        op_id: Uuid,
        operation: StagedOp,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<StagedOpRecord, FsError>;

    /// Apply all staged operations in ordinal order and persist a replayable result atomically.
    async fn commit_staged(
        &self,
        session: Uuid,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<StagedCommit, FsError>;

    /// Abort an open staging session. Replaying an abort is a no-op.
    async fn abort_staged(
        &self,
        session: Uuid,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<(), FsError>;

    /// Abort a staging session only when its deadline has passed.
    async fn expire_staging(
        &self,
        session: Uuid,
        now: DateTime<Utc>,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<(), FsError>;

    /// Persist a pending direct-upload request.
    async fn create_upload(
        &self,
        upload: NewUpload,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<UploadRequest, FsError>;

    /// Read a persisted direct-upload request snapshot.
    async fn get_upload(&self, upload: Uuid, ctx: DbReadCtx<'_>) -> Result<UploadRequest, FsError>;

    /// Commit a verified upload revision and the request result in one transaction.
    ///
    /// 返回完整 envelope（schema/0005 §3.3）：full 档 `commit.revision_id` 为真实
    /// UUID 且无附加回执；`current_only` 档为 `None` 且携带首次 Node 快照回执。
    async fn commit_upload(
        &self,
        upload: Uuid,
        revision: NewRevision,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<StoredUploadResult, FsError>;

    /// Abort a pending upload request. Replaying an abort is a no-op.
    async fn abort_upload(&self, upload: Uuid, ctx: crate::types::OpCtx<'_>)
    -> Result<(), FsError>;

    /// Abort a pending upload request only when its deadline has passed.
    async fn expire_upload(
        &self,
        upload: Uuid,
        now: DateTime<Utc>,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<(), FsError>;

    /// Persist a temporary GC-protection lease. Replaying the same lease is a no-op.
    async fn acquire_object_lease(
        &self,
        lease: ObjectLease,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<(), FsError>;

    /// Release a GC-protection lease. Replaying a release is a no-op.
    async fn release_object_lease(
        &self,
        lease: Uuid,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<(), FsError>;

    /// Return the candidate keys protected by committed/staged/upload/lease DB state.
    async fn referenced_object_keys(
        &self,
        keys: &[String],
        now: DateTime<Utc>,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<String>, FsError>;

    /// 子树 glob 检索（`under: None` 表示整个 workspace）。
    ///
    /// **glob 语法约定**（两侧方言必须一致）：匹配每个后代节点的 basename
    /// （`find -name` 语义）；`*` 匹配任意数量字符，`?` 匹配单个字符，其余字符为
    /// 字面量。pattern 不得含 `/`。adapter 把 glob 翻译成方言表达式并参数化绑定。
    async fn find(
        &self,
        ws: Uuid,
        under: Option<Uuid>,
        glob: &str,
        limit: NonZeroU64,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<NodeEntry>, FsError>;

    /// 子串匹配（双方言一致语义：PG `position()` / SQLite `instr()`）。
    /// `ignore_case=true` 时两侧都用 `LOWER()` 包裹（`grep -i` 的下推，设计文档 §7）。
    async fn grep(
        &self,
        ws: Uuid,
        under: Option<Uuid>,
        pattern: &str,
        ignore_case: bool,
        limit: NonZeroU64,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<GrepHit>, FsError>;

    /// 查询操作日志。
    async fn query_ops(
        &self,
        ws: Uuid,
        filter: OpFilter,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<OpEntry>, FsError>;

    /// 开启一个方言原生批次事务（类型擦除句柄），供多 op 协调器（0013 `undo_to`
    /// 的 Abort 策略）把一批 op 放进同一事务边界。ops 经 `OpCtx.tx` 复用该句柄；
    /// 方言不匹配仍返回 `dialect_mismatch`。**句柄被 Drop 而未 commit = 回滚**
    ///（sqlx `Transaction` 的默认行为），协调器无需兜底。
    async fn begin_batch(&self) -> Result<Box<dyn std::any::Any + Send>, FsError>;

    /// 提交批次事务句柄。
    async fn commit_batch(&self, handle: Box<dyn std::any::Any + Send>) -> Result<(), FsError>;

    /// 回滚批次事务句柄。
    async fn rollback_batch(&self, handle: Box<dyn std::any::Any + Send>) -> Result<(), FsError>;

    /// 写一条 op_log 记录（审计 marker；0013 的 undo 批次标记等核心编排场景）。
    /// 返回新行的 `log_id`。
    async fn log_operation(
        &self,
        ws: Uuid,
        record: crate::types::OpLogWrite,
        ctx: crate::types::OpCtx<'_>,
    ) -> Result<Uuid, FsError>;
}

/// 存储后端能力声明。L1 的 `read_url` 等只在对应能力为真时开放。
// 能力集本质上是四个正交的 bool 标志，位图/嵌套结构只会增加误读成本，
// 故允许 struct_excessive_bools（AGENTS.md：allow specific lints with justification）。
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct StorageCaps {
    /// 支持 presign GET。
    pub presign_get: bool,
    /// 支持 presign PUT。
    pub presign_put: bool,
    /// 支持 range read。
    pub range_read: bool,
    /// 支持前缀列举（孤儿 GC 需要）。
    pub list: bool,
}

impl StorageCaps {
    /// 全能力（s3 等远端对象存储）。
    #[must_use]
    pub fn full() -> Self {
        Self {
            presign_get: true,
            presign_put: true,
            range_read: true,
            list: true,
        }
    }

    /// 无 presign（memory/local-fs 等本地后端）。
    #[must_use]
    pub fn local() -> Self {
        Self {
            presign_get: false,
            presign_put: false,
            range_read: true,
            list: true,
        }
    }
}

/// 对象存储 adapter：内容字节的存取端口。
///
/// 实现约束：全异步；**presign 无能力的后端返回结构化 `unsupported` 错误，
/// 不得返回 `file://` 等伪装 URL**（暴露宿主路径且绕过访问边界）。
///
/// **locator 纪律（0015 §2.1/§2.4）**：读写删除一律按 [`ObjectLocator`] 寻址——
/// adapter **不得按字符串前缀猜测所有权**：`Managed` 的逻辑 key 由 adapter 叠加
/// 后端前缀，`Borrowed` 的原始 key 永不叠加、永不 delete（`delete`/`copy` 任一侧/
/// `put`/`presign_put` 对 `Borrowed` → 结构化 `invalid_input`，
/// constraint=`borrowed_object_immutable`；`presign_put` 仅 `staging/` Managed）。
/// 字段公开的 enum 可被字面量构造绕过 core 构造器，故各 adapter 在入口**复检**
/// 前缀规则与 key 语法（`crate::types::validate_object_key` /
/// `crate::types::is_reserved_object_key` 单一事实源）。`list`/`list_stream`
/// 保持逻辑前缀 `&str` 不扩 locator（唯一消费者是孤儿 GC；borrowed 永不被列举）；
/// `list` 返回去除后端配置前缀后的同一逻辑 key，三种后端语义必须一致。
#[async_trait]
pub trait StorageAdapter: Send + Sync {
    /// 后端能力声明。
    fn capabilities(&self) -> StorageCaps;

    /// 写入对象（`Borrowed` → `invalid_input`）。
    async fn put(&self, key: &ObjectLocator, data: Bytes, mime: &str) -> Result<(), FsError>;

    /// 有界聚合读取对象（可选字节范围）。选中范围超过 `max_bytes` 时返回
    /// `quota_exceeded`，不得先分配或读取超限正文。
    async fn get(
        &self,
        key: &ObjectLocator,
        range: Option<Range<u64>>,
        max_bytes: NonZeroU64,
    ) -> Result<Bytes, FsError>;

    /// 读取对象元数据，不下载正文。
    async fn head(&self, key: &ObjectLocator) -> Result<ObjectInfo, FsError>;

    /// 流式读取完整对象。返回值拥有底层读取状态，不借用 adapter。
    async fn get_stream(&self, key: &ObjectLocator) -> Result<ByteStream, FsError>;

    /// 流式列举对象元数据。参数错误和遍历错误作为 stream item 返回。
    fn list_stream(&self, prefix: &str) -> ObjectInfoStream;

    /// 在同一后端内复制对象，目标存在时覆盖；源不存在返回 `not_found`
    /// （任一侧 `Borrowed` → `invalid_input`）。
    async fn copy(&self, from: &ObjectLocator, to: &ObjectLocator) -> Result<(), FsError>;

    /// 生成 presign GET URL（时限 `ttl`；两态 locator 均允许——borrowed 读是
    /// adopt 的正当路径）。
    async fn presign_get(&self, key: &ObjectLocator, ttl: Duration) -> Result<String, FsError>;

    /// 生成 presign PUT URL（时限 `ttl`；仅 `staging/` Managed，其余 →
    /// `invalid_input`）。
    async fn presign_put(&self, key: &ObjectLocator, ttl: Duration) -> Result<String, FsError>;

    /// 删除对象（`Borrowed` → `invalid_input`，constraint=`borrowed_object_immutable`）。
    async fn delete(&self, key: &ObjectLocator) -> Result<(), FsError>;

    /// 有界聚合列举逻辑对象 key。孤儿 GC 必须直接消费 [`Self::list_stream`]。
    async fn list(&self, prefix: &str, limit: NonZeroUsize) -> Result<Vec<String>, FsError> {
        let mut stream = self.list_stream(prefix);
        let mut keys = Vec::with_capacity(limit.get().min(1024));
        while let Some(item) = stream.next().await {
            let info = item?;
            if keys.len() == limit.get() {
                return Err(FsError::new(
                    crate::ErrorCode::QuotaExceeded,
                    format!("object listing exceeds the {}-item limit", limit.get()),
                )
                .with_constraint("storage_list_limit"));
            }
            keys.push(info.key);
        }
        keys.sort();
        Ok(keys)
    }
}

// ---- 编译期 object-safety 断言（AGENTS.md 规则 8）----
// 若未来有人给 trait 方法加泛型参数，这里会编译失败（E0038），
// 把「禁止泛型方法」从文档约束变成编译器强制。
const _: fn() = || {
    const fn assert_obj_safe<T: ?Sized>() {}
    assert_obj_safe::<dyn DbAdapter>();
    assert_obj_safe::<dyn StorageAdapter>();
};

// 这两个函数体是「`Arc<dyn …>` 必须可构造」的编译期证据本身，永不调用；
// dead_code 是有意的（AGENTS.md：allow specific lints with justification）。
#[allow(dead_code)]
fn _arc_dyn_compiles(_: Arc<dyn DbAdapter>, _: Arc<dyn StorageAdapter>) {}
