//! CLI parser, migration, diagnostics, and demo acceptance tests.

use std::{process::Stdio, time::Duration};

use clap::{CommandFactory as _, Parser as _};
use holtfs::{ErrorCode, FsError};
use holtfs_cli::{Cli, CommandResult, execute};
use tokio::{io::AsyncWriteExt as _, process::Command};
use uuid::Uuid;

fn rendered(result: &CommandResult, json: bool) -> String {
    String::from_utf8(result.render(json).to_vec()).expect("report output is UTF-8")
}

async fn provisioned_database() -> (tempfile::NamedTempFile, String) {
    let database = tempfile::NamedTempFile::new().expect("temporary SQLite database");
    let url = format!("sqlite://{}", database.path().display());
    let migrate = Cli::try_parse_from(["holtfs", "migrate", "up", "--database-url", &url])
        .expect("parse fixture migration");
    let result = execute(&migrate).await.expect("migrate fixture database");
    assert_eq!(result.exit_code(), 0);
    (database, url)
}

async fn interactive_output(url: &str, workspace: &str, input: &[u8]) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_holtfs"))
        .args(["sh", "--workspace", workspace, "--database-url", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn interactive shell");
    let mut stdin = child.stdin.take().expect("piped child stdin");
    stdin.write_all(input).await.expect("write shell input");
    drop(stdin);
    tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("interactive shell did not exit")
        .expect("wait for interactive shell")
}

#[test]
fn help_surface_snapshot() {
    let mut command = Cli::command();
    let help = command.render_long_help().to_string();
    for expected in [
        "HoltFS workspace operations, provisioning, and diagnostics",
        "Usage: holtfs [OPTIONS] <COMMAND>",
        "migrate  Apply or inspect schema migrations",
        "doctor   Check database, schema, storage, presign, permissions, and orphan visibility",
        "demo     Run a zero-dependency in-process semantic demonstration",
        "sh       Execute a restricted workspace shell command or start an interactive session",
        "--database-url <URL>",
        "--max-source-bytes <MAX_SOURCE_BYTES>",
        "--max-pipe-stages <MAX_PIPE_STAGES>",
        "--max-command-count <MAX_COMMAND_COUNT>",
        "--json",
    ] {
        assert!(help.contains(expected), "help snapshot lost {expected:?}");
    }
    assert!(!help.contains("placeholder"));

    let shell_help = command
        .find_subcommand_mut("sh")
        .expect("shell subcommand")
        .render_long_help()
        .to_string();
    for expected in [
        "--workspace <WORKSPACE>",
        "-c, --command <SOURCE>",
        "--max-output-bytes <MAX_OUTPUT_BYTES>",
    ] {
        assert!(
            shell_help.contains(expected),
            "shell help snapshot lost {expected:?}"
        );
    }
}

#[tokio::test]
async fn dry_run_is_connection_free_and_does_not_render_database_url() {
    let cli = Cli::try_parse_from([
        "holtfs",
        "migrate",
        "up",
        "--dry-run",
        "--database-url",
        "postgres://user:secret@127.0.0.1:1/unreachable",
        "--database-schema",
        "alternate",
        "--json",
    ])
    .expect("parse dry-run command");
    let result = tokio::time::timeout(Duration::from_secs(1), execute(&cli))
        .await
        .expect("dry run must not wait for a connection")
        .expect("dry run plan");
    let output = rendered(&result, true);
    assert_eq!(result.exit_code(), 0);
    assert!(output.contains("\"dry_run\":true"));
    assert!(output.contains("alternate.schema_migrations"));
    for secret in ["user:secret", "127.0.0.1", "unreachable"] {
        assert!(!output.contains(secret), "dry-run output leaked {secret:?}");
    }
}

#[tokio::test]
async fn sqlite_migrate_status_and_doctor_pass() {
    let database = tempfile::NamedTempFile::new().expect("temporary SQLite database");
    let url = format!("sqlite://{}", database.path().display());
    let up = Cli::try_parse_from(["holtfs", "migrate", "up", "--database-url", &url, "--json"])
        .expect("parse migration");
    let result = execute(&up).await.expect("migrate SQLite");
    assert_eq!(result.exit_code(), 0);
    assert!(rendered(&result, true).contains(&format!(
        "\"current_version\":{}",
        holtfs_schema::SCHEMA_VERSION
    )));

    let status = Cli::try_parse_from([
        "holtfs",
        "migrate",
        "status",
        "--database-url",
        &url,
        "--json",
    ])
    .expect("parse status");
    let result = execute(&status).await.expect("status SQLite");
    assert!(rendered(&result, true).contains("\"pending\":[]"));

    let doctor = Cli::try_parse_from(["holtfs", "doctor", "--database-url", &url, "--json"])
        .expect("parse doctor");
    let result = execute(&doctor).await.expect("doctor SQLite");
    assert_eq!(result.exit_code(), 0, "{}", rendered(&result, false));
    assert!(rendered(&result, true).contains("\"healthy\":true"));
}

#[tokio::test]
async fn demo_is_repeatable_and_zero_dependency() {
    let cli = Cli::try_parse_from(["holtfs", "demo", "--json"]).expect("parse demo");
    let first_result = execute(&cli).await.expect("first demo");
    let second_result = execute(&cli).await.expect("second demo");
    let first = rendered(&first_result, true);
    let second = rendered(&second_result, true);
    assert_eq!(first, second);
    assert!(first.contains("\"steps_completed\":11"));
    assert!(first.contains("\"undo_restored\":true"));
    assert!(first.contains("\"shell_stdout\":\"shell-ready\\n\""));
}

#[tokio::test]
async fn shell_command_preserves_stdout_status_and_structured_stderr() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4().to_string();
    let success = Command::new(env!("CARGO_BIN_EXE_holtfs"))
        .args([
            "sh",
            "--workspace",
            &workspace,
            "-c",
            "mkdir -- /cli; echo hello > /cli/a.txt; cat -- /cli/a.txt | grep hello",
            "--database-url",
            &url,
        ])
        .output()
        .await
        .expect("execute shell command");
    assert!(success.status.success());
    assert_eq!(success.stdout, b"hello\n");
    assert!(success.stderr.is_empty());

    let failure = Command::new(env!("CARGO_BIN_EXE_holtfs"))
        .args([
            "sh",
            "--workspace",
            &workspace,
            "-c",
            "cat -- /missing",
            "--database-url",
            &url,
        ])
        .output()
        .await
        .expect("execute failing shell command");
    assert_eq!(failure.status.code(), Some(1));
    assert!(failure.stdout.is_empty());
    let stderr = String::from_utf8(failure.stderr).expect("shell stderr is UTF-8");
    assert_eq!(stderr.lines().count(), 1);
    let error = FsError::from_json_line(stderr.trim_end()).expect("structured shell error");
    assert_eq!(error.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn interactive_shell_handles_quit_and_eof_over_bounded_channels() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4().to_string();

    let quit = interactive_output(&url, &workspace, b"echo interactive\nquit\n").await;
    assert!(quit.status.success());
    assert!(String::from_utf8_lossy(&quit.stdout).contains("interactive\n"));

    let eof = interactive_output(&url, &workspace, b"echo eof\n").await;
    assert!(eof.status.success());
    assert!(String::from_utf8_lossy(&eof.stdout).contains("eof\n"));
}
