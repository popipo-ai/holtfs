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

pub mod local_fs;
pub mod memory;
pub mod s3;

pub use local_fs::LocalFsAdapter;
pub use memory::MemoryAdapter;
pub use s3::S3Adapter;
