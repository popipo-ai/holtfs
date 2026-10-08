//! OSS 原生后端（OpenDAL `services-oss`，0015 §2.3；0023 Phase 2）。
//!
//! OpenDAL 类型**不泄漏**出本模块（红线 2：port 只讲 core 类型）。operator 固定
//! root 为 bucket 根（D-impl-7：OpenDAL 的单一 `root` 表达不了「managed 加前缀、
//! borrowed 原样」的双区模型）；`managed_prefix` 只在本模块的 `physical_key` 映射
//! 函数叠加，与 `list` 返回时的反向剥离成对（同 s3.rs 的 `physical_key`/`logical_s3_key` 同构）。
//! presign 经 0.58.2 内建的 `presign_endpoint` / `presign_addressing_style`（单 operator，
//! 0015 §2.3 的双 endpoint 语义由服务层承载）。

use std::{num::NonZeroU64, ops::Range, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt as _, TryStreamExt as _};
use holtfs_core::{
    ByteStream, ErrorCode, FsError, ObjectInfo, ObjectInfoStream, ObjectLocator, OssConfig,
    StorageAdapter, StorageCaps, validate_object_prefix,
};
use opendal::{Metadata, Operator, services::Oss};

use crate::{
    bounded_read_range, locator_logical_key, reject_borrowed_write,
    require_staging_presign_put_key, validate_mime_type,
};

/// `opendal::ErrorKind` → 稳定粗粒度文案（0015 §2.3 错误映射纪律，与 `s3_error_kind`
/// 同一形状）：原始 `Display` 可能携带 endpoint/bucket/签名 query，**不得进入 agent
/// 面向的错误消息**——只允许这里的固定分类短语与逻辑 key。
fn oss_error_kind(kind: opendal::ErrorKind) -> &'static str {
    use opendal::ErrorKind as K;
    match kind {
        // Unexpected 与未来的新 kind 同落 wildcard（"storage backend error"）。
        K::Unsupported => "operation not supported by this backend",
        K::ConfigInvalid => "invalid storage configuration",
        K::NotFound => "object not found",
        K::PermissionDenied => "access denied by the storage backend",
        K::IsADirectory => "object path is a directory",
        K::NotADirectory => "object path is not a directory",
        K::AlreadyExists => "object already exists",
        K::RateLimited => "storage backend rate limited the request",
        K::IsSameFile => "copy source and destination are the same object",
        K::ConditionNotMatch => "request precondition failed",
        K::RangeNotSatisfied => "requested range is not satisfiable",
        _ => "storage backend error",
    }
}

fn map_oss_error(operation: &str, key: &str, error: &opendal::Error) -> FsError {
    if error.kind() == opendal::ErrorKind::NotFound {
        FsError::not_found(format!("object {key}"))
    } else {
        FsError::new(
            ErrorCode::Backend,
            format!("oss {operation} {key}: {}", oss_error_kind(error.kind())),
        )
    }
}

/// list 返回的物理 key → 逻辑 key（剥离 managed_prefix；与 `physical_key` 成对）。
fn logical_oss_key(managed_prefix: &str, physical: &str) -> Result<String, FsError> {
    if managed_prefix.is_empty() {
        return Ok(physical.to_string());
    }
    physical
        .strip_prefix(&format!("{managed_prefix}/"))
        .map(ToString::to_string)
        .ok_or_else(|| {
            FsError::new(
                ErrorCode::Backend,
                "oss list returned an object key outside the configured managed_prefix",
            )
        })
}

fn timestamp_to_utc(timestamp: opendal::raw::Timestamp) -> chrono::DateTime<chrono::Utc> {
    let system_time: std::time::SystemTime = timestamp.into();
    chrono::DateTime::<chrono::Utc>::from(system_time)
}

fn oss_object_info(logical: String, metadata: &Metadata) -> Result<ObjectInfo, FsError> {
    // 缺 mtime 即 fail-closed：GC 的 grace 判定依赖真实时间，不伪造 now()/epoch。
    let last_modified = metadata
        .last_modified()
        .map(timestamp_to_utc)
        .ok_or_else(|| {
            FsError::new(
                ErrorCode::Backend,
                "oss object metadata is missing last-modified",
            )
        })?;
    Ok(ObjectInfo::new(
        logical,
        metadata.content_length(),
        last_modified,
        metadata.etag().map(str::to_string),
    ))
}

