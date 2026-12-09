//! YAML, environment, and command-line configuration layering.

use std::path::PathBuf;

use clap::{Args, ValueEnum};
use config::{Config, ConfigBuilder, File, FileFormat, builder::DefaultState};
use holtfs::{ErrorCode, FsConfig, FsError, Limits};

/// Global configuration arguments shared by CLI subcommands.
#[derive(Clone, Debug, Default, Args)]
pub struct ConfigArgs {
    /// YAML configuration file. `HOLTFS_CONFIG` is used when this flag is absent.
    #[arg(long, value_name = "PATH", global = true)]
    pub config: Option<PathBuf>,
    /// Database overrides.
    #[command(flatten)]
    pub database: DatabaseArgs,
    /// Storage overrides.
    #[command(flatten)]
    pub storage: StorageArgs,
    /// Runtime limit overrides.
    #[command(flatten)]
    pub limits: LimitArgs,
}

/// Database configuration flags.
#[derive(Clone, Debug, Default, Args)]
pub struct DatabaseArgs {
    /// PostgreSQL or SQLite connection URL.
    #[arg(long = "database-url", visible_alias = "db", global = true)]
    pub url: Option<String>,
    /// PostgreSQL schema namespace.
    #[arg(
        long = "database-schema",
        visible_aliases = ["schema", "db-schema"],
        global = true
    )]
    pub schema: Option<String>,
    /// Layout YAML file (mode + file_graph); overrides `db.layout`.
    /// `HOLTFS_DATABASE_LAYOUT` is used when this flag is absent.
    #[arg(
        long = "database-layout",
        visible_alias = "db-layout",
        value_name = "PATH",
        global = true
    )]
    pub layout: Option<PathBuf>,
    /// Adapter connection-pool size.
    #[arg(long = "database-pool-size", global = true)]
    pub pool_size: Option<u32>,
}

/// Storage configuration flags.
#[derive(Clone, Debug, Default, Args)]
pub struct StorageArgs {
    /// Storage backend kind.
    #[arg(long = "storage", value_enum, global = true)]
    pub kind: Option<StorageKindArg>,
    /// Root directory for local-fs storage.
    #[arg(long = "local-root", global = true)]
    pub local_root: Option<String>,
    /// S3-compatible backend overrides.
    #[command(flatten)]
    pub s3: S3Args,
    /// Native OSS backend overrides.
    #[command(flatten)]
    pub oss: OssArgs,
}

/// S3-compatible storage flags.
#[derive(Clone, Debug, Default, Args)]
pub struct S3Args {
    /// S3-compatible endpoint.
    #[arg(long = "s3-endpoint", global = true)]
    pub endpoint: Option<String>,
    /// S3 region.
    #[arg(long = "s3-region", global = true)]
    pub region: Option<String>,
    /// S3 bucket.
    #[arg(long = "s3-bucket", global = true)]
    pub bucket: Option<String>,
    /// S3 credentials.
    #[command(flatten)]
    pub credentials: S3CredentialArgs,
    /// S3 request-shape options.
    #[command(flatten)]
    pub options: S3OptionArgs,
}

/// OSS backend flags (native OpenDAL services-oss; 0015 §2.3).
#[derive(Clone, Debug, Default, Args)]
pub struct OssArgs {
    /// OSS endpoint for server-side requests.
    #[arg(long = "oss-endpoint", global = true)]
    pub oss_endpoint: Option<String>,
    /// OSS endpoint used to mint presigned URLs; falls back to --oss-endpoint.
    #[arg(long = "oss-presign-endpoint", global = true)]
    pub oss_presign_endpoint: Option<String>,
    /// OSS bucket.
    #[arg(long = "oss-bucket", global = true)]
    pub oss_bucket: Option<String>,
    /// OSS access-key ID.
    #[arg(long = "oss-access-key-id", global = true)]
    pub oss_access_key_id: Option<String>,
    /// OSS access-key secret.
    #[arg(long = "oss-access-key-secret", global = true)]
    pub oss_access_key_secret: Option<String>,
    /// Optional STS security token.
    #[arg(long = "oss-security-token", global = true)]
    pub security_token: Option<String>,
    /// Physical prefix for managed objects (default `holtfs`).
    #[arg(long = "oss-managed-prefix", global = true)]
    pub managed_prefix: Option<String>,
    /// Addressing style: virtual, path, or cname.
    #[arg(long = "oss-addressing-style", global = true)]
    pub addressing_style: Option<String>,
    /// Presign addressing style; falls back to --oss-addressing-style.
    #[arg(long = "oss-presign-addressing-style", global = true)]
    pub presign_addressing_style: Option<String>,
}

