//! holtfs-shell — L2 shell 层（「抽象命令层」本体，设计文档 §8）。
//!
//! 职责：
//! - shell 字符串解析（词法/引号/管道/重定向，非完整 bash）
//! - `CommandRegistry`：所有命令经统一注册表分发（day 1 内建；`register_command` 自定义注册预留
//!   v1.1）
//! - 命令子集与 Unix 对齐的输出格式；stderr 单行 JSON 结构化错误
//!
//! 依赖方向：只依赖 `holtfs-core` 的 L1 语义接口，不得反向依赖。

#![forbid(unsafe_code)]

/// 返回 crate 版本号（骨架占位，P3 起被真实 API 取代）。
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
