//! Content reading, filtering, counting, and URL commands.

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use holtfs_core::{ErrorCode, FsError, GrepHit, NodeKind, WorkspacePath};

use super::{
    SUCCESS,
    args::{argument_error, parse_u64, paths, unknown_option},
};
use crate::{
    CommandCategory, CommandSpec, ExampleSpec, ExitStatusSpec, MutationSpec, OptionSpec,
    OutputKind, StdinBehavior,
    output::BoundedOutput,
    registry::{CommandContext, CommandHandler, CommandOutput},
};

const CAT_SPEC: CommandSpec = CommandSpec {
    name: "cat",
    usage: "cat [--] [path...]",
    summary: "concatenate file bytes or pipeline input",
    category: CommandCategory::Read,
    stdin: StdinBehavior::FallbackWhenPathAbsent,
    stdout: OutputKind::Bytes,
    mutation: MutationSpec::NEVER,
    options: &[],
    statuses: &[SUCCESS],
    runtime_requirements: &[],
    examples: &[ExampleSpec {
        source: "cat -- /notes/a.md",
        description: "read one workspace file as raw bytes",
    }],
};

const HEAD_SPEC: CommandSpec = CommandSpec {
    name: "head",
    usage: "head [-n N] [--] [path]",
    summary: "return the first lines of a file or pipeline input",
    category: CommandCategory::Read,
    stdin: StdinBehavior::FallbackWhenPathAbsent,
    stdout: OutputKind::Bytes,
    mutation: MutationSpec::NEVER,
    options: &[OptionSpec {
        forms: &["-n"],
        value_name: Some("N"),
        description: "positive number of lines; defaults to 10",
    }],
    statuses: &[SUCCESS],
    runtime_requirements: &[],
    examples: &[ExampleSpec {
        source: "head -n 5 -- /notes/a.md",
        description: "read the first five lines",
    }],
};

const TAIL_SPEC: CommandSpec = CommandSpec {
    name: "tail",
    usage: "tail [-n N] [--] [path]",
    summary: "return the last lines of a file or pipeline input",
    category: CommandCategory::Read,
    stdin: StdinBehavior::FallbackWhenPathAbsent,
    stdout: OutputKind::Bytes,
    mutation: MutationSpec::NEVER,
    options: &[OptionSpec {
        forms: &["-n"],
        value_name: Some("N"),
        description: "positive number of lines; defaults to 10",
    }],
    statuses: &[SUCCESS],
    runtime_requirements: &[],
    examples: &[ExampleSpec {
        source: "tail -n 5 -- /notes/a.md",
        description: "read the last five lines",
    }],
};

const WC_SPEC: CommandSpec = CommandSpec {
    name: "wc",
    usage: "wc [-c|-l|-w] [--] [path]",
    summary: "count bytes, lines, or ASCII-delimited words",
    category: CommandCategory::Read,
    stdin: StdinBehavior::FallbackWhenPathAbsent,
    stdout: OutputKind::Utf8Text,
    mutation: MutationSpec::NEVER,
    options: &[
        OptionSpec {
            forms: &["-c"],
            value_name: None,
            description: "print byte count",
        },
        OptionSpec {
            forms: &["-l"],
            value_name: None,
            description: "print newline count",
        },
        OptionSpec {
            forms: &["-w"],
            value_name: None,
            description: "print ASCII-delimited word count",
        },
    ],
    statuses: &[SUCCESS],
    runtime_requirements: &[],
    examples: &[ExampleSpec {
        source: "wc -l -- /notes/a.md",
        description: "count lines in one file",
    }],
};

const URL_SPEC: CommandSpec = CommandSpec {
    name: "url",
    usage: "url [--ttl SEC] -- path",
    summary: "create a presigned download URL for externally stored content",
    category: CommandCategory::Read,
    stdin: StdinBehavior::Ignored,
    stdout: OutputKind::Utf8Text,
    mutation: MutationSpec::NEVER,
    options: &[OptionSpec {
        forms: &["--ttl"],
        value_name: Some("SEC"),
        description: "positive URL lifetime in seconds; defaults to 300",
    }],
    statuses: &[SUCCESS],
    runtime_requirements: &["storage.presign_get"],
    examples: &[ExampleSpec {
        source: "url --ttl 60 -- /assets/report.pdf",
        description: "create a one-minute download URL",
    }],
};

const GREP_SPEC: CommandSpec = CommandSpec {
    name: "grep",
    usage: "grep [-rni] [--] pattern [path]",
    summary: "find a non-empty literal byte substring in content",
    category: CommandCategory::Search,
    stdin: StdinBehavior::FallbackWhenPathAbsent,
    stdout: OutputKind::Utf8Text,
    mutation: MutationSpec::NEVER,
    options: &[
        OptionSpec {
            forms: &["-r"],
            value_name: None,
            description: "accepted for Unix compatibility; workspace search is recursive",
        },
        OptionSpec {
            forms: &["-n"],
            value_name: None,
            description: "include one-based line numbers",
        },
        OptionSpec {
            forms: &["-i"],
            value_name: None,
            description: "compare ASCII letters without case",
        },
    ],
    statuses: &[
        SUCCESS,
        ExitStatusSpec {
            status: 1,
            meaning: "no match; stderr remains empty",
        },
    ],
    runtime_requirements: &[],
    examples: &[ExampleSpec {
        source: "grep -rn -- draft /notes",
        description: "recursively find draft with line numbers",
    }],
};

