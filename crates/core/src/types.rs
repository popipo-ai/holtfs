//! 核心领域类型（anchor spec §6 数据模型、`specs/schema/` 的 Rust 映射）。
//!
//! 这些类型同时是三个层次的共享词汇：L0 ops、L1 语义接口、port trait
//! （`crate::ports`）的方法签名。字段与 schema 契约的列一一对应；任何 schema 变更
//! 必须先走契约版本升级（AGENTS.md 规则 4）。

mod objects;
mod staging;

use std::{any::Any, fmt, num::NonZeroU64};

use chrono::{DateTime, Utc};
pub use objects::{
    AdoptMode, ContentDigest, ContentOwnership, CurrentOnlyWriteReceipt, GcFailure, GcOptions,
    GcReport, IntegrityStatus, MAX_REFERENCE_KEY_BATCH, NewUpload, ObjectInfo, ObjectLease,
    StoredUploadResult, UploadCommit, UploadRequest, UploadStatus, UploadTicket,
};
use serde::{Deserialize, Serialize};
pub use staging::{
    StagedCommit, StagedOp, StagedOpRecord, StagedOpResult, StagingSessionInfo, StagingStatus,
};
use uuid::Uuid;

use crate::{
    error::{ErrorCode, FsError},
    path::WorkspacePath,
};

/// 节点种类（契约 `nodes.kind`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    /// 文件（叶子，内容经 revision 链）。
    File,
    /// 目录。
    Directory,
}

impl NodeKind {
    /// 契约中的文本形式。
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "directory",
        }
    }
}

impl fmt::Display for NodeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl TryFrom<&str> for NodeKind {
    type Error = crate::error::FsError;
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "file" => Ok(Self::File),
            "directory" => Ok(Self::Directory),
            other => Err(crate::error::FsError::new(
                crate::error::ErrorCode::Internal,
                format!("unknown node kind from database: {other:?}"),
            )),
        }
    }
}

/// 文件树节点（契约 `nodes` 行）。稳定身份：`id` 永不变，`move`/`rename`
/// 只改 `parent_id`/`name`——宿主业务表可安全持有 `node_id`（§6 业务集成契约）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Node {
    /// 稳定身份（UUIDv4）。
    pub id: Uuid,
    /// 所属 workspace。
    pub workspace_id: Uuid,
    /// 父目录 id；`None` 表示位于 workspace 根。
    pub parent_id: Option<Uuid>,
    /// 叶名（不含 `/`，非空，≤255）。
    pub name: String,
    /// 文件或目录。
    pub kind: NodeKind,
    /// 当前生效的 committed revision；目录恒为 `None`。
    pub current_revision_id: Option<Uuid>,
    /// 软删除时间戳；`Some` 即已删除。
    pub deleted_at: Option<DateTime<Utc>>,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    /// 结构变更时间（内容写不更新它）。
    pub modified_at: DateTime<Utc>,
}

impl Node {
    /// 是否处于软删除状态。
    #[must_use]
    pub fn is_deleted(&self) -> bool {
        self.deleted_at.is_some()
    }

    /// 全字段构造（`#[non_exhaustive]` 使外部无法用字面量构造，这是唯一入口）。
    // Node 有 10 个字段；用全字段 new + allow 而非 TypedBuilder，因为多数字段由 DB
    // 行映射产生（adapter 侧逐字段给全），builder 的「可选字段」语义在这里是误导。
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        id: Uuid,
        workspace_id: Uuid,
        parent_id: Option<Uuid>,
        name: String,
        kind: NodeKind,
        current_revision_id: Option<Uuid>,
        deleted_at: Option<DateTime<Utc>>,
        created_at: DateTime<Utc>,
        modified_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id,
            workspace_id,
            parent_id,
            name,
            kind,
            current_revision_id,
            deleted_at,
            created_at,
            modified_at,
        }
    }
}

/// 内容存放位置（契约 `revisions.storage`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Storage {
    /// 正文内联在 `revisions.content_text`（≤ inline_threshold，文本优先）。
    Inline,
    /// 字节在对象存储，`revisions.content_key` 指向（非 URL）。
    External,
}

impl Storage {
    /// 契约中的文本形式。
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::External => "external",
        }
    }
}

impl TryFrom<&str> for Storage {
    type Error = crate::error::FsError;
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "inline" => Ok(Self::Inline),
            "external" => Ok(Self::External),
            other => Err(crate::error::FsError::new(
                crate::error::ErrorCode::Internal,
                format!("unknown storage kind from database: {other:?}"),
            )),
        }
    }
}

impl fmt::Display for Storage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Revision 内容引用（非法状态不可表示：inline 必有文本，external 必有 key）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "storage", rename_all = "snake_case")]
pub enum RevisionContent {
    /// 内联文本。
    Inline {
        /// 正文。
        text: String,
    },
    /// 对象存储引用。
    External {
        /// 内容寻址的对象 key（`content/<sha256>`）。
        content_key: String,
    },
}

impl RevisionContent {
    /// 对应的存储种类。
    #[must_use]
    pub fn storage(&self) -> Storage {
        match self {
            Self::Inline { .. } => Storage::Inline,
            Self::External { .. } => Storage::External,
        }
    }
}

/// Revision 状态（契约 `revisions.status`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevisionStatus {
    /// 已提交、生效。
    Committed,
    /// 暂存（staging 两阶段提交的中间态）。
    Staging,
    /// 已废弃。
    Abandoned,
}

