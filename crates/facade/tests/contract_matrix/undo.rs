//! savepoint / 会话级 undo 的契约套件（0013 §4 验证要点）。
//!
//! 覆盖：逆映射表每行的 happy-path 与冲突用例、嵌套 undo（redo 语义）、批次幂等重放、
//! Abort 整批回滚、Skip 部分完成报告、带外（绕过 HoltFS 的直连 SQL）变更的冲突检出、
//! move detail 的 from_parent/from_name 记录与旧行兼容。

use std::sync::Arc;

use anyhow::{Context as _, Result, bail, ensure};
use bytes::Bytes;
use holtfs_core::{
    Actor, ConflictPolicy, DbAdapter, ErrorCode, Limits, OpKind, OpLogWrite, RevisionChain,
    RuntimeOptions, Savepoint, StorageAdapter, UndoOpts, WorkspaceFs, WorkspacePath, WriteOpts,
};
use holtfs_storage::MemoryAdapter;
use uuid::Uuid;

use crate::support::capabilities_for;

fn path(input: &str) -> Result<WorkspacePath> {
    WorkspacePath::new(input).with_context(|| format!("invalid path {input}"))
}

fn fresh_fs(db: Arc<dyn DbAdapter>, label: &str) -> Result<WorkspaceFs> {
    let capabilities = capabilities_for(&*db, &MemoryAdapter::new());
    WorkspaceFs::new(
        db,
        Arc::new(MemoryAdapter::new()),
        Uuid::new_v4(),
        Actor::agent("matrix-undo", label)?,
        RuntimeOptions::new(64 * 1024, Limits::default())?,
        capabilities,
    )
    .context("build undo workspace")
}

async fn exists(fs: &WorkspaceFs, p: &str) -> Result<bool> {
    Ok(fs.stat(&path(p)?).await.is_ok())
}

async fn read_text(fs: &WorkspaceFs, p: &str) -> Result<Option<String>> {
    match fs.read(&path(p)?).await {
        Ok(content) => Ok(Some(String::from_utf8_lossy(&content.data).into_owned())),
        Err(_) => Ok(None),
    }
}