/// S3 credential flags.
#[derive(Clone, Debug, Default, Args)]
pub struct S3CredentialArgs {
    /// S3 access-key ID.
    #[arg(long = "s3-access-key-id", global = true)]
    pub access_key_id: Option<String>,
    /// S3 secret access key.
    #[arg(long = "s3-secret-access-key", global = true)]
    pub secret_access_key: Option<String>,
}

/// S3 request-shape flags.
#[derive(Clone, Debug, Default, Args)]
pub struct S3OptionArgs {
    /// Enable or disable path-style requests.
    #[arg(long = "s3-path-style", action = clap::ArgAction::Set, global = true)]
    pub path_style: Option<bool>,
    /// Logical object-key prefix.
    #[arg(long = "s3-prefix", global = true)]
    pub prefix: Option<String>,
}

/// Runtime-limit flag groups.
#[derive(Clone, Debug, Default, Args)]
pub struct LimitArgs {
    /// File and workspace limits.
    #[command(flatten)]
    pub files: FileLimitArgs,
    /// Search limits.
    #[command(flatten)]
    pub search: SearchLimitArgs,
    /// Shell parser and execution-shape limits.
    #[command(flatten)]
    pub shell: ShellLimitArgs,
    /// Lifecycle limits.
    #[command(flatten)]
    pub lifecycle: LifecycleLimitArgs,
}

/// File and workspace limit flags.
#[derive(Clone, Debug, Default, Args)]
pub struct FileLimitArgs {
    /// Inline text threshold in bytes.
    #[arg(long, global = true)]
    pub inline_threshold: Option<u64>,
    /// Maximum bytes in one file.
    #[arg(long, global = true)]
    pub max_file_size: Option<u64>,
    /// Maximum persisted nodes in one workspace.
    #[arg(long, global = true)]
    pub max_nodes_per_workspace: Option<u64>,
    /// Maximum bytes emitted by one command.
    #[arg(long, global = true)]
    pub max_output_bytes: Option<u64>,
}

/// Search limit flags.
#[derive(Clone, Debug, Default, Args)]
pub struct SearchLimitArgs {
    /// Maximum find results.
    #[arg(long, global = true)]
    pub max_find_results: Option<u64>,
    /// Maximum grep hits.
    #[arg(long, global = true)]
    pub max_grep_results: Option<u64>,
    /// Grep-specific timeout in seconds.
    #[arg(long, global = true)]
    pub grep_timeout: Option<u64>,
    /// Database operation timeout in seconds.
    #[arg(long, global = true)]
    pub operation_timeout: Option<u64>,
}

/// Shell source and execution-shape limit flags.
#[derive(Clone, Debug, Default, Args)]
pub struct ShellLimitArgs {
    /// Maximum bytes accepted in one shell source.
    #[arg(long, global = true)]
    pub max_source_bytes: Option<u64>,
    /// Maximum stages in one shell pipeline.
    #[arg(long, global = true)]
    pub max_pipe_stages: Option<u64>,
    /// Maximum commands in one shell source.
    #[arg(long, global = true)]
    pub max_command_count: Option<u64>,
}

/// Lifecycle limit flags.
#[derive(Clone, Debug, Default, Args)]
pub struct LifecycleLimitArgs {
    /// Maximum staging TTL in seconds.
    #[arg(long, global = true)]
    pub staging_ttl: Option<u64>,
    /// Maximum browser-upload TTL in seconds.
    #[arg(long, global = true)]
    pub upload_ttl: Option<u64>,
    /// Default orphan grace in seconds.
    #[arg(long, global = true)]
    pub orphan_grace: Option<u64>,
    /// Default GC reference-query batch size.
    #[arg(long, global = true)]
    pub gc_batch_size: Option<u64>,
}

/// CLI spelling for a storage backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum StorageKindArg {
    /// In-process memory backend.
    Memory,
    /// Tokio local-filesystem backend.
    LocalFs,
    /// S3-compatible object storage.
    S3,
    /// Native OSS backend (OpenDAL services-oss).
    Oss,
}

impl StorageKindArg {
    const fn config_name(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::LocalFs => "local_fs",
            Self::S3 => "s3",
            Self::Oss => "oss",
        }
    }
}

/// Resolve YAML, process environment, and explicit flags into one validated core configuration.
pub fn load(args: &ConfigArgs) -> Result<FsConfig, FsError> {
    load_with_environment(args, |name| std::env::var(name).ok())
}

