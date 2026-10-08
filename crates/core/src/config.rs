//! 配置体系（anchor spec §10）。
//!
//! 统一 `FsConfig { db, storage, inline_threshold, limits }`。代码侧直接使用 builder，
//! YAML / environment / CLI layering 由 CLI crate 在进程边界完成。

use std::{num::NonZeroU64, time::Duration};

use serde::{Deserialize, Serialize};
use typed_builder::TypedBuilder;

use crate::{Dialect, ErrorCode, FsError, layout::DbLayout};

/// Resolve the supported database dialect from a connection URL without opening it.
pub fn database_dialect(url: &str) -> Result<Dialect, FsError> {
    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        Ok(Dialect::Postgres)
    } else if url.starts_with("sqlite:") {
        Ok(Dialect::Sqlite)
    } else {
        Err(FsError::new(
            ErrorCode::InvalidInput,
            "database URL must use the postgres, postgresql, or sqlite scheme",
        )
        .with_constraint("database_url"))
    }
}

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

impl FsConfig {
    /// Validate configuration before opening any external resource.
    pub fn validate(&self) -> Result<(), FsError> {
        if self.db.url.trim().is_empty() {
            return Err(config_error(
                "database_url",
                "database URL must not be empty",
            ));
        }
        let dialect = database_dialect(&self.db.url)?;
        if dialect == Dialect::Postgres {
            validate_schema_name(&self.db.schema)?;
        }
        // 边界校验即终止：layout 一旦合法，后续 adapter/门禁只消费 ValidatedLayout。
        self.db.layout.validate(dialect)?;
        if self.db.pool_size == 0 {
            return Err(config_error(
                "database_pool_size",
                "database pool size must be non-zero",
            ));
        }
        self.limits.validate()
    }

    /// Extract the validated, secret-free runtime policy used by [`crate::WorkspaceFs`].
    pub fn runtime_options(&self) -> Result<RuntimeOptions, FsError> {
        self.validate()?;
        RuntimeOptions::new(self.inline_threshold, self.limits.clone())
    }
}

/// DB 配置。
#[derive(Clone, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct DbConfig {
    /// 连接串（postgres:// 或 sqlite 路径/`:memory:`）。
    #[builder(setter(into))]
    pub url: String,
    /// schema 命名空间（默认 `holtfs`；§5.4 命名空间可配）。
    #[builder(default = "holtfs".to_string(), setter(into))]
    pub schema: String,
    /// 连接池大小。
    #[builder(default = 10)]
    pub pool_size: u32,
    /// 逻辑契约 → 物理标识符布局（默认 canonical managed；spec 0014）。
    #[builder(default)]
    #[serde(default)]
    pub layout: DbLayout,
}

impl std::fmt::Debug for DbConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 连接串可能含 postgres://user:password@host/db，Debug 必须脱敏 userinfo。
        let redacted_url = redact_url_userinfo(&self.url);
        // layout 只打 mode + fingerprint（0018 §39）：全量映射会把宿主的表名与列名
        // 泄进日志，而 fingerprint 已足够定位——它与 layout 控制行、doctor 输出同值。
        // bound 只在 PostgreSQL 合法，故按 Postgres 校验取的就是运行时那份 fingerprint。
        let fingerprint = self
            .layout
            .validate(Dialect::Postgres)
            .map_or_else(|_| "invalid".to_string(), |v| v.fingerprint().to_string());
        f.debug_struct("DbConfig")
            .field("url", &redacted_url)
            .field("schema", &self.schema)
            .field("pool_size", &self.pool_size)
            .field("layout_mode", &self.layout.mode.as_str())
            .field("layout_contract_version", &self.layout.contract_version)
            .field("layout_fingerprint", &fingerprint)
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
    /// S3 兼容（AWS/R2/MinIO/Supabase Storage；OSS 请用 `Oss` 变体，0015 §2.5）。
    S3(S3Config),
    /// 原生 OSS（OpenDAL `services-oss`，0015 §2.3）。
    Oss(OssConfig),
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

