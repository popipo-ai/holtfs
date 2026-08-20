//! Schema migration CLI operations.

use std::fmt::Write as _;

use holtfs::{Dialect, ErrorCode, FsConfig, FsError, database_dialect};
use serde_json::{Value, json};
use sqlx::Connection as _;

use crate::CommandResult;

/// Execute `migrate up` or its pure dry run.
pub async fn up(config: &FsConfig, dry_run: bool) -> Result<CommandResult, FsError> {
    let dialect = database_dialect(&config.db.url)?;
    if dry_run {
        return render_plan("up", dialect, &config.db.schema);
    }
    let mut connection = connect(config).await?;
    let applied = holtfs_schema::migrate(&mut connection, dialect, &config.db.schema).await?;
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
    Ok(CommandResult::success(
        human,
        json!({
            "command": "migrate_up",
            "applied": applied,
            "current_version": status.current_version(),
            "pending": status.pending,
        }),
    ))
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