fn load_with_environment(
    flags: &ConfigArgs,
    get: impl Fn(&str) -> Option<String>,
) -> Result<FsConfig, FsError> {
    let environment = environment_args(&get)?;
    let path = flags.config.as_ref().or(environment.config.as_ref());
    let defaults = Limits::default();
    let gc_batch_size = u64::try_from(defaults.gc_batch_size).map_err(|_| {
        invalid_configuration("default GC batch size exceeds the configuration integer range")
    })?;
    let mut builder = Config::builder()
        .set_default("db.schema", "holtfs")
        .and_then(|value| value.set_default("db.pool_size", 10_u32))
        .and_then(|value| value.set_default("storage.backend.kind", "memory"))
        .and_then(|value| value.set_default("storage.backend.path_style", true))
        .and_then(|value| value.set_default("storage.backend.prefix", ""))
        .and_then(|value| value.set_default("inline_threshold", 64_u64 * 1024))
        .and_then(|value| value.set_default("limits.max_file_size", defaults.max_file_size))
        .and_then(|value| {
            value.set_default(
                "limits.max_nodes_per_workspace",
                defaults.max_nodes_per_workspace,
            )
        })
        .and_then(|value| value.set_default("limits.grep_timeout", defaults.grep_timeout.as_secs()))
        .and_then(|value| value.set_default("limits.max_find_results", defaults.max_find_results))
        .and_then(|value| value.set_default("limits.max_grep_results", defaults.max_grep_results))
        .and_then(|value| value.set_default("limits.max_output_bytes", defaults.max_output_bytes))
        .and_then(|value| value.set_default("limits.max_source_bytes", defaults.max_source_bytes))
        .and_then(|value| value.set_default("limits.max_pipe_stages", defaults.max_pipe_stages))
        .and_then(|value| value.set_default("limits.max_command_count", defaults.max_command_count))
        .and_then(|value| {
            value.set_default(
                "limits.operation_timeout",
                defaults.operation_timeout.as_secs(),
            )
        })
        .and_then(|value| value.set_default("limits.staging_ttl", defaults.staging_ttl.as_secs()))
        .and_then(|value| value.set_default("limits.upload_ttl", defaults.upload_ttl.as_secs()))
        .and_then(|value| value.set_default("limits.orphan_grace", defaults.orphan_grace.as_secs()))
        .and_then(|value| value.set_default("limits.gc_batch_size", gc_batch_size))
        .map_err(|_| invalid_configuration("failed to initialize configuration defaults"))?;
    if let Some(path) = path {
        builder = builder.add_source(
            File::from(path.clone())
                .format(FileFormat::Yaml)
                .required(true),
        );
    }
    builder = apply_overrides(builder, &environment)?;
    builder = apply_overrides(builder, flags)?;
    let resolved = builder
        .build()
        .and_then(config::Config::try_deserialize::<FsConfig>)
        .map_err(|_| {
            // 不插值反序列化错误原文：它可能回显配置值（0012 G2 error-redaction-lint）。
            invalid_configuration(
                "configuration is incomplete or invalid; check the YAML, environment, and flags",
            )
        })?;
    // layout 文件覆盖（`--database-layout` 优先，其次 `HOLTFS_DATABASE_LAYOUT`）：
    // 嵌套文档不走超长 inline env；文件只含 layout 自身（非整份 holtfs 配置）。
    let mut resolved = resolved;
    let layout_path = flags
        .database
        .layout
        .clone()
        .or_else(|| get("HOLTFS_DATABASE_LAYOUT").map(PathBuf::from));
    if let Some(layout_path) = layout_path {
        resolved.db.layout = load_layout_file(&layout_path)?;
    }
    resolved.validate()?;
    Ok(resolved)
}

/// 从 YAML 文件加载 `DbLayout`（含 mode/file_graph 的完整 layout 文档）。
/// `pub(crate)`：`adopt verify` 的 `--layout` 复用同一加载与脱敏路径。
pub(crate) fn load_layout_file(path: &std::path::Path) -> Result<holtfs::DbLayout, FsError> {
    Config::builder()
        .add_source(
            File::from(path.to_path_buf())
                .format(FileFormat::Yaml)
                .required(true),
        )
        .build()
        .and_then(config::Config::try_deserialize::<holtfs::DbLayout>)
        .map_err(|_| {
            // 与主配置路径同规：不插值反序列化错误原文，它会回显宿主的表名/列名
            // （0012 G2 error-redaction-lint）。定位信息给到文件路径为止。
            invalid_configuration(format!(
                "layout file {} is invalid: check mode, contract_version, and the file_graph \
                 bindings",
                path.display()
            ))
        })
}