/// OSS 寻址方式（0015 §2.3；OpenDAL `services-oss` 的 `addressing_style` 形参）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OssAddressingStyle {
    /// virtual-hosted（默认，OSS 原生要求）。
    #[default]
    Virtual,
    /// path-style。
    Path,
    /// CNAME 自定义域。
    Cname,
}

impl OssAddressingStyle {
    /// OpenDAL builder 接受的字符串值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Virtual => "virtual",
            Self::Path => "path",
            Self::Cname => "cname",
        }
    }
}

impl std::str::FromStr for OssAddressingStyle {
    type Err = FsError;

    /// 边界校验（reject, don't sanitize）：非法值即 `invalid_input`，调用方补 constraint。
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "virtual" => Ok(Self::Virtual),
            "path" => Ok(Self::Path),
            "cname" => Ok(Self::Cname),
            other => Err(FsError::new(
                ErrorCode::InvalidInput,
                format!(
                    "invalid oss addressing style: {other:?} (expected virtual, path, or cname)"
                ),
            )),
        }
    }
}

/// OSS 配置（原生 OpenDAL `services-oss`；0015 §2.3，与 `S3Config` 同形）。
#[derive(Clone, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct OssConfig {
    /// 服务端请求 endpoint（宿主 BFF 在内网时给 internal endpoint）。
    #[builder(setter(into))]
    pub endpoint: String,
    /// 生成 presign URL 的 endpoint（浏览器可达公网）；缺省回落 `endpoint`。
    #[builder(default, setter(into, strip_option))]
    pub presign_endpoint: Option<String>,
    /// bucket 名。
    #[builder(setter(into))]
    pub bucket: String,
    /// access key id。
    #[builder(setter(into))]
    pub access_key_id: String,
    /// access key secret（Debug 输出脱敏）。
    #[builder(setter(into))]
    pub access_key_secret: String,
    /// 可选 STS 临时 token（Debug 输出脱敏）。长驻进程推荐改用环境变量 / `role_arn` /
    /// OIDC 由 OpenDAL 内建刷新——不要把即将过期的 token 固化进 client 生命周期。
    #[builder(default, setter(into, strip_option))]
    pub security_token: Option<String>,
    /// managed 对象的物理前缀（默认 `holtfs`；borrowed 对象永不叠加）。
    #[builder(default = "holtfs".to_string(), setter(into))]
    pub managed_prefix: String,
    /// 寻址方式（virtual 默认 / path / cname）。
    #[builder(default)]
    pub addressing_style: OssAddressingStyle,
    /// presign 寻址方式（缺省回落 `addressing_style`）。
    #[builder(default, setter(strip_option))]
    pub presign_addressing_style: Option<OssAddressingStyle>,
}

impl OssConfig {
    /// presign endpoint（缺省回落 `endpoint`）。
    #[must_use]
    pub fn presign_endpoint_or_default(&self) -> &str {
        self.presign_endpoint.as_deref().unwrap_or(&self.endpoint)
    }

    /// presign 寻址方式（缺省回落 `addressing_style`）。
    #[must_use]
    pub fn presign_addressing_style_or_default(&self) -> OssAddressingStyle {
        self.presign_addressing_style
            .unwrap_or(self.addressing_style)
    }
}

impl std::fmt::Debug for OssConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 口径（S3Config 既有政策）：access_key_id 视为非秘密标识符明文展示；
        // access_key_secret 与 security_token 恒脱敏。
        f.debug_struct("OssConfig")
            .field("endpoint", &self.endpoint)
            .field("presign_endpoint", &self.presign_endpoint)
            .field("bucket", &self.bucket)
            .field("access_key_id", &self.access_key_id)
            .field("access_key_secret", &"<redacted>")
            .field(
                "security_token",
                &self.security_token.as_ref().map(|_| "<redacted>"),
            )
            .field("managed_prefix", &self.managed_prefix)
            .field("addressing_style", &self.addressing_style)
            .field("presign_addressing_style", &self.presign_addressing_style)
            .finish()
    }
}