impl RevisionStatus {
    /// 契约中的文本形式。
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::Staging => "staging",
            Self::Abandoned => "abandoned",
        }
    }
}

impl TryFrom<&str> for RevisionStatus {
    type Error = crate::error::FsError;
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "committed" => Ok(Self::Committed),
            "staging" => Ok(Self::Staging),
            "abandoned" => Ok(Self::Abandoned),
            other => Err(crate::error::FsError::new(
                crate::error::ErrorCode::Internal,
                format!("unknown revision status from database: {other:?}"),
            )),
        }
    }
}

impl fmt::Display for RevisionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 不可变内容版本（契约 `revisions` 行）。committed 后内容列不再变化。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Revision {
    /// 版本 id（UUIDv4）。
    pub id: Uuid,
    /// 所属节点。
    pub node_id: Uuid,
    /// 乐观并发边界：本版本基于哪个版本写出。
    pub base_revision_id: Option<Uuid>,
    /// 内容引用（inline 文本或 external key）。
    pub content: RevisionContent,
    /// 内容 sha256（hex）。
    pub content_hash: String,
    /// 内容字节数。
    pub size_bytes: i64,
    /// MIME 类型。
    pub mime_type: String,
    /// 内容完整性证明级别。
    pub integrity_status: IntegrityStatus,
    /// 对象所有权；borrowed 内容永不由 HoltFS GC 删除。
    pub content_ownership: ContentOwnership,
    /// 状态。
    pub status: RevisionStatus,
    /// 写入者标识（如 `agent:<session>/<turn>`）。
    pub actor: Option<String>,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
}

impl Revision {
    /// 全字段构造。
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        id: Uuid,
        node_id: Uuid,
        base_revision_id: Option<Uuid>,
        content: RevisionContent,
        content_hash: String,
        size_bytes: i64,
        mime_type: String,
        status: RevisionStatus,
        actor: Option<String>,
        created_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id,
            node_id,
            base_revision_id,
            content,
            content_hash,
            size_bytes,
            mime_type,
            integrity_status: IntegrityStatus::Verified,
            content_ownership: ContentOwnership::Managed,
            status,
            actor,
            created_at,
        }
    }

    /// 设置 revision 的完整性证明与对象所有权。
    #[must_use]
    pub fn with_provenance(
        mut self,
        integrity_status: IntegrityStatus,
        content_ownership: ContentOwnership,
    ) -> Self {
        self.integrity_status = integrity_status;
        self.content_ownership = content_ownership;
        self
    }
}

// ---------- 两态内容模型（0019 §3.2 / 0022 D-impl-5；current_only 无版本身份） ----------

/// `current_only` 档位的当前内容快照：读取时的实际内容与 provenance。
///
/// 不携带任何 revision 身份（无 `id`/`base`/`status`），也不是可回读的历史版本；
/// 节点的时间戳不伪装成内容版本时间（0022 §2）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ContentSnapshot {
    /// 所属节点。
    pub node_id: Uuid,
    /// 当前内容引用（inline 文本或 external key）。
    pub content: RevisionContent,
    /// 内容 sha256（hex）。
    pub content_hash: String,
    /// 内容字节数。
    pub size_bytes: i64,
    /// MIME 类型。
    pub mime_type: String,
    /// 内容完整性证明级别。
    pub integrity_status: IntegrityStatus,
    /// 对象所有权；borrowed 内容永不由 HoltFS GC 删除。
    pub content_ownership: ContentOwnership,
    /// 写入者标识。
    pub actor: Option<String>,
}

impl ContentSnapshot {
    /// 全字段构造。
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        node_id: Uuid,
        content: RevisionContent,
        content_hash: String,
        size_bytes: i64,
        mime_type: String,
        integrity_status: IntegrityStatus,
        content_ownership: ContentOwnership,
        actor: Option<String>,
    ) -> Self {
        Self {
            node_id,
            content,
            content_hash,
            size_bytes,
            mime_type,
            integrity_status,
            content_ownership,
            actor,
        }
    }
}

/// `read_current` 的两态返回（port 签名的一部分；`Arc<dyn DbAdapter>` 不变量要求
/// 具体类型、无泛型）。
///
/// serde 形状（`versioning` 标签）是运行时表示，不写入任何持久载荷。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "versioning", rename_all = "snake_case")]
pub enum CurrentContent {
    /// `full` 档：当前 committed revision。
    Versioned(Revision),
    /// `current_only` 档：当前内容快照（无版本身份）。
    Unversioned(ContentSnapshot),
}

/// `write_content` 的两态返回（`write_revision` 的更名后继）。
///
/// serde 形状同 [`CurrentContent`]，是运行时表示而非持久载荷。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "versioning", rename_all = "snake_case")]
pub enum ContentWriteResult {
    /// `full` 档：新写入的 committed revision。
    Versioned(Revision),
    /// `current_only` 档：首次写入完成后的节点快照（不含正文）。
    Unversioned(Node),
}

