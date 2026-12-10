//! holtfs-db — 数据库 adapter。
//!
//! 职责（见设计文档 §7）：`holtfs_core::ports::DbAdapter` 的 PostgreSQL / SQLite 实现。
//!
//! 约束：
//! - **不含迁移逻辑**——本 crate 假设 schema 契约已满足（见 §5 Schema 契约与迁移分层）， 契约由
//!   `holtfs-schema` 提供；facade/runtime 入口只读检查契约版本，永不由本 crate 执行 DDL。
//! - 全异步：禁止同步阻塞方法，任何实现不得 `block_on`。
//! - P1 写方法单事务原子性：幂等指纹检查 → 数据变更 → op log 写入；
//! - P2 staging/upload 状态机在 session/request 锁与 workspace tree 锁内复用 P1
//!   savepoint，终态结果和文件树变更同事务提交。

#![forbid(unsafe_code)]

pub mod error;
pub mod postgres;
mod shared;
pub mod sqlite;
mod staging;

pub use postgres::{PgRpcAdapter, PostgresAdapter, SUPPORTED_KERNEL_CONTRACT_VERSION};
pub use sqlite::SqliteAdapter;
