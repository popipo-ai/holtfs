//! Command-line provisioning, diagnostics, and demonstration surfaces.

#![forbid(unsafe_code)]

use clap::{Parser, Subcommand};
use holtfs::{ErrorCode, FsError};
use serde_json::Value;

pub mod config;
pub mod demo;
pub mod doctor;
mod migration;

/// HoltFS command line.
#[derive(Clone, Debug, Parser)]
#[command(
    name = "holtfs",
    version,
    about = "HoltFS provisioning and diagnostics"
)]
pub struct Cli {
    /// Emit one JSON object on stdout or one structured error on stderr.
    #[arg(long, global = true)]
    pub json: bool,
    /// Layered database, storage, and runtime configuration.
    #[command(flatten)]
    pub config: config::ConfigArgs,
    /// Operation to execute.
    #[command(subcommand)]
    pub command: Command,
}

/// Available CLI operations.
#[derive(Clone, Debug, Subcommand)]
pub enum Command {
    /// Apply or inspect schema migrations.
    Migrate {
        /// Migration operation.
        #[command(subcommand)]
        command: MigrateCommand,
    },
    /// Check database, schema, storage, presign, permissions, and orphan visibility.
    Doctor,
    /// Run a zero-dependency in-process semantic demonstration.
    Demo,
}

/// Migration operations.
#[derive(Clone, Debug, Subcommand)]
pub enum MigrateCommand {
    /// Apply every pending migration.
    Up {
        /// Print deterministic version/checksum/SQL without connecting.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show applied and pending migration versions.
    Status {
        /// Print the deterministic known migration plan without connecting.
        #[arg(long)]
        dry_run: bool,
    },
}

/// Renderable command result and stable process exit code.
#[derive(Clone, Debug, PartialEq)]
pub struct CommandResult {
    human: String,
    json: Value,
    exit_code: u8,
}

impl CommandResult {
    /// Build a result with an explicit stable exit code.
    #[must_use]
    pub fn new(human: String, json: Value, exit_code: u8) -> Self {
        Self {
            human,
            json,
            exit_code,
        }
    }

    /// Build a successful result.
    #[must_use]
    pub fn success(human: String, json: Value) -> Self {
        Self::new(human, json, 0)
    }

    /// Process exit code.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.exit_code
    }

    /// Render according to the global output mode.
    #[must_use]
    pub fn render(&self, json: bool) -> String {
        if json {
            serde_json::to_string(&self.json).unwrap_or_else(|_| {
                r#"{"code":"internal","message":"result serialization failed","retryable":false}"#
                    .to_string()
            })
        } else {
            self.human.clone()
        }
    }
}

/// Execute a parsed command without printing or terminating the process.
pub async fn execute(cli: &Cli) -> Result<CommandResult, FsError> {
    match &cli.command {
        Command::Demo => demo::run().await,
        Command::Doctor => {
            let config = config::load(&cli.config)?;
            Ok(doctor::run(&config).await)
        }
        Command::Migrate { command } => {
            let config = config::load(&cli.config)?;
            match command {
                MigrateCommand::Up { dry_run } => migration::up(&config, *dry_run).await,
                MigrateCommand::Status { dry_run } => migration::status(&config, *dry_run).await,
            }
        }
    }
}

/// Replace backend/internal details before a top-level error is rendered.
#[must_use]
pub fn public_error(error: &FsError) -> FsError {
    if matches!(error.code, ErrorCode::Backend | ErrorCode::Internal) {
        FsError::new(
            error.code,
            "operation failed without exposing backend details",
        )
        .with_retryable(error.retryable)
    } else {
        error.clone()
    }
}

/// Stable exit code for structured application errors.
#[must_use]
pub fn error_exit_code(error: &FsError) -> u8 {
    match error.code {
        ErrorCode::InvalidInput | ErrorCode::InvalidPath | ErrorCode::UnsupportedSyntax => 2,
        ErrorCode::SchemaMissing | ErrorCode::SchemaVersionTooOld => 3,
        ErrorCode::Backend | ErrorCode::Timeout => 4,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_level_backend_errors_are_redacted_and_single_line() {
        let private = FsError::new(
            ErrorCode::Backend,
            "postgres://user:secret@example.invalid/db: SELECT private_data",
        );
        let public = public_error(&private);
        let line = public.to_json_line();
        assert_eq!(error_exit_code(&public), 4);
        assert!(!line.contains("secret"));
        assert!(!line.contains("SELECT"));
        assert!(!line.contains('\n'));
    }

    #[test]
    fn stable_error_exit_code_groups_are_distinct() {
        assert_eq!(
            error_exit_code(&FsError::new(ErrorCode::InvalidInput, "invalid")),
            2
        );
        assert_eq!(
            error_exit_code(&FsError::new(
                ErrorCode::UnsupportedSyntax,
                "unsupported syntax"
            )),
            2
        );
        assert_eq!(
            error_exit_code(&FsError::new(ErrorCode::SchemaMissing, "missing")),
            3
        );
        assert_eq!(
            error_exit_code(&FsError::new(ErrorCode::NotFound, "missing")),
            1
        );
    }
}
