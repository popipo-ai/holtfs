//! Restricted program executor with registry-only dispatch and bounded byte pipelines.

use bytes::{Bytes, BytesMut};
use holtfs_core::{ErrorCode, FsError, WorkspaceFs, WriteOpts};

use crate::{
    CatalogError, CommandCatalog, ConditionalPipeline, Invocation, OutputMode, OutputRedirect,
    Pipeline, Program,
    output::{BoundedOutput, ensure_within_limit, output_quota_error},
    parse,
    registry::{CommandContext, CommandRegistry},
};

/// Result of one complete shell source execution.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShellExecution {
    /// Last executed pipeline status.
    pub status: u8,
    /// Raw stdout bytes. Binary `cat` output is preserved.
    pub stdout: Bytes,
    /// Empty on normal status results, otherwise exactly one serialized [`FsError`] JSON line.
    pub stderr: String,
}

impl ShellExecution {
    fn success(status: u8, stdout: Bytes) -> Self {
        Self {
            status,
            stdout,
            stderr: String::new(),
        }
    }

    fn error(error: &FsError) -> Self {
        let error = public_error(error);
        Self {
            status: error_status(&error),
            stdout: Bytes::new(),
            stderr: error.to_json_line(),
        }
    }
}

/// L2 shell bound to exactly one validated workspace facade.
#[derive(Clone, Debug)]
pub struct Shell {
    filesystem: WorkspaceFs,
    registry: CommandRegistry,
}

impl Shell {
    /// Bind the complete built-in registry to a workspace.
    pub fn new(filesystem: WorkspaceFs) -> Result<Self, CatalogError> {
        Ok(Self {
            filesystem,
            registry: CommandRegistry::builtins()?,
        })
    }