/// 新建 revision 的输入（`create_node` / `write_content` 的内容部分）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct NewRevision {
    /// CAS 边界：声明基于的当前版本；`None` 表示不检查（仅 create）。
    pub base_revision_id: Option<Uuid>,
    /// 内容引用。
    pub content: RevisionContent,
    /// 内容 sha256（hex）。
    pub content_hash: String,
    /// 内容字节数。
    pub size_bytes: i64,
    /// MIME 类型。
    pub mime_type: String,
    /// 内容完整性证明级别。
    pub integrity_status: IntegrityStatus,
    /// 对象所有权。
    pub content_ownership: ContentOwnership,
    /// 初始状态（通常为 committed；staging 流程 P2 落地）。
    pub status: RevisionStatus,
    /// 对应的审计操作种类（普通写为 `write`，撤销为 `undo`）。
    pub operation: OpKind,
}

impl NewRevision {
    /// 全字段构造。
    #[must_use]
    pub fn new(
        base_revision_id: Option<Uuid>,
        content: RevisionContent,
        content_hash: String,
        size_bytes: i64,
        mime_type: String,
        status: RevisionStatus,
    ) -> Self {
        Self {
            base_revision_id,
            content,
            content_hash,
            size_bytes,
            mime_type,
            integrity_status: IntegrityStatus::Verified,
            content_ownership: ContentOwnership::Managed,
            status,
            operation: OpKind::Write,
        }
    }

    /// inline 文本内容的便捷构造（自动算 hash 与 size）。
    #[must_use]
    pub fn inline_text(text: impl Into<String>, mime_type: impl Into<String>) -> Self {
        let text = text.into();
        // i64 是 SQLite INTEGER 的宽度；内存字符串长度超 i64::MAX（9 EB）物理不可能，
        // unwrap_or(i64::MAX) 只是类型收敛而非真实截断。
        let size = i64::try_from(text.len()).unwrap_or(i64::MAX);
        let hash = sha256_hex(text.as_bytes());
        Self {
            base_revision_id: None,
            content: RevisionContent::Inline { text },
            content_hash: hash,
            size_bytes: size,
            mime_type: mime_type.into(),
            integrity_status: IntegrityStatus::Verified,
            content_ownership: ContentOwnership::Managed,
            status: RevisionStatus::Committed,
            operation: OpKind::Write,
        }
    }

    /// 设置 CAS 边界（写路径声明基于哪个版本）。`#[non_exhaustive]` 使跨 crate
    /// 不能用结构更新语法，这是 CAS 场景的便捷入口。
    #[must_use]
    pub fn with_base_revision(mut self, base: Uuid) -> Self {
        self.base_revision_id = Some(base);
        self
    }

    /// 设置审计操作种类。`write_content` 仅接受 `write` 或 `undo`。
    #[must_use]
    pub fn with_operation(mut self, operation: OpKind) -> Self {
        self.operation = operation;
        self
    }

    /// 设置内容完整性证明与对象所有权（adopt 使用 borrowed）。
    #[must_use]
    pub fn with_provenance(
        mut self,
        integrity_status: IntegrityStatus,
        content_ownership: ContentOwnership,
    ) -> Self {
        self.integrity_status = integrity_status;
        self.content_ownership = content_ownership;
        self
    }

