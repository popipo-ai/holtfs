//! `holtfs kernel` — 离线导出 PostgreSQL 静态函数内核产物（0025 Phase 3）。
//!
//! 纯离线、零数据库连接：从全局 `--config` / `--database-schema` / `--database-layout`
//! 读取布局与 schema，生成逐字节确定的 `kernel.sql` / `control.sql` / `grants.sql` /
//! `manifest.json`，供宿主纳入自家 DBA 或 CI 审阅流水线。

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use clap::Subcommand;
use holtfs::{Dialect, ErrorCode, FsConfig, FsError, database_dialect};
use holtfs_schema::kernel::{
    KERNEL_CONTRACT_VERSION, KernelEmitConfig, PgKernelEmitter,
    install::render_control_upsert_sql,
    packaging::{
        EmittedKernelPackages, KernelPackageConfig, PGEXT_CONTROL_FILE, PGTLE_EXTENSION_FILE,
        POST_INSTALL_GRANTS_FILE, PgKernelPackager,
    },
};
use serde_json::json;

use crate::CommandResult;

const KERNEL_FILE: &str = "kernel.sql";
const CONTROL_FILE: &str = "control.sql";
const GRANTS_FILE: &str = "grants.sql";
const MANIFEST_FILE: &str = "manifest.json";
const PGTLE_DIR: &str = "pgtle";
const PGEXT_DIR: &str = "pgext";

/// Kernel provisioning operations.
#[derive(Clone, Debug, Subcommand)]
pub enum KernelCommand {
    /// Emit deterministic kernel SQL artifacts without connecting to a database.
    Emit {
        /// Least-privilege runtime role; also emits `grants.sql`.
        #[arg(long, value_name = "ROLE")]
        runtime_role: Option<String>,
        /// Output directory (created when missing).
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
    },
    /// Emit pure-SQL extension packages for pg_tle (Supabase) and Pigsty pgext.
    Package {
        /// Least-privilege runtime role targeted by `post_install_grants.sql`.
        #[arg(long, value_name = "ROLE")]
        runtime_role: Option<String>,
        /// Kernel version recorded in the extension file name and `capabilities()`.
        #[arg(long, value_name = "VER")]
        version: Option<String>,
        /// Output directory (created when missing).
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
    },
}

/// Dispatch one `kernel` operation.
pub async fn run(command: &KernelCommand, config: &FsConfig) -> Result<CommandResult, FsError> {
    match command {
        KernelCommand::Emit { runtime_role, out } => {
            emit(config, runtime_role.as_deref(), out).await
        }
        KernelCommand::Package {
            runtime_role,
            version,
            out,
        } => package(config, runtime_role.as_deref(), version.as_deref(), out).await,
    }
}

