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
    KERNEL_CONTRACT_VERSION, KernelEmitConfig, PgKernelEmitter, install::render_control_upsert_sql,
};
use serde_json::json;

use crate::CommandResult;

const KERNEL_FILE: &str = "kernel.sql";
const CONTROL_FILE: &str = "control.sql";
const GRANTS_FILE: &str = "grants.sql";
const MANIFEST_FILE: &str = "manifest.json";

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
}

/// Dispatch one `kernel` operation.
pub async fn run(command: &KernelCommand, config: &FsConfig) -> Result<CommandResult, FsError> {
    match command {
        KernelCommand::Emit { runtime_role, out } => {
            emit(config, runtime_role.as_deref(), out).await
        }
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
