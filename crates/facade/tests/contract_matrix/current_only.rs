//! current_only 档位的定向证据套件（0022 Phase 5 / 0019 §7 的退出证据清单）。
//!
//! 全部用例只在 `DbKind::PostgresBoundCurrentOnly` 臂执行（`run_case` 分流），在真实
//! PG + 真实 storage 上验收：
//! - R2：inline/external 互斥列切换无残留（物理行直读）；
//! - R3：首次回执跨覆写/移动/删除的重放、异指纹冲突、op_log 不重记、坏/未知版本 载荷
//!   internal、外层事务回滚无残留回执（后者在 host_tx.rs）、重连/重启后的 commit 与 upload finalize
//!   重放；
//! - R6：Scoped/staged 编辑无 base 成功，显式 base 在副作用前结构化拒绝。

use std::{num::NonZeroU32, str::FromStr as _, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, ensure};
use bytes::Bytes;
use holtfs_core::{
    Actor, DbReadCtx, ErrorCode, Limits, OpFilter, RevisionChain, RuntimeOptions, WorkspaceFs,
    WriteOpts,
};
use holtfs_db::PostgresAdapter;
use sqlx::{ConnectOptions as _, Row as _};
use uuid::Uuid;

use crate::{l1_p2::send_presigned_upload, support::*};

pub(crate) async fn current_only_contract(
    db: &DbHandle,
    storage: &StorageFixture,
    label: &str,
) -> Result<()> {
    ensure!(
        db.adapter.revision_chain() == RevisionChain::CurrentOnly,
        "{label}: current_only contract requires the current_only arm"
    );
    let workspace = Uuid::new_v4();
    let fs = WorkspaceFs::new(
        db.adapter.clone(),
        storage.adapter.clone(),
        workspace,
        Actor::agent("matrix-current-only", label)?,
        RuntimeOptions::new(32, Limits::default())?,
        capabilities_for(&*db.adapter, &*storage.adapter),
    )?;
    fs.mkdir(&path("/co")?, false)
        .await
        .context("mkdir the current_only evidence root")?;
    mutual_exclusion_switch_leaves_no_residue(&fs, db, label).await?;
    first_receipt_replay_survives_overwrite_move_and_delete(&fs, db, label).await?;
    corrupt_or_unknown_receipt_is_internal(&fs, db, label).await?;
    scoped_and_staged_edit_without_base(&fs, db, label).await?;
    restart_replays_committed_results(&fs, db, storage, label).await
}

/// 经管理连接直读 current_only 物理行（绕过 L1；断言互斥列无残留）。
async fn read_content_row(
    db: &DbHandle,
    workspace: Uuid,
    basename: &str,
) -> Result<(Option<String>, Option<String>, i64)> {
    sqlx::any::install_default_drivers();
    let mut connection = sqlx::any::AnyConnectOptions::from_str(&db.admin_url)
        .context("parse current_only admin URL")?
        .connect()
        .await
        .context("connect for the content-row probe")?;
    let names = current_only_constraint_names(db);
    let row = sqlx::query(&format!(
        "SELECT {} AS content_text, {} AS content_key, {} AS size_bytes FROM {} WHERE {} = \
         $1::uuid AND {} = $2 AND {} IS NULL",
        names.content_text,
        names.content_key,
        names.size,
        names.nodes,
        names.workspace_id,
        names.node_name,
        names.deleted_at,
    ))
    .bind(workspace.to_string())
    .bind(basename)
    .fetch_one(&mut connection)
    .await
    .context("read the current_only content row")?;
    Ok((
        row.try_get("content_text").context("decode content_text")?,
        row.try_get("content_key").context("decode content_key")?,
        row.try_get("size_bytes").context("decode size_bytes")?,
    ))
}

