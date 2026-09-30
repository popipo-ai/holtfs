//! Restricted-shell smoke contracts for the adapter matrix.

use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use bytes::Bytes;
use holtfs::{Shell, ShellExecution};
use holtfs_core::{
    Actor, DbAdapter, ErrorCode, FsError, Limits, RuntimeOptions, StorageAdapter, WorkspaceFs,
};
use uuid::Uuid;

use crate::support::*;

pub(crate) fn shell_error(execution: &ShellExecution, label: &str) -> Result<FsError> {
    FsError::from_json_line(&execution.stderr)
        .with_context(|| format!("{label}: shell stderr was not one structured JSON error"))
}

pub(crate) async fn shell_success(shell: &Shell, source: &str, label: &str) -> Result<Bytes> {
    let execution = shell.exec(source).await;
    ensure!(
        execution.status == 0 && execution.stderr.is_empty(),
        "{label}: shell source {source:?} failed with status {}: {}",
        execution.status,
        execution.stderr
    );
    Ok(execution.stdout)
}

pub(crate) async fn shell_read_contract(
    shell: &Shell,
    fs: &WorkspaceFs,
    label: &str,
) -> Result<Option<Uuid>> {
    shell_success(shell, "mkdir -p -- /shell/sub", label).await?;
    shell_success(shell, "echo alpha > /shell/a.txt", label).await?;
    let stat = fs.stat(&path("/shell/a.txt")?).await?;
    let initial_revision = match fs.capabilities().revision_chain {
        holtfs_core::RevisionChain::Full => {
            Some(stat.current_revision_id.context("shell initial revision")?)
        }
        // current_only：stat 不携带 revision 身份（schema/0005 §3.1）。
        holtfs_core::RevisionChain::CurrentOnly => {
            ensure!(
                stat.current_revision_id.is_none(),
                "{label}: current_only shell stat carried a revision id"
            );
            None
        }
    };
    shell_success(shell, "echo beta >> /shell/a.txt", label).await?;
    ensure!(
        shell_success(shell, "cat -- /shell/a.txt", label).await? == "alpha\nbeta\n",
        "{label}: shell cat/append mismatch"
    );
    ensure!(
        shell_success(shell, "head -n 1 -- /shell/a.txt", label).await? == "alpha\n",
        "{label}: shell head mismatch"
    );
    ensure!(
        shell_success(shell, "tail -n 1 -- /shell/a.txt", label).await? == "beta\n",
        "{label}: shell tail mismatch"
    );
    ensure!(
        shell_success(shell, "wc -l -- /shell/a.txt", label).await? == "2 /shell/a.txt\n",
        "{label}: shell wc mismatch"
    );
    ensure!(
        shell_success(shell, "grep -rni BETA /shell", label).await? == "/shell/a.txt:2:beta\n",
        "{label}: shell grep mismatch"
    );
    ensure!(
        shell_success(shell, "find /shell -name '*.txt' -type f", label).await? == "/shell/a.txt\n",
        "{label}: shell find mismatch"
    );
    ensure!(
        String::from_utf8_lossy(&shell_success(shell, "ls -lR -- /shell", label).await?)
            .contains("/shell/a.txt"),
        "{label}: shell recursive list mismatch"
    );
    ensure!(
        String::from_utf8_lossy(&shell_success(shell, "tree -- /shell", label).await?)
            .contains("sub/"),
        "{label}: shell tree mismatch"
    );
    ensure!(
        String::from_utf8_lossy(&shell_success(shell, "stat -- /shell/a.txt", label).await?)
            .contains("type=file"),
        "{label}: shell stat mismatch"
    );
    Ok(initial_revision)
}

pub(crate) async fn shell_write_history_contract(
    shell: &Shell,
    initial_revision: Option<Uuid>,
    label: &str,
) -> Result<()> {
    shell_success(shell, "cp -- /shell/a.txt /shell/copy.txt", label).await?;
    shell_success(shell, "mv -- /shell/copy.txt /shell/moved.txt", label).await?;
    shell_success(shell, "rm -- /shell/moved.txt", label).await?;
    shell_success(shell, "restore -- /shell/moved.txt", label).await?;
    ensure!(
        shell_success(shell, "cat -- /shell/moved.txt", label).await? == "alpha\nbeta\n",
        "{label}: shell copy/move/restore mismatch"
    );
    let Some(initial_revision) = initial_revision else {
        // current_only：undo 返回结构化 unsupported（L1 能力门禁直通 shell）；
        // log 正常（审计面不降级，0019 §4）。
        let undo = shell
            .exec(&format!("undo -- /shell/a.txt {}", Uuid::new_v4()))
            .await;
        ensure!(
            shell_error(&undo, label)?.code == ErrorCode::Unsupported,
            "{label}: shell undo did not return unsupported on current_only"
        );
        shell_success(shell, "log --last 20 -- /shell/a.txt", label).await?;
        return Ok(());
    };
    shell_success(
        shell,
        &format!("undo -- /shell/a.txt {initial_revision}"),
        label,
    )
    .await?;
    ensure!(
        shell_success(shell, "cat -- /shell/a.txt", label).await? == "alpha\n",
        "{label}: shell undo mismatch"
    );
    ensure!(
        String::from_utf8_lossy(
            &shell_success(shell, "log --last 20 -- /shell/a.txt", label).await?
        )
        .contains("\tundo\t"),
        "{label}: shell log mismatch"
    );
    Ok(())
}

pub(crate) async fn shell_capability_and_control_contract(
    shell: &Shell,
    storage: &dyn StorageAdapter,
    label: &str,
) -> Result<()> {
    shell_success(
        shell,
        "echo 0123456789012345678901234567890123456789 > /shell/external.txt",
        label,
    )
    .await?;
    let url = shell.exec("url --ttl 60 -- /shell/external.txt").await;
    if storage.capabilities().presign_get {
        ensure!(
            url.status == 0 && url.stdout.starts_with(b"http"),
            "{label}: shell url did not return a presigned URL"
        );
    } else {
        ensure!(
            shell_error(&url, label)?.code == ErrorCode::Unsupported,
            "{label}: shell url returned the wrong unsupported error"
        );
    }
    let no_match = shell
        .exec("echo value | grep absent || echo recovered")
        .await;
    ensure!(
        no_match.status == 0 && no_match.stdout == "recovered\n",
        "{label}: shell pipeline/OR semantics mismatch"
    );
    let unknown = shell.exec("unknown-command").await;
    ensure!(
        shell_error(&unknown, label)?.code == ErrorCode::Unsupported,
        "{label}: unknown shell command returned the wrong error"
    );
    Ok(())
}

pub(crate) async fn shell_contract(
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<()> {
    let fs = WorkspaceFs::new(
        db.clone(),
        storage.clone(),
        Uuid::new_v4(),
        Actor::agent("matrix-shell", label)?,
        RuntimeOptions::new(32, Limits::default())?,
        capabilities_for(&*db, &*storage),
    )?;
    let shell = Shell::new(fs.clone());
    ensure!(shell.commands().len() == 18, "{label}: incomplete registry");
    let initial_revision = shell_read_contract(&shell, &fs, label).await?;
    shell_write_history_contract(&shell, initial_revision, label).await?;
    shell_capability_and_control_contract(&shell, &*storage, label).await
}
