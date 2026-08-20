//! holtfs-storage — 对象存储 adapter。
//!
//! 职责（设计文档 §7）：`holtfs_core::ports::StorageAdapter` 的三个实现：
//! - **s3**：基于 `object_store` 包装（AWS/R2/MinIO/OSS/Supabase Storage 全覆盖， S3 兼容端点一律
//!   path-style，见 spike-object-store-presign）
//! - **local-fs**：开发用（`file://` 根目录直读直写；presign 返回结构化 `unsupported`，不伪装
//!   URL——评审修订，防暴露宿主路径）
//! - **memory**：测试用（同上）
//!
//! 约束：全异步（无 `block_on`）；presign 无能力的后端返回结构化 `unsupported`。

#![forbid(unsafe_code)]

use holtfs_core::{ErrorCode, FsError};

pub mod local_fs;
pub mod memory;
pub mod s3;

pub use local_fs::LocalFsAdapter;
pub use memory::MemoryAdapter;
pub use s3::S3Adapter;

/// 校验逻辑对象 key。所有后端共享同一语法，避免 local-fs 接受绝对路径而 S3
/// 静默去掉前导 `/` 等语义漂移。
fn validate_key(key: &str, allow_empty: bool, allow_trailing_slash: bool) -> Result<(), FsError> {
    if key.is_empty() {
        return if allow_empty {
            Ok(())
        } else {
            Err(FsError::new(
                ErrorCode::InvalidPath,
                "object key must not be empty",
            ))
        };
    }
    if key.starts_with('/') || key.contains('\0') {
        return Err(FsError::new(
            ErrorCode::InvalidPath,
            format!("invalid object key: {key:?}"),
        ));
    }
    let segments: Vec<_> = key.split('/').collect();
    let last = segments.len().saturating_sub(1);
    for (index, segment) in segments.iter().enumerate() {
        if segment.is_empty() && allow_trailing_slash && index == last {
            continue;
        }
        if segment.is_empty() || matches!(*segment, "." | "..") {
            return Err(FsError::new(
                ErrorCode::InvalidPath,
                format!("invalid object key: {key:?}"),
            ));
        }
    }
    Ok(())
}

fn validate_object_key(key: &str) -> Result<(), FsError> {
    validate_key(key, false, false)
}

fn validate_prefix(prefix: &str) -> Result<(), FsError> {
    validate_key(prefix, true, true)
}

fn validate_mime_type(mime: &str) -> Result<(), FsError> {
    if mime.is_empty() || mime.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "MIME type must be non-empty and must not contain control characters",
        ));
    }
    Ok(())
}