fn apply_overrides(
    mut builder: ConfigBuilder<DefaultState>,
    values: &ConfigArgs,
) -> Result<ConfigBuilder<DefaultState>, FsError> {
    macro_rules! apply {
        ($key:literal, $value:expr) => {
            if let Some(value) = $value {
                builder = builder.set_override($key, value).map_err(|_| {
                    invalid_configuration("failed to apply a configuration override")
                })?;
            }
        };
    }

    apply!("db.url", values.database.url.clone());
    apply!("db.schema", values.database.schema.clone());
    apply!("db.pool_size", values.database.pool_size);
    apply!(
        "storage.backend.kind",
        values.storage.kind.map(StorageKindArg::config_name)
    );
    apply!("storage.backend.root", values.storage.local_root.clone());
    apply!(
        "storage.backend.endpoint",
        values.storage.s3.endpoint.clone()
    );
    apply!("storage.backend.region", values.storage.s3.region.clone());
    apply!("storage.backend.bucket", values.storage.s3.bucket.clone());
    apply!(
        "storage.backend.access_key_id",
        values.storage.s3.credentials.access_key_id.clone()
    );
    apply!(
        "storage.backend.secret_access_key",
        values.storage.s3.credentials.secret_access_key.clone()
    );
    apply!(
        "storage.backend.path_style",
        values.storage.s3.options.path_style
    );
    apply!(
        "storage.backend.prefix",
        values.storage.s3.options.prefix.clone()
    );
    builder = apply_oss_overrides(builder, &values.storage.oss)?;
    apply!("inline_threshold", values.limits.files.inline_threshold);
    apply!("limits.max_file_size", values.limits.files.max_file_size);
    apply!(
        "limits.max_nodes_per_workspace",
        values.limits.files.max_nodes_per_workspace
    );
    apply!(
        "limits.max_output_bytes",
        values.limits.files.max_output_bytes
    );
    apply!(
        "limits.max_find_results",
        values.limits.search.max_find_results
    );
    apply!(
        "limits.max_grep_results",
        values.limits.search.max_grep_results
    );
    apply!(
        "limits.max_source_bytes",
        values.limits.shell.max_source_bytes
    );
    apply!(
        "limits.max_pipe_stages",
        values.limits.shell.max_pipe_stages
    );
    apply!(
        "limits.max_command_count",
        values.limits.shell.max_command_count
    );
    apply!("limits.grep_timeout", values.limits.search.grep_timeout);
    apply!(
        "limits.operation_timeout",
        values.limits.search.operation_timeout
    );
    apply!("limits.staging_ttl", values.limits.lifecycle.staging_ttl);
    apply!("limits.upload_ttl", values.limits.lifecycle.upload_ttl);
    apply!("limits.orphan_grace", values.limits.lifecycle.orphan_grace);
    apply!(
        "limits.gc_batch_size",
        values.limits.lifecycle.gc_batch_size
    );
    Ok(builder)
}

