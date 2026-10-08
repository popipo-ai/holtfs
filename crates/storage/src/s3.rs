//! S3 兼容后端（基于 `object_store` 0.14 包装）。
//!
//! 覆盖 AWS S3 / R2 / MinIO / Supabase Storage——S3 兼容端点一律
//! path-style（spike-object-store-presign 实测）。阿里云 OSS 请用 `OssAdapter`
//!（`kind: "oss"`，0015 §2.3/§2.5）；S3 兼容层接 OSS 的既有配置继续工作。

use std::{num::NonZeroU64, ops::Range, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt as _, TryStreamExt as _};
use holtfs_core::{
    ByteStream, ErrorCode, FsError, ObjectInfo, ObjectInfoStream, ObjectLocator, S3Config,
    StorageAdapter, StorageCaps, validate_object_prefix,
};
use object_store::{
    Attribute, Attributes, ObjectStore as _, ObjectStoreExt as _, PutPayload,
    aws::{AmazonS3, AmazonS3Builder},
    path::Path as StorePath,
    signer::Signer as _,
};

use crate::{
    bounded_read_range, locator_logical_key, reject_borrowed_write,
    require_staging_presign_put_key, validate_mime_type,
};

/// 把 object_store 错误归类为稳定的粗粒度原因——原始 `Display` 可能携带
/// endpoint/bucket/请求 URL（reqwest source），不得进入 agent 面向的错误消息。
fn s3_error_kind(error: &object_store::Error) -> &'static str {
    use object_store::Error as E;
    match error {
        E::Generic { .. } => "storage backend request failed",
        E::NotFound { .. } => "object not found",
        E::InvalidPath { .. } => "invalid object path",
        E::JoinError { .. } => "storage backend task failed",
        E::NotSupported { .. } | E::NotImplemented { .. } => {
            "operation not supported by this backend"
        }
        E::AlreadyExists { .. } => "object already exists",
        E::Precondition { .. } => "request precondition failed",
        E::NotModified { .. } => "object not modified",
        E::PermissionDenied { .. } | E::Unauthenticated { .. } => {
            "access denied by the storage backend"
        }
        E::UnknownConfigurationKey { .. } => "invalid storage configuration",
        _ => "storage backend error",
    }
}

fn map_s3_error(operation: &str, key: &str, error: &object_store::Error) -> FsError {
    if matches!(error, object_store::Error::NotFound { .. }) {
        FsError::not_found(format!("object {key}"))
    } else {
        FsError::new(
            ErrorCode::Backend,
            format!("s3 {operation} {key}: {}", s3_error_kind(error)),
        )
    }
}

fn logical_s3_key(backend_prefix: &str, physical: String) -> Result<String, FsError> {
    if backend_prefix.is_empty() {
        return Ok(physical);
    }
    physical
        .strip_prefix(&format!("{backend_prefix}/"))
        .map(ToString::to_string)
        .ok_or_else(|| {
            FsError::new(
                ErrorCode::Backend,
                "s3 list returned an object key outside the configured prefix",
            )
        })
}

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
        validate_object_prefix(&cfg.prefix)?;
        let store = AmazonS3Builder::new()
            .with_endpoint(&cfg.endpoint)
            .with_region(&cfg.region)
            .with_bucket_name(&cfg.bucket)
            .with_access_key_id(&cfg.access_key_id)
            .with_secret_access_key(&cfg.secret_access_key)
            .with_allow_http(cfg.endpoint.starts_with("http://"))
            .with_virtual_hosted_style_request(!cfg.path_style)
            .build()
            .map_err(|e| {
                FsError::new(
                    ErrorCode::InvalidInput,
                    format!("invalid s3 storage configuration: {}", s3_error_kind(&e)),
                )
            })?;
        Ok(Self {
            store,
            prefix: cfg
                .prefix
                .strip_suffix('/')
                .unwrap_or(&cfg.prefix)
                .to_string(),
        })
    }

    /// locator → 物理 key（adapter 内唯一 key 组装点；0015 §2.2）：`Managed` 叠加
    /// 配置的 prefix（空则原样）；`Borrowed` **永不叠加**（0015 §2.5 修复点——
    /// 此前 `full_key` 对一切 key 叠 prefix，borrowed adopt + 非空 prefix 必然错位）。
    fn physical_key(&self, locator: &ObjectLocator) -> Result<StorePath, FsError> {
        let key = locator_logical_key(locator)?;
        match locator {
            ObjectLocator::Managed { .. } => Ok(if self.prefix.is_empty() {
                StorePath::from(key)
            } else {
                StorePath::from(format!("{}/{key}", self.prefix))
            }),
            ObjectLocator::Borrowed { .. } => Ok(StorePath::from(key)),
        }
    }

    /// 带外播种（0023 D-impl-4）：绕过 port 在**原始 key**（不叠 prefix）写入——
    /// borrowed fixture 必须位于 managed prefix 之外，D-impl-2 回归才证明得了修复。
    /// **契约测试专用，非生产 API**。
    #[doc(hidden)]
    pub async fn seed_object(&self, key: &str, data: Bytes, mime: &str) -> Result<(), FsError> {
        holtfs_core::validate_object_key(key)?;
        validate_mime_type(mime)?;
        let options = Attributes::from_iter([(Attribute::ContentType, mime.to_string())]).into();
        self.store
            .put_opts(&StorePath::from(key), PutPayload::from_bytes(data), options)
            .await
            .map(|_put_result| ())
            .map_err(|e| map_s3_error("seed", key, &e))
    }
}