    /// 校验 P1 committed 写路径的不变量。
    ///
    /// adapter 在持久化边界调用，防止绕过 L1 的直接 port 调用把不一致的
    /// size/hash/content key 或 staging 状态写成当前版本。
    pub fn validate_committed(&self) -> Result<(), crate::error::FsError> {
        use crate::error::{ErrorCode, FsError};

        if self.status != RevisionStatus::Committed {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "create_node/write_content only accept committed revisions; use the staging API \
                 for other states",
            ));
        }
        if !matches!(self.operation, OpKind::Write | OpKind::Undo) {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "revision operation must be write or undo",
            ));
        }
        if self.size_bytes < 0 {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "revision size_bytes must be non-negative",
            ));
        }
        if self.mime_type.is_empty() || self.mime_type.bytes().any(|byte| byte.is_ascii_control()) {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "revision mime_type must be non-empty and contain no control characters",
            ));
        }
        if !is_sha256_hex(&self.content_hash) {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "revision content_hash must be a lowercase sha256 hex digest",
            ));
        }
        match &self.content {
            RevisionContent::Inline { text } => {
                if self.integrity_status != IntegrityStatus::Verified
                    || self.content_ownership != ContentOwnership::Managed
                {
                    return Err(FsError::new(
                        ErrorCode::InvalidInput,
                        "inline content must be verified and managed",
                    ));
                }
                let actual_size = i64::try_from(text.len()).map_err(|_| {
                    FsError::new(ErrorCode::InvalidInput, "inline content size exceeds i64")
                })?;
                if self.size_bytes != actual_size {
                    return Err(FsError::new(
                        ErrorCode::InvalidInput,
                        "inline content size does not match size_bytes",
                    ));
                }
                let actual_hash = sha256_hex(text.as_bytes());
                if self.content_hash != actual_hash {
                    return Err(FsError::new(
                        ErrorCode::InvalidInput,
                        "inline content hash does not match content_text",
                    ));
                }
            }
            RevisionContent::External { content_key } => {
                if !is_valid_object_key(content_key) {
                    return Err(FsError::new(
                        ErrorCode::InvalidPath,
                        format!("invalid external content key: {content_key:?}"),
                    ));
                }
                match self.content_ownership {
                    ContentOwnership::Managed => {
                        if self.integrity_status != IntegrityStatus::Verified {
                            return Err(FsError::new(
                                ErrorCode::InvalidInput,
                                "managed external content must be verified",
                            ));
                        }
                        let expected = format!("content/{}", self.content_hash);
                        if content_key != &expected {
                            return Err(FsError::new(
                                ErrorCode::InvalidInput,
                                format!("managed external content key must be {expected}"),
                            ));
                        }
                    }
                    ContentOwnership::Borrowed => {
                        if content_key == "content"
                            || content_key.starts_with("content/")
                            || content_key == "staging"
                            || content_key.starts_with("staging/")
                        {
                            return Err(FsError::new(
                                ErrorCode::InvalidInput,
                                "borrowed content cannot use the reserved content/ or staging/ \
                                 prefix",
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// 供 adapter 幂等记录使用的稳定、短请求表示。
    ///
    /// 内容正文由 `content_hash` 代表，避免把文件内容复制进 `op_log.detail`；其余会
    /// 影响结果的字段全部纳入，防止同键下 MIME、CAS base 或状态变化被误判为重放。
    #[must_use]
    pub fn request_fingerprint(&self) -> String {
        serde_json::json!({
            "base": self.base_revision_id,
            "hash": self.content_hash,
            "mime": self.mime_type,
            "integrity": self.integrity_status.as_str(),
            "operation": self.operation.as_str(),
            "ownership": self.content_ownership.as_str(),
            "size": self.size_bytes,
            "status": self.status.as_str(),
            "storage": self.content.storage().as_str(),
        })
        .to_string()
    }
}

pub(super) fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_valid_object_key(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with('/')
        && !key.contains('\0')
        && key
            .split('/')
            .all(|segment| !segment.is_empty() && !matches!(segment, "." | ".."))
}

fn sha256_hex(data: &[u8]) -> String {
    use std::fmt::Write as _;

    use sha2::Digest as _;

    let mut hasher = sha2::Sha256::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .fold(String::new(), |mut output, byte| {
            let _ = write!(output, "{byte:02x}");
            output
        })
}

/// 数据库方言（用于 `dialect_mismatch` 错误的双方方言名）。
///
/// 这是**封闭集合**：新增方言是破坏性变更（所有 match 处编译期暴露），有意不加
/// `#[non_exhaustive]`——port 的实现方集在 v1 就是 postgres/sqlite 两个。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    /// PostgreSQL（契约要求 ≥ 15）。
    Postgres,
    /// SQLite。
    Sqlite,
}

impl Dialect {
    /// 方言的稳定名称。
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Sqlite => "sqlite",
        }
    }
}

impl fmt::Display for Dialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 操作种类（契约 `op_log.op`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    /// 新建节点。
    Create,
    /// 写内容（新 revision）。
    Write,
    /// 建目录。
    Mkdir,
    /// 移动/重命名。
    Move,
    /// 软删除。
    Delete,
    /// 恢复软删除。
    Restore,
    /// staging 提交（P2）。
    Commit,
    /// 撤销到历史版本。
    Undo,
}

impl OpKind {
    /// 契约中的文本形式。
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Write => "write",
            Self::Mkdir => "mkdir",
            Self::Move => "move",
            Self::Delete => "delete",
            Self::Restore => "restore",
            Self::Commit => "commit",
            Self::Undo => "undo",
        }
    }
}

impl TryFrom<&str> for OpKind {
    type Error = crate::error::FsError;
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "create" => Ok(Self::Create),
            "write" => Ok(Self::Write),
            "mkdir" => Ok(Self::Mkdir),
            "move" => Ok(Self::Move),
            "delete" => Ok(Self::Delete),
            "restore" => Ok(Self::Restore),
            "commit" => Ok(Self::Commit),
            "undo" => Ok(Self::Undo),
            other => Err(crate::error::FsError::new(
                crate::error::ErrorCode::Internal,
                format!("unknown op kind from database: {other:?}"),
            )),
        }
    }
}

impl fmt::Display for OpKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 操作日志条目（契约 `op_log` 行，append-only）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OpEntry {
    /// 日志 id（UUIDv7，时间有序）。
    pub log_id: Uuid,
    /// 所属 workspace。
    pub workspace_id: Uuid,
    /// 受影响节点（若有）。
    pub node_id: Option<Uuid>,
    /// 操作种类。
    pub op: OpKind,
    /// 操作者标识。
    pub actor: Option<String>,
    /// 调用方幂等键。
    pub idempotency_key: Option<String>,
    /// 操作前版本（若有）。
    pub from_revision_id: Option<Uuid>,
    /// 操作后版本（若有）。
    pub to_revision_id: Option<Uuid>,
    /// 附加细节（含请求指纹，见 [`OpEntry::fingerprint`]）。
    pub detail: serde_json::Value,
    /// 发生时间。
    pub created_at: DateTime<Utc>,
}

impl OpEntry {
    /// 请求指纹在 `detail` 中的 JSON 键名（幂等冲突检测用）。
    pub const FINGERPRINT_KEY: &'static str = "request_fingerprint";

    /// 从 `detail` 读取请求指纹。
    #[must_use]
    pub fn fingerprint(&self) -> Option<&str> {
        self.detail
            .get(Self::FINGERPRINT_KEY)
            .and_then(serde_json::Value::as_str)
    }