fn environment_args(get: &impl Fn(&str) -> Option<String>) -> Result<ConfigArgs, FsError> {
    Ok(ConfigArgs {
        config: get("HOLTFS_CONFIG").map(PathBuf::from),
        database: DatabaseArgs {
            url: get("HOLTFS_DATABASE_URL"),
            schema: get("HOLTFS_DATABASE_SCHEMA"),
            layout: None,
            pool_size: parse_environment(get, "HOLTFS_DATABASE_POOL_SIZE")?,
        },
        storage: StorageArgs {
            kind: parse_storage_kind(get("HOLTFS_STORAGE_KIND"))?,
            local_root: get("HOLTFS_LOCAL_ROOT"),
            s3: S3Args {
                endpoint: get("HOLTFS_S3_ENDPOINT"),
                region: get("HOLTFS_S3_REGION"),
                bucket: get("HOLTFS_S3_BUCKET"),
                credentials: S3CredentialArgs {
                    access_key_id: get("HOLTFS_S3_ACCESS_KEY_ID"),
                    secret_access_key: get("HOLTFS_S3_SECRET_ACCESS_KEY"),
                },
                options: S3OptionArgs {
                    path_style: parse_environment(get, "HOLTFS_S3_PATH_STYLE")?,
                    prefix: get("HOLTFS_S3_PREFIX"),
                },
            },
            oss: OssArgs {
                oss_endpoint: get("HOLTFS_OSS_ENDPOINT"),
                oss_presign_endpoint: get("HOLTFS_OSS_PRESIGN_ENDPOINT"),
                oss_bucket: get("HOLTFS_OSS_BUCKET"),
                oss_access_key_id: get("HOLTFS_OSS_ACCESS_KEY_ID"),
                oss_access_key_secret: get("HOLTFS_OSS_ACCESS_KEY_SECRET"),
                security_token: get("HOLTFS_OSS_SECURITY_TOKEN"),
                managed_prefix: get("HOLTFS_OSS_MANAGED_PREFIX"),
                addressing_style: get("HOLTFS_OSS_ADDRESSING_STYLE"),
                presign_addressing_style: get("HOLTFS_OSS_PRESIGN_ADDRESSING_STYLE"),
            },
        },
        limits: LimitArgs {
            files: FileLimitArgs {
                inline_threshold: parse_environment(get, "HOLTFS_INLINE_THRESHOLD")?,
                max_file_size: parse_environment(get, "HOLTFS_MAX_FILE_SIZE")?,
                max_nodes_per_workspace: parse_environment(get, "HOLTFS_MAX_NODES_PER_WORKSPACE")?,
                max_output_bytes: parse_environment(get, "HOLTFS_MAX_OUTPUT_BYTES")?,
            },
            search: SearchLimitArgs {
                max_find_results: parse_environment(get, "HOLTFS_MAX_FIND_RESULTS")?,
                max_grep_results: parse_environment(get, "HOLTFS_MAX_GREP_RESULTS")?,
                grep_timeout: parse_environment(get, "HOLTFS_GREP_TIMEOUT")?,
                operation_timeout: parse_environment(get, "HOLTFS_OPERATION_TIMEOUT")?,
            },
            shell: ShellLimitArgs {
                max_source_bytes: parse_environment(get, "HOLTFS_MAX_SOURCE_BYTES")?,
                max_pipe_stages: parse_environment(get, "HOLTFS_MAX_PIPE_STAGES")?,
                max_command_count: parse_environment(get, "HOLTFS_MAX_COMMAND_COUNT")?,
            },
            lifecycle: LifecycleLimitArgs {
                staging_ttl: parse_environment(get, "HOLTFS_STAGING_TTL")?,
                upload_ttl: parse_environment(get, "HOLTFS_UPLOAD_TTL")?,
                orphan_grace: parse_environment(get, "HOLTFS_ORPHAN_GRACE")?,
                gc_batch_size: parse_environment(get, "HOLTFS_GC_BATCH_SIZE")?,
            },
        },
    })
}

/// OSS 后端覆盖键（拆出保持 apply_overrides 可读；同一宏形状）。
fn apply_oss_overrides(
    mut builder: ConfigBuilder<DefaultState>,
    values: &OssArgs,
) -> Result<ConfigBuilder<DefaultState>, FsError> {
    macro_rules! apply {
        ($key:literal, $value:expr) => {
            if let Some(value) = $value {
                builder = builder.set_override($key, value).map_err(|_| {
                    invalid_configuration("failed to apply a configuration override")
                })?;
            }
        };
    }
    apply!("storage.backend.endpoint", values.oss_endpoint.clone());
    apply!(
        "storage.backend.presign_endpoint",
        values.oss_presign_endpoint.clone()
    );
    apply!("storage.backend.bucket", values.oss_bucket.clone());
    apply!(
        "storage.backend.access_key_id",
        values.oss_access_key_id.clone()
    );
    apply!(
        "storage.backend.access_key_secret",
        values.oss_access_key_secret.clone()
    );
    apply!(
        "storage.backend.security_token",
        values.security_token.clone()
    );
    apply!(
        "storage.backend.managed_prefix",
        values.managed_prefix.clone()
    );
    apply!(
        "storage.backend.addressing_style",
        values.addressing_style.clone()
    );
    apply!(
        "storage.backend.presign_addressing_style",
        values.presign_addressing_style.clone()
    );
    Ok(builder)
}

fn parse_environment<T>(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
) -> Result<Option<T>, FsError>
where
    T: std::str::FromStr,
{
    get(name)
        .map(|value| {
            value.parse().map_err(|_| {
                FsError::new(
                    ErrorCode::InvalidInput,
                    format!("environment variable {name} has an invalid value"),
                )
                .with_constraint(name)
            })
        })
        .transpose()
}

fn parse_storage_kind(value: Option<String>) -> Result<Option<StorageKindArg>, FsError> {
    value
        .map(|value| {
            StorageKindArg::from_str(&value, true).map_err(|_| {
                FsError::new(
                    ErrorCode::InvalidInput,
                    "HOLTFS_STORAGE_KIND must be memory, local-fs, s3, or oss",
                )
                .with_constraint("HOLTFS_STORAGE_KIND")
            })
        })
        .transpose()
}

