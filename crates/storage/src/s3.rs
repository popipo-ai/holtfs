//! S3 兼容后端（基于 `object_store` 0.14 包装）。
//!
//! 覆盖 AWS S3 / R2 / MinIO / OSS / Supabase Storage——S3 兼容端点一律
//! path-style（spike-object-store-presign 实测）。

use std::{ops::Range, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use holtfs_core::{ErrorCode, FsError, S3Config, StorageAdapter, StorageCaps};
use object_store::{
    Attribute, Attributes, ObjectStore as _, ObjectStoreExt as _, PutPayload,
    aws::{AmazonS3, AmazonS3Builder},
    path::Path as StorePath,
    signer::Signer as _,
};

use crate::{validate_mime_type, validate_object_key, validate_prefix};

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
        validate_prefix(&cfg.prefix)?;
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
            prefix: cfg
                .prefix
                .strip_suffix('/')
                .unwrap_or(&cfg.prefix)
                .to_string(),
        })
    }

    /// key 加前缀。
    fn full_key(&self, key: &str) -> StorePath {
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

    async fn put(&self, key: &str, data: Bytes, mime: &str) -> Result<(), FsError> {
        validate_object_key(key)?;
        validate_mime_type(mime)?;
        let options = Attributes::from_iter([(Attribute::ContentType, mime.to_string())]).into();
        self.store
            .put_opts(&self.full_key(key), PutPayload::from_bytes(data), options)
            .await
            .map(|_put_result| ())
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("s3 put {key}: {e}")))
    }

    async fn get(&self, key: &str, range: Option<Range<u64>>) -> Result<Bytes, FsError> {
        validate_object_key(key)?;
        if range.as_ref().is_some_and(|value| value.start > value.end) {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "range start must not exceed range end",
            ));
        }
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
                    if matches!(e, object_store::Error::NotFound { .. }) {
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
        validate_object_key(key)?;
        self.store
            .signed_url(http::Method::GET, &self.full_key(key), ttl)
            .await
            .map(|u| u.to_string())
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("s3 presign_get {key}: {e}")))
    }

    async fn presign_put(&self, key: &str, ttl: Duration) -> Result<String, FsError> {
        validate_object_key(key)?;
        self.store
            .signed_url(http::Method::PUT, &self.full_key(key), ttl)
            .await
            .map(|u| u.to_string())
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("s3 presign_put {key}: {e}")))
    }

    async fn delete(&self, key: &str) -> Result<(), FsError> {
        validate_object_key(key)?;
        self.store
            .delete(&self.full_key(key))
            .await
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("s3 delete {key}: {e}")))
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, FsError> {
        use futures::StreamExt as _;
        validate_prefix(prefix)?;
        // `object_store::ObjectStore::list(Some(path))` treats `path` as a directory
        // and appends `/` to the provider request. Our port contract is an arbitrary
        // object-prefix (so `staging/hel` must match `staging/hello.txt`): list the
        // nearest directory scope and apply the exact logical prefix locally.
        let scope = if let Some(directory) = prefix.strip_suffix('/') {
            directory
        } else {
            prefix.rsplit_once('/').map_or("", |(parent, _name)| parent)
        };
        let physical_scope = if scope.is_empty() {
            (!self.prefix.is_empty()).then(|| StorePath::from(self.prefix.clone()))
        } else {
            Some(self.full_key(scope))
        };
        let mut out = Vec::new();
        let mut stream = self.store.list(physical_scope.as_ref());
        while let Some(item) = stream.next().await {
            let meta =
                item.map_err(|e| FsError::new(ErrorCode::Backend, format!("s3 list: {e}")))?;
            let physical = meta.location.to_string();
            let logical = if self.prefix.is_empty() {
                physical
            } else {
                physical
                    .strip_prefix(&format!("{}/", self.prefix))
                    .ok_or_else(|| {
                        FsError::new(
                            ErrorCode::Backend,
                            format!("s3 list returned key outside configured prefix: {physical}"),
                        )
                    })?
                    .to_string()
            };
            if logical.starts_with(prefix) {
                out.push(logical);
            }
        }
        out.sort();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use holtfs_core::S3Config;

    use super::S3Adapter;

    fn config(prefix: &str) -> S3Config {
        S3Config::builder()
            .endpoint("http://127.0.0.1:9000")
            .region("us-east-1")
            .bucket("test")
            .access_key_id("access")
            .secret_access_key("secret")
            .prefix(prefix)
            .build()
    }

    #[test]
    fn prefix_is_validated_instead_of_sanitized() {
        assert!(S3Adapter::new(&config("tenant/")).is_ok());
        for invalid in ["/tenant", "../tenant", "tenant//nested"] {
            let error = S3Adapter::new(&config(invalid)).expect_err("invalid prefix must fail");
            assert_eq!(error.code, holtfs_core::ErrorCode::InvalidPath);
        }
    }
}