#[async_trait]
impl StorageAdapter for S3Adapter {
    fn capabilities(&self) -> StorageCaps {
        StorageCaps::full()
    }

    async fn put(&self, locator: &ObjectLocator, data: Bytes, mime: &str) -> Result<(), FsError> {
        reject_borrowed_write(locator, "put")?;
        let key = locator_logical_key(locator)?;
        validate_mime_type(mime)?;
        let options = Attributes::from_iter([(Attribute::ContentType, mime.to_string())]).into();
        self.store
            .put_opts(
                &self.physical_key(locator)?,
                PutPayload::from_bytes(data),
                options,
            )
            .await
            .map(|_put_result| ())
            .map_err(|e| map_s3_error("put", key, &e))
    }

    async fn get(
        &self,
        locator: &ObjectLocator,
        range: Option<Range<u64>>,
        max_bytes: NonZeroU64,
    ) -> Result<Bytes, FsError> {
        let key = locator_logical_key(locator)?;
        let path = self.physical_key(locator)?;
        if let Some(requested) = range {
            let metadata = self
                .store
                .head(&path)
                .await
                .map_err(|error| map_s3_error("head", key, &error))?;
            let selected = bounded_read_range(metadata.size, Some(requested), max_bytes)?;
            if selected.is_empty() {
                return Ok(Bytes::new());
            }
            self.store
                .get_range(&path, selected)
                .await
                .map_err(|error| map_s3_error("get_range", key, &error))
        } else {
            let result = self
                .store
                .get(&path)
                .await
                .map_err(|error| map_s3_error("get", key, &error))?;
            bounded_read_range(result.meta.size, None, max_bytes)?;
            result
                .bytes()
                .await
                .map_err(|error| map_s3_error("read", key, &error))
        }
    }

    async fn head(&self, locator: &ObjectLocator) -> Result<ObjectInfo, FsError> {
        let key = locator_logical_key(locator)?;
        let metadata = self
            .store
            .head(&self.physical_key(locator)?)
            .await
            .map_err(|error| map_s3_error("head", key, &error))?;
        Ok(ObjectInfo::new(
            key.to_string(),
            metadata.size,
            metadata.last_modified,
            metadata.e_tag,
        ))
    }

    async fn get_stream(&self, locator: &ObjectLocator) -> Result<ByteStream, FsError> {
        let key = locator_logical_key(locator)?;
        let result = self
            .store
            .get(&self.physical_key(locator)?)
            .await
            .map_err(|error| map_s3_error("get", key, &error))?;
        let stream_key = key.to_string();
        Ok(Box::pin(result.into_stream().map_err(move |error| {
            map_s3_error("stream", &stream_key, &error)
        })))
    }

    fn list_stream(&self, prefix: &str) -> ObjectInfoStream {
        if let Err(error) = validate_object_prefix(prefix) {
            return Box::pin(futures::stream::once(async move { Err(error) }));
        }
        // `object_store::ObjectStore::list(Some(path))` treats `path` as a directory
        // and appends `/` to the provider request. Our port contract is an arbitrary
        // object-prefix, so scan the nearest directory and filter exact logical prefixes.
        let scope = prefix
            .strip_suffix('/')
            .unwrap_or_else(|| prefix.rsplit_once('/').map_or("", |(parent, _name)| parent));
        let physical_scope = if scope.is_empty() {
            (!self.prefix.is_empty()).then(|| StorePath::from(self.prefix.clone()))
        } else if self.prefix.is_empty() {
            Some(StorePath::from(scope))
        } else {
            Some(StorePath::from(format!("{}/{scope}", self.prefix)))
        };
        let exact_prefix = prefix.to_string();
        let backend_prefix = self.prefix.clone();
        Box::pin(
            self.store
                .list(physical_scope.as_ref())
                .filter_map(move |item| {
                    let exact_prefix = exact_prefix.clone();
                    let backend_prefix = backend_prefix.clone();
                    async move {
                        match item {
                            Ok(metadata) => {
                                let logical = match logical_s3_key(
                                    &backend_prefix,
                                    metadata.location.to_string(),
                                ) {
                                    Ok(logical) => logical,
                                    Err(error) => return Some(Err(error)),
                                };
                                logical.starts_with(&exact_prefix).then(|| {
                                    Ok(ObjectInfo::new(
                                        logical,
                                        metadata.size,
                                        metadata.last_modified,
                                        metadata.e_tag,
                                    ))
                                })
                            }
                            Err(error) => Some(Err(FsError::new(
                                ErrorCode::Backend,
                                format!("s3 list {exact_prefix}: {}", s3_error_kind(&error)),
                            ))),
                        }
                    }
                }),
        )
    }

