//! memory 后端（测试用）。presign 返回结构化 `unsupported`。

use std::{collections::BTreeMap, ops::Range, sync::Arc, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use holtfs_core::{ErrorCode, FsError, StorageAdapter, StorageCaps};
use tokio::sync::RwLock;

use crate::{validate_mime_type, validate_object_key, validate_prefix};

/// 进程内内存对象存储。
#[derive(Debug, Default)]
pub struct MemoryAdapter {
    objects: Arc<RwLock<BTreeMap<String, (Bytes, String)>>>,
}

impl MemoryAdapter {
    /// 新建空内存后端。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl StorageAdapter for MemoryAdapter {
    fn capabilities(&self) -> StorageCaps {
        StorageCaps::local()
    }

    async fn put(&self, key: &str, data: Bytes, mime: &str) -> Result<(), FsError> {
        validate_object_key(key)?;
        validate_mime_type(mime)?;
        self.objects
            .write()
            .await
            .insert(key.to_string(), (data, mime.to_string()));
        Ok(())
    }

    async fn get(&self, key: &str, range: Option<Range<u64>>) -> Result<Bytes, FsError> {
        validate_object_key(key)?;
        let objects = self.objects.read().await;
        let Some((data, _)) = objects.get(key) else {
            return Err(FsError::not_found(format!("object {key}")));
        };
        let Some(r) = range else {
            return Ok(data.clone());
        };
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
            "memory",
        ))
    }

    async fn presign_put(&self, key: &str, _ttl: Duration) -> Result<String, FsError> {
        validate_object_key(key)?;
        Err(FsError::unsupported(
            format!("presign_put for {key}"),
            "memory",
        ))
    }

    async fn delete(&self, key: &str) -> Result<(), FsError> {
        validate_object_key(key)?;
        self.objects.write().await.remove(key);
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, FsError> {
        validate_prefix(prefix)?;
        let objects = self.objects.read().await;
        Ok(objects
            .range(prefix.to_string()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, _)| k.clone())
            .collect())
    }
}
