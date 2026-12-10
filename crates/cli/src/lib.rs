//! Command-line provisioning, diagnostics, and demonstration surfaces.

#![forbid(unsafe_code)]

use bytes::Bytes;
use clap::{Parser, Subcommand};
use holtfs::{ErrorCode, FsError, ShellExecution};
use serde_json::Value;

mod adopt;
pub mod config;
pub mod demo;
pub mod doctor;
mod kernel;
pub mod mcp;
mod migration;
mod shell;

/// HoltFS command line.
#[derive(Clone, Debug, Parser)]
#[command(
    name = "holtfs",
    version,
    about = "HoltFS workspace operations, provisioning, and diagnostics"
)]
pub struct Cli {
    /// Emit JSON for report commands; shell stdout remains raw bytes.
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
    /// Scan host catalogs and dry-run proposed bound layouts for adoption.
    Adopt {
        /// Adoption operation.
        #[command(subcommand)]
        command: adopt::AdoptCommand,
    },
    /// Export PostgreSQL kernel artifacts without connecting to a database.
    Kernel {
        /// Kernel operation.
        #[command(subcommand)]
        command: kernel::KernelCommand,
    },
    /// Run a zero-dependency in-process semantic demonstration.
    Demo,
    /// Execute a restricted workspace shell command or start an interactive session.
    Sh {
        /// Workspace UUID to bind for the complete shell session.
        #[arg(long)]
        workspace: uuid::Uuid,
        /// Execute one source and exit instead of starting the interactive shell.
        #[arg(short = 'c', long = "command", value_name = "SOURCE")]
        source: Option<String>,
    },
    /// Serve the restricted workspace surface as a standard stdio MCP server.
    Mcp {
        /// Workspace UUID bound for the complete MCP session.
        #[arg(long)]
        workspace: uuid::Uuid,
        /// Actor identity recorded on every write.
        #[arg(long, default_value = "agent:holtfs-mcp/session")]
        actor: String,
        /// Write policy enforced by every MCP tool.
        #[arg(long, value_enum, default_value = "direct")]
        write_mode: mcp::McpWriteMode,
        /// Permit `holtfs_staging(action = "commit")` without host approval.
        #[arg(long)]
        allow_staging_commit: bool,
        /// Maximum UTF-8 characters of bash/diff text output per tool call.
        #[arg(long, default_value = "16000", value_name = "N")]
        max_output_chars: std::num::NonZeroUsize,
    },
}

/// Migration operations.
#[derive(Clone, Debug, Subcommand)]
pub enum MigrateCommand {
    /// Apply every pending migration.
    Up {
        /// Print deterministic version/checksum/SQL without connecting.
        #[arg(long)]
        dry_run: bool,
        /// Skip installing/refreshing the PostgreSQL function kernel.
        #[arg(long)]
        no_kernel: bool,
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
    output: CommandOutput,
    stderr: String,
    exit_code: u8,
}

#[derive(Clone, Debug, PartialEq)]
enum CommandOutput {
    Report { human: String, json: Value },
    Raw(Bytes),
}

impl CommandResult {
    /// Build a result with an explicit stable exit code.
    #[must_use]
    pub fn new(human: String, json: Value, exit_code: u8) -> Self {
        Self {
            output: CommandOutput::Report { human, json },
            stderr: String::new(),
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

    /// Render according to the global output mode without losing raw shell bytes.
    #[must_use]
    pub fn render(&self, json: bool) -> Bytes {
        match &self.output {
            CommandOutput::Report {
                human: _,
                json: value,
            } if json => serde_json::to_vec(value).map_or_else(
                |_| {
                    Bytes::from_static(
                        br#"{"code":"internal","message":"result serialization failed","retryable":false}"#,
                    )
                },
                Bytes::from,
            ),
            CommandOutput::Report { human, .. } => Bytes::copy_from_slice(human.as_bytes()),
            CommandOutput::Raw(bytes) => bytes.clone(),
        }
    }

    /// Structured stderr emitted by a shell execution, without a trailing newline.
    #[must_use]
    pub fn stderr(&self) -> &str {
        &self.stderr
    }

    /// Whether the CLI renderer should append one newline to stdout.
    #[must_use]
    pub const fn append_stdout_newline(&self) -> bool {
        matches!(&self.output, CommandOutput::Report { .. })
    }

    fn from_shell(execution: ShellExecution) -> Self {
        Self {
            output: CommandOutput::Raw(execution.stdout),
            stderr: execution.stderr,
            exit_code: execution.status,
        }
    }

    fn empty_raw() -> Self {
        Self {
            output: CommandOutput::Raw(Bytes::new()),
            stderr: String::new(),
            exit_code: 0,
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
        Command::Adopt { command } => adopt::run(command).await,
        Command::Kernel { command } => {
            let config = config::load(&cli.config)?;
            kernel::run(command, &config).await
        }
        Command::Migrate { command } => {
            let config = config::load(&cli.config)?;
            match command {
                MigrateCommand::Up { dry_run, no_kernel } => {
                    migration::up(&config, *dry_run, *no_kernel).await
                }
                MigrateCommand::Status { dry_run } => migration::status(&config, *dry_run).await,
            }
        }
        Command::Sh { workspace, source } => {
            let config = config::load(&cli.config)?;
            shell::run(config, *workspace, source.as_deref()).await
        }
        Command::Mcp {
            workspace,
            actor,
            write_mode,
            allow_staging_commit,
            max_output_chars,
        } => {
            let config = config::load(&cli.config)?;
            let options = mcp::McpOptions::new(*write_mode)
                .with_allow_staging_commit(*allow_staging_commit)
                .with_max_output_chars(*max_output_chars);
            mcp::run(config, *workspace, actor, options).await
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
