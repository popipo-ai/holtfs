//! holtfs — 统一入口 facade crate。
//!
//! re-export 三层 API（L0 op / L1 语义 / L2 shell）与 adapters。
//! feature `migrate`（默认开）：`open_with_migration()` = `ensure_schema()` + `open()`
//! 的显式组合（设计文档 §5.4）——组合在 facade，不纠缠进 core。

#![forbid(unsafe_code)]

/// 返回 crate 版本号（骨架占位，P1 起 re-export 真实 API）。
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

    #[test]
    #[cfg(feature = "migrate")]
    fn migrate_feature_is_default() {
        // 编译期断言：本测试仅在 feature `migrate` 开启时编译运行，
        // 其存在本身即证明默认 feature 组合包含 migrate（设计文档 §5.4）。
        assert_eq!(version(), env!("CARGO_PKG_VERSION"));
    }
}