fn oss_entry_info(
    managed_prefix: &str,
    exact_prefix: &str,
    entry: &opendal::Entry,
) -> Option<Result<ObjectInfo, FsError>> {
    let logical = match logical_oss_key(managed_prefix, entry.path()) {
        Ok(logical) => logical,
        Err(error) => return Some(Err(error)),
    };
    if !logical.starts_with(exact_prefix) {
        return None;
    }
    Some(oss_object_info(logical, entry.metadata()))
}

/// OSS 原生后端。
pub struct OssAdapter {
    operator: Operator,
    managed_prefix: String,
}

impl std::fmt::Debug for OssAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OssAdapter")
            .field("managed_prefix", &self.managed_prefix)
            .field("operator", &"<opendal operator>")
            .finish()
    }
}

impl OssAdapter {
    /// 从配置构建（operator 固定 root 为 bucket 根；presign 走独立 endpoint/寻址）。
    pub fn new(cfg: &OssConfig) -> Result<Self, FsError> {
        validate_object_prefix(&cfg.managed_prefix)?;
        let mut builder = Oss::default();
        builder = builder
            .root("/")
            .bucket(&cfg.bucket)
            .endpoint(&cfg.endpoint)
            .presign_endpoint(cfg.presign_endpoint_or_default())
            .addressing_style(cfg.addressing_style.as_str())
            .presign_addressing_style(cfg.presign_addressing_style_or_default().as_str())
            .access_key_id(&cfg.access_key_id)
            .access_key_secret(&cfg.access_key_secret);
        if let Some(token) = &cfg.security_token {
            builder = builder.security_token(token);
        }
        let operator = Operator::new(builder).map_err(|error| {
            FsError::new(
                ErrorCode::InvalidInput,
                format!(
                    "invalid oss storage configuration: {}",
                    oss_error_kind(error.kind())
                ),
            )
        })?;
        Ok(Self {
            operator,
            managed_prefix: cfg
                .managed_prefix
                .strip_suffix('/')
                .unwrap_or(&cfg.managed_prefix)
                .to_string(),
        })
    }

    /// locator → 物理 key（本模块唯一 key 组装点；0015 §2.2）：`Managed` 叠加
    /// `managed_prefix`（空则原样）；`Borrowed` 永不叠加（宿主既有对象的原始 key）。
    fn physical_key(&self, locator: &ObjectLocator) -> Result<String, FsError> {
        let key = locator_logical_key(locator)?;
        match locator {
            ObjectLocator::Managed { .. } => Ok(if self.managed_prefix.is_empty() {
                key.to_string()
            } else {
                format!("{}/{key}", self.managed_prefix)
            }),
            ObjectLocator::Borrowed { .. } => Ok(key.to_string()),
        }
    }

    /// 带外播种（0023 D-impl-4）：绕过 port 在**原始 key**（不叠 managed_prefix）
    /// 写入——borrowed fixture 必须位于 managed 命名空间之外。**契约测试专用，非生产 API**。
    #[doc(hidden)]
    pub async fn seed_object(&self, key: &str, data: Bytes, mime: &str) -> Result<(), FsError> {
        holtfs_core::validate_object_key(key)?;
        validate_mime_type(mime)?;
        self.operator
            .write_with(key, data)
            .content_type(mime)
            .await
            .map(|_meta| ())
            .map_err(|e| map_oss_error("seed", key, &e))
    }
}

#[async_trait]
impl StorageAdapter for OssAdapter {
    fn capabilities(&self) -> StorageCaps {
        StorageCaps::full()
    }

