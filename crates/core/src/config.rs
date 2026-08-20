//! 配置体系（anchor spec §10）。
//!
//! 统一 `FsConfig { db, storage, inline_threshold, limits }`。本阶段只提供代码构造
//! （builder）；env 注入（`HOLTFS_DATABASE_URL`、`HOLTFS_S3_*`）随 facade/CLI 落地（P2）。

use std::time::Duration;

use serde::{Deserialize, Serialize};
use typed_builder::TypedBuilder;

use crate::{ErrorCode, FsError};

/// 校验 PostgreSQL schema 标识符。
///
/// schema 名会进入 DDL/限定表名，数据库参数绑定无法覆盖标识符，因此只接受
/// 未加引号的便携 SQL 标识符：首字符为 ASCII 字母或 `_`，其余字符为 ASCII
/// 字母、数字或 `_`。调用方输入不做转义或清洗，非法值直接拒绝。
pub fn validate_schema_name(schema: &str) -> Result<(), FsError> {
    let mut chars = schema.chars();
    let Some(first) = chars.next() else {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "schema name must not be empty",
        ));
    };
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("invalid schema name: {schema}"),
        )
        .with_hint("use an unquoted SQL identifier containing only ASCII letters, digits, and _"));
    }
    Ok(())
}

/// 顶层配置。
#[derive(Clone, Debug, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct FsConfig {
    /// DB 配置。
    pub db: DbConfig,
    /// 对象存储配置。
    pub storage: StorageConfig,
    /// inline 阈值（字节），默认 64 KiB。文本 ≤ 阈值优先 inline（grep 可下推）。
    #[builder(default = 64 * 1024)]
    pub inline_threshold: u64,
    /// 配额。
    #[builder(default)]
    pub limits: Limits,
}

/// DB 配置。
#[derive(Clone, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct DbConfig {
    /// 连接串（postgres:// 或 sqlite 路径/`:memory:`）。
    #[builder(setter(into))]
    pub url: String,
    /// schema 命名空间（默认 `holtfs`；§5.4 命名空间可配，不做列名映射）。
    #[builder(default = "holtfs".to_string(), setter(into))]
    pub schema: String,
    /// 连接池大小。
    #[builder(default = 10)]
    pub pool_size: u32,
}

impl std::fmt::Debug for DbConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 连接串可能含 postgres://user:password@host/db，Debug 必须脱敏 userinfo。
        let redacted_url = redact_url_userinfo(&self.url);
        f.debug_struct("DbConfig")
            .field("url", &redacted_url)
            .field("schema", &self.schema)
            .field("pool_size", &self.pool_size)
            .finish()
    }
}

/// 脱敏 URL 的 userinfo 部分（`scheme://user:pass@host/...` → `scheme://user:***@host/...`）。
fn redact_url_userinfo(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let rest = &url[scheme_end + 3..];
    let Some(at) = rest.find('@') else {
        return url.to_string();
    };
    let userinfo = &rest[..at];
    let user = userinfo.split(':').next().unwrap_or("");
    format!("{}://{}:***@{}", &url[..scheme_end], user, &rest[at + 1..])
}

/// 对象存储配置。
#[derive(Clone, Debug, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct StorageConfig {
    /// 后端。
    pub backend: StorageBackend,
}

/// 对象存储后端。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StorageBackend {
    /// S3 兼容（AWS/R2/MinIO/OSS/Supabase Storage）。
    S3(S3Config),
    /// 宿主本地文件系统（开发用；presign 返回结构化 unsupported）。
    LocalFs {
        /// 根目录。
        root: String,
    },
    /// 进程内存（测试用；presign 返回结构化 unsupported）。
    Memory,
}

