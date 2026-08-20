//! Tree browsing and metadata commands.

use async_trait::async_trait;
use chrono::SecondsFormat;
use holtfs_core::{FsError, NodeEntry, NodeKind, WorkspacePath};

use super::args::{argument_error, one_path, unknown_option};
use crate::{
    output::BoundedOutput,
    registry::{CommandContext, CommandHandler, CommandOutput},
};

#[derive(Clone, Copy, Debug)]
pub(super) struct List;

#[async_trait]
impl CommandHandler for List {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let options = ListOptions::parse(context.args)?;
        let mut entries = if options.recursive {
            context.fs.find(&options.path, "*").await?
        } else {
            context.fs.list(&options.path).await?
        };
        if options.recursive {
            entries.retain(|entry| entry.path != options.path);
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        let mut output = BoundedOutput::new(context.output_limit);
        for entry in entries {
            if options.long {
                let stat = context.fs.stat(&entry.path).await?;
                output.push_fmt(format_args!(
                    "{}\t{}\t{}\t{}\n",
                    kind_letter(entry.node.kind),
                    stat.size_bytes,
                    entry
                        .node
                        .modified_at
                        .to_rfc3339_opts(SecondsFormat::Secs, true),
                    entry.path,
                ))?;
            } else if options.recursive {
                output.push_fmt(format_args!("{}\n", entry.path))?;
            } else {
                let name = entry.path.name().ok_or_else(|| {
                    argument_error("ls", "list returned the workspace root as a child")
                })?;
                output.push_fmt(format_args!("{name}\n"))?;
            }
        }
        Ok(CommandOutput::success(output.finish()))
    }
}

#[derive(Debug)]
struct ListOptions {
    long: bool,
    recursive: bool,
    path: WorkspacePath,
}

impl ListOptions {
    fn parse(args: &[String]) -> Result<Self, FsError> {
        let mut long = false;
        let mut recursive = false;
        let mut options = true;
        let mut paths = Vec::new();
        for argument in args {
            if options && argument == "--" {
                options = false;
            } else if options && argument.starts_with('-') {
                let flags = argument.strip_prefix('-').unwrap_or_default();
                if flags.is_empty() {
                    return Err(unknown_option("ls", argument));
                }
                for flag in flags.chars() {
                    match flag {
                        'l' => long = true,
                        'R' => recursive = true,
                        _ => return Err(unknown_option("ls", argument)),
                    }
                }
            } else {
                paths.push(WorkspacePath::new(argument)?);
            }
        }
        let path = match paths.as_slice() {
            [] => WorkspacePath::root(),
            [path] => path.clone(),
            _ => {
                return Err(argument_error(
                    "ls",
                    "ls accepts at most one workspace path",
                ));
            }
        };
        Ok(Self {
            long,
            recursive,
            path,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Tree;

#[async_trait]
impl CommandHandler for Tree {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let path = optional_path("tree", context.args)?;
        let mut entries = context.fs.find(&path, "*").await?;
        entries.retain(|entry| entry.path != path);
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        let base_depth = path.segments().count();
        let mut output = BoundedOutput::new(context.output_limit);
        output.push_fmt(format_args!("{path}\n"))?;
        for entry in entries {
            let depth = entry
                .path
                .segments()
                .count()
                .saturating_sub(base_depth)
                .saturating_sub(1);
            for _ in 0..=depth {
                output.push_str("  ")?;
            }
            let name = entry.path.name().ok_or_else(|| {
                argument_error("tree", "tree search returned an invalid root entry")
            })?;
            output.push_str(name)?;
            if entry.node.kind == NodeKind::Directory {
                output.push_str("/")?;
            }
            output.push_str("\n")?;
        }
        Ok(CommandOutput::success(output.finish()))
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Stat;

#[async_trait]
impl CommandHandler for Stat {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let path = one_path("stat", context.args)?;
        let stat = context.fs.stat(&path).await?;
        let revision = stat
            .current_revision_id
            .map_or_else(|| "-".to_string(), |id| id.to_string());
        let mime = if stat.mime_type.is_empty() {
            "-"
        } else {
            stat.mime_type.as_str()
        };
        let mut output = BoundedOutput::new(context.output_limit);
        output.push_fmt(format_args!(
            "type={}\tsize={}\tmodified={}\tmime={}\trevision={}\tpath={}\n",
            stat.node.kind,
            stat.size_bytes,
            stat.node
                .modified_at
                .to_rfc3339_opts(SecondsFormat::Secs, true),
            mime,
            revision,
            stat.path,
        ))?;
        Ok(CommandOutput::success(output.finish()))
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Find;

#[async_trait]
impl CommandHandler for Find {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let options = FindOptions::parse(context.args)?;
        let mut entries = context.fs.find(&options.path, &options.name).await?;
        if let Some(kind) = options.kind {
            entries.retain(|entry| entry.node.kind == kind);
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        render_paths(entries, context.output_limit)
    }
}

#[derive(Debug)]
struct FindOptions {
    path: WorkspacePath,
    name: String,
    kind: Option<NodeKind>,
}

impl FindOptions {
    fn parse(args: &[String]) -> Result<Self, FsError> {
        let mut path = None;
        let mut name = "*".to_string();
        let mut kind = None;
        let mut index = 0;
        let mut options = true;
        while index < args.len() {
            let argument = args
                .get(index)
                .ok_or_else(|| argument_error("find", "find argument index is out of bounds"))?;
            if options && argument == "--" {
                options = false;
                index += 1;
                continue;
            }
            if options && argument == "-name" {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| argument_error("find", "find -name requires a basename glob"))?;
                name.clone_from(value);
            } else if options && argument == "-type" {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| argument_error("find", "find -type requires `f` or `d`"))?;
                kind = Some(match value.as_str() {
                    "f" => NodeKind::File,
                    "d" => NodeKind::Directory,
                    _ => return Err(argument_error("find", "find -type requires `f` or `d`")),
                });
            } else if options && argument.starts_with('-') {
                return Err(unknown_option("find", argument));
            } else if path.is_some() {
                return Err(argument_error(
                    "find",
                    "find accepts at most one workspace path",
                ));
            } else {
                path = Some(WorkspacePath::new(argument)?);
            }
            index += 1;
        }
        Ok(Self {
            path: path.unwrap_or_else(WorkspacePath::root),
            name,
            kind,
        })
    }
}

fn optional_path(command: &'static str, args: &[String]) -> Result<WorkspacePath, FsError> {
    if args.is_empty() {
        Ok(WorkspacePath::root())
    } else {
        one_path(command, args)
    }
}

fn render_paths(entries: Vec<NodeEntry>, limit: u64) -> Result<CommandOutput, FsError> {
    let mut output = BoundedOutput::new(limit);
    for entry in entries {
        output.push_fmt(format_args!("{}\n", entry.path))?;
    }
    Ok(CommandOutput::success(output.finish()))
}

const fn kind_letter(kind: NodeKind) -> char {
    match kind {
        NodeKind::File => 'f',
        NodeKind::Directory => 'd',
    }
}
