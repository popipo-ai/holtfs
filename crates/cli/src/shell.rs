//! Restricted shell CLI wiring and the bounded-channel interactive terminal loop.

use std::io::{self, Write as _};

use holtfs::{Actor, ErrorCode, FsConfig, FsError, Shell, ShellExecution, open};
use rustyline::{
    CompletionType, Config, Context, Editor, Helper,
    completion::{Completer, Pair},
    error::ReadlineError,
    highlight::Highlighter,
    hint::Hinter,
    history::DefaultHistory,
    validate::Validator,
};
use tokio::{sync::mpsc, task::JoinHandle};
use uuid::Uuid;

use crate::CommandResult;

const REPL_CHANNEL_CAPACITY: usize = 1;
const PROMPT: &str = "holtfs> ";

pub(crate) async fn run(
    config: FsConfig,
    workspace: Uuid,
    source: Option<&str>,
) -> Result<CommandResult, FsError> {
    let filesystem = open(config, workspace, Actor::user("holtfs-cli")?).await?;
    let shell = Shell::new(filesystem).map_err(FsError::from)?;
    if let Some(source) = source {
        return Ok(CommandResult::from_shell(shell.exec(source).await));
    }
    run_interactive(shell).await?;
    Ok(CommandResult::empty_raw())
}

async fn run_interactive(shell: Shell) -> Result<(), FsError> {
    let commands = shell.commands();
    let (request_tx, mut request_rx) = mpsc::channel(REPL_CHANNEL_CAPACITY);
    let (response_tx, response_rx) = mpsc::channel(REPL_CHANNEL_CAPACITY);
    let reader = tokio::task::spawn_blocking(move || {
        blocking_repl(CommandCompleter::new(commands), &request_tx, response_rx)
    });

    while let Some(source) = request_rx.recv().await {
        let execution = shell.exec(&source).await;
        if response_tx.send(execution).await.is_err() {
            break;
        }
    }
    drop(response_tx);
    finish_reader(reader).await
}

async fn finish_reader(reader: JoinHandle<Result<(), FsError>>) -> Result<(), FsError> {
    reader.await.map_err(|_| {
        FsError::new(
            ErrorCode::Internal,
            "interactive terminal reader terminated unexpectedly",
        )
    })?
}

fn blocking_repl(
    helper: CommandCompleter,
    request_tx: &mpsc::Sender<String>,
    mut response_rx: mpsc::Receiver<ShellExecution>,
) -> Result<(), FsError> {
    let config = Config::builder()
        .completion_type(CompletionType::List)
        .build();
    let mut editor = Editor::<CommandCompleter, DefaultHistory>::with_config(config)
        .map_err(|_| terminal_error("failed to initialize the interactive terminal"))?;
    editor.set_helper(Some(helper));

    loop {
        let source = match editor.readline(PROMPT) {
            Ok(source) => source,
            Err(ReadlineError::Eof) => break,
            Err(ReadlineError::Interrupted) => continue,
            Err(_) => {
                return Err(terminal_error(
                    "failed to read from the interactive terminal",
                ));
            }
        };
        if is_exit_command(&source) {
            break;
        }
        if source.trim().is_empty() {
            continue;
        }
        editor
            .add_history_entry(&source)
            .map_err(|_| terminal_error("failed to record interactive command history"))?;
        request_tx.blocking_send(source).map_err(|_| {
            terminal_error("interactive shell executor request channel closed unexpectedly")
        })?;
        let execution = response_rx.blocking_recv().ok_or_else(|| {
            terminal_error("interactive shell executor response channel closed unexpectedly")
        })?;
        write_execution(&execution)?;
    }
    Ok(())
}