/// R2（schema/0005 §2）：覆写在同一条 UPDATE 中替换完整内容事实并清除互斥列——
/// inline → external → inline 往返后物理行无上一状态残留。
async fn mutual_exclusion_switch_leaves_no_residue(
    fs: &WorkspaceFs,
    db: &DbHandle,
    label: &str,
) -> Result<()> {
    fs.write(
        &path("/co/switch.txt")?,
        Bytes::from_static(b"inline body"),
        WriteOpts::new().with_mime_type("text/plain"),
    )
    .await
    .context("write the inline switch fixture")?;
    let (text, key, size) = read_content_row(db, fs.workspace_id(), "switch.txt").await?;
    ensure!(
        text.as_deref() == Some("inline body") && key.is_none() && size == 11,
        "{label}: inline write left unexpected content columns ({text:?}, {key:?}, {size})"
    );

    // 64B > 矩阵 inline 阈值（32）——切换到 external。
    let external_body = Bytes::from(vec![0x4Cu8; 64]);
    let external_key = format!("content/{}", migration_checksum(&"L".repeat(64)));
    fs.write(
        &path("/co/switch.txt")?,
        external_body.clone(),
        WriteOpts::new().with_mime_type("application/octet-stream"),
    )
    .await
    .context("overwrite the switch fixture with external content")?;
    let (text, key, size) = read_content_row(db, fs.workspace_id(), "switch.txt").await?;
    ensure!(
        text.is_none() && key.as_deref() == Some(external_key.as_str()) && size == 64,
        "{label}: external overwrite left an inline residue ({text:?}, {key:?}, {size})"
    );
    let read = fs
        .read(&path("/co/switch.txt")?)
        .await
        .context("read the external switch state")?;
    ensure!(
        !read.inline && read.data == external_body,
        "{label}: external switch content mismatch"
    );

    fs.write(
        &path("/co/switch.txt")?,
        Bytes::from_static(b"back inline"),
        WriteOpts::new().with_mime_type("text/plain"),
    )
    .await
    .context("overwrite the switch fixture back to inline")?;
    let (text, key, size) = read_content_row(db, fs.workspace_id(), "switch.txt").await?;
    ensure!(
        text.as_deref() == Some("back inline") && key.is_none() && size == 11,
        "{label}: inline overwrite left an external residue ({text:?}, {key:?}, {size})"
    );
    Ok(())
}

/// R3（schema/0005 §3.2）：首次回执在覆写/移动/软删除后仍是同键同指纹的答案；
/// 异指纹结构化冲突；重放不再写 op_log。
async fn first_receipt_replay_survives_overwrite_move_and_delete(
    fs: &WorkspaceFs,
    db: &DbHandle,
    label: &str,
) -> Result<()> {
    let key = format!("co-receipt-{label}");
    let opts = || {
        WriteOpts::new()
            .with_mime_type("text/plain")
            .with_idempotency_key(key.clone())
    };
    let first = fs
        .write(
            &path("/co/r3.txt")?,
            Bytes::from_static(b"first receipt"),
            opts(),
        )
        .await
        .context("write the receipt fixture")?;
    ensure!(
        first.current_revision_id.is_none(),
        "{label}: current_only write carried a revision id"
    );
    let keyed_ops = || async {
        db.adapter
            .query_ops(
                fs.workspace_id(),
                OpFilter::new().with_idempotency_key(key.clone()),
                DbReadCtx::autonomous(),
            )
            .await
    };
    ensure!(
        keyed_ops().await.context("count keyed ops")?.len() == 1,
        "{label}: the first keyed write must log exactly one op"
    );

    // 覆写（不带键）改变当前内容，但不改写首次回执。
    fs.write(
        &path("/co/r3.txt")?,
        Bytes::from_static(b"second overwrite"),
        WriteOpts::new().with_mime_type("text/plain"),
    )
    .await
    .context("overwrite after the keyed write")?;
    let replayed = fs
        .write(
            &path("/co/r3.txt")?,
            Bytes::from_static(b"first receipt"),
            opts(),
        )
        .await
        .context("replay after an overwrite")?;
    ensure!(
        replayed == first,
        "{label}: replay after overwrite did not return the first receipt"
    );

    // 移动后重放：目标路径已不存在，预查按（workspace, 键）命中回执。
    fs.r#move(&path("/co/r3.txt")?, &path("/co/r3-moved.txt")?)
        .await
        .context("move after the keyed write")?;
    let replayed = fs
        .write(
            &path("/co/r3.txt")?,
            Bytes::from_static(b"first receipt"),
            opts(),
        )
        .await
        .context("replay after a move")?;
    ensure!(
        replayed == first,
        "{label}: replay after move did not return the first receipt"
    );

    // 软删除后重放：同上。
    fs.remove(&path("/co/r3-moved.txt")?, false)
        .await
        .context("remove after the keyed write")?;
    let replayed = fs
        .write(
            &path("/co/r3.txt")?,
            Bytes::from_static(b"first receipt"),
            opts(),
        )
        .await
        .context("replay after a delete")?;
    ensure!(
        replayed == first,
        "{label}: replay after delete did not return the first receipt"
    );

    // 同键异指纹：结构化冲突。
    let conflict = fs
        .write(
            &path("/co/r3.txt")?,
            Bytes::from_static(b"different content"),
            opts(),
        )
        .await;
    ensure!(
        conflict.is_err_and(|error| error.code == ErrorCode::IdempotencyConflict),
        "{label}: same key with a different payload did not conflict"
    );

    // 任何重放/冲突都不重写 op_log。
    ensure!(
        keyed_ops().await.context("recount keyed ops")?.len() == 1,
        "{label}: replays or conflicts appended to the op log"
    );
    Ok(())
}

