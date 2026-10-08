//! holtfs-core — HoltFS 核心。
//!
//! 职责（见 `specs/feat/0001-holtfs-design.md` §8）：
//! - 树模型与路径解析（parent_id 邻接表）
//! - L0 op 原语（[`ops`]）：组合 port 的编排（inline/external 分流、hash 先行）
//! - L1 语义接口（[`fs`]）：`WorkspaceFs` —— tree/revision 操作与 staging/upload/adopt/GC
//!   lifecycle；`with_tx` 提供单 op 同事务域门面
//! - op log 审计、结构化错误 [`FsError`]、配置 [`FsConfig`]
//!
//! 依赖方向（不可反转）：port trait（[`ports::DbAdapter`] / [`ports::StorageAdapter`]）
//! 与领域类型定义在本 crate；adapter 实现 crate（`holtfs-db` / `holtfs-storage`）
//! 依赖本 crate；调用方向是 `shell → core → adapters`。

#![forbid(unsafe_code)]

pub mod capabilities;
pub mod config;
pub mod contract;
pub mod error;
pub mod fs;
pub mod layout;
mod lifecycle;
pub mod ops;
pub mod path;
pub mod ports;
pub mod types;
mod undo;

pub use capabilities::{Capabilities, PresignSupport, RevisionChain};
pub use config::{
    DbConfig, FsConfig, Limits, OssAddressingStyle, OssConfig, RuntimeOptions, S3Config,
    StorageBackend, StorageConfig, database_dialect, validate_schema_name,
};
pub use contract::{
    Bindability, CURRENT_ONLY_LAYOUT_CONTRACT_VERSION, ColumnUse, LAYOUT_CONTRACT_VERSION,
    LOGICAL_TABLES, LogicalColumn, LogicalFk, LogicalTable, SUPPORTED_LAYOUT_CONTRACT_VERSIONS,
    UseContext, grant_manifest, logical_fks, table as contract_table,
    table_for as contract_table_for,
};
pub use error::{ErrorCode, FsError};
pub use fs::{FileContent, NodeStat, ScopedFs, WorkspaceFs, WriteOpts};
pub use layout::{
    CurrentOnlyNodeColumns, DbLayout, FileGraphBinding, LayoutMode, MetadataColumns, NodeColumns,
    RevisionColumns, TableBinding, ValidatedCurrentOnlyFileGraph, ValidatedFileGraph,
    ValidatedFullFileGraph, ValidatedLayout, ValidatedTable, quote_pg_ident,
};
pub use lifecycle::StagingSession;
pub use path::{MAX_SEGMENT_LEN, WorkspacePath, validate_name_glob};
pub use ports::{ByteStream, DbAdapter, ObjectInfoStream, StorageAdapter, StorageCaps};
pub use types::{
    Actor, AdoptMode, ConflictPolicy, ContentDigest, ContentOwnership, ContentSnapshot,
    ContentWriteResult, CurrentContent, CurrentOnlyWriteReceipt, DbReadCtx, Dialect, GcFailure,
    GcOptions, GcReport, GrepHit, IntegrityStatus, MAX_REFERENCE_KEY_BATCH, NewRevision, NewUpload,
    Node, NodeEntry, NodeKind, ObjectInfo, ObjectLease, ObjectLocator, OpCtx, OpEntry, OpFilter,
    OpKind, OpLogWrite, RevertedOp, Revision, RevisionContent, RevisionStatus, Savepoint,
    StagedCommit, StagedOp, StagedOpRecord, StagedOpResult, StagingSessionInfo, StagingStatus,
    Storage, StoredUploadResult, UndoConflict, UndoOpts, UndoReport, UploadCommit, UploadRequest,
    UploadStatus, UploadTicket, is_reserved_object_key, validate_object_key,
    validate_object_prefix,
};
pub use undo::{savepoint, undo_to};
