//! Whole-file and tree mutation commands.

use async_trait::async_trait;
use holtfs_core::{FsError, WorkspacePath, WriteOpts};

use super::{
    SUCCESS,
    args::{argument_error, literal_positionals, paths, unknown_option},
};
use crate::{
    CommandCategory, CommandSpec, ExampleSpec, MutationSpec, OptionSpec, OutputKind, StdinBehavior,
    output::BoundedOutput,
    registry::{CommandContext, CommandHandler, CommandOutput},
};

const ECHO_SPEC: CommandSpec = CommandSpec {
    name: "echo",
    usage: "echo [--] [text...]",
    summary: "print text; an allowed redirect overwrites or appends a whole file",
    category: CommandCategory::Write,
    stdin: StdinBehavior::Ignored,
    stdout: OutputKind::Utf8Text,
    mutation: MutationSpec::syntax_dependent(&["echo ... > path", "echo ... >> path"]),
    options: &[],
    statuses: &[SUCCESS],
    runtime_requirements: &[],
    examples: &[ExampleSpec {
        source: "echo draft > /notes/a.md",
        description: "overwrite a whole file with one text line",
    }],
};

const MKDIR_SPEC: CommandSpec = CommandSpec {
    name: "mkdir",
    usage: "mkdir [-p] -- path...",
    summary: "create one or more directories",
    category: CommandCategory::Write,
    stdin: StdinBehavior::Ignored,
    stdout: OutputKind::Utf8Text,
    mutation: MutationSpec::ALWAYS,
    options: &[OptionSpec {
        forms: &["-p"],
        value_name: None,
        description: "create missing parent directories",
    }],
    statuses: &[SUCCESS],
    runtime_requirements: &[],
    examples: &[ExampleSpec {
        source: "mkdir -p -- /notes/drafts",
        description: "create a directory and missing parents",
    }],
};

const MV_SPEC: CommandSpec = CommandSpec {
    name: "mv",
    usage: "mv -- source destination",
    summary: "move or rename one node while preserving identity",
    category: CommandCategory::Write,
    stdin: StdinBehavior::Ignored,
    stdout: OutputKind::Utf8Text,
    mutation: MutationSpec::ALWAYS,
    options: &[],
    statuses: &[SUCCESS],
    runtime_requirements: &[],
    examples: &[ExampleSpec {
        source: "mv -- /notes/a.md /notes/archive/a.md",
        description: "move one node to a new absolute path",
    }],
};

const CP_SPEC: CommandSpec = CommandSpec {
    name: "cp",
    usage: "cp -- source destination",
    summary: "copy one complete file into a new revision",
    category: CommandCategory::Write,
    stdin: StdinBehavior::Ignored,
    stdout: OutputKind::Utf8Text,
    mutation: MutationSpec::ALWAYS,
    options: &[],
    statuses: &[SUCCESS],
    runtime_requirements: &[],
    examples: &[ExampleSpec {
        source: "cp -- /notes/a.md /notes/a-copy.md",
        description: "copy one whole file",
    }],
};

const RM_SPEC: CommandSpec = CommandSpec {
    name: "rm",
    usage: "rm [-r] -- path...",
    summary: "soft-delete files or directory subtrees",
    category: CommandCategory::Write,
    stdin: StdinBehavior::Ignored,
    stdout: OutputKind::Utf8Text,
    mutation: MutationSpec::ALWAYS,
    options: &[OptionSpec {
        forms: &["-r"],
        value_name: None,
        description: "allow recursive directory deletion",
    }],
    statuses: &[SUCCESS],
    runtime_requirements: &[],
    examples: &[ExampleSpec {
        source: "rm -r -- /notes/drafts",
        description: "soft-delete a directory subtree",
    }],
};

const RESTORE_SPEC: CommandSpec = CommandSpec {
    name: "restore",
    usage: "restore -- path...",
    summary: "restore nodes from their soft-delete batch",
    category: CommandCategory::Write,
    stdin: StdinBehavior::Ignored,
    stdout: OutputKind::Utf8Text,
    mutation: MutationSpec::ALWAYS,
    options: &[],
    statuses: &[SUCCESS],
    runtime_requirements: &[],
    examples: &[ExampleSpec {
        source: "restore -- /notes/drafts",
        description: "restore a recoverably deleted subtree",
    }],
};

#[derive(Clone, Copy, Debug)]
pub(super) struct Echo;

#[async_trait]
impl CommandHandler for Echo {
    fn spec(&self) -> &'static CommandSpec {
        &ECHO_SPEC
    }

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
    fn spec(&self) -> &'static CommandSpec {
        &MKDIR_SPEC
    }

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
    fn spec(&self) -> &'static CommandSpec {
        &MV_SPEC
    }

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
    fn spec(&self) -> &'static CommandSpec {
        &CP_SPEC
    }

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
    fn spec(&self) -> &'static CommandSpec {
        &RM_SPEC
    }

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
    fn spec(&self) -> &'static CommandSpec {
        &RESTORE_SPEC
    }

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