fn invalid_configuration(message: impl Into<String>) -> FsError {
    FsError::new(ErrorCode::InvalidInput, message.into()).with_constraint("configuration")
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, io::Write as _};

    use holtfs::StorageBackend;

    use super::*;

    fn yaml_file() -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().expect("temporary YAML config");
        write!(
            file,
            r"db:
  url: sqlite://yaml.db
  schema: yaml_schema
  pool_size: 3
storage:
  backend:
    kind: s3
    endpoint: https://objects.example
    region: test-region
    bucket: yaml-bucket
    access_key_id: yaml-key
    secret_access_key: yaml-secret
    path_style: true
    prefix: yaml/
inline_threshold: 4096
limits:
  max_file_size: 1000
  max_source_bytes: 101
  max_pipe_stages: 11
  max_command_count: 7
"
        )
        .expect("write YAML config");
        file.flush().expect("flush YAML config");
        file
    }

    fn layout_file() -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().expect("temporary layout file");
        write!(
            file,
            r"mode: bound
file_graph:
  nodes:
    table: public.workspace_files
    columns:
      id: id
      workspace_id: workspace_id
      parent_id: parent_file_id
      name: basename
      kind: node_kind
      current_revision_id: current_revision_id
      deleted_at: deleted_at
      created_at: created_at
      modified_at: updated_at
  revisions:
    table: public.workspace_revisions
    columns:
      id: id
      node_id: file_id
      base_revision_id: base_revision_id
      storage: storage
      content_text: content
      content_key: object_key
      content_hash: content_hash
      size_bytes: size
      mime_type: mime
      status: commit_status
      actor: actor
      created_at: created_at
  revision_metadata:
    table: public.workspace_revision_provenance
    columns:
      revision_id: revision_id
      integrity_status: integrity_status
      content_ownership: content_ownership
      created_at: created_at
"
        )
        .expect("write layout file");
        file.flush().expect("flush layout file");
        file
    }

    #[test]
    fn layout_file_env_overrides_database_layout() {
        let layout = layout_file();
        let environment = HashMap::from([
            ("HOLTFS_DATABASE_URL", "postgres://localhost/holtfs"),
            (
                "HOLTFS_DATABASE_LAYOUT",
                layout.path().to_str().expect("layout path"),
            ),
        ]);
        let config = load_with_environment(&ConfigArgs::default(), |name| {
            environment.get(name).map(|value| (*value).to_string())
        })
        .expect("layout file config");
        assert_eq!(config.db.layout.mode, holtfs::LayoutMode::Bound);
        let graph = config.db.layout.file_graph.as_ref().expect("file_graph");
        let holtfs::FileGraphBinding::Full {
            nodes, revisions, ..
        } = graph
        else {
            panic!("layout file fixture is the full closure");
        };
        assert_eq!(nodes.table, "public.workspace_files");
        assert_eq!(nodes.columns.name, "basename");
        assert_eq!(revisions.columns.node_id, "file_id");
    }

    #[test]
    fn layout_file_invalid_identifier_names_the_path() {
        let mut file = tempfile::NamedTempFile::new().expect("temporary layout file");
        write!(
            file,
            r"mode: bound
file_graph:
  nodes:
    table: public.workspace_files
    columns:
      id: id
      workspace_id: workspace_id
      parent_id: parent_file_id
      name: has space
      kind: node_kind
      current_revision_id: current_revision_id
      deleted_at: deleted_at
      created_at: created_at
      modified_at: updated_at
  revisions:
    table: public.workspace_revisions
    columns:
      id: id
      node_id: file_id
      base_revision_id: base_revision_id
      storage: storage
      content_text: content
      content_key: object_key
      content_hash: content_hash
      size_bytes: size
      mime_type: mime
      status: commit_status
      actor: actor
      created_at: created_at
  revision_metadata:
    table: public.workspace_revision_provenance
    columns:
      revision_id: revision_id
      integrity_status: integrity_status
      content_ownership: content_ownership
      created_at: created_at
"
        )
        .expect("write bad layout file");
        file.flush().expect("flush bad layout file");
        let environment = HashMap::from([
            ("HOLTFS_DATABASE_URL", "postgres://localhost/holtfs"),
            (
                "HOLTFS_DATABASE_LAYOUT",
                file.path().to_str().expect("layout path"),
            ),
        ]);
        let error = load_with_environment(&ConfigArgs::default(), |name| {
            environment.get(name).map(|value| (*value).to_string())
        })
        .expect_err("invalid identifier must fail");
        assert_eq!(error.code, ErrorCode::LayoutInvalid);
        assert_eq!(
            error.constraint.as_deref(),
            Some("database.layout.file_graph.nodes")
        );
    }

    /// 反序列化失败只暴露文件路径：serde/config 的错误原文会回显宿主的表名与列名，
    /// 与主配置路径同规（0012 G2）。这里钉死 redaction 本身，而不只是「报了错」。
    #[test]
    fn layout_file_deserialization_error_does_not_echo_the_document() {
        let mut file = tempfile::NamedTempFile::new().expect("temporary layout file");
        write!(
            file,
            r"mode: bound
file_graph:
  nodes:
    table: host_private.secret_files
    columns:
      id: host_secret_id
"
        )
        .expect("write incomplete layout file");
        file.flush().expect("flush incomplete layout file");
        let error = load_layout_file(file.path()).expect_err("incomplete layout must fail");
        assert_eq!(error.code, ErrorCode::InvalidInput);
        assert_eq!(error.constraint.as_deref(), Some("configuration"));
        assert!(
            error
                .message
                .contains(file.path().to_str().expect("layout path")),
            "error must name the offending file: {}",
            error.message
        );
        for echoed in [
            "host_private",
            "secret_files",
            "host_secret_id",
            "missing field",
        ] {
            assert!(
                !error.message.contains(echoed),
                "layout document echoed into the error: {}",
                error.message
            );
        }
    }

    /// kind: oss 的 YAML 端到端解码（storage.backend 标签枚举 + 全字段 + 缺省回落）。
    #[test]
    fn oss_yaml_config_decodes_end_to_end() {
        let mut file = tempfile::NamedTempFile::new().expect("temporary OSS YAML config");
        write!(
            file,
            r"db:
  url: sqlite://oss.db
  schema: holtfs
storage:
  backend:
    kind: oss
    endpoint: https://oss-cn-example.aliyuncs.com
    presign_endpoint: https://public.example.com
    bucket: fixture-bucket
    access_key_id: akid
    access_key_secret: secret
    security_token: sts-token
    managed_prefix: tenant-a
    addressing_style: path
    presign_addressing_style: cname
inline_threshold: 4096
"
        )
        .expect("write OSS YAML config");
        file.flush().expect("flush OSS YAML config");
        // 未经脱敏包装直接解码，定位真实错误（生产路径的包装在 config::load）。
        let resolved = Config::builder()
            .set_default("db.schema", "holtfs")
            .and_then(|value| value.set_default("db.pool_size", 10_u32))
            .and_then(|value| value.set_default("storage.backend.kind", "memory"))
            .and_then(|value| value.set_default("storage.backend.path_style", true))
            .and_then(|value| value.set_default("storage.backend.prefix", ""))
            .and_then(|value| value.set_default("inline_threshold", 64_u64 * 1024))
            .and_then(|value| value.set_default("limits.max_file_size", 256_u64 * 1024 * 1024))
            .and_then(|value| value.set_default("limits.max_nodes_per_workspace", 1_000_000_u64))
            .and_then(|value| value.set_default("limits.grep_timeout", 30_u64))
            .and_then(|value| value.set_default("limits.max_find_results", 10_000_u64))
            .and_then(|value| value.set_default("limits.max_grep_results", 10_000_u64))
            .and_then(|value| value.set_default("limits.max_output_bytes", 16_u64 * 1024 * 1024))
            .and_then(|value| value.set_default("limits.max_source_bytes", 64_u64 * 1024))
            .and_then(|value| value.set_default("limits.max_pipe_stages", 16_u64))
            .and_then(|value| value.set_default("limits.max_command_count", 64_u64))
            .and_then(|value| value.set_default("limits.operation_timeout", 30_u64))
            .and_then(|value| value.set_default("limits.staging_ttl", 3_600_u64))
            .and_then(|value| value.set_default("limits.upload_ttl", 900_u64))
            .and_then(|value| value.set_default("limits.orphan_grace", 3_600_u64))
            .and_then(|value| value.set_default("limits.gc_batch_size", 256_u64))
            .expect("defaults")
            .add_source(
                File::from(file.path().to_path_buf())
                    .format(FileFormat::Yaml)
                    .required(true),
            )
            .build()
            .expect("build")
            .try_deserialize::<holtfs::FsConfig>()
            .expect("oss YAML must deserialize");
        let holtfs::StorageBackend::Oss(oss) = &resolved.storage.backend else {
            panic!("kind oss did not select the Oss backend");
        };
        assert_eq!(oss.endpoint, "https://oss-cn-example.aliyuncs.com");
        assert_eq!(
            oss.presign_endpoint_or_default(),
            "https://public.example.com"
        );
        assert_eq!(oss.bucket, "fixture-bucket");
        assert_eq!(oss.access_key_id, "akid");
        assert_eq!(oss.access_key_secret, "secret");
        assert_eq!(oss.security_token.as_deref(), Some("sts-token"));
        assert_eq!(oss.managed_prefix, "tenant-a");
        assert_eq!(oss.addressing_style, holtfs::OssAddressingStyle::Path);
        assert_eq!(
            oss.presign_addressing_style_or_default(),
            holtfs::OssAddressingStyle::Cname
        );
        // 走生产加载路径（含 flag/env 覆盖）。
        let loaded = load_with_environment(
            &ConfigArgs {
                config: Some(file.path().to_path_buf()),
                ..ConfigArgs::default()
            },
            |_| None,
        )
        .expect("config::load must accept the oss YAML");
        let holtfs::StorageBackend::Oss(oss) = &loaded.storage.backend else {
            panic!("kind oss did not select the Oss backend via config::load");
        };
        assert_eq!(oss.managed_prefix, "tenant-a");

        // 与二进制同路径的 `sqlite::memory:` URL + config::load（此前在二进制复现失败）。
        let loaded = load_with_environment(
            &ConfigArgs {
                config: Some(file.path().to_path_buf()),
                ..ConfigArgs::default()
            },
            |name| std::env::var(name).ok(),
        )
        .expect("config::load must accept the oss YAML with real environment lookup");
        let holtfs::StorageBackend::Oss(_) = &loaded.storage.backend else {
            panic!("kind oss did not select the Oss backend via config::load");
        };
    }

    #[test]
    fn flags_override_environment_which_overrides_yaml() {
        let file = yaml_file();
        let environment = HashMap::from([
            ("HOLTFS_DATABASE_URL", "sqlite://environment.db"),
            ("HOLTFS_DATABASE_SCHEMA", "environment_schema"),
            ("HOLTFS_S3_SECRET_ACCESS_KEY", "environment-secret"),
            ("HOLTFS_MAX_FILE_SIZE", "2000"),
            ("HOLTFS_MAX_SOURCE_BYTES", "201"),
            ("HOLTFS_MAX_PIPE_STAGES", "21"),
        ]);
        let mut flags = ConfigArgs {
            config: Some(file.path().to_path_buf()),
            ..ConfigArgs::default()
        };
        flags.database.url = Some("sqlite://flag.db".to_string());
        flags.storage.s3.credentials.secret_access_key = Some("flag-secret".to_string());
        flags.limits.files.max_file_size = Some(3000);
        flags.limits.shell.max_source_bytes = Some(301);

        let config = load_with_environment(&flags, |name| {
            environment.get(name).map(|value| (*value).to_string())
        })
        .expect("layered config");
        assert_eq!(config.db.url, "sqlite://flag.db");
        assert_eq!(config.db.schema, "environment_schema");
        assert_eq!(config.db.pool_size, 3);
        assert_eq!(config.limits.max_file_size, 3000);
        assert_eq!(config.limits.max_source_bytes, 301);
        assert_eq!(config.limits.max_pipe_stages, 21);
        assert_eq!(config.limits.max_command_count, 7);
        let StorageBackend::S3(s3) = &config.storage.backend else {
            panic!("expected S3 backend");
        };
        assert_eq!(s3.secret_access_key, "flag-secret");
        let debug = format!("{config:?}");
        for secret in ["yaml-secret", "environment-secret", "flag-secret"] {
            assert!(
                !debug.contains(secret),
                "secret leaked through Debug: {debug}"
            );
        }
    }

    #[test]
    fn environment_parse_errors_do_not_echo_values() {
        let secret = "value-that-must-not-leak";
        let error = load_with_environment(&ConfigArgs::default(), |name| {
            (name == "HOLTFS_DATABASE_POOL_SIZE").then(|| secret.to_string())
        })
        .expect_err("invalid environment value must fail");
        assert_eq!(error.code, ErrorCode::InvalidInput);
        assert!(!format!("{error:?}").contains(secret));
    }

    #[test]
    fn s3_flags_inherit_builder_equivalent_optional_defaults() {
        let mut flags = ConfigArgs::default();
        flags.database.url = Some("sqlite://defaults.db".to_string());
        flags.storage.kind = Some(StorageKindArg::S3);
        flags.storage.s3.endpoint = Some("https://objects.example".to_string());
        flags.storage.s3.region = Some("test-region".to_string());
        flags.storage.s3.bucket = Some("test-bucket".to_string());
        flags.storage.s3.credentials.access_key_id = Some("test-key".to_string());
        flags.storage.s3.credentials.secret_access_key = Some("test-secret".to_string());

        let config = load_with_environment(&flags, |_| None).expect("S3 flags with defaults");
        let StorageBackend::S3(s3) = config.storage.backend else {
            panic!("expected S3 backend");
        };
        assert!(s3.path_style);
        assert!(s3.prefix.is_empty());
    }
}
