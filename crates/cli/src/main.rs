//! HoltFS provisioning and diagnostics binary.

#![forbid(unsafe_code)]

use std::{
    io::{self, Write as _},
    process::ExitCode,
};

use clap::Parser as _;
use tokio::io::AsyncWriteExt as _;

#[tokio::main]
async fn main() -> ExitCode {
    let json_requested = std::env::args_os().any(|argument| argument == "--json");
    let cli = match holtfs_cli::Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => return render_parse_error(&error, json_requested),
    };
    match holtfs_cli::execute(&cli).await {
        Ok(result) => match write_result(&result, cli.json).await {
            Ok(()) => ExitCode::from(result.exit_code()),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        },
        Err(error) => {
            let error = holtfs_cli::public_error(&error);
            if cli.json {
                write_stderr(&error.to_json_line());
            } else {
                write_stderr(&format!("error [{}]: {}", error.code, error.message));
                if let Some(hint) = &error.hint {
                    write_stderr(&format!("hint: {hint}"));
                }
            }
            ExitCode::from(holtfs_cli::error_exit_code(&error))
        }
    }
}

fn render_parse_error(error: &clap::Error, json_requested: bool) -> ExitCode {
    if error.use_stderr() && json_requested {
        let public = holtfs_cli::public_error(
            &holtfs::FsError::new(
                holtfs::ErrorCode::InvalidInput,
                "invalid command-line arguments",
            )
            .with_hint("run `holtfs --help` to inspect the supported command surface"),
        );
        write_stderr(&public.to_json_line());
    } else {
        let _ = error.print();
    }
    ExitCode::from(u8::try_from(error.exit_code()).unwrap_or(2))
}

async fn write_result(result: &holtfs_cli::CommandResult, json: bool) -> io::Result<()> {
    let rendered = result.render(json);
    if !rendered.is_empty() || result.append_stdout_newline() {
        let mut stdout = tokio::io::stdout();
        stdout.write_all(&rendered).await?;
        if result.append_stdout_newline() {
            stdout.write_all(b"\n").await?;
        }
        stdout.flush().await?;
    }
    if !result.stderr().is_empty() {
        let mut stderr = tokio::io::stderr();
        stderr.write_all(result.stderr().as_bytes()).await?;
        if !result.stderr().ends_with('\n') {
            stderr.write_all(b"\n").await?;
        }
        stderr.flush().await?;
    }
    Ok(())
}

fn write_stderr(line: &str) {
    let _ = writeln!(io::stderr().lock(), "{line}");
}
