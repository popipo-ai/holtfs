//! memory 后端（测试用）。presign 返回结构化 `unsupported`。

use std::{collections::BTreeMap, num::NonZeroU64, ops::Range, sync::Arc, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use holtfs_core::{
    ByteStream, ErrorCode, FsError, ObjectInfo, ObjectInfoStream, ObjectLocator, StorageAdapter,
    StorageCaps,
};
use tokio::sync::RwLock;

use crate::{bounded_read_range, validate_mime_type, validate_prefix};

#[derive(Clone, Debug)]
struct MemoryObject {
    data: Bytes,
    mime_type: String,
    last_modified: chrono::DateTime<Utc>,
}

/// 进程内内存对象存储。
#[derive(Clone, Debug, Default)]
pub struct MemoryAdapter {
    objects: Arc<RwLock<BTreeMap<String, MemoryObject>>>,
}

impl MemoryAdapter {
    /// 新建空内存后端。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 宿主侧种子写入（测试夹具专用）：模拟宿主自有渠道写入 borrowed 命名空间，
    /// 不经 storage port——0015 起 port 对 borrowed 拒绝写，宿主对象天然不由
    /// HoltFS 写入。
    pub async fn host_put(&self, key: &str, data: Bytes, mime: &str) {
        self.objects.write().await.insert(
            key.to_string(),
            MemoryObject {
                data,
                mime_type: mime.to_string(),
                last_modified: Utc::now(),
            },
        );
    }
}

#[async_trait]
impl StorageAdapter for MemoryAdapter {
    fn capabilities(&self) -> StorageCaps {
        StorageCaps::local()
    }

    async fn put(&self, locator: &ObjectLocator, data: Bytes, mime: &str) -> Result<(), FsError> {
        locator.ensure_mutable("put")?;
        validate_mime_type(mime)?;
        self.objects.write().await.insert(
            locator.key().to_string(),
            MemoryObject {
                data,
                mime_type: mime.to_string(),
                last_modified: Utc::now(),
            },
        );
        Ok(())
    }

    async fn get(
        &self,
        locator: &ObjectLocator,
        range: Option<Range<u64>>,
        max_bytes: NonZeroU64,
    ) -> Result<Bytes, FsError> {
        let key = locator.key();
        let objects = self.objects.read().await;
        let Some(object) = objects.get(key) else {
            return Err(FsError::not_found(format!("object {key}")));
        };
        let object_size = u64::try_from(object.data.len()).map_err(|_| {
            FsError::new(
                ErrorCode::Internal,
                "memory object size exceeds the supported u64 range",
            )
        })?;
        let selected = bounded_read_range(object_size, range, max_bytes)?;
        let start = usize::try_from(selected.start)
            .map_err(|_| FsError::new(ErrorCode::InvalidInput, "range start overflows usize"))?;
        let end = usize::try_from(selected.end)
            .map_err(|_| FsError::new(ErrorCode::InvalidInput, "range end overflows usize"))?;
        Ok(object.data.slice(start..end))
    }

    async fn head(&self, locator: &ObjectLocator) -> Result<ObjectInfo, FsError> {
        let key = locator.key();
        let objects = self.objects.read().await;
        let Some(object) = objects.get(key) else {
            return Err(FsError::not_found(format!("object {key}")));
        };
        let size_bytes = u64::try_from(object.data.len()).map_err(|_| {
            FsError::new(
                ErrorCode::Internal,
                "memory object size exceeds the supported u64 range",
            )
        })?;
        Ok(ObjectInfo::new(
            key.to_string(),
            size_bytes,
            object.last_modified,
            None,
        ))
    }

    async fn get_stream(&self, locator: &ObjectLocator) -> Result<ByteStream, FsError> {
        let key = locator.key();
        let objects = self.objects.read().await;
        let Some(object) = objects.get(key) else {
            return Err(FsError::not_found(format!("object {key}")));
        };
        let data = object.data.clone();
        Ok(Box::pin(futures::stream::once(async move { Ok(data) })))
    }

    fn list_stream(&self, prefix: &str) -> ObjectInfoStream {
        if let Err(error) = validate_prefix(prefix) {
            return Box::pin(futures::stream::once(async move { Err(error) }));
        }
        let initial = (Arc::clone(&self.objects), prefix.to_string(), None);
        Box::pin(futures::stream::unfold(
            initial,
            |(objects, prefix, after): (_, String, Option<String>)| async move {
                let cursor = after.as_ref().map_or_else(
                    || prefix.clone(),
                    |previous| {
                        let mut cursor = previous.clone();
                        cursor.push('\0');
                        cursor
                    },
                );
                let next = {
                    let objects = objects.read().await;
                    objects
                        .range(cursor..)
                        .next()
                        .map(|(key, object)| (key.clone(), object.data.len(), object.last_modified))
                };
                let (key, size, last_modified) = next?;
                if !key.starts_with(&prefix) {
                    return None;
                }
                let item = u64::try_from(size)
                    .map(|size_bytes| ObjectInfo::new(key.clone(), size_bytes, last_modified, None))
                    .map_err(|_| {
                        FsError::new(
                            ErrorCode::Internal,
                            "memory object size exceeds the supported u64 range",
                        )
                    });
                Some((item, (objects, prefix, Some(key))))
            },
        ))
    }

    async fn copy(&self, from: &ObjectLocator, to: &ObjectLocator) -> Result<(), FsError> {
        from.ensure_mutable("copy")?;
        to.ensure_mutable("copy")?;
        let (from_key, to_key) = (from.key(), to.key());
        let mut objects = self.objects.write().await;
        let Some(source) = objects.get(from_key).cloned() else {
            return Err(FsError::not_found(format!("object {from_key}")));
        };
        if from_key != to_key {
            objects.insert(
                to_key.to_string(),
                MemoryObject {
                    data: source.data,
                    mime_type: source.mime_type,
                    last_modified: Utc::now(),
                },
            );
        }
        Ok(())
    }

    async fn presign_get(
        &self,
        locator: &ObjectLocator,
        _ttl: Duration,
    ) -> Result<String, FsError> {
        Err(FsError::unsupported(
            format!("presign_get for {}", locator.key()),
            "memory",
        ))
    }

    async fn presign_put(
        &self,
        locator: &ObjectLocator,
        _ttl: Duration,
    ) -> Result<String, FsError> {
        locator.ensure_staging("presign_put")?;
        Err(FsError::unsupported(
            format!("presign_put for {}", locator.key()),
            "memory",
        ))
    }

    async fn delete(&self, locator: &ObjectLocator) -> Result<(), FsError> {
        locator.ensure_mutable("delete")?;
        self.objects.write().await.remove(locator.key());
        Ok(())
    }
}
