//! holtfs-core — HoltFS 核心。
//!
//! 职责（见 `specs/feat/0001-holtfs-design.md` §8）：
//! - 树模型与路径解析（parent_id 邻接表）
//! - L0 op 原语（`ops`）：resolve/create_node/write_revision/move_node/soft_delete 等
//! - L1 语义接口（`fs`）：read/write/mkdir/move/remove/list/find/grep/stat/url/log/undo
//! - op log 审计、结构化错误 `FsError`、配置 `FsConfig`
//!
//! 依赖方向（不可反转）：port trait（[`ports::DbAdapter`] / [`ports::StorageAdapter`]）
//! 与领域类型定义在本 crate；adapter 实现 crate（`holtfs-db` / `holtfs-storage`）
//! 依赖本 crate；调用方向是 `shell → core → adapters`。

#![forbid(unsafe_code)]

pub mod config;
pub mod error;
pub mod path;
pub mod ports;
pub mod types;

pub use config::{DbConfig, FsConfig, Limits, S3Config, StorageBackend, StorageConfig};
pub use error::{ErrorCode, FsError};
pub use path::{MAX_SEGMENT_LEN, WorkspacePath};
pub use ports::{DbAdapter, Dialect, StorageAdapter, StorageCaps};
pub use types::{
    Actor, GrepHit, NewRevision, Node, NodeEntry, NodeKind, OpCtx, OpEntry, OpFilter, OpKind,
    Revision, RevisionContent, RevisionStatus, Storage,
};