    async fn put(&self, locator: &ObjectLocator, data: Bytes, mime: &str) -> Result<(), FsError> {
        reject_borrowed_write(locator, "put")?;
        let key = locator_logical_key(locator)?;
        validate_mime_type(mime)?;
        let path = self.physical_key(locator)?;
        self.operator
            .write_with(&path, data)
            .content_type(mime)
            .await
            .map(|_meta| ())
            .map_err(|e| map_oss_error("put", key, &e))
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
                .operator
                .stat(&path)
                .await
                .map_err(|error| map_oss_error("head", key, &error))?;
            let selected =
                bounded_read_range(metadata.content_length(), Some(requested), max_bytes)?;
            if selected.is_empty() {
                return Ok(Bytes::new());
            }
            let buffer = self
                .operator
                .read_with(&path)
                .range(selected)
                .await
                .map_err(|error| map_oss_error("get_range", key, &error))?;
            Ok(buffer.to_bytes())
        } else {
            let buffer = self
                .operator
                .read(&path)
                .await
                .map_err(|error| map_oss_error("get", key, &error))?;
            let size = u64::try_from(buffer.len()).map_err(|_| {
                FsError::new(
                    ErrorCode::Internal,
                    "oss object size exceeds the supported u64 range",
                )
            })?;
            bounded_read_range(size, None, max_bytes)?;
            Ok(buffer.to_bytes())
        }
    }

    async fn head(&self, locator: &ObjectLocator) -> Result<ObjectInfo, FsError> {
        let key = locator_logical_key(locator)?;
        let metadata = self
            .operator
            .stat(&self.physical_key(locator)?)
            .await
            .map_err(|error| map_oss_error("head", key, &error))?;
        oss_object_info(key.to_string(), &metadata)
    }

    async fn get_stream(&self, locator: &ObjectLocator) -> Result<ByteStream, FsError> {
        let key = locator_logical_key(locator)?;
        let reader = self
            .operator
            .reader(&self.physical_key(locator)?)
            .await
            .map_err(|error| map_oss_error("get", key, &error))?;
        let stream = reader
            .into_stream(..)
            .await
            .map_err(|error| map_oss_error("get", key, &error))?;
        let stream_key = key.to_string();
        Ok(Box::pin(stream.map(move |item| {
            item.map(|buffer| buffer.to_bytes())
                .map_err(|error| map_oss_error("stream", &stream_key, &error))
        })))
    }

    fn list_stream(&self, prefix: &str) -> ObjectInfoStream {
        if let Err(error) = validate_object_prefix(prefix) {
            return Box::pin(futures::stream::once(async move { Err(error) }));
        }
        // port 契约是任意对象前缀；OpenDAL lister 按目录列举——取最近的父目录扫描，
        // 再按精确逻辑前缀过滤（同 s3.rs list_stream 的手法）。
        let scope = prefix
            .strip_suffix('/')
            .unwrap_or_else(|| prefix.rsplit_once('/').map_or("", |(parent, _name)| parent));
        let physical_scope = if scope.is_empty() {
            (!self.managed_prefix.is_empty()).then(|| format!("{}/", self.managed_prefix))
        } else if self.managed_prefix.is_empty() {
            Some(format!("{scope}/"))
        } else {
            Some(format!("{}/{scope}", self.managed_prefix))
        };
        let operator = self.operator.clone();
        let managed_prefix = self.managed_prefix.clone();
        let exact_prefix = prefix.to_string();
        let list_prefix = exact_prefix.clone();
        let create = async move {
            operator
                .lister(physical_scope.as_deref().unwrap_or(""))
                .await
                .map_err(|error| map_oss_error("list", &list_prefix, &error))
        };
        Box::pin(
            futures::stream::once(create)
                .map_ok(move |lister| {
                    let managed_prefix = managed_prefix.clone();
                    let exact_prefix = exact_prefix.clone();
                    lister.filter_map(move |item| {
                        let managed_prefix = managed_prefix.clone();
                        let exact_prefix = exact_prefix.clone();
                        async move {
                            match item {
                                Ok(entry) => oss_entry_info(&managed_prefix, &exact_prefix, &entry),
                                Err(error) => {
                                    Some(Err(map_oss_error("list", &exact_prefix, &error)))
                                }
                            }
                        }
                    })
                })
                .try_flatten(),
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
        self.operator
            .copy(&source, &destination)
            .await
            .map(|_meta| ())
            .map_err(|error| map_oss_error("copy", from_key, &error))
    }

    async fn presign_get(&self, locator: &ObjectLocator, ttl: Duration) -> Result<String, FsError> {
        let key = locator_logical_key(locator)?;
        let request = self
            .operator
            .presign_read(&self.physical_key(locator)?, ttl)
            .await
            .map_err(|error| map_oss_error("presign_get", key, &error))?;
        // presign URL（含签名 query）只作为返回值给调用方，永不进日志/错误消息/Debug。
        Ok(request.uri().to_string())
    }

    async fn presign_put(&self, locator: &ObjectLocator, ttl: Duration) -> Result<String, FsError> {
        let key = require_staging_presign_put_key(locator)?;
        let request = self
            .operator
            .presign_write(&self.physical_key(locator)?, ttl)
            .await
            .map_err(|error| map_oss_error("presign_put", key, &error))?;
        Ok(request.uri().to_string())
    }

    async fn delete(&self, locator: &ObjectLocator) -> Result<(), FsError> {
        reject_borrowed_write(locator, "delete")?;
        let key = locator_logical_key(locator)?;
        self.operator
            .delete(&self.physical_key(locator)?)
            .await
            .map_err(|e| map_oss_error("delete", key, &e))
    }
}