fn write_execution(execution: &ShellExecution) -> Result<(), FsError> {
    if !execution.stdout.is_empty() {
        let mut stdout = io::stdout().lock();
        stdout
            .write_all(&execution.stdout)
            .and_then(|()| stdout.flush())
            .map_err(|_| terminal_error("failed to write interactive shell stdout"))?;
    }
    if !execution.stderr.is_empty() {
        let mut stderr = io::stderr().lock();
        stderr
            .write_all(execution.stderr.as_bytes())
            .and_then(|()| {
                if execution.stderr.ends_with('\n') {
                    Ok(())
                } else {
                    stderr.write_all(b"\n")
                }
            })
            .and_then(|()| stderr.flush())
            .map_err(|_| terminal_error("failed to write interactive shell stderr"))?;
    }
    Ok(())
}

fn terminal_error(message: &'static str) -> FsError {
    FsError::new(ErrorCode::Backend, message)
}

fn is_exit_command(source: &str) -> bool {
    matches!(source.trim(), "exit" | "quit")
}

#[derive(Clone, Debug)]
struct CommandCompleter {
    commands: Vec<&'static str>,
}

impl CommandCompleter {
    const fn new(commands: Vec<&'static str>) -> Self {
        Self { commands }
    }
}

impl Completer for CommandCompleter {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        position: usize,
        _context: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Self::Candidate>)> {
        let Some((start, fragment)) = command_fragment(line, position) else {
            return Ok((position, Vec::new()));
        };
        let candidates = self
            .commands
            .iter()
            .filter(|command| command.starts_with(fragment))
            .map(|command| Pair {
                display: (*command).to_string(),
                replacement: (*command).to_string(),
            })
            .collect();
        Ok((start, candidates))
    }
}

impl Hinter for CommandCompleter {
    type Hint = String;
}

impl Highlighter for CommandCompleter {}
impl Validator for CommandCompleter {}
impl Helper for CommandCompleter {}

fn command_fragment(line: &str, position: usize) -> Option<(usize, &str)> {
    let prefix = line.get(..position)?;
    let segment_start = prefix
        .char_indices()
        .rev()
        .find(|(_, character)| matches!(character, ';' | '|' | '&'))
        .map_or(0, |(index, character)| index + character.len_utf8());
    let segment = prefix.get(segment_start..)?;
    let fragment = segment.trim_start();
    if fragment.chars().any(char::is_whitespace) {
        return None;
    }
    let start = segment_start.checked_add(segment.len().checked_sub(fragment.len())?)?;
    Some((start, fragment))
}

#[cfg(test)]
mod tests {
    use rustyline::history::MemHistory;

    use super::*;

    #[test]
    fn completion_uses_only_registry_names_at_command_positions() {
        let helper = CommandCompleter::new(vec!["cat", "grep", "tree"]);
        let history = MemHistory::new();
        let context = Context::new(&history);
        let source = "cat -- /a | gr";
        let (start, candidates) = helper
            .complete(source, source.len(), &context)
            .expect("completion succeeds");
        assert_eq!(start, 12);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].replacement, "grep");

        let (_, argument_candidates) = helper
            .complete("cat /ho", 7, &context)
            .expect("argument completion succeeds");
        assert!(argument_candidates.is_empty());
    }

    #[test]
    fn repl_controls_are_exact_and_not_registered_commands() {
        assert!(is_exit_command(" exit "));
        assert!(is_exit_command("quit"));
        assert!(!is_exit_command("exit now"));
        assert!(
            !CommandCompleter::new(vec!["cat", "grep"])
                .commands
                .contains(&"exit")
        );
        assert_eq!(REPL_CHANNEL_CAPACITY, 1);
    }

    #[tokio::test]
    async fn blocking_reader_panics_become_structured_errors() {
        let reader = tokio::task::spawn_blocking(|| -> Result<(), FsError> {
            panic!("intentional reader panic")
        });
        let error = finish_reader(reader)
            .await
            .expect_err("reader panic must be handled");
        assert_eq!(error.code, ErrorCode::Internal);
        assert!(!error.to_json_line().contains("intentional reader panic"));
    }
}
