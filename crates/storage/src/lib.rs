//! holtfs-storage — 对象存储 adapter。
//!
//! 职责（设计文档 §7）：`holtfs_core::ports::StorageAdapter` 的实现：
//! - **s3**：基于 `object_store` 包装（AWS/R2/MinIO/Supabase Storage；S3 兼容端点一律
//!   path-style，见 spike-object-store-presign）
//! - **oss**：阿里云 OSS 原生（OpenDAL `services-oss`，0015 §2.3）
//! - **local-fs**：开发用（`file://` 根目录直读直写；presign 返回结构化 `unsupported`，不伪装
//!   URL——评审修订，防暴露宿主路径）
//! - **memory**：测试用（同上）
//!
//! 约束：全异步（无 `block_on`）；presign 无能力的后端返回结构化 `unsupported`。
//! key 语法与保留前缀判定以 core 为单一事实源（0023 D-impl-3）；§2.4 locator 防线
//! 由本 crate 的共享助手在每个 adapter 入口复检（不依赖 core 构造器自觉）。

#![forbid(unsafe_code)]

use std::{num::NonZeroU64, ops::Range};

use holtfs_core::{ErrorCode, FsError, ObjectLocator, is_reserved_object_key, validate_object_key};

pub mod local_fs;
pub mod memory;
pub mod oss;
pub mod s3;

pub use local_fs::LocalFsAdapter;
pub use memory::MemoryAdapter;
pub use oss::OssAdapter;
pub use s3::S3Adapter;

/// §2.4 防线共享实现（三 adapter 入口各自调用）。enum 变体字段可被字面量构造绕过
/// core 的验证型构造器，故每个 adapter 在入口**复检**：Managed 必须落在保留前缀、
/// Borrowed 禁止保留前缀、key 语法复用 core 单一事实源。
fn locator_logical_key(locator: &ObjectLocator) -> Result<&str, FsError> {
    match locator {
        ObjectLocator::Managed { logical_key } => {
            validate_object_key(logical_key)?;
            if !(logical_key.starts_with("content/") || logical_key.starts_with("staging/")) {
                return Err(FsError::new(
                    ErrorCode::InvalidInput,
                    format!(
                        "managed object key must use the reserved content/ or staging/ prefix: \
                         {logical_key}"
                    ),
                )
                .with_constraint("managed_key_prefix"));
            }
            Ok(logical_key)
        }
        ObjectLocator::Borrowed { object_key } => {
            validate_object_key(object_key)?;
            if is_reserved_object_key(object_key) {
                return Err(FsError::new(
                    ErrorCode::InvalidInput,
                    format!(
                        "borrowed object key cannot use the reserved content/ or staging/ prefix: \
                         {object_key}"
                    ),
                )
                .with_constraint("borrowed_key_reserved_prefix"));
            }
            Ok(object_key)
        }
    }
}

/// §2.4 写防线：`delete`/`copy` 任一侧/`put`/`presign_put` 对 `Borrowed` 一律
/// 结构化拒绝——borrowed 对象对 HoltFS 不可变。
fn reject_borrowed_write(locator: &ObjectLocator, operation: &str) -> Result<(), FsError> {
    if let ObjectLocator::Borrowed { object_key } = locator {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!(
                "storage {operation} on borrowed object {object_key}: borrowed objects are \
                 immutable to HoltFS"
            ),
        )
        .with_constraint("borrowed_object_immutable"));
    }
    Ok(())
}

/// `presign_put` 仅 `staging/` Managed（§2.4）：Borrowed 先命中写防线；
/// Managed 非 staging 前缀拒绝。presign_get 两态允许，不走本函数。
fn require_staging_presign_put_key(locator: &ObjectLocator) -> Result<&str, FsError> {
    reject_borrowed_write(locator, "presign_put")?;
    let key = locator_logical_key(locator)?;
    if !key.starts_with("staging/") {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("presign_put is restricted to managed staging/ object keys: {key}"),
        )
        .with_constraint("presign_put_scope"));
    }
    Ok(key)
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
