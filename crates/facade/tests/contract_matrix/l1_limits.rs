//! L1 quota and limit contracts.

use std::{
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, ensure};
use bytes::Bytes;
use holtfs_core::{
    Actor, AdoptMode, DbAdapter, ErrorCode, Limits, RuntimeOptions, StorageAdapter, WorkspaceFs,
    WorkspacePath, WriteOpts,
};
use uuid::Uuid;

use crate::support::*;

pub(crate) async fn l1_limits_contract(
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<()> {
    l1_file_and_direct_node_limits(db.clone(), storage.clone(), label).await?;
    l1_staged_node_limit(db.clone(), storage.clone(), label).await?;
    l1_search_limits(db, storage, label).await
}

pub(crate) async fn l1_concurrent_node_limit_contract(
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<()> {
    let concurrent = WorkspaceFs::new(
        db,
        storage,
        Uuid::new_v4(),
        Actor::agent("matrix-concurrent-node-limit", label),
        RuntimeOptions::new(32, Limits::builder().max_nodes_per_workspace(1).build())?,
    )?;
    let left_path = path("/left")?;
    let right_path = path("/right")?;
    let (left, right) = tokio::join!(
        concurrent.mkdir(&left_path, false),
        concurrent.mkdir(&right_path, false)
    );
    let outcomes = [left, right];
    ensure!(
        outcomes.iter().filter(|result| result.is_ok()).count() == 1
            && outcomes
                .iter()
                .filter(|result| {
                    result.as_ref().is_err_and(|error| {
                        error.code == ErrorCode::QuotaExceeded
                            && error.constraint.as_deref() == Some("max_nodes_per_workspace")
                    })
                })
                .count()
                == 1,
        "{label}: concurrent creates crossed the strict workspace node limit"
    );
    ensure!(
        concurrent.list(&WorkspacePath::root()).await?.len() == 1,
        "{label}: concurrent node-limit race persisted more than one node"
    );
    Ok(())
}

pub(crate) async fn l1_file_and_direct_node_limits(
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<()> {
    let file_limits = Limits::builder()
        .max_file_size(3)
        .max_nodes_per_workspace(1)
        .build();
    let limited = WorkspaceFs::new(
        db.clone(),
        storage.clone(),
        Uuid::new_v4(),
        Actor::agent("matrix-limits", label),
        RuntimeOptions::new(32, file_limits)?,
    )?;
    let oversized = Bytes::from_static(b"four");
    let error = limited
        .write(
            &path("/oversized.bin")?,
            oversized.clone(),
            WriteOpts::new().with_mime_type("application/octet-stream"),
        )
        .await
        .expect_err("oversized direct write must fail");
    ensure!(
        error.code == ErrorCode::QuotaExceeded
            && error.constraint.as_deref() == Some("max_file_size"),
        "{label}: direct write did not enforce max_file_size"
    );
    let session = limited.stage(Duration::from_mins(5), None).await?;
    let error = session
        .write(
            &path("/staged.bin")?,
            oversized.clone(),
            WriteOpts::new().with_mime_type("application/octet-stream"),
        )
        .await
        .expect_err("oversized staged write must fail");
    ensure!(
        error.code == ErrorCode::QuotaExceeded,
        "{label}: staged write did not enforce max_file_size"
    );
    session.abort().await?;
    let error = limited
        .request_upload(
            &path("/upload.bin")?,
            &migration_checksum("four"),
            4,
            "application/octet-stream",
            Duration::from_mins(5),
            WriteOpts::new(),
        )
        .await
        .expect_err("oversized upload request must fail before capability dispatch");
    ensure!(
        error.code == ErrorCode::QuotaExceeded,
        "{label}: upload request did not enforce max_file_size"
    );
    let borrowed_key = format!("borrowed/limit-{}", Uuid::new_v4());
    storage
        .put(&borrowed_key, oversized, "application/octet-stream")
        .await?;
    let error = limited
        .adopt(
            &path("/borrowed.bin")?,
            &borrowed_key,
            AdoptMode::Verify,
            WriteOpts::new(),
        )
        .await
        .expect_err("oversized adopt must fail");
    ensure!(
        error.code == ErrorCode::QuotaExceeded,
        "{label}: adopt did not enforce max_file_size"
    );

    limited.mkdir(&path("/first")?, false).await?;
    let error = limited
        .mkdir(&path("/second")?, false)
        .await
        .expect_err("second node must exceed workspace quota");
    ensure!(
        error.code == ErrorCode::QuotaExceeded
            && error.constraint.as_deref() == Some("max_nodes_per_workspace"),
        "{label}: adapter did not enforce max_nodes_per_workspace"
    );

    l1_concurrent_node_limit_contract(db, storage, label).await
}

pub(crate) async fn l1_staged_node_limit(
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<()> {
    let staged_limited = WorkspaceFs::new(
        db.clone(),
        storage.clone(),
        Uuid::new_v4(),
        Actor::agent("matrix-staged-limit", label),
        RuntimeOptions::new(32, Limits::builder().max_nodes_per_workspace(1).build())?,
    )?;
    let staged = staged_limited.stage(Duration::from_mins(5), None).await?;
    staged.mkdir(&path("/one")?, false).await?;
    staged.mkdir(&path("/two")?, false).await?;
    let error = staged
        .commit()
        .await
        .expect_err("staged commit must enforce node quota atomically");
    ensure!(
        error.code == ErrorCode::QuotaExceeded,
        "{label}: staged commit did not enforce node quota"
    );
    ensure!(
        staged_limited
            .stat(&path("/one")?)
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: quota failure partially committed staged nodes"
    );
    Ok(())
}

pub(crate) async fn l1_search_limits(
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<()> {
    let search_workspace = Uuid::new_v4();
    let search_limits = Limits::builder()
        .max_find_results(1)
        .max_grep_results(1)
        .build();
    let search = WorkspaceFs::new(
        db,
        storage,
        search_workspace,
        Actor::agent("matrix-search-limit", label),
        RuntimeOptions::new(64 * 1024, search_limits)?,
    )?;
    for name in ["/a.txt", "/b.txt"] {
        search
            .write(
                &path(name)?,
                Bytes::from_static(b"needle\nneedle"),
                WriteOpts::new().with_mime_type("text/plain"),
            )
            .await?;
    }
    ensure!(
        search.find(&WorkspacePath::root(), "*.txt").await?.len() == 1,
        "{label}: find SQL limit was not enforced"
    );
    ensure!(
        search
            .grep(&WorkspacePath::root(), "needle", false)
            .await?
            .len()
            == 1,
        "{label}: grep result limit was not enforced"
    );

    Ok(())
}