/// S3 配置。
#[derive(Clone, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct S3Config {
    /// 端点（S3 兼容端点用 path-style，见 spike-object-store-presign）。
    #[builder(setter(into))]
    pub endpoint: String,
    /// region。
    #[builder(setter(into))]
    pub region: String,
    /// bucket 名。
    #[builder(setter(into))]
    pub bucket: String,
    /// access key id。
    #[builder(setter(into))]
    pub access_key_id: String,
    /// secret access key（Debug 输出脱敏）。
    #[builder(setter(into))]
    pub secret_access_key: String,
    /// path-style 访问（S3 兼容端点恒 true；仅 AWS 官方可 false）。
    #[builder(default = true)]
    pub path_style: bool,
    /// key 前缀（默认 `""`，建议 `holtfs/`）。
    #[builder(default, setter(into))]
    pub prefix: String,
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field("path_style", &self.path_style)
            .field("prefix", &self.prefix)
            .finish()
    }
}

/// 配额（默认值 + 可配；集中式 FsLimits 的完整版见附录 A，此处为先行的最小集）。
#[derive(Clone, Debug, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct Limits {
    /// 单文件最大字节数。
    #[builder(default = 256 * 1024 * 1024)]
    pub max_file_size: u64,
    /// 单 workspace 最大节点数。
    #[builder(default = 1_000_000)]
    pub max_nodes_per_workspace: u64,
    /// grep 超时。
    #[builder(default = Duration::from_secs(30))]
    pub grep_timeout: Duration,
    /// find 单调用最大返回行数。
    #[builder(default = 10_000)]
    pub max_find_results: u64,
    /// grep 单调用最大返回行数。
    #[builder(default = 10_000)]
    pub max_grep_results: u64,
    /// 单命令输出最大字节数（防 cat 巨文件爆 context）。
    #[builder(default = 16 * 1024 * 1024)]
    pub max_output_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self::builder().build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_config_debug_redacts_secret() {
        let cfg = S3Config::builder()
            .endpoint("http://127.0.0.1:9500")
            .region("us-east-1")
            .bucket("b")
            .access_key_id("akid")
            .secret_access_key("super-secret-value")
            .build();
        let dbg = format!("{cfg:?}");
        assert!(
            !dbg.contains("super-secret-value"),
            "secret leaked in Debug: {dbg}"
        );
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn db_config_debug_redacts_password() {
        let cfg = DbConfig::builder()
            .url("postgres://holtfs:s3cret-pw@db.internal:5432/app")
            .build();
        let dbg = format!("{cfg:?}");
        assert!(
            !dbg.contains("s3cret-pw"),
            "db password leaked in Debug: {dbg}"
        );
        assert!(
            dbg.contains("holtfs:***@db.internal"),
            "should keep user+host: {dbg}"
        );

        // 无凭证的 URL 原样输出
        let plain = DbConfig::builder().url("sqlite::memory:").build();
        assert!(format!("{plain:?}").contains("sqlite::memory:"));
    }

    #[test]
    fn limits_defaults_are_sane() {
        let l = Limits::default();
        assert!(l.max_file_size > 0);
        assert!(l.grep_timeout > Duration::ZERO);
    }

    #[test]
    fn fs_config_builds_with_defaults() {
        let cfg = FsConfig::builder()
            .db(DbConfig::builder().url("sqlite::memory:").build())
            .storage(
                StorageConfig::builder()
                    .backend(StorageBackend::Memory)
                    .build(),
            )
            .build();
        assert_eq!(cfg.inline_threshold, 64 * 1024);
        assert_eq!(cfg.db.schema, "holtfs");
    }

    #[test]
    fn schema_name_rejects_sql_fragments() {
        assert!(validate_schema_name("holtfs_contract_1").is_ok());
        assert!(validate_schema_name("_private").is_ok());
        for invalid in ["", "1schema", "with-dash", "x; DROP SCHEMA x", "quoted\""] {
            let error = validate_schema_name(invalid).expect_err("invalid schema must fail");
            assert_eq!(error.code, ErrorCode::InvalidInput);
        }
    }
}
