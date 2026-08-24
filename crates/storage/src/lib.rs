//! holtfs-storage — 对象存储 adapter。
//!
//! 职责（设计文档 §7）：`holtfs_core::ports::StorageAdapter` 的四个实现：
//! - **s3**：基于 `object_store` 包装（AWS/R2/MinIO/Supabase Storage，S3 兼容端点一律
//!   path-style，见 spike-object-store-presign）
//! - **oss**：原生阿里云 OSS（0015，基于 OpenDAL `services-oss`；双 endpoint + STS）
//! - **local-fs**：开发用（`file://` 根目录直读直写；presign 返回结构化 `unsupported`，不伪装
//!   URL——评审修订，防暴露宿主路径）
//! - **memory**：测试用（同上）
//!
//! 约束：全异步（无 `block_on`）；presign 无能力的后端返回结构化 `unsupported`。

#![forbid(unsafe_code)]

use std::{num::NonZeroU64, ops::Range};

use holtfs_core::{ErrorCode, FsError};

pub mod local_fs;
pub mod memory;
pub mod oss;
pub mod s3;

pub use local_fs::LocalFsAdapter;
pub use memory::MemoryAdapter;
pub use oss::OssAdapter;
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

/// Validate a requested aggregate read before allocating its result buffer.
fn bounded_read_range(
    object_size: u64,
    requested: Option<Range<u64>>,
    max_bytes: NonZeroU64,
) -> Result<Range<u64>, FsError> {
    let selected = requested.unwrap_or(0..object_size);
    if selected.start > selected.end || selected.end > object_size {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!(
                "range {}..{} is out of bounds for {object_size}-byte object",
                selected.start, selected.end
            ),
        ));
    }
    let selected_size = selected.end.checked_sub(selected.start).ok_or_else(|| {
        FsError::new(
            ErrorCode::InvalidInput,
            "range length underflowed the supported u64 range",
        )
    })?;
    if selected_size > max_bytes.get() {
        return Err(FsError::new(
            ErrorCode::QuotaExceeded,
            format!(
                "selected object range is {selected_size} bytes, exceeding the {}-byte limit",
                max_bytes.get()
            ),
        )
        .with_constraint("storage_get_max_bytes"));
    }
    Ok(selected)
}