/// R3（schema/0005 §3.2）：载荷缺失或版本未知的已提交回执是 `internal`——
/// 不得降级为重新执行。
async fn corrupt_or_unknown_receipt_is_internal(
    fs: &WorkspaceFs,
    db: &DbHandle,
    label: &str,
) -> Result<()> {
    let key = format!("co-corrupt-{label}");
    let opts = || {
        WriteOpts::new()
            .with_mime_type("text/plain")
            .with_idempotency_key(key.clone())
    };
    fs.write(
        &path("/co/corrupt.txt")?,
        Bytes::from_static(b"receipt payload"),
        opts(),
    )
    .await
    .context("write the corruption fixture")?;

    sqlx::any::install_default_drivers();
    let mut connection = sqlx::any::AnyConnectOptions::from_str(&db.admin_url)
        .context("parse current_only admin URL")?
        .connect()
        .await
        .context("connect for the receipt sabotage")?;
    let op_log = format!("{}.op_log", db.schema);

    // 未知版本：回执 version=2。
    sqlx::query(&format!(
        "UPDATE {op_log} SET detail = jsonb_set(detail, '{{current_only_result,version}}', \
         '2'::jsonb) WHERE idempotency_key = $1"
    ))
    .bind(&key)
    .execute(&mut connection)
    .await
    .context("sabotage the receipt version")?;
    let unknown_version = fs
        .write(
            &path("/co/corrupt.txt")?,
            Bytes::from_static(b"receipt payload"),
            opts(),
        )
        .await;
    ensure!(
        unknown_version.is_err_and(|error| error.code == ErrorCode::Internal),
        "{label}: unknown receipt version did not return internal"
    );

    // 缺回执：移除整个 current_only_result。
    sqlx::query(&format!(
        "UPDATE {op_log} SET detail = detail - 'current_only_result' WHERE idempotency_key = $1"
    ))
    .bind(&key)
    .execute(&mut connection)
    .await
    .context("remove the receipt payload")?;
    let missing = fs
        .write(
            &path("/co/corrupt.txt")?,
            Bytes::from_static(b"receipt payload"),
            opts(),
        )
        .await;
    ensure!(
        missing.is_err_and(|error| error.code == ErrorCode::Internal),
        "{label}: a missing receipt did not return internal"
    );
    // 两次拒绝都没有重新执行：内容未被重写、节点仍是首次创建的那棵。
    let current = fs
        .read(&path("/co/corrupt.txt")?)
        .await
        .context("read after rejected replays")?;
    ensure!(
        current.data == Bytes::from_static(b"receipt payload"),
        "{label}: a rejected replay re-executed the write"
    );
    Ok(())
}

