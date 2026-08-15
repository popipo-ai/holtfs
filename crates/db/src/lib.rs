//! holtfs-db — 数据库 adapter。
//!
//! 职责（见设计文档 §7）：`DbAdapter` 语义操作级 trait + PostgreSQL / SQLite 实现。
//!
//! 约束：
//! - **不含迁移逻辑**——本 crate 假设 schema 契约已满足（见 §5 Schema 契约与迁移分层）， 契约由
//!   `holtfs-schema` 提供；runtime 只读检查契约版本，永不执行 DDL。
//! - 全异步：禁止同步阻塞方法，任何实现不得 `block_on`。

#![forbid(unsafe_code)]

/// 返回 crate 版本号（骨架占位，P1 起被真实 API 取代）。
#[must_use]
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_set() {
        assert!(!version().is_empty());
    }
}
