//! holtfs-storage — 对象存储 adapter。
//!
//! 职责（见设计文档 §7）：`StorageAdapter` trait（基于 `object_store` 包装）+
//! s3 / local-fs / memory 后端 + 写一致性（staging → finalize）与孤儿 GC。
//!
//! 约束：全异步——禁止同步阻塞方法，任何实现不得 `block_on`。

#![forbid(unsafe_code)]

/// 返回 crate 版本号（骨架占位，P2 起被真实 API 取代）。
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