/// R6（0019 §4.1）：Scoped（宿主事务）与 staged 编辑不注入 base；显式 base 在
/// 任何副作用前结构化拒绝。
// Scoped 与 staged 两段证据线性编排（同套件的既有 too_many_lines 论证）。
#[allow(clippy::too_many_lines)]
async fn scoped_and_staged_edit_without_base(
    fs: &WorkspaceFs,
    db: &DbHandle,
    label: &str,
) -> Result<()> {
    use sqlx::Connection as _;

    // Scoped：宿主事务内 write + edit，提交后可见。
    let mut connection = sqlx::postgres::PgConnection::connect(&db.url)
        .await
        .context("connect the scoped-edit host transaction")?;
    let mut tx = connection.begin().await.context("begin scoped edit tx")?;
    {
        let mut scoped = fs.with_tx(&mut *tx);
        scoped
            .write(
                &path("/co/scoped.txt")?,
                Bytes::from_static(b"alpha beta"),
                WriteOpts::new().with_mime_type("text/plain"),
            )
            .await
            .context("scoped write")?;
        scoped
            .edit(&path("/co/scoped.txt")?, "beta", "gamma", WriteOpts::new())
            .await
            .context("scoped edit without a base")?;
        let visible = scoped
            .read(&path("/co/scoped.txt")?)
            .await
            .context("scoped read inside the host transaction")?;
        ensure!(
            visible.data == Bytes::from_static(b"alpha gamma"),
            "{label}: scoped edit mismatch inside the host transaction"
        );
    }
    tx.commit().await.context("commit the scoped edit tx")?;
    let committed = fs
        .read(&path("/co/scoped.txt")?)
        .await
        .context("read the committed scoped edit")?;
    ensure!(
        committed.data == Bytes::from_static(b"alpha gamma"),
        "{label}: committed scoped edit mismatch"
    );

    // staged：write + edit 在 commit 时整体应用。edit 读已提交树的当前快照，
    // 故其目标先以普通写落 committed；同会话另有新建 write。
    fs.write(
        &path("/co/staged.txt")?,
        Bytes::from_static(b"red fish"),
        WriteOpts::new().with_mime_type("text/plain"),
    )
    .await
    .context("commit the staged-edit base file")?;
    let session = fs
        .stage(Duration::from_mins(5), None)
        .await
        .context("stage the edit session")?;
    session
        .edit(&path("/co/staged.txt")?, "red", "blue", WriteOpts::new())
        .await
        .context("staged edit without a base")?;
    session
        .write(
            &path("/co/staged-new.txt")?,
            Bytes::from_static(b"new staged file"),
            WriteOpts::new().with_mime_type("text/plain"),
        )
        .await
        .context("staged write")?;
    let committed = session.commit().await.context("commit the staged edit")?;
    ensure!(
        committed.operations.len() == 2,
        "{label}: staged session lost an operation"
    );
    let staged = fs
        .read(&path("/co/staged.txt")?)
        .await
        .context("read the staged edit result")?;
    ensure!(
        staged.data == Bytes::from_static(b"blue fish"),
        "{label}: staged edit mismatch"
    );
    let staged_new = fs
        .read(&path("/co/staged-new.txt")?)
        .await
        .context("read the staged write result")?;
    ensure!(
        staged_new.data == Bytes::from_static(b"new staged file"),
        "{label}: staged write mismatch"
    );

    // 显式 base：staged write/edit 都在追加前结构化拒绝（双层校验的 L1 层）。
    let session = fs
        .stage(Duration::from_mins(5), None)
        .await
        .context("stage the explicit-base session")?;
    let staged_write = session
        .write(
            &path("/co/staged-base.txt")?,
            Bytes::from_static(b"pinned"),
            WriteOpts::new().with_base_revision(Uuid::new_v4()),
        )
        .await;
    ensure!(
        staged_write.is_err_and(|error| error.code == ErrorCode::Unsupported),
        "{label}: staged write accepted an explicit base"
    );
    let staged_edit = session
        .edit(
            &path("/co/staged.txt")?,
            "blue",
            "green",
            WriteOpts::new().with_base_revision(Uuid::new_v4()),
        )
        .await;
    ensure!(
        staged_edit.is_err_and(|error| error.code == ErrorCode::Unsupported),
        "{label}: staged edit accepted an explicit base"
    );
    session
        .abort()
        .await
        .context("abort the explicit-base session")?;
    Ok(())
}

