//! Content reading, filtering, counting, and URL commands.

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use holtfs_core::{FsError, GrepHit, WorkspacePath};

use super::args::{argument_error, parse_u64, paths, unknown_option};
use crate::{
    output::BoundedOutput,
    registry::{CommandContext, CommandHandler, CommandOutput},
};

#[derive(Clone, Copy, Debug)]
pub(super) struct Cat;

#[async_trait]
impl CommandHandler for Cat {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let parsed = paths("cat", context.args)?;
        if let Some(stdin) = context.stdin {
            if !parsed.is_empty() {
                return Err(stdin_path_conflict("cat"));
            }
            return Ok(CommandOutput::success(stdin.clone()));
        }
        if parsed.is_empty() {
            return Err(argument_error(
                "cat",
                "cat requires at least one path when pipeline stdin is absent",
            ));
        }
        let mut output = BoundedOutput::new(context.output_limit);
        for path in parsed {
            let file = context.fs.read(&path).await?;
            output.push(&file.data)?;
        }
        Ok(CommandOutput::success(output.finish()))
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Head;

#[async_trait]
impl CommandHandler for Head {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let options = LineOptions::parse("head", context.args)?;
        let input = read_single_input(context, options.path.as_ref(), "head").await?;
        let mut output = BoundedOutput::new(context.output_limit);
        for (index, line) in input.split_inclusive(|byte| *byte == b'\n').enumerate() {
            if u64::try_from(index).map_or(true, |value| value >= options.count) {
                break;
            }
            output.push(line)?;
        }
        Ok(CommandOutput::success(output.finish()))
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Tail;

#[async_trait]
impl CommandHandler for Tail {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let options = LineOptions::parse("tail", context.args)?;
        let input = read_single_input(context, options.path.as_ref(), "tail").await?;
        let lines: Vec<&[u8]> = input.split_inclusive(|byte| *byte == b'\n').collect();
        let count = usize::try_from(options.count).unwrap_or(usize::MAX);
        let start = lines.len().saturating_sub(count);
        let mut output = BoundedOutput::new(context.output_limit);
        for line in lines.get(start..).unwrap_or_default() {
            output.push(line)?;
        }
        Ok(CommandOutput::success(output.finish()))
    }
}

#[derive(Debug)]
struct LineOptions {
    count: u64,
    path: Option<WorkspacePath>,
}

impl LineOptions {
    fn parse(command: &'static str, args: &[String]) -> Result<Self, FsError> {
        let mut count = 10;
        let mut path = None;
        let mut index = 0;
        let mut options = true;
        while index < args.len() {
            let argument = args.get(index).ok_or_else(|| {
                argument_error(
                    command,
                    format!("{command} argument index is out of bounds"),
                )
            })?;
            if options && argument == "--" {
                options = false;
            } else if options && argument == "-n" {
                index += 1;
                let value = args.get(index).ok_or_else(|| {
                    argument_error(command, format!("{command} -n requires a line count"))
                })?;
                count = parse_u64(command, "-n", value)?;
            } else if options && argument.starts_with('-') {
                return Err(unknown_option(command, argument));
            } else if path.is_some() {
                return Err(argument_error(
                    command,
                    format!("{command} accepts at most one workspace path"),
                ));
            } else {
                path = Some(WorkspacePath::new(argument)?);
            }
            index += 1;
        }
        Ok(Self { count, path })
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct WordCount;

#[async_trait]
impl CommandHandler for WordCount {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let options = WordCountOptions::parse(context.args)?;
        let input = read_single_input(context, options.path.as_ref(), "wc").await?;
        let bytes = u64::try_from(input.len()).unwrap_or(u64::MAX);
        let lines = input.iter().fold(0_u64, |count, byte| {
            count.saturating_add(u64::from(*byte == b'\n'))
        });
        let words = count_ascii_words(&input);
        let mut output = BoundedOutput::new(context.output_limit);
        match options.mode {
            CountMode::Bytes => output.push_fmt(format_args!("{bytes}"))?,
            CountMode::Lines => output.push_fmt(format_args!("{lines}"))?,
            CountMode::Words => output.push_fmt(format_args!("{words}"))?,
            CountMode::All => output.push_fmt(format_args!("{lines} {words} {bytes}"))?,
        }
        if let Some(path) = options.path {
            output.push_fmt(format_args!(" {path}"))?;
        }
        output.push_str("\n")?;
        Ok(CommandOutput::success(output.finish()))
    }
}

#[derive(Clone, Copy, Debug)]
enum CountMode {
    All,
    Bytes,
    Lines,
    Words,
}

#[derive(Debug)]
struct WordCountOptions {
    mode: CountMode,
    path: Option<WorkspacePath>,
}

impl WordCountOptions {
    fn parse(args: &[String]) -> Result<Self, FsError> {
        let mut selected = Vec::new();
        let mut path = None;
        let mut options = true;
        for argument in args {
            if options && argument == "--" {
                options = false;
            } else if options && argument.starts_with('-') {
                let flags = argument.strip_prefix('-').unwrap_or_default();
                if flags.is_empty() {
                    return Err(unknown_option("wc", argument));
                }
                for flag in flags.chars() {
                    selected.push(match flag {
                        'c' => CountMode::Bytes,
                        'l' => CountMode::Lines,
                        'w' => CountMode::Words,
                        _ => return Err(unknown_option("wc", argument)),
                    });
                }
            } else if path.is_some() {
                return Err(argument_error(
                    "wc",
                    "wc accepts at most one workspace path",
                ));
            } else {
                path = Some(WorkspacePath::new(argument)?);
            }
        }
        let mode = match selected.as_slice() {
            [] => CountMode::All,
            [mode] => *mode,
            _ => {
                return Err(argument_error(
                    "wc",
                    "wc accepts at most one of -c, -l, or -w",
                ));
            }
        };
        Ok(Self { mode, path })
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Url;

#[async_trait]
impl CommandHandler for Url {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let (ttl, path) = parse_url_args(context.args)?;
        let url = context.fs.read_url(&path, Duration::from_secs(ttl)).await?;
        let mut output = BoundedOutput::new(context.output_limit);
        output.push_fmt(format_args!("{url}\n"))?;
        Ok(CommandOutput::success(output.finish()))
    }
}

fn parse_url_args(args: &[String]) -> Result<(u64, WorkspacePath), FsError> {
    let mut ttl = 300;
    let mut path = None;
    let mut index = 0;
    let mut options = true;
    while index < args.len() {
        let argument = args
            .get(index)
            .ok_or_else(|| argument_error("url", "url argument index is out of bounds"))?;
        if options && argument == "--" {
            options = false;
        } else if options && argument == "--ttl" {
            index += 1;
            let value = args
                .get(index)
                .ok_or_else(|| argument_error("url", "url --ttl requires seconds"))?;
            ttl = parse_u64("url", "--ttl", value)?;
            if ttl == 0 {
                return Err(argument_error("url", "url --ttl must be non-zero"));
            }
        } else if options && argument.starts_with('-') {
            return Err(unknown_option("url", argument));
        } else if path.is_some() {
            return Err(argument_error(
                "url",
                "url requires exactly one workspace path",
            ));
        } else {
            path = Some(WorkspacePath::new(argument)?);
        }
        index += 1;
    }
    let path = path.ok_or_else(|| argument_error("url", "url requires one workspace path"))?;
    Ok((ttl, path))
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Grep;

#[async_trait]
impl CommandHandler for Grep {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let options = GrepOptions::parse(context.args)?;
        if let Some(stdin) = context.stdin {
            if options.path.is_some() {
                return Err(stdin_path_conflict("grep"));
            }
            return grep_stdin(
                stdin,
                &options,
                context.output_limit,
                context.fs.limits().max_grep_results,
            );
        }
        let path = options.path.clone().unwrap_or_else(WorkspacePath::root);
        let mut hits = context
            .fs
            .grep(&path, &options.pattern, options.ignore_case)
            .await?;
        hits.sort_by(|left, right| {
            left.path
                .cmp(&right.path)
                .then(left.line_number.cmp(&right.line_number))
        });
        render_grep_hits(hits, &options, context.output_limit)
    }
}

#[derive(Debug)]
struct GrepOptions {
    pattern: String,
    path: Option<WorkspacePath>,
    recursive: bool,
    numbers: bool,
    ignore_case: bool,
}

impl GrepOptions {
    fn parse(args: &[String]) -> Result<Self, FsError> {
        let mut recursive = false;
        let mut numbers = false;
        let mut ignore_case = false;
        let mut positionals = Vec::new();
        let mut options = true;
        for argument in args {
            if options && argument == "--" {
                options = false;
            } else if options && argument.starts_with('-') {
                let flags = argument.strip_prefix('-').unwrap_or_default();
                if flags.is_empty() {
                    return Err(unknown_option("grep", argument));
                }
                for flag in flags.chars() {
                    match flag {
                        'r' => recursive = true,
                        'n' => numbers = true,
                        'i' => ignore_case = true,
                        _ => return Err(unknown_option("grep", argument)),
                    }
                }
            } else {
                positionals.push(argument.as_str());
            }
        }
        let (pattern, path) = match positionals.as_slice() {
            [pattern] => ((*pattern).to_string(), None),
            [pattern, path] => ((*pattern).to_string(), Some(WorkspacePath::new(path)?)),
            _ => {
                return Err(argument_error(
                    "grep",
                    "grep requires a pattern and accepts at most one workspace path",
                ));
            }
        };
        Ok(Self {
            pattern,
            path,
            recursive,
            numbers,
            ignore_case,
        })
    }
}

fn render_grep_hits(
    hits: Vec<GrepHit>,
    options: &GrepOptions,
    limit: u64,
) -> Result<CommandOutput, FsError> {
    if hits.is_empty() {
        return Ok(CommandOutput::new(1, Bytes::new()));
    }
    let mut output = BoundedOutput::new(limit);
    for hit in hits {
        if options.numbers {
            output.push_fmt(format_args!(
                "{}:{}:{}\n",
                hit.path, hit.line_number, hit.line
            ))?;
        } else if options.recursive {
            output.push_fmt(format_args!("{}:{}\n", hit.path, hit.line))?;
        } else {
            output.push_fmt(format_args!("{}\n", hit.line))?;
        }
    }
    Ok(CommandOutput::success(output.finish()))
}

fn grep_stdin(
    input: &Bytes,
    options: &GrepOptions,
    limit: u64,
    hit_limit: u64,
) -> Result<CommandOutput, FsError> {
    let mut output = BoundedOutput::new(limit);
    let mut hits = 0_u64;
    for (index, raw_line) in input.split_inclusive(|byte| *byte == b'\n').enumerate() {
        let line = raw_line.strip_suffix(b"\n").unwrap_or(raw_line);
        if bytes_contain(line, options.pattern.as_bytes(), options.ignore_case) {
            hits = hits.saturating_add(1);
            if options.numbers {
                let line_number = u64::try_from(index)
                    .ok()
                    .and_then(|value| value.checked_add(1))
                    .ok_or_else(|| argument_error("grep", "grep line number overflows"))?;
                output.push_fmt(format_args!("{line_number}:"))?;
            }
            output.push(line)?;
            output.push_str("\n")?;
            if hits >= hit_limit {
                break;
            }
        }
    }
    Ok(CommandOutput::new(u8::from(hits == 0), output.finish()))
}

fn bytes_contain(haystack: &[u8], needle: &[u8], ignore_case: bool) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|window| {
        window.iter().zip(needle).all(|(left, right)| {
            if ignore_case {
                left.eq_ignore_ascii_case(right)
            } else {
                left == right
            }
        })
    })
}

async fn read_single_input(
    context: CommandContext<'_>,
    path: Option<&WorkspacePath>,
    command: &'static str,
) -> Result<Bytes, FsError> {
    if let Some(stdin) = context.stdin {
        if path.is_some() {
            return Err(stdin_path_conflict(command));
        }
        return Ok(stdin.clone());
    }
    let path = path.ok_or_else(|| {
        argument_error(
            command,
            format!("{command} requires a path when pipeline stdin is absent"),
        )
    })?;
    Ok(context.fs.read(path).await?.data)
}

fn count_ascii_words(input: &[u8]) -> u64 {
    let mut count = 0_u64;
    let mut inside = false;
    for byte in input {
        if byte.is_ascii_whitespace() {
            inside = false;
        } else if !inside {
            count = count.saturating_add(1);
            inside = true;
        }
    }
    count
}

fn stdin_path_conflict(command: &'static str) -> FsError {
    argument_error(
        command,
        format!("{command} cannot combine pipeline stdin with a path argument"),
    )
}
