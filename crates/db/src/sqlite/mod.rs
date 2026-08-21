//! SQLite 后端的 `DbAdapter` 实现。
//!
//! 约束（契约 §5 / AGENTS.md 规则 3、4）：
//! - 不含迁移逻辑——假设契约已满足，永不执行 DDL；
//! - 全异步（sqlx `SqlitePool`，无 `block_on`）；
//! - 单 op 写入与 staging/upload 终态转换均保持各自的事务原子性；
//! - `OpCtx.tx` 为 `Some` 时加入宿主事务（downcast 到 `SqliteConnection`， 方言不匹配返回
//!   `dialect_mismatch`）。

mod adapter;
mod conn;
mod row;

pub use adapter::SqliteAdapter;