#[cfg(test)]
mod tests {
    use holtfs_core::{OssAddressingStyle, StorageAdapter as _};

    use super::*;

    fn config(managed_prefix: &str) -> OssConfig {
        OssConfig::builder()
            .endpoint("http://127.0.0.1:9000")
            .bucket("test")
            .access_key_id("access")
            .access_key_secret("secret")
            .managed_prefix(managed_prefix)
            .build()
    }

    #[test]
    fn managed_prefix_is_validated_and_styles_fall_back() {
        assert!(OssAdapter::new(&config("holtfs/")).is_ok());
        for invalid in ["/tenant", "../tenant", "tenant//nested"] {
            let error = OssAdapter::new(&config(invalid)).expect_err("invalid prefix must fail");
            assert_eq!(error.code, ErrorCode::InvalidPath);
        }
        let cfg = config("holtfs");
        assert_eq!(cfg.presign_endpoint_or_default(), cfg.endpoint);
        assert_eq!(
            cfg.presign_addressing_style_or_default(),
            OssAddressingStyle::Virtual
        );
        let styled = OssConfig::builder()
            .endpoint("https://oss-cn-example.aliyuncs.com")
            .bucket("test")
            .access_key_id("access")
            .access_key_secret("secret")
            .presign_endpoint("https://public.example.com".to_string())
            .presign_addressing_style(OssAddressingStyle::Cname)
            .build();
        assert_eq!(
            styled.presign_endpoint_or_default(),
            "https://public.example.com"
        );
        assert_eq!(
            styled.presign_addressing_style_or_default(),
            OssAddressingStyle::Cname
        );
    }

    /// 0015 §2.2 映射表全组合：managed_prefix 空/非空 × Managed/Borrowed。Borrowed
    /// 永不叠加（宿主既有对象）；剥离与映射成对（list 返回逻辑 key）。
    #[test]
    fn physical_key_maps_managed_with_prefix_and_borrowed_raw() {
        let managed = ObjectLocator::managed("content/abc").expect("managed");
        let borrowed = ObjectLocator::borrowed("prod/a.png").expect("borrowed");

        let unprefixed = OssAdapter::new(&config("")).expect("adapter without prefix");
        assert_eq!(
            unprefixed.physical_key(&managed).expect("map"),
            "content/abc"
        );
        assert_eq!(
            unprefixed.physical_key(&borrowed).expect("map"),
            "prod/a.png"
        );

        let prefixed = OssAdapter::new(&config("holtfs")).expect("adapter with prefix");
        assert_eq!(
            prefixed.physical_key(&managed).expect("map"),
            "holtfs/content/abc"
        );
        assert_eq!(prefixed.physical_key(&borrowed).expect("map"), "prod/a.png");
        assert_eq!(
            logical_oss_key("holtfs", "holtfs/content/abc").expect("strip"),
            "content/abc"
        );
        assert_eq!(
            logical_oss_key("", "content/abc").expect("strip"),
            "content/abc"
        );
        assert!(logical_oss_key("holtfs", "other/content/abc").is_err());
    }

