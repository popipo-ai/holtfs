//! holtfs-schema — schema 契约与迁移（设计文档 §5）。
//!
//! 职责：
//! - 内嵌双方言规范 DDL（`migrations/postgres/`、`migrations/sqlite/`）， 唯一事实源为
//!   `specs/schema/0001-contract.md`
//! - `SCHEMA_VERSION` 常量（整数递增，runtime 要求最低版本）
//! - `migrate()` / `status()` / `verify()` API
//!
//! 本 crate 是唯一允许执行 DDL 的地方；`holtfs-db` 与 `holtfs-core` 对 provision 机制零感知。

#![forbid(unsafe_code)]

/// 当前 schema 契约版本（占位；P0 产出契约文档后生效）。
pub const SCHEMA_VERSION: i32 = 0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_version_starts_at_zero_before_contract_lands() {
        // P0 产出契约文档后，SCHEMA_VERSION 升为 1；此处钉住占位语义。
        assert_eq!(SCHEMA_VERSION, 0);
    }
}
