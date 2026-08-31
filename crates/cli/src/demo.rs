//! Zero-dependency end-to-end demonstration.

use bytes::Bytes;
use holtfs::{
    Actor, DbConfig, ErrorCode, FsConfig, FsError, Shell, StorageBackend, StorageConfig,
    WorkspacePath, WriteOpts, open_with_migration,
};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::CommandResult;

/// Stable summary of the demo workflow.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct DemoReport {
    /// Number of completed semantic operations in the documented chain.
    pub steps_completed: u32,
    /// Path after the move and restore operations.
    pub final_path: &'static str,
    /// Number of grep hits observed before the move.
    pub grep_hits: usize,
    /// SHA-256 of the bytes observed after undo.
    pub final_content_sha256: String,
    /// Whether undo restored the initial revision bytes.
    pub undo_restored: bool,
    /// Stable stdout produced by the restricted shell pipeline.
    pub shell_stdout: String,
}

/// Run the fully in-process demonstration.
pub async fn run() -> Result<CommandResult, FsError> {
    let database_url = format!(
        "sqlite:file:holtfs_demo_{}?mode=memory&cache=shared",
        Uuid::new_v4()
    );
    let config = FsConfig::builder()
        .db(DbConfig::builder().url(database_url).build())
        .storage(
            StorageConfig::builder()
                .backend(StorageBackend::Memory)
                .build(),
        )
        .build();
    let filesystem = open_with_migration(config, Uuid::new_v4(), Actor::system()).await?;

    let directory = WorkspacePath::new("/demo")?;
    let original_path = WorkspacePath::new("/demo/hello.txt")?;
    let final_path = WorkspacePath::new("/demo/moved.txt")?;
    filesystem.mkdir(&directory, false).await?;
    let original = Bytes::from_static(b"hello from holtfs\nsearchable line\n");
    let node = filesystem
        .write(
            &original_path,
            original.clone(),
            WriteOpts::new().with_mime_type("text/plain"),
        )
        .await?;
    let initial_revision = node.current_revision_id.ok_or_else(|| {
        FsError::new(
            holtfs::ErrorCode::Internal,
            "demo write returned a file without a revision",
        )
    })?;
    let read = filesystem.read(&original_path).await?;
    let hits = filesystem.grep(&directory, "searchable", false).await?;
    filesystem.r#move(&original_path, &final_path).await?;
    filesystem.remove(&final_path, false).await?;
    filesystem.restore(&final_path).await?;
    filesystem.undo(&final_path, initial_revision).await?;
    let final_content = filesystem.read(&final_path).await?;
    let shell_execution = Shell::new(filesystem)
        .map_err(FsError::from)?
        .exec("echo shell-ready > /demo/shell.txt; cat -- /demo/shell.txt | grep ready")
        .await;
    if shell_execution.status != 0 {
        let error = FsError::from_json_line(&shell_execution.stderr).map_err(|_| {
            FsError::new(
                ErrorCode::Internal,
                "demo shell returned an invalid structured error",
            )
        })?;
        return Err(error);
    }
    let shell_stdout = String::from_utf8(shell_execution.stdout.to_vec()).map_err(|_| {
        FsError::new(
            ErrorCode::Internal,
            "demo shell returned non-UTF-8 output for its fixed text pipeline",
        )
    })?;

    let report = DemoReport {
        steps_completed: 11,
        final_path: "/demo/moved.txt",
        grep_hits: hits.len(),
        final_content_sha256: sha256(&final_content.data),
        undo_restored: read.data == original && final_content.data == original,
        shell_stdout,
    };
    let human = format!(
        "demo completed: {} steps\nfinal path: {}\ngrep hits: {}\nundo restored: {}\nshell \
         stdout: {:?}\ncontent sha256: {}",
        report.steps_completed,
        report.final_path,
        report.grep_hits,
        report.undo_restored,
        report.shell_stdout,
        report.final_content_sha256
    );
    Ok(CommandResult::success(human, json!(report)))
}

fn sha256(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .fold(String::new(), |mut output, byte| {
            use std::fmt::Write as _;
            let _ = write!(output, "{byte:02x}");
            output
        })
}
