//! Audit log and immutable revision history commands.

use async_trait::async_trait;
use chrono::SecondsFormat;
use holtfs_core::{FsError, WorkspacePath};
use uuid::Uuid;

use super::args::{argument_error, literal_positionals, parse_u64, unknown_option};
use crate::{
    output::BoundedOutput,
    registry::{CommandContext, CommandHandler, CommandOutput},
};

#[derive(Clone, Copy, Debug)]
pub(super) struct Log;

#[async_trait]
impl CommandHandler for Log {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let options = LogOptions::parse(context.args)?;
        let entries = context.fs.log(options.path.as_ref(), options.last).await?;
        let mut output = BoundedOutput::new(context.output_limit);
        for entry in entries {
            let target = options.path.as_ref().map_or_else(
                || {
                    entry
                        .node_id
                        .map_or_else(|| "-".to_string(), |id| id.to_string())
                },
                ToString::to_string,
            );
            let from = entry
                .from_revision_id
                .map_or_else(|| "-".to_string(), |id| id.to_string());
            let to = entry
                .to_revision_id
                .map_or_else(|| "-".to_string(), |id| id.to_string());
            let actor = entry.actor.as_deref().unwrap_or("-");
            output.push_fmt(format_args!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                entry
                    .created_at
                    .to_rfc3339_opts(SecondsFormat::Millis, true),
                entry.op,
                entry.log_id,
                target,
                from,
                to,
                actor,
            ))?;
        }
        Ok(CommandOutput::success(output.finish()))
    }
}

#[derive(Debug)]
struct LogOptions {
    last: u32,
    path: Option<WorkspacePath>,
}

impl LogOptions {
    fn parse(args: &[String]) -> Result<Self, FsError> {
        let mut last = 20;
        let mut path = None;
        let mut index = 0;
        let mut options = true;
        while index < args.len() {
            let argument = args
                .get(index)
                .ok_or_else(|| argument_error("log", "log argument index is out of bounds"))?;
            if options && argument == "--" {
                options = false;
            } else if options && argument == "--last" {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| argument_error("log", "log --last requires a count"))?;
                let parsed = parse_u64("log", "--last", value)?;
                last = u32::try_from(parsed)
                    .map_err(|_| argument_error("log", "log --last exceeds the supported range"))?;
                if last == 0 {
                    return Err(argument_error("log", "log --last must be non-zero"));
                }
            } else if options && argument.starts_with('-') {
                return Err(unknown_option("log", argument));
            } else if path.is_some() {
                return Err(argument_error(
                    "log",
                    "log accepts at most one workspace path",
                ));
            } else {
                path = Some(WorkspacePath::new(argument)?);
            }
            index += 1;
        }
        Ok(Self { last, path })
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Undo;

#[async_trait]
impl CommandHandler for Undo {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let values = literal_positionals("undo", context.args)?;
        let [path, revision] = values.as_slice() else {
            return Err(argument_error(
                "undo",
                "undo requires one workspace path and one revision UUID",
            ));
        };
        let path = WorkspacePath::new(path)?;
        let revision = Uuid::parse_str(revision)
            .map_err(|_| argument_error("undo", "undo revision must be a UUID"))?;
        let restored = context.fs.undo(&path, revision).await?;
        let mut output = BoundedOutput::new(context.output_limit);
        output.push_fmt(format_args!("{}\n", restored.id))?;
        Ok(CommandOutput::success(output.finish()))
    }
}