    /// 全字段构造。
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        log_id: Uuid,
        workspace_id: Uuid,
        node_id: Option<Uuid>,
        op: OpKind,
        actor: Option<String>,
        idempotency_key: Option<String>,
        from_revision_id: Option<Uuid>,
        to_revision_id: Option<Uuid>,
        detail: serde_json::Value,
        created_at: DateTime<Utc>,
    ) -> Self {
        Self {
            log_id,
            workspace_id,
            node_id,
            op,
            actor,
            idempotency_key,
            from_revision_id,
            to_revision_id,
            detail,
            created_at,
        }
    }
}

/// op_log 查询过滤器。
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct OpFilter {
    /// 按节点过滤。
    pub node_id: Option<Uuid>,
    /// 按操作种类过滤。
    pub op: Option<OpKind>,
    /// 按操作者过滤。
    pub actor: Option<String>,
    /// 只返回 `log_id` 晚于该水位的条目（0013 undo_to 的水位窗口）。
    pub after: Option<Uuid>,
    /// 按调用方幂等键过滤（批次重放定位，0013）。
    pub idempotency_key: Option<String>,
    /// 返回条数上限。
    pub limit: Option<u32>,
}

impl OpFilter {
    /// 空过滤器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 按节点过滤。
    #[must_use]
    pub fn with_node(mut self, id: Uuid) -> Self {
        self.node_id = Some(id);
        self
    }

    /// 按操作种类过滤。
    #[must_use]
    pub fn with_op(mut self, op: OpKind) -> Self {
        self.op = Some(op);
        self
    }

    /// 只返回 `log_id` 晚于该水位的条目。
    #[must_use]
    pub fn with_after(mut self, watermark: Uuid) -> Self {
        self.after = Some(watermark);
        self
    }

    /// 按调用方幂等键过滤。
    #[must_use]
    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// 按操作者过滤。
    #[must_use]
    pub fn with_actor(mut self, actor: impl Into<String>) -> Self {
        self.actor = Some(actor.into());
        self
    }

    /// 返回条数上限。
    #[must_use]
    pub fn with_limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }
}

// ---------- savepoint / 会话级 undo（0013） ----------

/// 一条 op_log 写入（0013 `undo_to` 的批次 marker 等核心编排场景；`DbAdapter::log_operation`
/// 的载荷）。
#[derive(Clone, Debug, typed_builder::TypedBuilder)]
#[non_exhaustive]
pub struct OpLogWrite {
    /// 受影响节点（若有）。
    #[builder(default, setter(strip_option))]
    pub node: Option<Uuid>,
    /// 操作种类。
    pub op: OpKind,
    /// 操作者。
    #[builder(setter(into))]
    pub actor: String,
    /// 调用方幂等键。
    #[builder(default, setter(strip_option, into))]
    pub idempotency_key: Option<String>,
    /// 操作前版本（若有）。
    #[builder(default, setter(strip_option))]
    pub from_revision: Option<Uuid>,
    /// 操作后版本（若有）。
    #[builder(default, setter(strip_option))]
    pub to_revision: Option<Uuid>,
    /// 附加细节。
    pub detail: serde_json::Value,
}

/// savepoint：一个轻量水位 token（当前最大 `op_log.log_id`，UUIDv7 时间有序）。
/// 服务端零存储——op_log 本身就是全部状态；调用方可持久化。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Savepoint {
    /// 所属 workspace。
    pub workspace: Uuid,
    /// 水位（含）之前的 op 不受 `undo_to` 影响。
    pub watermark: Uuid,
    /// 创建时间（展示用）。
    pub created_at: DateTime<Utc>,
}

impl Savepoint {
    /// 由持久化的分量重建 token（0013：serde JSON 是传输形状，本构造器是调用方
    /// 侧的程序化入口；0022 Phase 7）。
    #[must_use]
    pub const fn new(workspace: Uuid, watermark: Uuid, created_at: DateTime<Utc>) -> Self {
        Self {
            workspace,
            watermark,
            created_at,
        }
    }
}

/// 冲突处理策略（0013 D3）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ConflictPolicy {
    /// 跳过冲突节点并入报告（默认；能倒回多少算多少 + 如实报告）。
    #[default]
    Skip,
    /// 任一冲突即整批回滚（全批一个事务边界）。
    Abort,
}

/// `undo_to` 选项。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UndoOpts {
    /// 批次幂等键：重放返回首次报告，不重复补偿。
    pub idempotency_key: Option<String>,
    /// 冲突策略。
    pub on_conflict: ConflictPolicy,
}

impl UndoOpts {
    /// 默认选项（Skip + 无幂等键）。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 携带批次幂等键。
    #[must_use]
    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// 设置冲突策略。
    #[must_use]
    pub fn with_conflict_policy(mut self, policy: ConflictPolicy) -> Self {
        self.on_conflict = policy;
        self
    }
}

/// 一条已完成补偿的记录。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RevertedOp {
    /// 被补偿的原 op 的 log_id。
    pub source_log_id: Uuid,
    /// 补偿 op 的种类。
    pub op: OpKind,
    /// 目标节点。
    pub node_id: Option<Uuid>,
    /// 补偿 op 的派生幂等键（`{batch}:undo-comp:{source_log_id}`——op_log 行的精确定位）。
    pub compensation_idempotency_key: Option<String>,
}