async fn emit(
    config: &FsConfig,
    runtime_role: Option<&str>,
    out: &Path,
) -> Result<CommandResult, FsError> {
    if database_dialect(&config.db.url)? != Dialect::Postgres {
        return Err(FsError::new(
            ErrorCode::Unsupported,
            "the PostgreSQL function kernel is PostgreSQL-only; SQLite has no PL/pgSQL",
        )
        .with_hint("provide a PostgreSQL database URL and a managed or bound layout"));
    }

    let mut emit_config = KernelEmitConfig::from_layout(&config.db.schema, &config.db.layout)?;
    if let Some(role) = runtime_role {
        emit_config = emit_config.with_runtime_role(role)?;
    }
    let bundle = PgKernelEmitter::emit(&emit_config)?;
    let control_sql = render_control_upsert_sql(&config.db.schema, &bundle, &emit_config)?;

    tokio::fs::create_dir_all(out).await.map_err(|_| {
        FsError::new(
            ErrorCode::Backend,
            "failed to create the kernel output directory",
        )
    })?;

    write_artifact(&out.join(KERNEL_FILE), bundle.kernel_sql.as_bytes()).await?;
    let control_bytes = format!("{control_sql}\n");
    write_artifact(&out.join(CONTROL_FILE), control_bytes.as_bytes()).await?;
    let grants_written = if emit_config.runtime_role.is_some() {
        let mut grants = bundle.grants_sql.join("\n");
        grants.push('\n');
        write_artifact(&out.join(GRANTS_FILE), grants.as_bytes()).await?;
        true
    } else {
        remove_stale_artifact(&out.join(GRANTS_FILE)).await?;
        false
    };

    let function_count = bundle.functions.len();
    let public_function_count = bundle.public_function_count();
    let kernel_sql_sha256 = bundle.kernel_sql_sha256.clone();
    let kernel_version = emit_config.kernel_version.clone();
    let managed_schema = emit_config.managed_schema.clone();
    let layout_mode = emit_config.layout.mode().as_str();
    let revision_chain = emit_config.layout.revision_chain().as_str();
    let layout_fingerprint = emit_config.layout.fingerprint().to_string();

    let mut files = BTreeSet::from([CONTROL_FILE, KERNEL_FILE, MANIFEST_FILE]);
    if grants_written {
        files.insert(GRANTS_FILE);
    }
    let files: Vec<&str> = files.into_iter().collect();
    let manifest = json!({
        "kernel_contract_version": KERNEL_CONTRACT_VERSION,
        "kernel_version": &kernel_version,
        "managed_schema": &managed_schema,
        "layout_mode": layout_mode,
        "revision_chain": revision_chain,
        "layout_fingerprint": &layout_fingerprint,
        "kernel_sql_sha256": &kernel_sql_sha256,
        "function_count": function_count,
        "public_function_count": public_function_count,
        "files": &files,
    });
    let mut manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|_| {
        FsError::new(
            ErrorCode::Internal,
            "failed to serialize the kernel manifest",
        )
    })?;
    manifest_bytes.push(b'\n');
    write_artifact(&out.join(MANIFEST_FILE), &manifest_bytes).await?;

    let human = format!(
        "kernel emit ({layout_mode}, {revision_chain}, schema {managed_schema}): wrote {} to {}\n  \
         kernel_sql_sha256: {kernel_sql_sha256}\n  functions: {function_count} \
         ({public_function_count} public)",
        files.join(", "),
        out.display(),
    );
    Ok(CommandResult::success(
        human,
        json!({
            "command": "kernel_emit",
            "managed_schema": &managed_schema,
            "layout_mode": layout_mode,
            "revision_chain": revision_chain,
            "layout_fingerprint": &layout_fingerprint,
            "kernel_version": &kernel_version,
            "kernel_contract_version": KERNEL_CONTRACT_VERSION,
            "kernel_sql_sha256": &kernel_sql_sha256,
            "function_count": function_count,
            "public_function_count": public_function_count,
            "files": &files,
            "out": out.display().to_string(),
        }),
    ))
}

/// Emit the two pure-SQL extension packages (`pg_tle` and Pigsty `pgext`) offline.
async fn package(
    config: &FsConfig,
    runtime_role: Option<&str>,
    version: Option<&str>,
    out: &Path,
) -> Result<CommandResult, FsError> {
    if database_dialect(&config.db.url)? != Dialect::Postgres {
        return Err(FsError::new(
            ErrorCode::Unsupported,
            "pure-SQL extension packages are PostgreSQL-only; SQLite has no PL/pgSQL",
        )
        .with_hint("provide a PostgreSQL database URL"));
    }
    if matches!(config.db.layout.mode, holtfs::LayoutMode::Bound) {
        return Err(FsError::new(
            ErrorCode::Unsupported,
            "pure-SQL extension packages only support the managed layout",
        )
        .with_hint(
            "bound layouts use host-owned physical tables and are not distributable as a public \
             extension; use `holtfs kernel emit` instead",
        ));
    }

    let mut package_config = KernelPackageConfig::new().with_managed_schema(&config.db.schema)?;
    if let Some(role) = runtime_role {
        package_config = package_config.with_runtime_role(role)?;
    }
    if let Some(version) = version {
        package_config = package_config.with_kernel_version(version)?;
    }
    let packages = PgKernelPackager::emit(&package_config)?;
    let files = write_package_files(out, &packages).await?;
    write_package_manifest(out, &packages, &files).await?;

    let human = format!(
        "kernel package (managed, schema {}): wrote {} to {}\n  kernel_sql_sha256: {}\n  \
         functions: {} ({} public)",
        packages.managed_schema,
        files.join(", "),
        out.display(),
        packages.kernel_sql_sha256,
        packages.function_count,
        packages.public_function_count,
    );
    Ok(CommandResult::success(
        human,
        json!({
            "command": "kernel_package",
            "managed_schema": &packages.managed_schema,
            "kernel_version": &packages.kernel_version,
            "layout_mode": "managed",
            "layout_fingerprint": &packages.layout_fingerprint,
            "kernel_contract_version": KERNEL_CONTRACT_VERSION,
            "kernel_sql_sha256": &packages.kernel_sql_sha256,
            "function_count": packages.function_count,
            "public_function_count": packages.public_function_count,
            "pgtle_extension_file": format!("{PGTLE_DIR}/{PGTLE_EXTENSION_FILE}"),
            "pgext_control_file": format!("{PGEXT_DIR}/{}", packages.pgext.control_file_name),
            "pgext_sql_file": format!("{PGEXT_DIR}/{}", packages.pgext.sql_file_name),
            "files": &files,
            "out": out.display().to_string(),
        }),
    ))
}

