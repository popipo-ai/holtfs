//! L1 P1 inline/version/external/search contracts and orchestrator.

use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, Result, bail, ensure};
use bytes::Bytes;
use holtfs_core::{
    Actor, DbAdapter, ErrorCode, Limits, RevisionChain, RuntimeOptions, StorageAdapter,
    WorkspaceFs, WriteOpts,
};
use uuid::Uuid;

use crate::{l1_limits::l1_limits_contract, l1_p2::l1_p2_contract, support::*};

pub(crate) async fn l1_inline_contract(fs: &WorkspaceFs, label: &str) -> Result<Option<Uuid>> {
    fs.mkdir(&path("/notes")?, false)
        .await
        .context("L1 mkdir")?;
    fs.write(
        &path("/notes/inline.md")?,
        Bytes::from_static(b"hello matrix"),
        WriteOpts::new().with_mime_type("text/markdown"),
    )
    .await
    .context("L1 inline write")?;
    let inline = fs
        .read(&path("/notes/inline.md")?)
        .await
        .context("L1 inline read")?;
    ensure!(inline.inline, "{label}: text should be inline");
    ensure!(
        &inline.data[..] == b"hello matrix",
        "{label}: inline mismatch"
    );
    let first_stat = fs
        .stat(&path("/notes/inline.md")?)
        .await
        .context("L1 stat inline file")?;
    ensure!(
        first_stat.size_bytes == 12,
        "{label}: inline stat size mismatch"
    );
    ensure!(
        first_stat.mime_type == "text/markdown",
        "{label}: inline stat MIME mismatch"
    );
    let first_revision = match fs.capabilities().revision_chain {
        RevisionChain::Full => Some(
            first_stat
                .current_revision_id
                .context("L1 stat omitted current revision")?,
        ),
        // schema/0005 §3.1：current_only 的公开 revision 字段恒为 null——不伪造版本身份。
        RevisionChain::CurrentOnly => {
            ensure!(
                first_stat.current_revision_id.is_none(),
                "{label}: current_only stat carried a revision id"
            );
            None
        }
    };

    let listed = fs.list(&path("/notes")?).await.context("L1 list")?;
    ensure!(
        listed
            .iter()
            .any(|entry| entry.path.as_str() == "/notes/inline.md"),
        "{label}: L1 list omitted inline file"
    );
    let found = fs.find(&path("/")?, "*.md").await.context("L1 find")?;
    ensure!(
        found
            .iter()
            .any(|entry| entry.path.as_str() == "/notes/inline.md"),
        "{label}: L1 find omitted inline file"
    );
    Ok(first_revision)
}

/// 版本契约按档位条件化（0022 Phase 5 / 0019 §7）：full 为 CAS + undo；current_only
/// 为无 base 覆写 + 显式 base/undo 的结构化 unsupported + 无 base edit——不整链跳过。
pub(crate) async fn l1_version_contract(
    fs: &WorkspaceFs,
    label: &str,
    first_revision: Option<Uuid>,
) -> Result<()> {
    let Some(first_revision) = first_revision else {
        // current_only：覆写不携带 CAS base（last writer wins，0019 §4.1）。
        let overwritten = fs
            .write(
                &path("/notes/inline.md")?,
                Bytes::from_static(b"changed matrix"),
                WriteOpts::new().with_mime_type("text/markdown"),
            )
            .await
            .context("L1 current_only overwrite")?;
        ensure!(
            overwritten.current_revision_id.is_none(),
            "{label}: current_only overwrite carried a revision id"
        );
        let changed = fs
            .read(&path("/notes/inline.md")?)
            .await
            .context("L1 read overwritten file")?;
        ensure!(
            &changed.data[..] == b"changed matrix",
            "{label}: current_only overwrite mismatch"
        );
        // 显式 base 在任何副作用前结构化 unsupported（R6）。
        let with_base = fs
            .write(
                &path("/notes/inline.md")?,
                Bytes::from_static(b"pinned"),
                WriteOpts::new().with_base_revision(Uuid::new_v4()),
            )
            .await;
        ensure!(
            with_base.is_err_and(|error| error.code == ErrorCode::Unsupported),
            "{label}: current_only accepted an explicit CAS base"
        );
        let undo = fs.undo(&path("/notes/inline.md")?, Uuid::new_v4()).await;
        ensure!(
            undo.is_err_and(|error| error.code == ErrorCode::Unsupported),
            "{label}: current_only undo did not return unsupported"
        );
        // 无 base edit 成功（读当前快照后整体覆写；R6 的 Workspace 编辑证据），
        // 并把内容写回 full 分支的同款落点，让下游审计断言两档同文。
        fs.edit(
            &path("/notes/inline.md")?,
            "changed",
            "hello",
            WriteOpts::new(),
        )
        .await
        .context("L1 current_only edit without base")?;
        let restored = fs
            .read(&path("/notes/inline.md")?)
            .await
            .context("L1 read edited file")?;
        ensure!(
            &restored.data[..] == b"hello matrix",
            "{label}: current_only edit mismatch"
        );
        return Ok(());
    };
    fs.write(
        &path("/notes/inline.md")?,
        Bytes::from_static(b"changed matrix"),
        WriteOpts::new()
            .with_mime_type("text/markdown")
            .with_base_revision(first_revision),
    )
    .await
    .context("L1 CAS overwrite")?;
    let changed = fs
        .read(&path("/notes/inline.md")?)
        .await
        .context("L1 read overwritten file")?;
    ensure!(
        &changed.data[..] == b"changed matrix",
        "{label}: overwrite mismatch"
    );
    fs.undo(&path("/notes/inline.md")?, first_revision)
        .await
        .context("L1 undo")?;
    let undone = fs
        .read(&path("/notes/inline.md")?)
        .await
        .context("L1 read undone file")?;
    ensure!(
        &undone.data[..] == b"hello matrix",
        "{label}: undo mismatch"
    );
    Ok(())
}