/// 一个冲突（目标当前状态 ≠ 水位后 op 序列推出的应有状态）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UndoConflict {
    /// 被跳过的原 op 的 log_id。
    pub source_log_id: Uuid,
    /// 原 op 的种类。
    pub op: OpKind,
    /// 目标节点。
    pub node_id: Option<Uuid>,
    /// 期望状态描述。
    pub expected: String,
    /// 实际状态描述。
    pub actual: String,
}

/// `undo_to` 的报告。`completed=false` 且 conflicts 非空 = 部分完成（Skip）
/// 或整批回滚（Abort——此时 reverted 恒为空且报告如实标记）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UndoReport {
    /// 已完成的补偿（按补偿执行顺序）。
    pub reverted: Vec<RevertedOp>,
    /// 冲突（按检出顺序）。
    pub conflicts: Vec<UndoConflict>,
    /// 是否全部补偿完成（无冲突）。
    pub completed: bool,
}

/// 操作者身份（写入 `revisions.actor` / `op_log.actor`）。
///
/// 文本形式：`agent:<session>/<turn>`、`user:<id>`、`system`。
///
/// 验证型 newtype（与 [`crate::WorkspacePath`] 同构）：构造即验证，拒绝空文本与
/// Unicode `Cc` 控制字符。该校验承载 INV-1b（`specs/feat/0009` §4.1）——actor 由
/// 宿主传入且会被 `log` 渲染成 TSV 字段，含 `\n` / `\t` 的 actor 能伪造出 agent
/// 会误信的假审计行。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[non_exhaustive]
pub struct Actor {
    /// 序列化后的身份字符串。
    id: String,
}

impl Actor {
    /// agent 身份（session/turn 级溯源）。
    pub fn agent(session: &str, turn: &str) -> Result<Self, FsError> {
        validate_actor_component(session, "session")?;
        validate_actor_component(turn, "turn")?;
        Ok(Self {
            id: format!("agent:{session}/{turn}"),
        })
    }

    /// 人类用户身份。
    pub fn user(id: &str) -> Result<Self, FsError> {
        validate_actor_component(id, "user id")?;
        Ok(Self {
            id: format!("user:{id}"),
        })
    }

    /// 系统进程身份。常量文本，不可能非法，故保持中缀。
    #[must_use]
    pub fn system() -> Self {
        Self {
            id: "system".to_string(),
        }
    }

    /// 从已格式化的字符串构造（不解释格式，但仍校验字符集）。
    ///
    /// 这是 SDK 与 DB 行解码共用的入口：调用方自带格式约定，HoltFS 只保证
    /// 渲染安全性。
    pub fn raw(id: impl Into<String>) -> Result<Self, FsError> {
        let id = id.into();
        validate_actor_component(&id, "actor")?;
        Ok(Self { id })
    }

    /// 文本形式。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.id
    }
}

/// actor 文本片段的共享校验：非空且无控制字符。
fn validate_actor_component(value: &str, field: &str) -> Result<(), FsError> {
    if value.is_empty() {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("actor {field} must not be empty"),
        )
        .with_constraint("actor"));
    }
    if value.chars().any(char::is_control) {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("actor {field} must not contain control characters"),
        )
        .with_hint("control characters are rejected, not escaped; remove them from the actor")
        .with_constraint("actor"));
    }
    Ok(())
}

impl<'de> Deserialize<'de> for Actor {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            id: String,
        }
        let raw = Raw::deserialize(deserializer)?;
        Self::raw(raw.id).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.id)
    }
}

#[derive(Clone)]
pub(crate) struct SemanticFingerprint(String);

impl SemanticFingerprint {
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }

    /// 文本视图（字段级借用场景的零拷贝访问）。
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// 操作上下文：每一次写操作穿过全部层时携带的身份与幂等信息。
///
/// `tx` 字段是「同事务域」的实现机制（spike-external-transaction-handle）：
/// `None` = HoltFS 自治事务（单 op 单事务）；`Some` = 加入宿主事务，宿主回滚
/// 时 HoltFS 的写入一并消失。宿主必须传**解引用后的方言连接**（`&mut *tx`），
/// 由 adapter 内 downcast；方言不匹配返回 `dialect_mismatch` 结构化错误。
pub struct OpCtx<'t> {
    /// 操作者身份。
    pub actor: Actor,
    /// 调用方幂等键；`Some` 时同键重放返回首次结果、异指纹报 `idempotency_conflict`。
    pub idempotency_key: Option<String>,
    /// Core-orchestrated semantic fingerprint used when one L1 operation may dispatch to
    /// different adapter primitives across retries (for example create-then-overwrite).
    /// Low-level callers normally leave this as `None`.
    pub(crate) semantic_fingerprint: Option<SemanticFingerprint>,
    /// Core-supplied node ceiling, enforced by adapters under the workspace tree lock.
    pub(crate) max_nodes_per_workspace: Option<NonZeroU64>,
    /// 宿主事务句柄（解引用后的方言连接）。
    pub tx: Option<&'t mut (dyn Any + Send)>,
}

impl fmt::Debug for OpCtx<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpCtx")
            .field("actor", &self.actor)
            .field("idempotency_key", &self.idempotency_key)
            .field(
                "semantic_fingerprint",
                &self
                    .semantic_fingerprint
                    .as_ref()
                    .map(|_| "<core semantic fingerprint>"),
            )
            .field("max_nodes_per_workspace", &self.max_nodes_per_workspace)
            .field("tx", &self.tx.as_ref().map(|_| "<host tx>"))
            .finish()
    }
}

