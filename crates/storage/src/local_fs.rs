//! local-fs 后端（开发用）。presign 返回结构化 `unsupported`——不返回
//! `file://` 伪装 URL（会暴露宿主文件系统路径并绕过内容访问边界）。

use std::{ops::Range, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use holtfs_core::{ErrorCode, FsError, StorageAdapter, StorageCaps};

use crate::{validate_mime_type, validate_object_key, validate_prefix};

/// 宿主本地文件系统后端。
#[derive(Debug)]
pub struct LocalFsAdapter {
    root: std::path::PathBuf,
}

impl LocalFsAdapter {
    /// 以 `root` 为内容根目录。
    #[must_use]
    pub fn new(root: impl Into<std::path::PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn full_path(&self, key: &str) -> std::path::PathBuf {
        self.root.join(key)
    }

    /// 拒绝 root 或 key 已存在路径段中的符号链接，避免 local 后端沿链接逃出根目录。
    async fn reject_symlink_path(&self, path: &std::path::Path) -> Result<(), FsError> {
        let relative = path.strip_prefix(&self.root).map_err(|error| {
            FsError::new(
                ErrorCode::InvalidPath,
                format!("object path escaped local root: {error}"),
            )
        })?;
        let mut current = self.root.clone();
        for component in std::iter::once(std::path::Path::new(""))
            .chain(relative.ancestors().collect::<Vec<_>>().into_iter().rev())
        {
            if !component.as_os_str().is_empty() {
                current = self.root.join(component);
            }
            match tokio::fs::symlink_metadata(&current).await {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(FsError::new(
                        ErrorCode::InvalidPath,
                        format!(
                            "symbolic links are not allowed in local object paths: {}",
                            current.display()
                        ),
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(FsError::new(
                        ErrorCode::Backend,
                        format!("inspect {}: {error}", current.display()),
                    ));
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl StorageAdapter for LocalFsAdapter {
    fn capabilities(&self) -> StorageCaps {
        StorageCaps::local()
    }

    async fn put(&self, key: &str, data: Bytes, mime: &str) -> Result<(), FsError> {
        validate_object_key(key)?;
        validate_mime_type(mime)?;
        let path = self.full_path(key);
        self.reject_symlink_path(&path).await?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| FsError::new(ErrorCode::Backend, format!("mkdir: {e}")))?;
            self.reject_symlink_path(parent).await?;
        }
        tokio::fs::write(&path, &data)
            .await
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("write {}: {e}", path.display())))
    }

    async fn get(&self, key: &str, range: Option<Range<u64>>) -> Result<Bytes, FsError> {
        validate_object_key(key)?;
        let path = self.full_path(key);
        self.reject_symlink_path(&path).await?;
        let data = tokio::fs::read(&path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                FsError::not_found(format!("object {key}"))
            } else {
                FsError::new(ErrorCode::Backend, format!("read {}: {e}", path.display()))
            }
        })?;
        let data = Bytes::from(data);
        let Some(r) = range else { return Ok(data) };
        let start = usize::try_from(r.start)
            .map_err(|_| FsError::new(ErrorCode::InvalidInput, "range start overflows usize"))?;
        let end = usize::try_from(r.end)
            .map_err(|_| FsError::new(ErrorCode::InvalidInput, "range end overflows usize"))?;
        if start > data.len() || end > data.len() || start > end {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                format!(
                    "range {start}..{end} out of bounds for {}-byte object",
                    data.len()
                ),
            ));
        }
        Ok(data.slice(start..end))
    }

    async fn presign_get(&self, key: &str, _ttl: Duration) -> Result<String, FsError> {
        validate_object_key(key)?;
        Err(FsError::unsupported(
            format!("presign_get for {key}"),
            "local-fs",
        ))
    }

    async fn presign_put(&self, key: &str, _ttl: Duration) -> Result<String, FsError> {
        validate_object_key(key)?;
        Err(FsError::unsupported(
            format!("presign_put for {key}"),
            "local-fs",
        ))
    }

    async fn delete(&self, key: &str) -> Result<(), FsError> {
        validate_object_key(key)?;
        let path = self.full_path(key);
        self.reject_symlink_path(&path).await?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(FsError::new(
                ErrorCode::Backend,
                format!("delete {}: {e}", path.display()),
            )),
        }
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, FsError> {
        validate_prefix(prefix)?;
        self.reject_symlink_path(&self.root).await?;
        let mut out = Vec::new();
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            let mut rd = match tokio::fs::read_dir(&dir).await {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(FsError::new(
                        ErrorCode::Backend,
                        format!("read_dir {}: {e}", dir.display()),
                    ));
                }
            };
            loop {
                let entry = match rd.next_entry().await {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(error) => {
                        return Err(FsError::new(
                            ErrorCode::Backend,
                            format!("read next entry in {}: {error}", dir.display()),
                        ));
                    }
                };
                let p = entry.path();
                let ft = entry
                    .file_type()
                    .await
                    .map_err(|e| FsError::new(ErrorCode::Backend, format!("file_type: {e}")))?;
                if ft.is_dir() {
                    stack.push(p);
                } else if ft.is_symlink() {
                    return Err(FsError::new(
                        ErrorCode::InvalidPath,
                        format!(
                            "symbolic links are not allowed in local object paths: {}",
                            p.display()
                        ),
                    ));
                } else if let Ok(rel) = p.strip_prefix(&self.root) {
                    let logical = rel.to_string_lossy().replace('\\', "/");
                    if logical.starts_with(prefix) {
                        out.push(logical);
                    }
                }
            }
        }
        out.sort();
        Ok(out)
    }
}