/// R3（schema/0005 §3.3）：重连/重启（新连接池的新 facade）后，staging commit 与
/// upload finalize 都从协调表的首次结果重放。presign 只在具能力的 storage 执行；
/// 不支持者按 StorageCaps 断言 `unsupported`（不因档位跳过）。
// 重启重放与非 presign 降级线性编排（同套件的既有 too_many_lines 论证）。
#[allow(clippy::too_many_lines)]
async fn restart_replays_committed_results(
    fs: &WorkspaceFs,
    db: &DbHandle,
    storage: &StorageFixture,
    label: &str,
) -> Result<()> {
    // staging：commit 后经「重启」的 facade 重放同一报告。
    let session = fs
        .stage(Duration::from_mins(5), None)
        .await
        .context("stage the restart session")?;
    session
        .write(
            &path("/co/restart.txt")?,
            Bytes::from_static(b"restart staged body"),
            WriteOpts::new().with_mime_type("text/plain"),
        )
        .await
        .context("stage the restart write")?;
    let committed = session
        .commit()
        .await
        .context("commit the restart session")?;

    let restarted_adapter = PostgresAdapter::connect_with_layout(
        &db.url,
        &db.schema,
        NonZeroU32::new(2).unwrap_or(NonZeroU32::MIN),
        &db.layout,
    )
    .await
    .context("reconnect the current_only adapter (simulated restart)")?;
    let restarted = WorkspaceFs::new(
        Arc::new(restarted_adapter),
        storage.adapter.clone(),
        fs.workspace_id(),
        Actor::agent("matrix-current-only-restart", label)?,
        RuntimeOptions::new(32, Limits::default())?,
        capabilities_for(&*db.adapter, &*storage.adapter),
    )?;
    let reattached = restarted
        .attach_staging(session.id())
        .await
        .context("attach the committed session after a restart")?;
    ensure!(
        reattached
            .commit()
            .await
            .context("replay the commit after a restart")?
            == committed,
        "{label}: staging commit replay after a restart changed the report"
    );

    if !storage.adapter.capabilities().presign_put {
        // 无 presign 能力的 storage：申请即 unsupported（l1_upload_contract 逐臂
        // 断言；这里钉 current_only 档位的同一行为）。
        let error = fs
            .request_upload(
                &path("/co/upload.bin")?,
                &migration_checksum("current_only restart upload"),
                26,
                "application/octet-stream",
                Duration::from_mins(5),
                WriteOpts::new(),
            )
            .await;
        ensure!(
            error.is_err_and(|error| error.code == ErrorCode::Unsupported),
            "{label}: current_only upload on a non-presign storage did not return unsupported"
        );
        return Ok(());
    }

    // upload：finalize 后经「重启」的 facade 重放同一 Node 回执。
    let body = Bytes::from_static(b"current_only restart upload");
    let ticket = fs
        .request_upload(
            &path("/co/upload.bin")?,
            &migration_checksum("current_only restart upload"),
            u64::try_from(body.len()).context("upload body length")?,
            "application/octet-stream",
            Duration::from_mins(5),
            WriteOpts::new(),
        )
        .await
        .context("request the restart upload")?;
    send_presigned_upload(&ticket, body.clone()).await?;
    let first = fs
        .finalize_upload(ticket.upload_id)
        .await
        .context("finalize the restart upload")?;
    ensure!(
        first.current_revision_id.is_none(),
        "{label}: current_only finalize carried a revision id"
    );
    let replayed = restarted
        .finalize_upload(ticket.upload_id)
        .await
        .context("replay the finalize after a restart")?;
    ensure!(
        replayed == first,
        "{label}: finalize replay after a restart did not return the first receipt"
    );
    let content = restarted
        .read(&path("/co/upload.bin")?)
        .await
        .context("read the uploaded content after a restart")?;
    ensure!(
        content.data == body,
        "{label}: uploaded content mismatch after a restart"
    );
    Ok(())
}