impl<'t> OpCtx<'t> {
    /// 自治事务上下文（单 op 单事务）。
    #[must_use]
    pub fn autonomous(actor: Actor) -> Self {
        Self {
            actor,
            idempotency_key: None,
            semantic_fingerprint: None,
            max_nodes_per_workspace: None,
            tx: None,
        }
    }

    /// 带幂等键的自治事务上下文。
    #[must_use]
    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// Core-generated fingerprint for adapter idempotency checks.
    #[doc(hidden)]
    #[must_use]
    pub fn semantic_fingerprint(&self) -> Option<&str> {
        self.semantic_fingerprint
            .as_ref()
            .map(|fingerprint| fingerprint.0.as_str())
    }

    /// Attach a strict per-workspace node ceiling for adapter-side enforcement.
    #[doc(hidden)]
    #[must_use]
    pub fn with_max_nodes_per_workspace(mut self, limit: NonZeroU64) -> Self {
        self.max_nodes_per_workspace = Some(limit);
        self
    }

    /// Adapter-visible node ceiling carried by this operation.
    #[doc(hidden)]
    #[must_use]
    pub const fn max_nodes_per_workspace(&self) -> Option<NonZeroU64> {
        self.max_nodes_per_workspace
    }

    /// 加入宿主事务的上下文。`tx` 必须是解引用后的方言连接（`&mut *tx`）。
    #[must_use]
    pub fn in_host_tx(actor: Actor, tx: &'t mut (dyn Any + Send)) -> Self {
        Self {
            actor,
            idempotency_key: None,
            semantic_fingerprint: None,
            max_nodes_per_workspace: None,
            tx: Some(tx),
        }
    }
}

/// 数据库读取上下文。
///
/// 自治读取从 adapter 连接池获取连接；事务内读取复用宿主传入的方言连接，
/// 因而可以看见同一事务中尚未提交的前序写入。与 [`OpCtx`] 分离是为了避免把
/// actor/幂等键错误地扩散到只读端口。
pub struct DbReadCtx<'t> {
    /// 宿主事务句柄（解引用后的方言连接）。
    pub tx: Option<&'t mut (dyn Any + Send)>,
}

impl fmt::Debug for DbReadCtx<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbReadCtx")
            .field("tx", &self.tx.as_ref().map(|_| "<host tx>"))
            .finish()
    }
}

impl<'t> DbReadCtx<'t> {
    /// 从 adapter 连接池读取已提交状态。
    #[must_use]
    pub const fn autonomous() -> Self {
        Self { tx: None }
    }

    /// 在宿主事务连接上读取，包括该事务尚未提交的前序写入。
    #[must_use]
    pub fn in_host_tx(tx: &'t mut (dyn Any + Send)) -> Self {
        Self { tx: Some(tx) }
    }

    /// 为一次短生命周期调用重新借用当前读取上下文。
    #[must_use]
    pub fn reborrow(&mut self) -> DbReadCtx<'_> {
        DbReadCtx {
            tx: self.tx.as_deref_mut(),
        }
    }
}

/// `find`/`list` 的结果项（节点 + 其当前 revision 摘要）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct NodeEntry {
    /// 节点。
    pub node: Node,
    /// 解析后的 workspace 绝对路径。
    pub path: WorkspacePath,
}

/// `grep` 命中。**行级粒度**（行号从 1 起）；file 级命中见 [`NodeEntry`]（adapter 的
/// SQL 下推只到「哪些文件命中」，行号由 core 在读到 inline 内容后计算——见
/// 设计文档 §7 grep 语义）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct GrepHit {
    /// 命中的文件节点。
    pub node: Node,
    /// 命中文件在 workspace 内的绝对路径。
    pub path: WorkspacePath,
    /// 命中行（行号从 1 起）。
    pub line_number: u64,
    /// 命中行内容。
    pub line: String,
}

impl NodeEntry {
    /// 全字段构造。
    #[must_use]
    pub fn new(node: Node, path: WorkspacePath) -> Self {
        Self { node, path }
    }
}

