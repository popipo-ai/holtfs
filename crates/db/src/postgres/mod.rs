//! PostgreSQL 后端的 `DbAdapter` 实现。
//!
//! 约束（契约 §5 / AGENTS.md 规则 3、4）：
//! - 不含迁移逻辑——假设契约已满足（PG ≥ 15，`NULLS NOT DISTINCT`），永不执行 DDL；
//! - 全异步（sqlx `PgPool`，无 `block_on`）；
//! - 单 op 写入与 staging/upload 终态转换均保持各自的事务原子性；
//! - `OpCtx.tx` 为 `Some` 时加入宿主事务（downcast 到 `PgConnection`， 方言不匹配返回
//!   `dialect_mismatch`）。
//!
//! 与 SQLite 实现的差异仅在方言层：`$n` 占位符、原生 UUID/TIMESTAMPTZ/JSONB、
//! `position()` 子串函数、`INSERT ... RETURNING`。

mod adapter;
mod conn;
mod locks;
mod plan;
mod row;
mod rpc_adapter;

pub use adapter::PostgresAdapter;
pub use rpc_adapter::{PgRpcAdapter, SUPPORTED_KERNEL_CONTRACT_VERSION};
