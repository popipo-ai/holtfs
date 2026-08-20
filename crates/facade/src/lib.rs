//! holtfs — 统一入口 facade crate。
//!
//! re-export 三层 API（L0 op / L1 语义 / L2 shell）与 adapters。
//! feature `migrate`（默认开）：[`open_with_migration`] = `ensure_schema()` + `open()`
//! 的显式组合（设计文档 §5.4）——组合在 facade，不纠缠进 core。

#![forbid(unsafe_code)]

pub use holtfs_core::*; // 三层 API + 领域类型 + port trait
pub use holtfs_db::{PostgresAdapter, SqliteAdapter};
pub use holtfs_storage::{LocalFsAdapter, MemoryAdapter, S3Adapter};

/// 契约版本检查 + 缺失时迁移（feature `migrate` 的组合入口）。
///
/// 这是「组合」而非「纠缠」——core 不知道 provision 机制，本函数只在
/// facade 层把 `holtfs_schema::migrate` 与 `holtfs_schema::schema_version`
/// 串起来（设计文档 §5.4）。
#[cfg(feature = "migrate")]
pub async fn open_with_migration(
    conn: &mut sqlx::AnyConnection,
    dialect: Dialect,
    schema: &str,
) -> Result<(), FsError> {
    holtfs_schema::migrate(conn, dialect, schema).await?;
    Ok(())
}
