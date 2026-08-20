//! holtfs — 统一入口 facade crate。
//!
//! P1 re-export L0/L1 API 与 DB/storage adapters；L2 shell 在后续阶段接入。
//! feature `migrate`（默认开）提供 [`open_with_migration`]，在调用方构造 adapter
//! 前显式完成迁移与只读契约检查；provision 逻辑不进入 core 或 DB adapter。

#![forbid(unsafe_code)]

pub use holtfs_core::*; // 三层 API + 领域类型 + port trait
pub use holtfs_db::{PostgresAdapter, SqliteAdapter};
pub use holtfs_storage::{LocalFsAdapter, MemoryAdapter, S3Adapter};

/// 应用迁移并检查 runtime 所需契约版本（feature `migrate` 的组合入口）。
///
/// 本函数只准备调用方提供的连接，不构造 adapter 或 [`WorkspaceFs`]。core 不知道
/// provision 机制，DB adapter 也不执行 DDL（设计文档 §5.4）。
#[cfg(feature = "migrate")]
pub async fn open_with_migration(
    conn: &mut sqlx::AnyConnection,
    dialect: Dialect,
    schema: &str,
) -> Result<(), FsError> {
    holtfs_schema::migrate(conn, dialect, schema).await?;
    holtfs_schema::ensure_schema(conn, dialect, schema).await
}