    async fn copy(&self, from: &ObjectLocator, to: &ObjectLocator) -> Result<(), FsError> {
        reject_borrowed_write(from, "copy")?;
        reject_borrowed_write(to, "copy")?;
        let from_key = locator_logical_key(from)?;
        if from_key == locator_logical_key(to)? {
            self.head(from).await?;
            return Ok(());
        }
        let source = self.physical_key(from)?;
        let destination = self.physical_key(to)?;
        self.store
            .copy(&source, &destination)
            .await
            .map_err(|error| map_s3_error("copy", from_key, &error))
    }

    async fn presign_get(&self, locator: &ObjectLocator, ttl: Duration) -> Result<String, FsError> {
        let key = locator_logical_key(locator)?;
        self.store
            .signed_url(http::Method::GET, &self.physical_key(locator)?, ttl)
            .await
            .map(|u| u.to_string())
            .map_err(|e| map_s3_error("presign_get", key, &e))
    }

    async fn presign_put(&self, locator: &ObjectLocator, ttl: Duration) -> Result<String, FsError> {
        let key = require_staging_presign_put_key(locator)?;
        self.store
            .signed_url(http::Method::PUT, &self.physical_key(locator)?, ttl)
            .await
            .map(|u| u.to_string())
            .map_err(|e| map_s3_error("presign_put", key, &e))
    }

    async fn delete(&self, locator: &ObjectLocator) -> Result<(), FsError> {
        reject_borrowed_write(locator, "delete")?;
        let key = locator_logical_key(locator)?;
        self.store
            .delete(&self.physical_key(locator)?)
            .await
            .map_err(|e| map_s3_error("delete", key, &e))
    }
}

#[cfg(test)]
mod tests {
    use holtfs_core::{ObjectLocator, S3Config, StorageAdapter as _};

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

    /// 0015 §2.2 映射表全组合：prefix 空/非空 × Managed/Borrowed。Borrowed 永不叠加
    /// prefix——这就是 §2.5 的修复点（此前 `full_key` 对一切 key 叠 prefix）。
    #[test]
    fn physical_key_maps_managed_with_prefix_and_borrowed_raw() {
        let managed = ObjectLocator::managed("content/abc").expect("managed");
        let borrowed = ObjectLocator::borrowed("prod/a.png").expect("borrowed");

        let unprefixed = S3Adapter::new(&config("")).expect("adapter without prefix");
        assert_eq!(
            unprefixed.physical_key(&managed).expect("map").to_string(),
            "content/abc"
        );
        assert_eq!(
            unprefixed.physical_key(&borrowed).expect("map").to_string(),
            "prod/a.png"
        );

        let prefixed = S3Adapter::new(&config("tenant")).expect("adapter with prefix");
        assert_eq!(
            prefixed.physical_key(&managed).expect("map").to_string(),
            "tenant/content/abc"
        );
        // 修复钉死：borrowed key 原样，不叠 tenant/。
        assert_eq!(
            prefixed.physical_key(&borrowed).expect("map").to_string(),
            "prod/a.png"
        );
        // 反向剥离与映射成对：list 返回逻辑 key，不泄漏物理前缀。
        assert_eq!(
            super::logical_s3_key("tenant", "tenant/content/abc".to_string()).expect("strip"),
            "content/abc"
        );
        assert_eq!(
            super::logical_s3_key("", "content/abc".to_string()).expect("strip"),
            "content/abc"
        );
        assert!(super::logical_s3_key("tenant", "other/content/abc".to_string()).is_err());
    }