/// Centralized runtime limits.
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
    #[serde(with = "duration_serde")]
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
    /// 单次 shell 执行接受的最大 source 字节数。
    #[builder(default = 64 * 1024)]
    pub max_source_bytes: u64,
    /// 单条 shell pipeline 的最大 stage 数。
    #[builder(default = 16)]
    pub max_pipe_stages: u64,
    /// 单次 shell source 的最大 command 数。
    #[builder(default = 64)]
    pub max_command_count: u64,
    /// Database-backed operation deadline used by bounded find/grep execution.
    #[builder(default = Duration::from_secs(30))]
    #[serde(with = "duration_serde")]
    pub operation_timeout: Duration,
    /// Maximum caller-selected staging session TTL.
    #[builder(default = Duration::from_hours(1))]
    #[serde(with = "duration_serde")]
    pub staging_ttl: Duration,
    /// Maximum caller-selected browser upload TTL.
    #[builder(default = Duration::from_mins(15))]
    #[serde(with = "duration_serde")]
    pub upload_ttl: Duration,
    /// Minimum object age before orphan GC may delete it.
    #[builder(default = Duration::from_hours(1))]
    #[serde(with = "duration_serde")]
    pub orphan_grace: Duration,
    /// Maximum number of object keys in one GC reference query.
    #[builder(default = 256)]
    pub gc_batch_size: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl Limits {
    /// Validate every load-bearing limit at the runtime construction boundary.
    pub fn validate(&self) -> Result<(), FsError> {
        for (name, value) in [
            ("max_file_size", self.max_file_size),
            ("max_nodes_per_workspace", self.max_nodes_per_workspace),
            ("max_find_results", self.max_find_results),
            ("max_grep_results", self.max_grep_results),
            ("max_output_bytes", self.max_output_bytes),
            ("max_source_bytes", self.max_source_bytes),
            ("max_pipe_stages", self.max_pipe_stages),
            ("max_command_count", self.max_command_count),
        ] {
            if value == 0 {
                return Err(config_error(name, format!("{name} must be non-zero")));
            }
        }
        for (name, value) in [
            ("grep_timeout", self.grep_timeout),
            ("operation_timeout", self.operation_timeout),
            ("staging_ttl", self.staging_ttl),
            ("upload_ttl", self.upload_ttl),
            ("orphan_grace", self.orphan_grace),
        ] {
            if value.is_zero() {
                return Err(config_error(name, format!("{name} must be non-zero")));
            }
        }
        if self.orphan_grace <= self.operation_timeout {
            return Err(config_error(
                "orphan_grace",
                "orphan_grace must be greater than operation_timeout",
            ));
        }
        if self.gc_batch_size == 0 || self.gc_batch_size > crate::MAX_REFERENCE_KEY_BATCH {
            return Err(config_error(
                "gc_batch_size",
                format!(
                    "gc_batch_size must be between 1 and {}",
                    crate::MAX_REFERENCE_KEY_BATCH
                ),
            ));
        }
        // 有界检索按 `limit + 1` 探测溢出（`specs/feat/0009` D4），故上限本身还要
        // 留出探测位——`limit + 1` 必须仍落在 DB `LIMIT` 的合法范围内。
        for (name, value) in [
            ("max_find_results", self.max_find_results),
            ("max_grep_results", self.max_grep_results),
        ] {
            let probe = value
                .checked_add(1)
                .filter(|probe| i64::try_from(*probe).is_ok());
            if probe.is_none() {
                return Err(config_error(
                    name,
                    format!(
                        "{name} must leave room for the overflow probe within the database LIMIT \
                         range"
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// Validated, secret-free policy retained by an opened workspace facade.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RuntimeOptions {
    /// Inline text threshold in bytes.
    inline_threshold: u64,
    /// Runtime resource limits.
    limits: Limits,
    max_file_size: NonZeroU64,
    max_nodes_per_workspace: NonZeroU64,
    search: SearchLimits,
}

#[derive(Clone, Copy, Debug)]
struct SearchLimits {
    find: NonZeroU64,
    grep: NonZeroU64,
}

impl RuntimeOptions {
    /// Construct runtime options after validating all limits.
    pub fn new(inline_threshold: u64, limits: Limits) -> Result<Self, FsError> {
        limits.validate()?;
        let max_file_size = validated_nonzero(limits.max_file_size, "max_file_size")?;
        let max_nodes_per_workspace =
            validated_nonzero(limits.max_nodes_per_workspace, "max_nodes_per_workspace")?;
        let search = SearchLimits {
            find: validated_nonzero(limits.max_find_results, "max_find_results")?,
            grep: validated_nonzero(limits.max_grep_results, "max_grep_results")?,
        };
        Ok(Self {
            inline_threshold,
            limits,
            max_file_size,
            max_nodes_per_workspace,
            search,
        })
    }

    /// Inline text threshold in bytes.
    #[must_use]
    pub const fn inline_threshold(&self) -> u64 {
        self.inline_threshold
    }

    /// Validated runtime limits.
    #[must_use]
    pub const fn limits(&self) -> &Limits {
        &self.limits
    }

    pub(crate) const fn max_file_size(&self) -> NonZeroU64 {
        self.max_file_size
    }

    pub(crate) const fn max_nodes_per_workspace(&self) -> NonZeroU64 {
        self.max_nodes_per_workspace
    }

    pub(crate) const fn max_find_results(&self) -> NonZeroU64 {
        self.search.find
    }

    pub(crate) const fn max_grep_results(&self) -> NonZeroU64 {
        self.search.grep
    }
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        let limits = Limits::default();
        Self {
            inline_threshold: 64 * 1024,
            max_file_size: NonZeroU64::new(limits.max_file_size).unwrap_or(NonZeroU64::MIN),
            max_nodes_per_workspace: NonZeroU64::new(limits.max_nodes_per_workspace)
                .unwrap_or(NonZeroU64::MIN),
            search: SearchLimits {
                find: NonZeroU64::new(limits.max_find_results).unwrap_or(NonZeroU64::MIN),
                grep: NonZeroU64::new(limits.max_grep_results).unwrap_or(NonZeroU64::MIN),
            },
            limits,
        }
    }
}

fn validated_nonzero(value: u64, constraint: &'static str) -> Result<NonZeroU64, FsError> {
    NonZeroU64::new(value).ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            format!("validated {constraint} unexpectedly became zero"),
        )
        .with_constraint(constraint)
    })
}

fn config_error(constraint: &'static str, message: impl Into<String>) -> FsError {
    FsError::new(ErrorCode::InvalidInput, message).with_constraint(constraint)
}

mod duration_serde {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Seconds(u64),
        Exact { secs: u64, nanos: u32 },
    }

    #[derive(Serialize)]
    struct Exact {
        secs: u64,
        nanos: u32,
    }

    pub fn serialize<S>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if value.subsec_nanos() == 0 {
            value.as_secs().serialize(serializer)
        } else {
            Exact {
                secs: value.as_secs(),
                nanos: value.subsec_nanos(),
            }
            .serialize(serializer)
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Duration, D::Error>
    where
        D: Deserializer<'de>,
    {
        match Repr::deserialize(deserializer)? {
            Repr::Seconds(seconds) => Ok(Duration::from_secs(seconds)),
            Repr::Exact { secs, nanos } => Ok(Duration::new(secs, nanos)),
        }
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

    /// bound layout 的物理标识符全部用 `host_` 前缀，便于断言它们不出现在 Debug 里。
    const HOST_BOUND_LAYOUT: &str = r#"{
      "mode": "bound",
      "file_graph": {
        "nodes": {
          "table": "host_app.host_private_files",
          "columns": {
            "id": "id", "workspace_id": "host_tenant", "parent_id": "host_parent",
            "name": "host_basename", "kind": "host_kind",
            "current_revision_id": "host_current_rev", "deleted_at": "host_deleted_at",
            "created_at": "host_created_at", "modified_at": "host_updated_at"
          }
        },
        "revisions": {
          "table": "host_app.host_revisions",
          "columns": {
            "id": "id", "node_id": "host_file_id", "base_revision_id": "host_base",
            "storage": "host_storage", "content_text": "host_content",
            "content_key": "host_object_key", "content_hash": "host_hash",
            "size_bytes": "host_size", "mime_type": "host_mime",
            "status": "host_commit_status", "actor": "host_actor",
            "created_at": "host_created_at"
          }
        },
        "revision_metadata": {
          "table": "host_app.host_provenance",
          "columns": {
            "revision_id": "host_revision_id", "integrity_status": "host_integrity",
            "content_ownership": "host_ownership", "created_at": "host_created_at"
          }
        }
      }
    }"#;

    #[test]
    fn db_config_debug_does_not_leak_bound_layout_mappings() {
        let layout: DbLayout = serde_json::from_str(HOST_BOUND_LAYOUT).expect("valid bound layout");
        let cfg = DbConfig::builder()
            .url("postgres://holtfs@db.internal:5432/app")
            .layout(layout)
            .build();
        let dbg = format!("{cfg:?}");
        assert!(
            !dbg.contains("host_"),
            "host table/column mapping leaked in Debug: {dbg}"
        );
        assert!(dbg.contains("layout_mode: \"bound\""), "{dbg}");
        let fingerprint = dbg
            .split("layout_fingerprint: \"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_default();
        assert_eq!(
            fingerprint.len(),
            64,
            "fingerprint must be sha256 hex so logs stay correlatable: {dbg}"
        );
    }

    #[test]
    fn limits_defaults_are_sane() {
        let l = Limits::default();
        assert!(l.max_file_size > 0);
        assert!(l.max_source_bytes > 0);
        assert!(l.max_pipe_stages > 0);
        assert!(l.max_command_count > 0);
        assert!(l.grep_timeout > Duration::ZERO);
        l.validate().expect("default limits should validate");
        assert!(l.orphan_grace > l.operation_timeout);
    }

    #[test]
    fn limits_reject_zero_and_unsafe_gc_grace() {
        let zero = Limits::builder().max_file_size(0).build();
        let error = zero.validate().expect_err("zero limit must fail");
        assert_eq!(error.code, ErrorCode::InvalidInput);
        assert_eq!(error.constraint.as_deref(), Some("max_file_size"));

        for (limits, constraint) in [
            (
                Limits::builder().max_source_bytes(0).build(),
                "max_source_bytes",
            ),
            (
                Limits::builder().max_pipe_stages(0).build(),
                "max_pipe_stages",
            ),
            (
                Limits::builder().max_command_count(0).build(),
                "max_command_count",
            ),
        ] {
            let error = limits.validate().expect_err("zero shell limit must fail");
            assert_eq!(error.code, ErrorCode::InvalidInput);
            assert_eq!(error.constraint.as_deref(), Some(constraint));
        }

        let grace = Limits::builder()
            .operation_timeout(Duration::from_secs(30))
            .orphan_grace(Duration::from_secs(30))
            .build();
        let error = grace.validate().expect_err("unsafe GC grace must fail");
        assert_eq!(error.constraint.as_deref(), Some("orphan_grace"));
    }

    #[test]
    fn duration_config_accepts_seconds_and_preserves_fractional_values() {
        let document = serde_json::json!({
            "max_file_size": 1,
            "max_nodes_per_workspace": 1,
            "grep_timeout": 2,
            "max_find_results": 1,
            "max_grep_results": 1,
            "max_output_bytes": 1,
            "max_source_bytes": 1,
            "max_pipe_stages": 1,
            "max_command_count": 1,
            "operation_timeout": { "secs": 0, "nanos": 500_000_000 },
            "staging_ttl": 10,
            "upload_ttl": 10,
            "orphan_grace": 2,
            "gc_batch_size": 1,
        });
        let parsed: Limits = serde_json::from_value(document).expect("valid limits config");
        assert_eq!(parsed.grep_timeout, Duration::from_secs(2));
        assert_eq!(parsed.operation_timeout, Duration::from_millis(500));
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
