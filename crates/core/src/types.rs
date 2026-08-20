//! 核心领域类型（anchor spec §6 数据模型、`specs/schema/0001-contract.md` 的 Rust 映射）。
//!
//! 这些类型同时是三个层次的共享词汇：L0 ops、L1 语义接口、port trait
//! （`crate::ports`）的方法签名。字段与契约 v1 的列一一对应；任何 schema 变更
//! 必须先走契约版本升级（AGENTS.md 规则 4）。

use std::{any::Any, fmt};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::path::WorkspacePath;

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
    /// 状态。
    pub status: RevisionStatus,
    /// 写入者标识（如 `agent:<session>/<turn>`）。
    pub actor: Option<String>,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
}

/// 新建 revision 的输入（`create_node` / `write_revision` 的内容部分）。
#[derive(Clone, Debug, PartialEq, Eq)]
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
    /// 初始状态（通常为 committed；staging 流程 P2 落地）。
    pub status: RevisionStatus,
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
    /// 返回条数上限。
    pub limit: Option<u32>,
}

/// 操作者身份（写入 `revisions.actor` / `op_log.actor`）。
///
/// 文本形式：`agent:<session>/<turn>`、`user:<id>`、`system`。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Actor {
    /// 序列化后的身份字符串。
    id: String,
}

impl Actor {
    /// agent 身份（session/turn 级溯源）。
    #[must_use]
    pub fn agent(session: &str, turn: &str) -> Self {
        Self {
            id: format!("agent:{session}/{turn}"),
        }
    }

    /// 人类用户身份。
    #[must_use]
    pub fn user(id: &str) -> Self {
        Self {
            id: format!("user:{id}"),
        }
    }

    /// 系统进程身份。
    #[must_use]
    pub fn system() -> Self {
        Self {
            id: "system".to_string(),
        }
    }

    /// 从已格式化的字符串构造（信任调用方格式）。
    #[must_use]
    pub fn raw(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }

    /// 文本形式。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.id
    }
}

impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.id)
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
    /// 宿主事务句柄（解引用后的方言连接）。
    pub tx: Option<&'t mut (dyn Any + Send)>,
}

impl fmt::Debug for OpCtx<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpCtx")
            .field("actor", &self.actor)
            .field("idempotency_key", &self.idempotency_key)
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
            tx: None,
        }
    }

    /// 带幂等键的自治事务上下文。
    #[must_use]
    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// 加入宿主事务的上下文。`tx` 必须是解引用后的方言连接（`&mut *tx`）。
    #[must_use]
    pub fn in_host_tx(actor: Actor, tx: &'t mut (dyn Any + Send)) -> Self {
        Self {
            actor,
            idempotency_key: None,
            tx: Some(tx),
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

/// `grep` 命中（file 级；行级细化在 core 的 L1 完成，见设计文档 §7 grep 语义）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct GrepHit {
    /// 命中的文件节点。
    pub node: Node,
    /// 命中行（行号从 1 起）。
    pub line_number: u64,
    /// 命中行内容。
    pub line: String,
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
        assert_eq!(Actor::agent("s1", "t2").as_str(), "agent:s1/t2");
        assert_eq!(Actor::user("u42").as_str(), "user:u42");
        assert_eq!(Actor::system().as_str(), "system");
        assert_eq!(Actor::agent("s1", "t2").to_string(), "agent:s1/t2");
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
}