#[derive(Clone, Copy, Debug)]
pub(super) struct Cat;

#[async_trait]
impl CommandHandler for Cat {
    fn spec(&self) -> &'static CommandSpec {
        &CAT_SPEC
    }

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
    fn spec(&self) -> &'static CommandSpec {
        &HEAD_SPEC
    }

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
    fn spec(&self) -> &'static CommandSpec {
        &TAIL_SPEC
    }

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
                // INV-3：`-n 0` 的空输出与「文件本身为空」不可区分，与
                // `log --last 0` / `url --ttl 0` 的既有处置对齐，一律拒绝。
                if count == 0 {
                    return Err(FsError::new(
                        ErrorCode::InvalidInput,
                        format!("{command} -n must be non-zero"),
                    )
                    .with_hint("pass a positive line count, or use `wc -l` to check emptiness")
                    .with_constraint("line_count"));
                }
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
    fn spec(&self) -> &'static CommandSpec {
        &WC_SPEC
    }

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
    fn spec(&self) -> &'static CommandSpec {
        &URL_SPEC
    }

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
    fn spec(&self) -> &'static CommandSpec {
        &GREP_SPEC
    }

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
        // 输出是否带路径前缀由「结果可能来自多个文件」决定，而非由 flag 决定
        // （与 GNU grep 的多文件参数行为一致）。根目录无节点行，直接判定为目录。
        let multi_file =
            path.is_root() || context.fs.stat(&path).await?.node.kind == NodeKind::Directory;
        let mut hits = context
            .fs
            .grep(&path, &options.pattern, options.ignore_case)
            .await?;
        hits.sort_by(|left, right| {
            left.path
                .cmp(&right.path)
                .then(left.line_number.cmp(&right.line_number))
        });
        render_grep_hits(hits, &options, multi_file, context.output_limit)
    }
}

#[derive(Debug)]
struct GrepOptions {
    pattern: String,
    path: Option<WorkspacePath>,
    numbers: bool,
    ignore_case: bool,
}

impl GrepOptions {
    fn parse(args: &[String]) -> Result<Self, FsError> {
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
                        // 检索恒按子树进行（core 的 grep port 以子树为单位），
                        // `-r` 接受但无语义作用，仅为 GNU 调用习惯兼容。
                        'r' => {}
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
        // INV-3：空 pattern 匹配一切，是「这个 pattern 匹配了全部内容」这一假结论
        // 的成因。core 侧另有兜底校验，此处早失败以省去 DB 往返。
        if pattern.is_empty() {
            return Err(
                FsError::new(ErrorCode::InvalidInput, "grep pattern must not be empty")
                    .with_hint("pass a non-empty substring to search for")
                    .with_constraint("grep_pattern"),
            );
        }
        Ok(Self {
            pattern,
            path,
            numbers,
            ignore_case,
        })
    }
}

fn render_grep_hits(
    hits: Vec<GrepHit>,
    options: &GrepOptions,
    multi_file: bool,
    limit: u64,
) -> Result<CommandOutput, FsError> {
    if hits.is_empty() {
        return Ok(CommandOutput::new(1, Bytes::new()));
    }
    let mut output = BoundedOutput::new(limit);
    for hit in hits {
        match (multi_file, options.numbers) {
            (true, true) => output.push_fmt(format_args!(
                "{}:{}:{}\n",
                hit.path, hit.line_number, hit.line
            ))?,
            (true, false) => output.push_fmt(format_args!("{}:{}\n", hit.path, hit.line))?,
            (false, true) => {
                output.push_fmt(format_args!("{}:{}\n", hit.line_number, hit.line))?;
            }
            (false, false) => output.push_fmt(format_args!("{}\n", hit.line))?,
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
            // INV-2：超限即结构化失败，绝不交出截断结果——否则 agent 会把
            // 「前 N 条」当成「全部」。
            if hits > hit_limit {
                return Err(FsError::new(
                    ErrorCode::QuotaExceeded,
                    format!("grep matched more than {hit_limit} matches"),
                )
                .with_hint("narrow the search: pass a longer pattern")
                .with_constraint("max_grep_results"));
            }
            if options.numbers {
                let line_number = u64::try_from(index)
                    .ok()
                    .and_then(|value| value.checked_add(1))
                    .ok_or_else(|| argument_error("grep", "grep line number overflows"))?;
                output.push_fmt(format_args!("{line_number}:"))?;
            }
            output.push(line)?;
            output.push_str("\n")?;
        }
    }
    Ok(CommandOutput::new(u8::from(hits == 0), output.finish()))
}

fn bytes_contain(haystack: &[u8], needle: &[u8], ignore_case: bool) -> bool {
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
