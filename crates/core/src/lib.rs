//! holtfs-core — HoltFS 核心。
//!
//! 职责（见 `specs/feat/0001-holtfs-design.md` §8）：
//! - 树模型与路径解析（parent_id 邻接表）
//! - L0 op 原语（`ops`）：resolve/create_node/write_revision/move_node/soft_delete 等
//! - L1 语义接口（`fs`）：read/write/mkdir/move/remove/list/find/grep/stat/url/log/undo
//! - op log 审计、结构化错误 `FsError`、配置 `FsConfig`
//!
//! 依赖方向（不可反转）：`shell` → `core` → adapters（`holtfs-db` / `holtfs-storage`）。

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
