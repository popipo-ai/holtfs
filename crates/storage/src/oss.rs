//! 原生阿里云 OSS 后端（0015，基于 OpenDAL `services-oss`）。
//!
//! 与 S3 adapter 只共享 [`StorageAdapter`] port，不共享签名 policy：OSS 原生访问
//! 要求 virtual-hosted 域名，双 endpoint（内网 server 请求 / 公网 presign）是一等
//! 配置。OpenDAL 类型不泄漏出本模块。

use std::{num::NonZeroU64, ops::Range, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt as _, TryStreamExt as _};
use holtfs_core::{
    ByteStream, ErrorCode, FsError, ObjectInfo, ObjectInfoStream, ObjectLocator, OssConfig,
    StorageAdapter, StorageCaps,
};
use opendal::{Operator, services::Oss};

use crate::{bounded_read_range, validate_mime_type, validate_prefix};

/// 把 OpenDAL 错误归类为稳定的粗粒度原因——原始 `Display` 可能携带 endpoint/bucket/
/// 签名 query，不得进入 agent 面向的错误消息（与 `s3_error_kind` 同一纪律）。
fn oss_error_kind(error: &opendal::Error) -> &'static str {
    match error.kind() {
        opendal::ErrorKind::NotFound => "object not found",
        opendal::ErrorKind::PermissionDenied => "access denied by the storage backend",
        opendal::ErrorKind::IsADirectory | opendal::ErrorKind::NotADirectory => {
            "invalid object path"
        }
        opendal::ErrorKind::AlreadyExists => "object already exists",
        opendal::ErrorKind::RateLimited => "storage backend rate limited the request",
        opendal::ErrorKind::IsSameFile => "copy source and destination are the same object",
        opendal::ErrorKind::ConditionNotMatch => "request precondition failed",
        opendal::ErrorKind::Unsupported => "operation not supported by this backend",
        opendal::ErrorKind::ConfigInvalid => "invalid storage configuration",
        _ => "storage backend error",
    }
}

fn map_oss_error(operation: &str, key: &str, error: &opendal::Error) -> FsError {
    if error.kind() == opendal::ErrorKind::NotFound {
        FsError::not_found(format!("object {key}"))
    } else {
        FsError::new(
            ErrorCode::Backend,
            format!("oss {operation} {key}: {}", oss_error_kind(error)),
        )
    }
}

/// managed 物理 key 反向剥离（list 返回逻辑 key，不泄漏 `managed_prefix`）。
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
                "oss list returned an object key outside the managed prefix",
            )
        })
}

fn to_utc(timestamp: opendal::raw::Timestamp) -> Result<chrono::DateTime<chrono::Utc>, FsError> {
    let timestamp = timestamp.into_inner();
    let secs = timestamp.as_second();
    let nanos = u32::try_from(timestamp.subsec_nanosecond()).map_err(|_| {
        FsError::new(
            ErrorCode::Backend,
            "oss returned a negative last-modified subsecond",
        )
    })?;
    chrono::DateTime::from_timestamp(secs, nanos).ok_or_else(|| {
        FsError::new(
            ErrorCode::Backend,
            "oss returned an out-of-range last-modified timestamp",
        )
    })
}

/// 原生阿里云 OSS 后端。
pub struct OssAdapter {
    operator: Operator,
    managed_prefix: String,
}

/// 从配置构建裸 OpenDAL operator（测试夹具专用：契约矩阵的宿主侧种子通道——
/// 宿主自有 client 写 borrowed 命名空间，不经 [`StorageAdapter`] port）。
#[doc(hidden)]
pub fn build_raw_oss_operator(cfg: &OssConfig) -> Result<Operator, FsError> {
    OssAdapter::new(cfg).map(|adapter| adapter.operator)
}

impl std::fmt::Debug for OssAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OssAdapter")
            .field("managed_prefix", &self.managed_prefix)
            .field("operator", &"<opendal>")
            .finish()
    }
}

