//! holtfs-db — 数据库 adapter。
//!
//! 职责（见设计文档 §7）：`holtfs_core::ports::DbAdapter` 的 PostgreSQL / SQLite 实现。
//!
//! 约束：
//! - **不含迁移逻辑**——本 crate 假设 schema 契约已满足（见 §5 Schema 契约与迁移分层）， 契约由
//!   `holtfs-schema` 提供；facade/runtime 入口只读检查契约版本，永不由本 crate 执行 DDL。
//! - 全异步：禁止同步阻塞方法，任何实现不得 `block_on`。
//! - 写方法单事务原子性：幂等指纹检查 → 数据变更 → op log 写入，同一事务。

#![forbid(unsafe_code)]

pub mod error;
pub mod postgres;
pub mod sqlite;

pub use postgres::PostgresAdapter;
pub use sqlite::SqliteAdapter;