impl GrepHit {
    /// 全字段构造。
    #[must_use]
    pub fn new(node: Node, path: WorkspacePath, line_number: u64, line: String) -> Self {
        Self {
            node,
            path,
            line_number,
            line,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_kind_roundtrip() {
        for kind in [NodeKind::File, NodeKind::Directory] {
            let s = kind.as_str();
            assert_eq!(NodeKind::try_from(s).unwrap(), kind);
        }
    }

    #[test]
    fn actor_formats() {
        assert_eq!(Actor::agent("s1", "t2").unwrap().as_str(), "agent:s1/t2");
        assert_eq!(Actor::user("u42").unwrap().as_str(), "user:u42");
        assert_eq!(Actor::system().as_str(), "system");
        assert_eq!(Actor::agent("s1", "t2").unwrap().to_string(), "agent:s1/t2");
        assert_eq!(Actor::raw("custom:id").unwrap().as_str(), "custom:id");
    }

    // INV-1b：actor 由宿主传入且被 `log` 渲染成 TSV 字段，控制字符能伪造审计行。
    #[test]
    fn actor_rejects_control_characters_and_empty() {
        for (session, turn) in [("s\n1", "t"), ("s", "t\t2"), ("", "t"), ("s", "")] {
            let error = Actor::agent(session, turn).expect_err("must reject");
            assert_eq!(error.code, ErrorCode::InvalidInput);
            assert_eq!(error.constraint.as_deref(), Some("actor"));
        }
        for id in ["u\n42", "u\u{7f}", ""] {
            assert!(Actor::user(id).is_err(), "user id {id:?} must be rejected");
            assert!(Actor::raw(id).is_err(), "raw actor {id:?} must be rejected");
        }
    }

    // 反序列化是第二条构造路径，必须与构造器同样严格，否则 newtype 不变量可绕过。
    #[test]
    fn actor_deserialization_validates() {
        let clean = serde_json::to_string(&Actor::system()).unwrap();
        assert_eq!(
            serde_json::from_str::<Actor>(&clean).unwrap(),
            Actor::system()
        );
        assert!(serde_json::from_str::<Actor>(r#"{"id":"agent:a\nb/c"}"#).is_err());
        assert!(serde_json::from_str::<Actor>(r#"{"id":""}"#).is_err());
    }

    #[test]
    fn revision_content_storage_mapping() {
        let inline = RevisionContent::Inline { text: "x".into() };
        let external = RevisionContent::External {
            content_key: "content/abc".into(),
        };
        assert_eq!(inline.storage(), Storage::Inline);
        assert_eq!(external.storage(), Storage::External);
        assert_eq!(Storage::Inline.as_str(), "inline");
        assert_eq!(RevisionStatus::Committed.as_str(), "committed");
        assert_eq!(OpKind::Move.as_str(), "move");
    }

    #[test]
    fn op_entry_fingerprint_from_detail() {
        let entry = OpEntry {
            log_id: Uuid::now_v7(),
            workspace_id: Uuid::new_v4(),
            node_id: None,
            op: OpKind::Write,
            actor: Some("agent:s/t".into()),
            idempotency_key: Some("k1".into()),
            from_revision_id: None,
            to_revision_id: None,
            detail: serde_json::json!({ "request_fingerprint": "fp123" }),
            created_at: Utc::now(),
        };
        assert_eq!(entry.fingerprint(), Some("fp123"));
    }

    #[test]
    fn committed_revision_validation_rejects_inconsistent_content() {
        let valid = NewRevision::inline_text("hello", "text/plain");
        valid.validate_committed().expect("valid inline revision");

        let mut bad_size = valid.clone();
        bad_size.size_bytes += 1;
        assert_eq!(
            bad_size
                .validate_committed()
                .expect_err("size mismatch")
                .code,
            crate::ErrorCode::InvalidInput
        );

        let mut bad_hash = valid.clone();
        bad_hash.content_hash = "0".repeat(64);
        assert_eq!(
            bad_hash
                .validate_committed()
                .expect_err("hash mismatch")
                .code,
            crate::ErrorCode::InvalidInput
        );

        let mut bad_operation = valid;
        bad_operation.operation = OpKind::Delete;
        assert_eq!(
            bad_operation
                .validate_committed()
                .expect_err("invalid revision operation")
                .code,
            crate::ErrorCode::InvalidInput
        );

        let bad_mime = NewRevision::inline_text("hello", "text/plain\tinvalid");
        assert_eq!(
            bad_mime
                .validate_committed()
                .expect_err("MIME control character")
                .code,
            crate::ErrorCode::InvalidInput
        );
    }

    #[test]
    fn request_fingerprint_covers_metadata_and_cas_base() {
        let base = NewRevision::inline_text("same", "text/plain");
        let mut changed_mime = base.clone();
        changed_mime.mime_type = "text/markdown".to_string();
        let changed_base = base.clone().with_base_revision(Uuid::new_v4());
        let changed_operation = base.clone().with_operation(OpKind::Undo);
        let changed_provenance = base
            .clone()
            .with_provenance(IntegrityStatus::Declared, ContentOwnership::Borrowed);

        assert_ne!(
            base.request_fingerprint(),
            changed_mime.request_fingerprint()
        );
        assert_ne!(
            base.request_fingerprint(),
            changed_base.request_fingerprint()
        );
        assert_ne!(
            base.request_fingerprint(),
            changed_operation.request_fingerprint()
        );
        assert_ne!(
            base.request_fingerprint(),
            changed_provenance.request_fingerprint()
        );
    }

    #[test]
    fn revision_provenance_rejects_illegal_combinations() {
        let inline_borrowed = NewRevision::inline_text("same", "text/plain")
            .with_provenance(IntegrityStatus::Verified, ContentOwnership::Borrowed);
        assert_eq!(
            inline_borrowed
                .validate_committed()
                .expect_err("inline borrowed content is invalid")
                .code,
            crate::ErrorCode::InvalidInput
        );

        let borrowed_reserved = NewRevision::new(
            None,
            RevisionContent::External {
                content_key: format!("content/{}", "a".repeat(64)),
            },
            "a".repeat(64),
            1,
            "application/octet-stream".to_string(),
            RevisionStatus::Committed,
        )
        .with_provenance(IntegrityStatus::Declared, ContentOwnership::Borrowed);
        assert_eq!(
            borrowed_reserved
                .validate_committed()
                .expect_err("borrowed content cannot use managed prefixes")
                .code,
            crate::ErrorCode::InvalidInput
        );
    }
}
