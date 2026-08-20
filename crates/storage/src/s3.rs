//! S3 兼容后端（基于 `object_store` 0.12 包装）。
//!
//! 覆盖 AWS S3 / R2 / MinIO / OSS / Supabase Storage——S3 兼容端点一律
//! path-style（spike-object-store-presign 实测）。

use std::{ops::Range, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use holtfs_core::{ErrorCode, FsError, S3Config, StorageAdapter, StorageCaps};
use object_store::{
    ObjectStore as _, PutPayload,
    aws::{AmazonS3, AmazonS3Builder},
    path::Path as StorePath,
    signer::Signer as _,
};

/// S3 兼容后端。
///
/// 持有具体的 `AmazonS3` 而非 `Box<dyn ObjectStore>`——`signed_url`（presign）
/// 来自独立的 `Signer` trait，只有具体类型实现它。
pub struct S3Adapter {
    store: AmazonS3,
    prefix: String,
}

impl std::fmt::Debug for S3Adapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Adapter")
            .field("prefix", &self.prefix)
            .field("store", &"<object_store>")
            .finish()
    }
}

impl S3Adapter {
    /// 从配置构建（S3 兼容端点恒 path-style）。
    pub fn new(cfg: &S3Config) -> Result<Self, FsError> {
        let store = AmazonS3Builder::new()
            .with_endpoint(&cfg.endpoint)
            .with_region(&cfg.region)
            .with_bucket_name(&cfg.bucket)
            .with_access_key_id(&cfg.access_key_id)
            .with_secret_access_key(&cfg.secret_access_key)
            .with_allow_http(cfg.endpoint.starts_with("http://"))
            .with_virtual_hosted_style_request(!cfg.path_style)
            .build()
            .map_err(|e| FsError::new(ErrorCode::InvalidInput, format!("build s3 store: {e}")))?;
        Ok(Self {
            store,
            prefix: cfg.prefix.trim_matches('/').to_string(),
        })
    }

    /// key 加前缀。
    fn full_key(&self, key: &str) -> StorePath {
        let key = key.trim_start_matches('/');
        if self.prefix.is_empty() {
            StorePath::from(key)
        } else {
            StorePath::from(format!("{}/{key}", self.prefix))
        }
    }
}

#[async_trait]
impl StorageAdapter for S3Adapter {
    fn capabilities(&self) -> StorageCaps {
        StorageCaps::full()
    }

    async fn put(&self, key: &str, data: Bytes, _mime: &str) -> Result<(), FsError> {
        self.store
            .put(&self.full_key(key), PutPayload::from_bytes(data))
            .await
            .map(|_put_result| ())
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("s3 put {key}: {e}")))
    }

    async fn get(&self, key: &str, range: Option<Range<u64>>) -> Result<Bytes, FsError> {
        let path = self.full_key(key);
        match range {
            Some(r) => {
                self.store.get_range(&path, r).await.map_err(|e| {
                    FsError::new(ErrorCode::Backend, format!("s3 get_range {key}: {e}"))
                })
            }
            None => self
                .store
                .get(&path)
                .await
                .map_err(|e| {
                    if e.to_string().contains("not found") || e.to_string().contains("NoSuchKey") {
                        FsError::not_found(format!("object {key}"))
                    } else {
                        FsError::new(ErrorCode::Backend, format!("s3 get {key}: {e}"))
                    }
                })?
                .bytes()
                .await
                .map_err(|e| FsError::new(ErrorCode::Backend, format!("s3 read bytes {key}: {e}"))),
        }
    }

    async fn presign_get(&self, key: &str, ttl: Duration) -> Result<String, FsError> {
        self.store
            .signed_url(http::Method::GET, &self.full_key(key), ttl)
            .await
            .map(|u| u.to_string())
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("s3 presign_get {key}: {e}")))
    }

    async fn presign_put(&self, key: &str, ttl: Duration) -> Result<String, FsError> {
        self.store
            .signed_url(http::Method::PUT, &self.full_key(key), ttl)
            .await
            .map(|u| u.to_string())
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("s3 presign_put {key}: {e}")))
    }

    async fn delete(&self, key: &str) -> Result<(), FsError> {
        self.store
            .delete(&self.full_key(key))
            .await
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("s3 delete {key}: {e}")))
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, FsError> {
        use futures::StreamExt as _;
        let path = self.full_key(prefix);
        let mut out = Vec::new();
        let mut stream = self.store.list(Some(&path));
        while let Some(item) = stream.next().await {
            let meta =
                item.map_err(|e| FsError::new(ErrorCode::Backend, format!("s3 list: {e}")))?;
            out.push(meta.location.to_string());
        }
        Ok(out)
    }
}