pub(crate) async fn undo_contract(
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<()> {
    let _ = storage;
    // move detail 的 from_parent/from_name 记录是两档共有契约（move 在 current_only
    // 不降级，0019 §4）——先全档执行，再按档位分流 undo 语义。
    move_detail_records_from_fields(db.clone(), label).await?;
    if db.revision_chain() == RevisionChain::CurrentOnly {
        return current_only_history_unsupported(db, label).await;
    }
    happy_path_and_inverse_rows(db.clone(), label).await?;
    nested_undo_is_redo(db.clone(), label).await?;
    batch_replay_returns_first_report(db.clone(), label).await?;
    abort_rolls_back_everything(db.clone(), label).await?;
    skip_reports_conflicts_and_continues(db, label).await
}

/// current_only 的历史系操作全部结构化 `unsupported`（0019 §4；R9 的反向锚：
/// 只断言降级面，生命周期套件照常执行）。
async fn current_only_history_unsupported(db: Arc<dyn DbAdapter>, label: &str) -> Result<()> {
    let fs = fresh_fs(db, label)?;
    fs.write(
        &path("/historyless.txt")?,
        Bytes::from_static(b"v1"),
        WriteOpts::new(),
    )
    .await?;
    let undo = fs.undo(&path("/historyless.txt")?, Uuid::new_v4()).await;
    let Err(error) = undo else {
        bail!("{label}: current_only undo unexpectedly succeeded");
    };
    ensure!(
        error.code == ErrorCode::Unsupported,
        "{label}: current_only undo returned {}",
        error.code
    );
    let savepoint = fs.savepoint().await;
    let Err(error) = savepoint else {
        bail!("{label}: current_only savepoint unexpectedly succeeded");
    };
    ensure!(
        error.code == ErrorCode::Unsupported,
        "{label}: current_only savepoint returned {}",
        error.code
    );
    // undo_to 的门禁先于水位校验（L1 在能力层拒绝；Savepoint 是 non_exhaustive
    // 公开类型，合成值经 serde 形状构造）。
    let synthetic: Savepoint = serde_json::from_value(serde_json::json!({
        "workspace": fs.workspace_id(),
        "watermark": Uuid::new_v4(),
        "created_at": chrono::Utc::now(),
    }))
    .context("build a synthetic savepoint")?;
    let undo_to = fs.undo_to(&synthetic, UndoOpts::new()).await;
    let Err(error) = undo_to else {
        bail!("{label}: current_only undo_to unexpectedly succeeded");
    };
    ensure!(
        error.code == ErrorCode::Unsupported,
        "{label}: current_only undo_to returned {}",
        error.code
    );
    Ok(())
}

/// savepoint → mkdir/write×2/move/delete/restore 混合批 → undo_to 全量倒回（逆映射表
/// 每行的 happy path）。
async fn happy_path_and_inverse_rows(db: Arc<dyn DbAdapter>, label: &str) -> Result<()> {
    let fs = fresh_fs(db, label)?;
    // 水位前的既有内容：不应被本次 undo 触碰。
    fs.write(
        &path("/keep.txt")?,
        Bytes::from_static(b"keep"),
        WriteOpts::new(),
    )
    .await?;
    let keep_rev = fs.stat(&path("/keep.txt")?).await?.current_revision_id;

    let sp = fs.savepoint().await?;
    fs.mkdir(&path("/dir")?, false).await?;
    fs.write(
        &path("/dir/a.txt")?,
        Bytes::from_static(b"v1"),
        WriteOpts::new(),
    )
    .await?;
    fs.write(
        &path("/dir/a.txt")?,
        Bytes::from_static(b"v2"),
        WriteOpts::new(),
    )
    .await?;
    fs.write(&path("/b.txt")?, Bytes::from_static(b"b"), WriteOpts::new())
        .await?;
    fs.r#move(&path("/b.txt")?, &path("/dir/b.txt")?).await?;
    fs.remove(&path("/dir/b.txt")?, false).await?;
    fs.restore(&path("/dir/b.txt")?).await?;

    let report = fs.undo_to(&sp, UndoOpts::new()).await?;
    ensure!(report.completed, "{label}: undo must complete: {report:?}");
    ensure!(
        report.conflicts.is_empty(),
        "{label}: no conflicts expected"
    );
    // create×3（dir、a.txt、b.txt）+ write×1（v2）+ move×1 + delete×1 + restore×1 = 7 补偿
    ensure!(
        report.reverted.len() == 7,
        "{label}: expected 7 compensations, got {}",
        report.reverted.len()
    );
    ensure!(!exists(&fs, "/dir").await?, "{label}: /dir must be gone");
    ensure!(
        !exists(&fs, "/b.txt").await?,
        "{label}: /b.txt must be gone"
    );
    let keep = fs.stat(&path("/keep.txt")?).await?;
    ensure!(
        keep.current_revision_id == keep_rev,
        "{label}: pre-watermark content must be untouched"
    );
    Ok(())
}

/// 嵌套 undo：第二次 undo_to 同一水位 = 把第一次的补偿再补偿（redo 语义）。
async fn nested_undo_is_redo(db: Arc<dyn DbAdapter>, label: &str) -> Result<()> {
    let fs = fresh_fs(db, label)?;
    let sp = fs.savepoint().await?;
    fs.write(
        &path("/x.txt")?,
        Bytes::from_static(b"one"),
        WriteOpts::new(),
    )
    .await?;
    let first = fs.undo_to(&sp, UndoOpts::new()).await?;
    ensure!(first.completed, "{label}: first undo must complete");
    ensure!(
        !exists(&fs, "/x.txt").await?,
        "{label}: /x.txt must be gone after undo"
    );

    let second = fs.undo_to(&sp, UndoOpts::new()).await?;
    ensure!(
        second.completed,
        "{label}: second undo (redo) must complete"
    );
    ensure!(
        read_text(&fs, "/x.txt").await?.as_deref() == Some("one"),
        "{label}: nested undo must restore the content (redo)"
    );
    Ok(())
}

/// 批次幂等：同键重放返回首次报告且不重复补偿。
async fn batch_replay_returns_first_report(db: Arc<dyn DbAdapter>, label: &str) -> Result<()> {
    let fs = fresh_fs(db, label)?;
    let sp = fs.savepoint().await?;
    fs.write(
        &path("/r.txt")?,
        Bytes::from_static(b"replay"),
        WriteOpts::new(),
    )
    .await?;
    let opts = || UndoOpts::new().with_idempotency_key("undo-batch-1");
    let first = fs.undo_to(&sp, opts()).await?;
    ensure!(first.completed);
    let second = fs.undo_to(&sp, opts()).await?;
    ensure!(
        second == first,
        "{label}: replay must return the first report verbatim"
    );
    // 同键异水位 → idempotency_conflict
    fs.write(
        &path("/r2.txt")?,
        Bytes::from_static(b"x"),
        WriteOpts::new(),
    )
    .await?;
    let sp2 = fs.savepoint().await?;
    let conflict = fs.undo_to(&sp2, opts()).await;
    ensure!(
        conflict.is_err_and(|e| e.code == holtfs_core::ErrorCode::IdempotencyConflict),
        "{label}: same key with different watermark must conflict"
    );
    Ok(())
}

/// Abort：检出冲突即整批回滚（可补偿项也不落）。
async fn abort_rolls_back_everything(db: Arc<dyn DbAdapter>, label: &str) -> Result<()> {
    let fs = fresh_fs(db.clone(), label)?;
    let moved_node = fs
        .write(
            &path("/moved.txt")?,
            Bytes::from_static(b"m"),
            WriteOpts::new(),
        )
        .await?;
    let sp = fs.savepoint().await?;
    fs.write(
        &path("/good.txt")?,
        Bytes::from_static(b"g"),
        WriteOpts::new(),
    )
    .await?;
    // 伪造一条 legacy move 行（detail 缺 from_parent/from_name）——不可补偿。
    db.log_operation(
        fs.workspace_id(),
        OpLogWrite::builder()
            .node(moved_node.id)
            .op(OpKind::Move)
            .actor("legacy")
            .detail(serde_json::json!({"new_name": "moved.txt", "new_parent": null}))
            .build(),
        holtfs_core::OpCtx::autonomous(Actor::system()),
    )
    .await?;
    let report = fs
        .undo_to(
            &sp,
            UndoOpts::new().with_conflict_policy(ConflictPolicy::Abort),
        )
        .await?;
    ensure!(
        !report.completed,
        "{label}: abort report must be incomplete"
    );
    ensure!(
        report.reverted.is_empty(),
        "{label}: abort must roll back all"
    );
    ensure!(report.conflicts.len() == 1, "{label}: exactly one conflict");
    // good.txt 的补偿也随批回滚——它仍在。
    ensure!(
        exists(&fs, "/good.txt").await?,
        "{label}: compensatable op must survive rollback"
    );
    Ok(())
}

/// Skip：冲突进报告，其余补偿照常完成。
async fn skip_reports_conflicts_and_continues(db: Arc<dyn DbAdapter>, label: &str) -> Result<()> {
    let fs = fresh_fs(db.clone(), label)?;
    let moved_node = fs
        .write(
            &path("/legacy.txt")?,
            Bytes::from_static(b"l"),
            WriteOpts::new(),
        )
        .await?;
    let sp = fs.savepoint().await?;
    fs.write(
        &path("/victim.txt")?,
        Bytes::from_static(b"v"),
        WriteOpts::new(),
    )
    .await?;
    db.log_operation(
        fs.workspace_id(),
        OpLogWrite::builder()
            .node(moved_node.id)
            .op(OpKind::Move)
            .actor("legacy")
            .detail(serde_json::json!({"new_name": "legacy.txt", "new_parent": null}))
            .build(),
        holtfs_core::OpCtx::autonomous(Actor::system()),
    )
    .await?;
    let report = fs.undo_to(&sp, UndoOpts::new()).await?;
    ensure!(!report.completed);
    ensure!(
        report.reverted.len() == 1,
        "{label}: one compensation applied"
    );
    ensure!(
        report.conflicts.len() == 1,
        "{label}: one conflict reported"
    );
    ensure!(
        !exists(&fs, "/victim.txt").await?,
        "{label}: compensatable op must be applied under Skip"
    );
    ensure!(
        exists(&fs, "/legacy.txt").await?,
        "{label}: conflicted node untouched"
    );
    Ok(())
}

/// move 的 detail 必须记录 from_parent/from_name（双方言；旧行缺省兼容读为冲突）。
async fn move_detail_records_from_fields(db: Arc<dyn DbAdapter>, label: &str) -> Result<()> {
    let fs = fresh_fs(db, label)?;
    fs.mkdir(&path("/from")?, false).await?;
    fs.mkdir(&path("/to")?, false).await?;
    fs.write(
        &path("/from/a.txt")?,
        Bytes::from_static(b"a"),
        WriteOpts::new(),
    )
    .await?;
    fs.r#move(&path("/from/a.txt")?, &path("/to/b.txt")?)
        .await?;
    let entries = fs.log(None, 1).await?;
    let latest = entries.first().context("one move entry")?;
    ensure!(latest.op == OpKind::Move, "{label}: latest op must be move");
    ensure!(
        latest.detail.get("from_name").and_then(|v| v.as_str()) == Some("a.txt"),
        "{label}: move detail must record from_name, got {}",
        latest.detail
    );
    ensure!(
        latest.detail.get("from_parent").is_some(),
        "{label}: move detail must record from_parent"
    );
    Ok(())
}
