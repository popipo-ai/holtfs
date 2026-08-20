//! Whole-file and tree mutation commands.

use async_trait::async_trait;
use holtfs_core::{FsError, WorkspacePath, WriteOpts};

use super::args::{argument_error, literal_positionals, paths, unknown_option};
use crate::{
    output::BoundedOutput,
    registry::{CommandContext, CommandHandler, CommandOutput},
};

#[derive(Clone, Copy, Debug)]
pub(super) struct Echo;

#[async_trait]
impl CommandHandler for Echo {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let words = literal_positionals("echo", context.args)?;
        let mut output = BoundedOutput::new(context.output_limit);
        for (index, word) in words.iter().enumerate() {
            if index > 0 {
                output.push_str(" ")?;
            }
            output.push_str(word)?;
        }
        output.push_str("\n")?;
        Ok(CommandOutput::success(output.finish()))
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct MakeDirectory;

#[async_trait]
impl CommandHandler for MakeDirectory {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let (parents, parsed) = flag_and_paths("mkdir", context.args, 'p')?;
        require_paths("mkdir", &parsed)?;
        for path in parsed {
            context.fs.mkdir(&path, parents).await?;
        }
        Ok(CommandOutput::empty())
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Move;

#[async_trait]
impl CommandHandler for Move {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let parsed = paths("mv", context.args)?;
        let [source, destination] = parsed.as_slice() else {
            return Err(argument_error(
                "mv",
                "mv requires one source and one destination path",
            ));
        };
        context.fs.r#move(source, destination).await?;
        Ok(CommandOutput::empty())
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Copy;

#[async_trait]
impl CommandHandler for Copy {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let parsed = paths("cp", context.args)?;
        let [source, destination] = parsed.as_slice() else {
            return Err(argument_error(
                "cp",
                "cp requires one source and one destination path",
            ));
        };
        let file = context.fs.read(source).await?;
        context
            .fs
            .write(
                destination,
                file.data,
                WriteOpts::new().with_mime_type(file.mime_type),
            )
            .await?;
        Ok(CommandOutput::empty())
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Remove;

#[async_trait]
impl CommandHandler for Remove {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let (recursive, parsed) = flag_and_paths("rm", context.args, 'r')?;
        require_paths("rm", &parsed)?;
        for path in parsed {
            context.fs.remove(&path, recursive).await?;
        }
        Ok(CommandOutput::empty())
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Restore;

#[async_trait]
impl CommandHandler for Restore {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let parsed = paths("restore", context.args)?;
        require_paths("restore", &parsed)?;
        for path in parsed {
            context.fs.restore(&path).await?;
        }
        Ok(CommandOutput::empty())
    }
}

fn flag_and_paths(
    command: &'static str,
    args: &[String],
    supported_flag: char,
) -> Result<(bool, Vec<WorkspacePath>), FsError> {
    let mut enabled = false;
    let mut literal_args = Vec::new();
    let mut options = true;
    for argument in args {
        if options && argument == "--" {
            options = false;
        } else if options && argument.starts_with('-') {
            let flags = argument.strip_prefix('-').unwrap_or_default();
            if flags.is_empty() || !flags.chars().all(|flag| flag == supported_flag) {
                return Err(unknown_option(command, argument));
            }
            enabled = true;
        } else {
            literal_args.push(argument.clone());
        }
    }
    Ok((enabled, paths(command, &literal_args)?))
}

fn require_paths(command: &'static str, paths: &[WorkspacePath]) -> Result<(), FsError> {
    if paths.is_empty() {
        Err(argument_error(
            command,
            format!("{command} requires at least one workspace path"),
        ))
    } else {
        Ok(())
    }
}