pub(crate) async fn l1_external_contract(
    fs: &WorkspaceFs,
    storage: &dyn StorageAdapter,
    label: &str,
) -> Result<()> {
    let external_data = Bytes::from(vec![0xA5; 128]);
    let opts = || {
        WriteOpts::new()
            .with_mime_type("application/octet-stream")
            .with_idempotency_key(format!("l1-external-{label}"))
    };
    let created = fs
        .write(&path("/notes/blob.bin")?, external_data.clone(), opts())
        .await
        .context("L1 external write")?;
    let replayed = fs
        .write(&path("/notes/blob.bin")?, external_data.clone(), opts())
        .await
        .context("L1 external write replay")?;
    ensure!(
        replayed.id == created.id && replayed.current_revision_id == created.current_revision_id,
        "{label}: L1 write replay changed its result"
    );
    ensure!(
        fs.log(Some(&path("/notes/blob.bin")?), 10)
            .await
            .context("L1 external write replay log")?
            .len()
            == 1,
        "{label}: L1 write replay appended another operation"
    );
    let external = fs
        .read(&path("/notes/blob.bin")?)
        .await
        .context("L1 external read")?;
    ensure!(!external.inline, "{label}: binary should be external");
    ensure!(external.data == external_data, "{label}: external mismatch");

    let read_url = fs
        .read_url(&path("/notes/blob.bin")?, Duration::from_mins(1))
        .await;
    if storage.capabilities().presign_get {
        let url = read_url.context("L1 presign GET")?;
        ensure!(url.starts_with("http"), "{label}: malformed L1 URL");
    } else {
        let Err(error) = read_url else {
            bail!("{label}: L1 read_url unexpectedly succeeded");
        };
        ensure!(
            error.code == ErrorCode::Unsupported,
            "{label}: L1 read_url returned {}",
            error.code
        );
    }
    Ok(())
}

pub(crate) async fn l1_search_move_and_audit_contract(fs: &WorkspaceFs, label: &str) -> Result<()> {
    let grep = fs
        .grep(&path("/notes")?, "MATRIX", true)
        .await
        .context("L1 grep")?;
    ensure!(grep.len() == 1, "{label}: L1 grep returned {}", grep.len());
    ensure!(
        grep.first()
            .is_some_and(|hit| hit.path.as_str() == "/notes/inline.md"),
        "{label}: L1 grep returned the wrong path"
    );
    fs.r#move(&path("/notes/inline.md")?, &path("/notes/renamed.md")?)
        .await
        .context("L1 move")?;
    fs.remove(&path("/notes/renamed.md")?, false)
        .await
        .context("L1 remove")?;
    fs.restore(&path("/notes/renamed.md")?)
        .await
        .context("L1 restore")?;
    let restored = fs
        .read(&path("/notes/renamed.md")?)
        .await
        .context("L1 read restored file")?;
    ensure!(
        &restored.data[..] == b"hello matrix",
        "{label}: restore mismatch"
    );
    let ops = fs
        .log(Some(&path("/notes/renamed.md")?), 50)
        .await
        .context("L1 operation log")?;
    ensure!(!ops.is_empty(), "{label}: L1 operation log is empty");
    let expected_actor = format!("agent:matrix-session/{label}");
    ensure!(
        ops.iter()
            .all(|entry| entry.actor.as_deref() == Some(expected_actor.as_str())),
        "{label}: L1 operation log lost actor attribution"
    );
    Ok(())
}

pub(crate) async fn l1_error_contract(fs: &WorkspaceFs, label: &str) -> Result<()> {
    let missing = fs.read(&path("/missing")?).await;
    let Err(error) = missing else {
        bail!("{label}: missing read unexpectedly succeeded");
    };
    ensure!(
        error.code == ErrorCode::NotFound,
        "{label}: missing read returned {}",
        error.code
    );
    ensure!(
        !error.to_json_line().contains('\n'),
        "{label}: structured error is not one line"
    );
    Ok(())
}

pub(crate) async fn l1_contract(
    db: Arc<dyn DbAdapter>,
    storage: &StorageFixture,
    label: &str,
) -> Result<()> {
    let workspace_id = Uuid::new_v4();
    let fs = WorkspaceFs::new(
        db.clone(),
        storage.adapter.clone(),
        workspace_id,
        Actor::agent("matrix-session", label)?,
        RuntimeOptions::new(32, Limits::default())?,
        capabilities_for(&*db, &*storage.adapter),
    )?;
    let first_revision = l1_inline_contract(&fs, label).await?;
    l1_version_contract(&fs, label, first_revision).await?;
    l1_external_contract(&fs, &*storage.adapter, label).await?;
    l1_search_move_and_audit_contract(&fs, label).await?;
    l1_error_contract(&fs, label).await?;
    l1_limits_contract(db.clone(), storage, label).await?;
    l1_p2_contract(&fs, db, storage, label).await
}