    /// Return all available command names in stable lexical order.
    #[must_use]
    pub fn commands(&self) -> Vec<&'static str> {
        self.registry.commands()
    }

    /// Return the validated static command catalog for this shell instance.
    #[must_use]
    pub const fn command_catalog(&self) -> &CommandCatalog {
        self.registry.catalog()
    }

    /// Parse and execute a complete source without exposing parser or backend internals.
    pub async fn exec(&self, source: &str) -> ShellExecution {
        let program = match parse(source, self.filesystem.limits()) {
            Ok(program) => program,
            Err(error) => return ShellExecution::error(&error),
        };
        match self.execute_program(program).await {
            Ok((status, stdout)) => ShellExecution::success(status, stdout),
            Err(error) => ShellExecution::error(&error),
        }
    }

    async fn execute_program(&self, program: Program) -> Result<(u8, Bytes), FsError> {
        let limit = self.filesystem.limits().max_output_bytes;
        let mut stdout = BoundedOutput::new(limit);
        let mut status = 0;
        for chain in program.chains {
            let (chain_status, chain_stdout) =
                self.execute_chain(chain.first, chain.additional).await?;
            status = chain_status;
            stdout.push(&chain_stdout)?;
        }
        Ok((status, stdout.finish()))
    }

    async fn execute_chain(
        &self,
        first: Pipeline,
        additional: Vec<ConditionalPipeline>,
    ) -> Result<(u8, Bytes), FsError> {
        let limit = self.filesystem.limits().max_output_bytes;
        let mut stdout = BoundedOutput::new(limit);
        let (mut status, first_stdout) = self.execute_pipeline(first).await?;
        stdout.push(&first_stdout)?;
        for conditional in additional {
            let pipeline = match conditional {
                ConditionalPipeline::And(pipeline) if status == 0 => Some(pipeline),
                ConditionalPipeline::Or(pipeline) if status != 0 => Some(pipeline),
                ConditionalPipeline::And(_) | ConditionalPipeline::Or(_) => None,
            };
            if let Some(pipeline) = pipeline {
                let (next_status, next_stdout) = self.execute_pipeline(pipeline).await?;
                status = next_status;
                stdout.push(&next_stdout)?;
            }
        }
        Ok((status, stdout.finish()))
    }

    async fn execute_pipeline(&self, pipeline: Pipeline) -> Result<(u8, Bytes), FsError> {
        let limit = self.filesystem.limits().max_output_bytes;
        let mut stdin: Option<Bytes> = None;
        let mut status = 0;
        for invocation in pipeline.stages {
            let command_name = invocation.argv.first().ok_or_else(|| {
                FsError::new(
                    ErrorCode::Internal,
                    "validated invocation has no command name",
                )
            })?;
            let output = self
                .registry
                .dispatch(
                    command_name,
                    CommandContext {
                        fs: &self.filesystem,
                        catalog: self.registry.catalog(),
                        args: invocation.argv.get(1..).unwrap_or_default(),
                        stdin: stdin.as_ref(),
                        output_limit: limit,
                    },
                )
                .await?;
            ensure_within_limit(&output.stdout, limit)?;
            status = output.status;
            let command_stdout = self.apply_redirect(invocation, output.stdout).await?;
            ensure_within_limit(&command_stdout, limit)?;
            stdin = Some(command_stdout);
        }
        Ok((status, stdin.unwrap_or_default()))
    }

    async fn apply_redirect(
        &self,
        invocation: Invocation,
        stdout: Bytes,
    ) -> Result<Bytes, FsError> {
        let Some(redirect) = invocation.output else {
            return Ok(stdout);
        };
        match redirect.mode {
            OutputMode::Write => {
                self.filesystem
                    .write(
                        &redirect.target,
                        stdout,
                        WriteOpts::new().with_mime_type("text/plain"),
                    )
                    .await?;
            }
            OutputMode::Append => self.append_redirect(&redirect, stdout).await?,
        }
        Ok(Bytes::new())
    }

    async fn append_redirect(
        &self,
        redirect: &OutputRedirect,
        appended: Bytes,
    ) -> Result<(), FsError> {
        let existing = match self.filesystem.stat(&redirect.target).await {
            Ok(stat) => {
                let content = self.filesystem.read(&redirect.target).await?;
                Some((content, stat.current_revision_id))
            }
            Err(error) if error.code == ErrorCode::NotFound => None,
            Err(error) => return Err(error),
        };

        let (prefix, mime_type, base_revision) = existing.map_or_else(
            || (Bytes::new(), "text/plain".to_string(), None),
            |(content, revision)| (content.data, content.mime_type, revision),
        );
        let prefix_size = u64::try_from(prefix.len()).map_err(|_| output_quota_error())?;
        let appended_size = u64::try_from(appended.len()).map_err(|_| output_quota_error())?;
        let total_size = prefix_size.checked_add(appended_size).ok_or_else(|| {
            FsError::new(ErrorCode::QuotaExceeded, "appended file size overflows")
                .with_constraint("max_file_size")
        })?;
        if total_size > self.filesystem.limits().max_file_size {
            return Err(FsError::new(
                ErrorCode::QuotaExceeded,
                "appended file exceeds the configured file-size limit",
            )
            .with_constraint("max_file_size"));
        }
        let capacity = prefix
            .len()
            .checked_add(appended.len())
            .ok_or_else(output_quota_error)?;
        let mut combined = BytesMut::with_capacity(capacity);
        combined.extend_from_slice(&prefix);
        combined.extend_from_slice(&appended);
        let mut options = WriteOpts::new().with_mime_type(mime_type);
        if let Some(revision) = base_revision {
            options = options.with_base_revision(revision);
        }
        self.filesystem
            .write(&redirect.target, combined.freeze(), options)
            .await?;
        Ok(())
    }
}

fn error_status(error: &FsError) -> u8 {
    match error.code {
        ErrorCode::InvalidInput | ErrorCode::InvalidPath | ErrorCode::UnsupportedSyntax => 2,
        ErrorCode::Backend | ErrorCode::Timeout => 4,
        _ => 1,
    }
}

fn public_error(error: &FsError) -> FsError {
    if matches!(error.code, ErrorCode::Backend | ErrorCode::Internal) {
        FsError::new(
            error.code,
            "shell operation failed without exposing backend details",
        )
        .with_retryable(error.retryable)
    } else {
        error.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_and_internal_errors_are_redacted() {
        for code in [ErrorCode::Backend, ErrorCode::Internal] {
            let private = FsError::new(
                code,
                "postgres://user:secret@private.invalid/db SELECT confidential",
            );
            let execution = ShellExecution::error(&private);
            assert!(!execution.stderr.contains("secret"));
            assert!(!execution.stderr.contains("SELECT"));
            let public = FsError::from_json_line(&execution.stderr).expect("structured error");
            assert_eq!(public.code, code);
        }
    }
}