/// 写出两种形态的五个产物，返回相对路径清单（稳定顺序）。
async fn write_package_files(
    out: &Path,
    packages: &EmittedKernelPackages,
) -> Result<Vec<String>, FsError> {
    let pgtle_dir = out.join(PGTLE_DIR);
    let pgext_dir = out.join(PGEXT_DIR);
    create_output_dir(&pgtle_dir).await?;
    create_output_dir(&pgext_dir).await?;

    write_artifact(
        &pgtle_dir.join(PGTLE_EXTENSION_FILE),
        packages.pgtle.extension_sql.as_bytes(),
    )
    .await?;
    write_artifact(
        &pgtle_dir.join(POST_INSTALL_GRANTS_FILE),
        packages.pgtle.post_install_grants_sql.as_bytes(),
    )
    .await?;
    write_artifact(
        &pgext_dir.join(PGEXT_CONTROL_FILE),
        packages.pgext.control_content.as_bytes(),
    )
    .await?;
    write_artifact(
        &pgext_dir.join(&packages.pgext.sql_file_name),
        packages.pgext.sql_content.as_bytes(),
    )
    .await?;
    write_artifact(
        &pgext_dir.join(POST_INSTALL_GRANTS_FILE),
        packages.pgext.post_install_grants_sql.as_bytes(),
    )
    .await?;

    Ok(vec![
        MANIFEST_FILE.to_string(),
        format!("{PGEXT_DIR}/{}", packages.pgext.control_file_name),
        format!("{PGEXT_DIR}/{}", packages.pgext.sql_file_name),
        format!("{PGEXT_DIR}/{POST_INSTALL_GRANTS_FILE}"),
        format!("{PGTLE_DIR}/{PGTLE_EXTENSION_FILE}"),
        format!("{PGTLE_DIR}/{POST_INSTALL_GRANTS_FILE}"),
    ])
}

async fn write_package_manifest(
    out: &Path,
    packages: &EmittedKernelPackages,
    files: &[String],
) -> Result<(), FsError> {
    let manifest = json!({
        "kernel_contract_version": KERNEL_CONTRACT_VERSION,
        "kernel_version": &packages.kernel_version,
        "managed_schema": &packages.managed_schema,
        "layout_fingerprint": &packages.layout_fingerprint,
        "kernel_sql_sha256": &packages.kernel_sql_sha256,
        "function_count": packages.function_count,
        "public_function_count": packages.public_function_count,
        "files": files,
    });
    let mut manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|_| {
        FsError::new(
            ErrorCode::Internal,
            "failed to serialize the extension package manifest",
        )
    })?;
    manifest_bytes.push(b'\n');
    write_artifact(&out.join(MANIFEST_FILE), &manifest_bytes).await
}

async fn create_output_dir(path: &Path) -> Result<(), FsError> {
    tokio::fs::create_dir_all(path).await.map_err(|_| {
        FsError::new(
            ErrorCode::Backend,
            format!(
                "failed to create the package output directory {}",
                path.display()
            ),
        )
    })
}

async fn write_artifact(path: &Path, contents: &[u8]) -> Result<(), FsError> {
    tokio::fs::write(path, contents).await.map_err(|_| {
        FsError::new(
            ErrorCode::Backend,
            format!("failed to write kernel artifact {}", path.display()),
        )
    })
}

/// 未请求 `grants.sql` 时移除可能的陈旧产物；文件不存在不是错误。
async fn remove_stale_artifact(path: &Path) -> Result<(), FsError> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(FsError::new(
            ErrorCode::Backend,
            format!("failed to remove stale kernel artifact {}", path.display()),
        )),
    }
}
