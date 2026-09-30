//! Host-transaction savepoint contracts.

use std::sync::Arc;

use anyhow::{Context as _, Result, bail, ensure};
use bytes::Bytes;
use holtfs_core::{Actor, ErrorCode, Limits, RuntimeOptions, WorkspaceFs, WriteOpts};
use holtfs_storage::MemoryAdapter;
use uuid::Uuid;

use crate::support::*;

pub(crate) async fn scoped_savepoint_body(
    fs: &WorkspaceFs,
    tx: &mut (dyn std::any::Any + Send),
    label: &str,
) -> Result<()> {
    let mut scoped = fs.with_tx(tx);
    let Err(conflict) = scoped.r#move(&path("/a.txt")?, &path("/b.txt")?).await else {
        bail!("{label}: duplicate move unexpectedly succeeded");
    };
    ensure!(
        conflict.code == ErrorCode::AlreadyExists,
        "{label}: duplicate move returned {}",
        conflict.code
    );
    scoped
        .write(
            &path("/after-error.txt")?,
            Bytes::from_static(b"savepoint survived"),
            WriteOpts::new().with_mime_type("text/plain"),
        )
        .await
        .context("write after failed operation")?;
    let content = scoped
        .read(&path("/after-error.txt")?)
        .await
        .context("read after failed operation")?;
    ensure!(
        content.data == Bytes::from_static(b"savepoint survived"),
        "{label}: transaction was not usable after failed operation"
    );
    Ok(())
}

pub(crate) async fn host_transaction_contract(
    kind: DbKind,
    handle: &DbHandle,
    label: &str,
) -> Result<()> {
    use sqlx::Connection as _;

    let fs = WorkspaceFs::new(
        handle.adapter.clone(),
        Arc::new(MemoryAdapter::new()),
        Uuid::new_v4(),
        Actor::agent("matrix-host-tx", label)?,
        RuntimeOptions::new(64 * 1024, Limits::default())?,
        capabilities_for(&*handle.adapter, &MemoryAdapter::new()),
    )?;
    for name in ["/a.txt", "/b.txt"] {
        fs.write(
            &path(name)?,
            Bytes::from_static(b"baseline"),
            WriteOpts::new().with_mime_type("text/plain"),
        )
        .await
        .with_context(|| format!("{label}: create {name}"))?;
    }

    match kind {
        DbKind::Sqlite => {
            let mut connection = sqlx::sqlite::SqliteConnection::connect(&handle.url)
                .await
                .context("connect SQLite host transaction")?;
            let mut tx = connection
                .begin()
                .await
                .context("begin SQLite host transaction")?;
            scoped_savepoint_body(&fs, &mut *tx, label).await?;
            tx.rollback()
                .await
                .context("rollback SQLite host transaction")?;
        }
        DbKind::Postgres | DbKind::PostgresBound | DbKind::PostgresBoundCurrentOnly => {
            let mut connection = sqlx::postgres::PgConnection::connect(&handle.url)
                .await
                .context("connect PostgreSQL host transaction")?;
            let mut tx = connection
                .begin()
                .await
                .context("begin PostgreSQL host transaction")?;
            scoped_savepoint_body(&fs, &mut *tx, label).await?;
            tx.rollback()
                .await
                .context("rollback PostgreSQL host transaction")?;
        }
    }
    let rolled_back = fs.stat(&path("/after-error.txt")?).await;
    ensure!(
        rolled_back.is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: host rollback did not erase post-error write"
    );
    if kind == DbKind::PostgresBoundCurrentOnly {
        current_only_rollback_leaves_no_receipt(&fs, handle, label).await?;
    }
    Ok(())
}

/// R3（schema/0005 §3.2）：外层宿主事务回滚时数据与回执一同回滚——事务内的
/// current_only 写入回执不得残留为重放命中（回滚后同键同指纹必须**重新执行**，
/// 返回新节点而非被回滚的首次快照）。
async fn current_only_rollback_leaves_no_receipt(
    fs: &WorkspaceFs,
    handle: &DbHandle,
    label: &str,
) -> Result<()> {
    use sqlx::Connection as _;

    let mut connection = sqlx::postgres::PgConnection::connect(&handle.url)
        .await
        .context("connect current_only receipt rollback probe")?;
    let rolled_back_id = {
        let mut tx = connection
            .begin()
            .await
            .context("begin current_only receipt transaction")?;
        let mut scoped = fs.with_tx(&mut *tx);
        let written = scoped
            .write(
                &path("/tx-receipt.txt")?,
                Bytes::from_static(b"rolled back receipt"),
                WriteOpts::new()
                    .with_mime_type("text/plain")
                    .with_idempotency_key(format!("host-tx-receipt-{label}")),
            )
            .await
            .context("write inside the host transaction")?;
        tx.rollback()
            .await
            .context("rollback the host transaction with a receipt")?;
        written.id
    };
    ensure!(
        fs.stat(&path("/tx-receipt.txt")?)
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: rolled-back current_only write left a visible node"
    );
    // 同键同内容：回执随事务消失，必须重新执行（新节点 id），而非返回被回滚的回执。
    let reexecuted = fs
        .write(
            &path("/tx-receipt.txt")?,
            Bytes::from_static(b"rolled back receipt"),
            WriteOpts::new()
                .with_mime_type("text/plain")
                .with_idempotency_key(format!("host-tx-receipt-{label}")),
        )
        .await
        .context("re-execute after the receipt rolled back")?;
    ensure!(
        reexecuted.id != rolled_back_id,
        "{label}: replay returned the rolled-back receipt"
    );
    let content = fs
        .read(&path("/tx-receipt.txt")?)
        .await
        .context("read the re-executed write")?;
    ensure!(
        content.data == Bytes::from_static(b"rolled back receipt"),
        "{label}: re-executed write content mismatch"
    );
    Ok(())
}