    /// §2.4 防线在 adapter 入口复检（不触网络）：写类操作对 Borrowed 一律
    /// `borrowed_object_immutable`；presign_put 仅 staging/ Managed；字面量构造绕过
    /// core 构造器同样被拦。
    #[tokio::test]
    async fn locator_defense_rejects_at_the_adapter_entrance() {
        let adapter = OssAdapter::new(&config("holtfs")).expect("adapter");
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
                    .put(&borrowed, Bytes::from_static(b"x"), "text/plain")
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
                    .presign_put(&borrowed, Duration::from_mins(1))
                    .await
                    .err()
                    .map(|error| (error.code, error.constraint.unwrap_or_default())),
            ),
        ] {
            let (code, constraint) =
                outcome.unwrap_or_else(|| panic!("{operation} on Borrowed succeeded"));
            assert_eq!(code, ErrorCode::InvalidInput, "{operation}");
            assert_eq!(constraint, "borrowed_object_immutable", "{operation}");
        }
        let scope = adapter
            .presign_put(
                &ObjectLocator::managed("content/abc").expect("managed"),
                Duration::from_mins(1),
            )
            .await
            .expect_err("presign_put outside staging/ must fail");
        assert_eq!(scope.code, ErrorCode::InvalidInput);
        assert_eq!(scope.constraint.as_deref(), Some("presign_put_scope"));
        let literal = adapter
            .head(&ObjectLocator::Managed {
                logical_key: "prod/not-managed.png".to_string(),
            })
            .await
            .expect_err("literal off-prefix Managed must fail");
        assert_eq!(literal.code, ErrorCode::InvalidInput);
        assert_eq!(literal.constraint.as_deref(), Some("managed_key_prefix"));
    }

    /// 错误分类：NotFound → 结构化 not_found；其余 → backend + 固定分类短语；
    /// 原始 Display 可能携带 endpoint/bucket/签名 query——零泄漏（0015 §2.3 纪律）。
    #[test]
    fn error_classification_is_stable_and_never_leaks_backend_details() {
        let leak_host = "secret-bucket.oss-cn-hangzhou.aliyuncs.com";
        let leak_sig = "X-Oss-Signature=deadbeef&OSSAccessKeyId=secret-ak";
        let cases: Vec<(opendal::ErrorKind, ErrorCode, &str)> = vec![
            (
                opendal::ErrorKind::NotFound,
                ErrorCode::NotFound,
                "object content/ab",
            ),
            (
                opendal::ErrorKind::PermissionDenied,
                ErrorCode::Backend,
                "access denied by the storage backend",
            ),
            (
                opendal::ErrorKind::ConfigInvalid,
                ErrorCode::Backend,
                "invalid storage configuration",
            ),
            (
                opendal::ErrorKind::RateLimited,
                ErrorCode::Backend,
                "storage backend rate limited the request",
            ),
            (
                opendal::ErrorKind::RangeNotSatisfied,
                ErrorCode::Backend,
                "requested range is not satisfiable",
            ),
            (
                opendal::ErrorKind::Unexpected,
                ErrorCode::Backend,
                "storage backend error",
            ),
            (
                opendal::ErrorKind::Unsupported,
                ErrorCode::Backend,
                "operation not supported by this backend",
            ),
            (
                opendal::ErrorKind::AlreadyExists,
                ErrorCode::Backend,
                "object already exists",
            ),
            (
                opendal::ErrorKind::IsADirectory,
                ErrorCode::Backend,
                "object path is a directory",
            ),
            (
                opendal::ErrorKind::NotADirectory,
                ErrorCode::Backend,
                "object path is not a directory",
            ),
            (
                opendal::ErrorKind::IsSameFile,
                ErrorCode::Backend,
                "copy source and destination are the same object",
            ),
            (
                opendal::ErrorKind::ConditionNotMatch,
                ErrorCode::Backend,
                "request precondition failed",
            ),
        ];
        for (kind, code, message) in cases {
            let raw = opendal::Error::new(
                kind,
                format!("request to https://{leak_host}/content/ab?{leak_sig} failed"),
            );
            let error = map_oss_error("get", "content/ab", &raw);
            assert_eq!(error.code, code, "{kind:?}");
            assert!(
                error.message.contains(message),
                "{kind:?}: {}",
                error.message
            );
            for secret in [
                leak_host,
                leak_sig,
                "secret-bucket",
                "secret-ak",
                "Signature",
            ] {
                assert!(
                    !error.message.contains(secret),
                    "{kind:?}: agent-facing message leaked {secret}: {}",
                    error.message
                );
            }
        }
    }

    #[test]
    fn config_debug_is_redacted() {
        let cfg = OssConfig::builder()
            .endpoint("https://oss-cn-example.aliyuncs.com")
            .bucket("test")
            .access_key_id("akid")
            .access_key_secret("ak-secret-value")
            .security_token("sts-token-value".to_string())
            .build();
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("ak-secret-value"));
        assert!(!debug.contains("sts-token-value"));
        assert!(debug.contains("<redacted>"));
        assert!(debug.contains("oss-cn-example.aliyuncs.com"));
    }
}
