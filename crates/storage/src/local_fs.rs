//! local-fs 后端（开发用）。presign 返回结构化 `unsupported`——不返回
//! `file://` 伪装 URL（会暴露宿主文件系统路径并绕过内容访问边界）。

use std::{ops::Range, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use holtfs_core::{ErrorCode, FsError, StorageAdapter, StorageCaps};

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

    fn full_path(&self, key: &str) -> Result<std::path::PathBuf, FsError> {
        // 路径穿越防护：key 只能是相对路径，不得含 `..` 或 `.` 段或绝对形态。
        // 尾部 `/` 合法（list 的前缀语义），中间的 `.`/`..` 非法。
        let rel = key.trim_start_matches('/');
        let segs: Vec<&str> = rel.split('/').collect();
        let last = segs.len() - 1;
        for (i, seg) in segs.iter().enumerate() {
            if seg.is_empty() && i == last {
                continue; // 尾部斜杠
            }
            if seg.is_empty() || *seg == ".." || *seg == "." {
                return Err(FsError::new(
                    ErrorCode::InvalidPath,
                    format!("invalid object key: {key:?}"),
                ));
            }
        }
        Ok(self.root.join(rel))
    }
}

#[async_trait]
impl StorageAdapter for LocalFsAdapter {
    fn capabilities(&self) -> StorageCaps {
        StorageCaps::local()
    }

    async fn put(&self, key: &str, data: Bytes, _mime: &str) -> Result<(), FsError> {
        let path = self.full_path(key)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| FsError::new(ErrorCode::Backend, format!("mkdir: {e}")))?;
        }
        tokio::fs::write(&path, &data)
            .await
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("write {}: {e}", path.display())))
    }

    async fn get(&self, key: &str, range: Option<Range<u64>>) -> Result<Bytes, FsError> {
        let path = self.full_path(key)?;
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
        Err(FsError::unsupported(
            format!("presign_get for {key}"),
            "local-fs",
        ))
    }

    async fn presign_put(&self, key: &str, _ttl: Duration) -> Result<String, FsError> {
        Err(FsError::unsupported(
            format!("presign_put for {key}"),
            "local-fs",
        ))
    }

    async fn delete(&self, key: &str) -> Result<(), FsError> {
        let path = self.full_path(key)?;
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
        let base = self.full_path(prefix)?;
        let mut out = Vec::new();
        let mut stack = vec![base];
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
            while let Ok(Some(entry)) = rd.next_entry().await {
                let p = entry.path();
                let ft = entry
                    .file_type()
                    .await
                    .map_err(|e| FsError::new(ErrorCode::Backend, format!("file_type: {e}")))?;
                if ft.is_dir() {
                    stack.push(p);
                } else if let Ok(rel) = p.strip_prefix(&self.root) {
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        out.sort();
        Ok(out)
    }
}
