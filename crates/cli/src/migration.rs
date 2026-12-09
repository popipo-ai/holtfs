//! Schema migration CLI operations.

use std::fmt::Write as _;

use holtfs::{Dialect, ErrorCode, FsConfig, FsError, database_dialect};
use holtfs_schema::kernel::{
    KernelEmitConfig,
    install::{KernelInstallReport, install_pg_kernel},
};
use serde_json::{Value, json};
use sqlx::Connection as _;

use crate::CommandResult;

/// Execute `migrate up` or its pure dry run.
pub async fn up(
    config: &FsConfig,
    dry_run: bool,
    no_kernel: bool,
) -> Result<CommandResult, FsError> {
    let dialect = database_dialect(&config.db.url)?;
    if dry_run {
        return render_plan("up", dialect, &config.db.schema);
    }
    let mut connection = connect(config).await?;
    let applied = holtfs_schema::migrate(&mut connection, dialect, &config.db.schema).await?;
    // bound layout：claim layout fingerprint（schema/0004 §3——claim 只发生在 migrate；
    // open/doctor 只读比对）。bound 表的 DDL 归宿主，migrate 不触碰（layout-blind）。
    let claimed_fingerprint = {
        let validated = config.db.layout.validate(dialect)?;
        if holtfs_schema::bound::claim_layout_fingerprint(
            &mut connection,
            dialect,
            &config.db.schema,
            &validated,
        )
        .await?
        {
            Some(validated.fingerprint().chars().take(12).collect::<String>())
        } else {
            None
        }
    };
    // PG 函数内核：在 managed 表迁移与 bound fingerprint claim 之后安装/刷新，
    // 并原子 upsert `holtfs.control['pg_kernel']`（0024 §7）。SQLite 无 PL/pgSQL，
    // 保持零内核动作。
    let kernel = if dialect == Dialect::Postgres && !no_kernel {
        Some(install_kernel(config).await?)
    } else {
        None
    };
    let status = holtfs_schema::status(&mut connection, dialect, &config.db.schema).await?;
    let human = if applied.is_empty() {
        format!("schema is current at version {}", status.current_version())
    } else {
        format!(
            "applied versions: {}\nschema is current at version {}",
            applied
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            status.current_version()
        )
    };
    let human = match &claimed_fingerprint {
        Some(short) => format!(
            "{human}\nbound layout fingerprint claimed: {short}… (bound 表 DDL 归宿主，未触碰)"
        ),
        None => human,
    };
    let human = match (&kernel, dialect) {
        (Some(report), _) => format!(
            "{human}\npostgres function kernel installed: v{} ({} functions, {} public)",
            report.kernel_version, report.function_count, report.public_function_count
        ),
        (None, Dialect::Postgres) if no_kernel => {
            format!("{human}\npostgres function kernel install skipped (--no-kernel)")
        }
        (None, _) => human,
    };
    Ok(CommandResult::success(
        human,
        json!({
            "command": "migrate_up",
            "applied": applied,
            "current_version": status.current_version(),
            "pending": status.pending,
            "layout_fingerprint_claimed": claimed_fingerprint,
            "kernel_installed": kernel.is_some(),
            "kernel_version": kernel.as_ref().map(|report| report.kernel_version.clone()),
            "kernel_sql_sha256": kernel.as_ref().map(|report| report.kernel_sql_sha256.clone()),
            "kernel_function_count": kernel.as_ref().map(|report| report.function_count),
        }),
    ))
}

/// 以同一运行时 DSN 建立独立 `PgConnection` 并安装函数内核。
async fn install_kernel(config: &FsConfig) -> Result<KernelInstallReport, FsError> {
    let emit = KernelEmitConfig::from_layout(&config.db.schema, &config.db.layout)?;
    let mut connection = sqlx::postgres::PgConnection::connect(&config.db.url)
        .await
        .map_err(|_| {
            FsError::new(
                ErrorCode::Backend,
                "failed to connect for the PostgreSQL kernel install",
            )
            .with_retryable(true)
        })?;
    install_pg_kernel(&mut connection, &emit).await
}

/// Execute `migrate status` or its pure dry run.
pub async fn status(config: &FsConfig, dry_run: bool) -> Result<CommandResult, FsError> {
    let dialect = database_dialect(&config.db.url)?;
    if dry_run {
        return render_plan("status", dialect, &config.db.schema);
    }
    let mut connection = connect(config).await?;
    let status = holtfs_schema::status(&mut connection, dialect, &config.db.schema).await?;
    let applied = status
        .applied
        .values()
        .map(|row| {
            json!({
                "version": row.version,
                "applied_at": row.applied_at,
                "checksum": row.checksum,
            })
        })
        .collect::<Vec<_>>();
    let human = format!(
        "current version: {}\npending versions: {}",
        status.current_version(),
        if status.pending.is_empty() {
            "none".to_string()
        } else {
            status
                .pending
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    Ok(CommandResult::success(
        human,
        json!({
            "command": "migrate_status",
            "current_version": status.current_version(),
            "applied": applied,
            "pending": status.pending,
        }),
    ))
}

fn render_plan(
    mode: &'static str,
    dialect: Dialect,
    schema: &str,
) -> Result<CommandResult, FsError> {
    let plan = holtfs_schema::plan(dialect, schema)?;
    let mut human = format!(
        "dry-run migration plan ({}, schema {})",
        plan.dialect, plan.schema
    );
    for migration in &plan.migrations {
        write!(
            human,
            "\n\nversion: {}\nchecksum: {}\n{}",
            migration.version,
            migration.checksum,
            migration.sql.trim()
        )
        .map_err(|_| FsError::new(ErrorCode::Internal, "failed to render migration plan"))?;
    }
    let value = serde_json::to_value(&plan).map_err(|_| {
        FsError::new(
            ErrorCode::Internal,
            "failed to serialize the migration plan",
        )
    })?;
    let Value::Object(mut object) = value else {
        return Err(FsError::new(
            ErrorCode::Internal,
            "migration plan serialization returned an invalid shape",
        ));
    };
    object.insert("command".to_string(), json!(format!("migrate_{mode}")));
    object.insert("dry_run".to_string(), json!(true));
    Ok(CommandResult::success(human, Value::Object(object)))
}

async fn connect(config: &FsConfig) -> Result<sqlx::AnyConnection, FsError> {
    sqlx::any::install_default_drivers();
    sqlx::AnyConnection::connect(&config.db.url)
        .await
        .map_err(|_| {
            FsError::new(ErrorCode::Backend, "failed to connect to the database")
                .with_retryable(true)
        })
}
