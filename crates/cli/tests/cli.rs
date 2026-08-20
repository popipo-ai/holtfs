//! CLI parser, migration, diagnostics, and demo acceptance tests.

use std::time::Duration;

use clap::{CommandFactory as _, Parser as _};
use holtfs_cli::{Cli, execute};

#[test]
fn help_surface_snapshot() {
    let help = Cli::command().render_long_help().to_string();
    for expected in [
        "HoltFS provisioning and diagnostics",
        "Usage: holtfs [OPTIONS] <COMMAND>",
        "migrate  Apply or inspect schema migrations",
        "doctor   Check database, schema, storage, presign, permissions, and orphan visibility",
        "demo     Run a zero-dependency in-process semantic demonstration",
        "--database-url <URL>",
        "--max-source-bytes <MAX_SOURCE_BYTES>",
        "--max-pipe-stages <MAX_PIPE_STAGES>",
        "--max-command-count <MAX_COMMAND_COUNT>",
        "--json",
    ] {
        assert!(help.contains(expected), "help snapshot lost {expected:?}");
    }
    assert!(!help.contains("placeholder"));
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
    let output = result.render(true);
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
    assert!(result.render(true).contains("\"current_version\":2"));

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
    assert!(result.render(true).contains("\"pending\":[]"));

    let doctor = Cli::try_parse_from(["holtfs", "doctor", "--database-url", &url, "--json"])
        .expect("parse doctor");
    let result = execute(&doctor).await.expect("doctor SQLite");
    assert_eq!(result.exit_code(), 0, "{}", result.render(false));
    assert!(result.render(true).contains("\"healthy\":true"));
}

#[tokio::test]
async fn demo_is_repeatable_and_zero_dependency() {
    let cli = Cli::try_parse_from(["holtfs", "demo", "--json"]).expect("parse demo");
    let first = execute(&cli).await.expect("first demo").render(true);
    let second = execute(&cli).await.expect("second demo").render(true);
    assert_eq!(first, second);
    assert!(first.contains("\"steps_completed\":8"));
    assert!(first.contains("\"undo_restored\":true"));
}