    /// §2.4 防线在 adapter 入口复检（不触网络）：写类操作对 Borrowed 一律
    /// `borrowed_object_immutable`；presign_put 仅 staging/ Managed。
    #[tokio::test]
    async fn locator_defense_rejects_at_the_adapter_entrance() {
        let adapter = S3Adapter::new(&config("tenant")).expect("adapter");
        let borrowed = ObjectLocator::borrowed("prod/a.png").expect("borrowed");
        for (operation, outcome) in [
            (
                "delete",
                adapter
                    .delete(&borrowed)
                    .await
                    .err()
                    .map(|error| (error.code, error.constraint.unwrap_or_default())),
            ),
            (
                "put",
                adapter
                    .put(&borrowed, bytes::Bytes::from_static(b"x"), "text/plain")
                    .await
                    .err()
                    .map(|error| (error.code, error.constraint.unwrap_or_default())),
            ),
            (
                "copy-from",
                adapter
                    .copy(
                        &borrowed,
                        &ObjectLocator::managed("staging/dst").expect("managed"),
                    )
                    .await
                    .err()
                    .map(|error| (error.code, error.constraint.unwrap_or_default())),
            ),
            (
                "copy-to",
                adapter
                    .copy(
                        &ObjectLocator::managed("staging/src").expect("managed"),
                        &borrowed,
                    )
                    .await
                    .err()
                    .map(|error| (error.code, error.constraint.unwrap_or_default())),
            ),
            (
                "presign_put",
                adapter
                    .presign_put(&borrowed, std::time::Duration::from_mins(1))
                    .await
                    .err()
                    .map(|error| (error.code, error.constraint.unwrap_or_default())),
            ),
        ] {
            let (code, constraint) =
                outcome.unwrap_or_else(|| panic!("{operation} on Borrowed succeeded"));
            assert_eq!(code, holtfs_core::ErrorCode::InvalidInput, "{operation}");
            assert_eq!(constraint, "borrowed_object_immutable", "{operation}");
        }
        let scope = adapter
            .presign_put(
                &ObjectLocator::managed("content/abc").expect("managed"),
                std::time::Duration::from_mins(1),
            )
            .await
            .expect_err("presign_put outside staging/ must fail");
        assert_eq!(scope.code, holtfs_core::ErrorCode::InvalidInput);
        assert_eq!(scope.constraint.as_deref(), Some("presign_put_scope"));
        // 字面量构造绕过 core 构造器：off-prefix Managed 同样被复检拒绝。
        let literal = adapter
            .head(&ObjectLocator::Managed {
                logical_key: "prod/not-managed.png".to_string(),
            })
            .await
            .expect_err("literal off-prefix Managed must fail");
        assert_eq!(literal.code, holtfs_core::ErrorCode::InvalidInput);
        assert_eq!(literal.constraint.as_deref(), Some("managed_key_prefix"));
    }

    #[test]
    fn backend_error_messages_do_not_leak_endpoint_or_bucket() {
        use holtfs_core::ErrorCode;

        use super::{map_s3_error, s3_error_kind};

        let leak = "http://minio.internal:9000/tenant-secret-bucket";
        let cases = vec![
            object_store::Error::Generic {
                store: "S3",
                source: format!("error performing PUT {leak}/content/ab - response error").into(),
            },
            object_store::Error::PermissionDenied {
                path: "tenant-secret-bucket/content/ab".to_string(),
                source: leak.into(),
            },
            object_store::Error::Unauthenticated {
                path: "tenant-secret-bucket/content/ab".to_string(),
                source: leak.into(),
            },
            object_store::Error::NotFound {
                path: "tenant-secret-bucket/content/ab".to_string(),
                source: leak.into(),
            },
        ];
        for raw in cases {
            let error = map_s3_error("put", "content/ab", &raw);
            assert!(
                !error.message.contains("minio.internal")
                    && !error.message.contains("tenant-secret-bucket"),
                "agent-facing message must not leak backend topology: {}",
                error.message
            );
            assert!(error.hint.as_deref().is_none_or(|hint| {
                !hint.contains("minio.internal") && !hint.contains("tenant-secret-bucket")
            }));
        }
        let denied = map_s3_error(
            "put",
            "content/ab",
            &object_store::Error::PermissionDenied {
                path: "hidden".to_string(),
                source: "hidden".into(),
            },
        );
        assert_eq!(denied.code, ErrorCode::Backend);
        assert_eq!(
            denied.message,
            "s3 put content/ab: access denied by the storage backend"
        );
        // NotFound 仍映射为结构化 not_found，且不含后端细节
        let missing = map_s3_error(
            "get",
            "content/ab",
            &object_store::Error::NotFound {
                path: "hidden".to_string(),
                source: "hidden".into(),
            },
        );
        assert_eq!(missing.code, ErrorCode::NotFound);
        // 构造期错误同样只暴露稳定归类
        let build = s3_error_kind(&object_store::Error::UnknownConfigurationKey {
            store: "S3",
            key: "endpoint".to_string(),
        });
        assert_eq!(build, "invalid storage configuration");
    }
}