impl OssAdapter {
    /// 从配置构建。endpoint/presign_endpoint 与 addressing style 直接映射 OpenDAL；
    /// 缺省回落在配置层已表达（见 [`OssConfig`] 字段文档）。
    pub fn new(cfg: &OssConfig) -> Result<Self, FsError> {
        validate_prefix(&cfg.managed_prefix)?;
        // OpenDAL 0.58 的 HTTP transport 是显式进程级安装（first-installed-wins）：
        // 宿主若已安装自有 transport，此调用不覆盖；否则装上 reqwest-rustls 默认实现。
        opendal::install_default();
        let mut builder = Oss::default()
            .endpoint(&cfg.endpoint)
            .bucket(&cfg.bucket)
            .access_key_id(&cfg.access_key_id)
            .access_key_secret(&cfg.access_key_secret)
            .addressing_style(cfg.addressing_style.as_str());
        if let Some(presign_endpoint) = &cfg.presign_endpoint {
            builder = builder.presign_endpoint(presign_endpoint);
        }
        if let Some(token) = &cfg.security_token {
            builder = builder.security_token(token);
        }
        if let Some(style) = cfg.presign_addressing_style {
            builder = builder.presign_addressing_style(style.as_str());
        }
        let operator = Operator::new(builder).map_err(|error| {
            FsError::new(
                ErrorCode::InvalidInput,
                format!(
                    "invalid oss storage configuration: {}",
                    oss_error_kind(&error)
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

    /// locator 映射物理 key（0015 §2.2）：managed 逻辑 key 叠加 `managed_prefix`，
    /// borrowed 原始 key 原样。
    fn full_key(&self, locator: &ObjectLocator) -> String {
        match locator {
            ObjectLocator::Managed { logical_key } if !self.managed_prefix.is_empty() => {
                format!("{}/{logical_key}", self.managed_prefix)
            }
            _ => locator.key().to_string(),
        }
    }

    /// stat → port 的 ObjectInfo（key 还原为逻辑 key）。
    async fn info(&self, locator: &ObjectLocator) -> Result<ObjectInfo, FsError> {
        let key = locator.key();
        let metadata = self
            .operator
            .stat(&self.full_key(locator))
            .await
            .map_err(|error| map_oss_error("head", key, &error))?;
        let last_modified = match metadata.last_modified() {
            Some(timestamp) => to_utc(timestamp)?,
            None => chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
        };
        Ok(ObjectInfo::new(
            key.to_string(),
            metadata.content_length(),
            last_modified,
            metadata.etag().map(ToString::to_string),
        ))
    }
}

#[async_trait]
impl StorageAdapter for OssAdapter {
    fn capabilities(&self) -> StorageCaps {
        StorageCaps::full()
    }

    async fn put(&self, locator: &ObjectLocator, data: Bytes, mime: &str) -> Result<(), FsError> {
        locator.ensure_mutable("put")?;
        validate_mime_type(mime)?;
        let key = locator.key();
        self.operator
            .write_with(&self.full_key(locator), data)
            .content_type(mime)
            .await
            .map(|_metadata| ())
            .map_err(|error| map_oss_error("put", key, &error))
    }

    async fn get(
        &self,
        locator: &ObjectLocator,
        range: Option<Range<u64>>,
        max_bytes: NonZeroU64,
    ) -> Result<Bytes, FsError> {
        let key = locator.key();
        let path = self.full_key(locator);
        // 先 stat 再聚合：OpenDAL 的 read 直接聚合为 Buffer，有界契约必须在
        // 下载前判定（与 s3 range read 的 head 前置同一形态）。
        let metadata = self
            .operator
            .stat(&path)
            .await
            .map_err(|error| map_oss_error("head", key, &error))?;
        let selected = bounded_read_range(metadata.content_length(), range, max_bytes)?;
        if selected.is_empty() {
            return Ok(Bytes::new());
        }
        let buffer = self
            .operator
            .read_with(&path)
            .range(selected)
            .await
            .map_err(|error| map_oss_error("get", key, &error))?;
        Ok(buffer.to_bytes())
    }

    async fn head(&self, locator: &ObjectLocator) -> Result<ObjectInfo, FsError> {
        self.info(locator).await
    }

    async fn get_stream(&self, locator: &ObjectLocator) -> Result<ByteStream, FsError> {
        let key = locator.key();
        let reader = self
            .operator
            .reader(&self.full_key(locator))
            .await
            .map_err(|error| map_oss_error("get", key, &error))?;
        let stream = reader
            .into_bytes_stream(..)
            .await
            .map_err(|error| map_oss_error("get", key, &error))?;
        let stream_key = key.to_string();
        Ok(Box::pin(stream.map(move |chunk| {
            chunk.map_err(|_error| {
                FsError::new(
                    ErrorCode::Backend,
                    format!("oss stream {stream_key}: storage backend read failed"),
                )
            })
        })))
    }

    fn list_stream(&self, prefix: &str) -> ObjectInfoStream {
        if let Err(error) = validate_prefix(prefix) {
            return Box::pin(futures::stream::once(async move { Err(error) }));
        }
        // list 语义 = managed 命名空间（0015 §2.1）：物理 scope 恒叠加 managed_prefix；
        // OpenDAL list 是目录语义，扫描最近目录后按精确逻辑前缀过滤（与 s3 同一形态）。
        let scope = prefix
            .strip_suffix('/')
            .unwrap_or_else(|| prefix.rsplit_once('/').map_or("", |(parent, _name)| parent));
        let physical_scope = if scope.is_empty() {
            if self.managed_prefix.is_empty() {
                String::new()
            } else {
                format!("{}/", self.managed_prefix)
            }
        } else if self.managed_prefix.is_empty() {
            format!("{scope}/")
        } else {
            format!("{}/{scope}/", self.managed_prefix)
        };
        let exact_prefix = prefix.to_string();
        let managed_prefix = self.managed_prefix.clone();
        let operator = self.operator.clone();
        let make_lister =
            async move { operator.lister_with(&physical_scope).recursive(true).await };
        Box::pin(
            futures::stream::once(make_lister)
                .map_err(move |error| {
                    FsError::new(
                        ErrorCode::Backend,
                        format!("oss list: {}", oss_error_kind(&error)),
                    )
                })
                .map_ok(move |lister| {
                    let exact_prefix = exact_prefix.clone();
                    let managed_prefix = managed_prefix.clone();
                    lister.filter_map(move |item| {
                        let exact_prefix = exact_prefix.clone();
                        let managed_prefix = managed_prefix.clone();
                        async move {
                            match item {
                                Ok(entry) => {
                                    if entry.metadata().mode() != opendal::EntryMode::FILE {
                                        return None;
                                    }
                                    let logical =
                                        match logical_oss_key(&managed_prefix, entry.path()) {
                                            Ok(logical) => logical,
                                            Err(error) => return Some(Err(error)),
                                        };
                                    if !logical.starts_with(&exact_prefix) {
                                        return None;
                                    }
                                    let last_modified =
                                        entry.metadata().last_modified().map(to_utc);
                                    let info = match last_modified {
                                        Some(Ok(last_modified)) => Ok(ObjectInfo::new(
                                            logical,
                                            entry.metadata().content_length(),
                                            last_modified,
                                            entry.metadata().etag().map(ToString::to_string),
                                        )),
                                        Some(Err(error)) => Err(error),
                                        None => Ok(ObjectInfo::new(
                                            logical,
                                            entry.metadata().content_length(),
                                            chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
                                            entry.metadata().etag().map(ToString::to_string),
                                        )),
                                    };
                                    Some(info)
                                }
                                Err(error) => Some(Err(FsError::new(
                                    ErrorCode::Backend,
                                    format!("oss list {exact_prefix}: {}", oss_error_kind(&error)),
                                ))),
                            }
                        }
                    })
                })
                .try_flatten(),
        )
    }

    async fn copy(&self, from: &ObjectLocator, to: &ObjectLocator) -> Result<(), FsError> {
        from.ensure_mutable("copy")?;
        to.ensure_mutable("copy")?;
        if from == to {
            self.head(from).await?;
            return Ok(());
        }
        let from_key = from.key();
        self.operator
            .copy(&self.full_key(from), &self.full_key(to))
            .await
            .map(|_metadata| ())
            .map_err(|error| map_oss_error("copy", from_key, &error))
    }

    async fn presign_get(&self, locator: &ObjectLocator, ttl: Duration) -> Result<String, FsError> {
        let key = locator.key();
        let request = self
            .operator
            .presign_read(&self.full_key(locator), ttl)
            .await
            .map_err(|error| map_oss_error("presign_get", key, &error))?;
        Ok(request.uri().to_string())
    }

    async fn presign_put(&self, locator: &ObjectLocator, ttl: Duration) -> Result<String, FsError> {
        locator.ensure_staging("presign_put")?;
        let key = locator.key();
        let request = self
            .operator
            .presign_write(&self.full_key(locator), ttl)
            .await
            .map_err(|error| map_oss_error("presign_put", key, &error))?;
        Ok(request.uri().to_string())
    }

    async fn delete(&self, locator: &ObjectLocator) -> Result<(), FsError> {
        locator.ensure_mutable("delete")?;
        let key = locator.key();
        self.operator
            .delete(&self.full_key(locator))
            .await
            .map_err(|error| map_oss_error("delete", key, &error))
    }
}
