//! L1 P2 staging, adopt, upload, and GC contracts.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, Result, ensure};
use bytes::Bytes;
use holtfs_core::{
    Actor, AdoptMode, ContentOwnership, DbAdapter, DbReadCtx, ErrorCode, GcOptions,
    IntegrityStatus, Limits, NewUpload, ObjectLocator, RuntimeOptions, StorageAdapter,
    UploadStatus, WorkspaceFs, WriteOpts,
};
use uuid::Uuid;

use crate::support::*;

pub(crate) async fn send_presigned_upload(
    ticket: &holtfs_core::UploadTicket,
    body: Bytes,
) -> Result<()> {
    let mut request = reqwest::Client::new().put(&ticket.url).body(body);
    for (name, value) in &ticket.headers {
        request = request.header(name, value);
    }
    let response = request.send().await.context("send presigned upload")?;
    ensure!(
        response.status().is_success(),
        "presigned upload returned {}",
        response.status()
    );
    Ok(())
}

pub(crate) async fn l1_staging_contract(fs: &WorkspaceFs, label: &str) -> Result<()> {
    let ttl = Duration::from_mins(5);
    let idempotency_key = format!("l1-stage-{label}");
    let session = fs
        .stage(ttl, Some(&idempotency_key))
        .await
        .context("L1 begin staging")?;
    let replay = fs
        .stage(ttl, Some(&idempotency_key))
        .await
        .context("L1 replay staging begin")?;
    ensure!(
        replay.id() == session.id(),
        "{label}: L1 staging begin did not replay"
    );
    session
        .mkdir(&path("/p2-atomic")?, false)
        .await
        .context("L1 stage mkdir")?;
    session
        .write(
            &path("/p2-atomic/data.bin")?,
            Bytes::from_static(b"matrix staged external bytes"),
            WriteOpts::new().with_mime_type("application/octet-stream"),
        )
        .await
        .context("L1 stage external write")?;
    ensure!(
        fs.stat(&path("/p2-atomic")?)
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: staged namespace became visible before commit"
    );
    let committed = session.commit().await.context("L1 commit staging")?;
    ensure!(
        session.commit().await.context("L1 replay staging commit")? == committed,
        "{label}: L1 staging commit did not replay"
    );
    // 终态 session 必须能只凭 id 从 DB 重新 attach：SDK 侧在终态后驱逐句柄缓存以限制
    // 增长，commit/abort 重放与 info 读取都依赖这条路径，而非驻留的内存句柄。
    let reattached = fs
        .attach_staging(session.id())
        .await
        .context("L1 attach a committed staging session")?;
    ensure!(
        reattached
            .commit()
            .await
            .context("L1 replay commit through a reattached handle")?
            == committed,
        "{label}: reattached staging handle did not replay the commit"
    );
    ensure!(
        reattached
            .info()
            .await
            .context("L1 read info through a reattached handle")?
            .id
            == session.id(),
        "{label}: reattached staging handle reported a different session"
    );
    ensure!(
        fs.attach_staging(Uuid::new_v4())
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: attaching an unknown staging session must be not_found"
    );
    ensure!(
        fs.read(&path("/p2-atomic/data.bin")?)
            .await
            .context("L1 read staged result")?
            .data
            == Bytes::from_static(b"matrix staged external bytes"),
        "{label}: L1 staged content mismatch"
    );
    Ok(())
}

pub(crate) async fn l1_adopt_replay_and_cas_contract(
    fs: &WorkspaceFs,
    borrowed_key: &str,
    body_size: u64,
    label: &str,
) -> Result<()> {
    let adopt_opts = || {
        WriteOpts::new()
            .with_mime_type("application/octet-stream")
            .with_idempotency_key(format!("l1-adopt-{label}"))
    };
    let adopted = fs
        .adopt(
            &path("/borrowed.bin")?,
            borrowed_key,
            AdoptMode::Verify,
            adopt_opts(),
        )
        .await
        .context("L1 verify adopt")?;
    let replayed_adopt = fs
        .adopt(
            &path("/borrowed.bin")?,
            borrowed_key,
            AdoptMode::Verify,
            adopt_opts(),
        )
        .await
        .context("L1 verify adopt replay")?;
    ensure!(
        replayed_adopt.id == adopted.id
            && replayed_adopt.current_revision_id == adopted.current_revision_id,
        "{label}: L1 adopt replay changed its result"
    );
    let changed_replay = fs
        .adopt(
            &path("/borrowed.bin")?,
            borrowed_key,
            AdoptMode::Declare {
                sha256: migration_checksum("matrix borrowed bytes"),
                size_bytes: body_size,
            },
            adopt_opts(),
        )
        .await;
    ensure!(
        changed_replay.is_err_and(|error| error.code == ErrorCode::IdempotencyConflict),
        "{label}: L1 adopt accepted changed payload under one idempotency key"
    );
    let stale_cas = fs
        .adopt(
            &path("/borrowed.bin")?,
            borrowed_key,
            AdoptMode::Verify,
            WriteOpts::new().with_base_revision(Uuid::new_v4()),
        )
        .await;
    // 0019 §4：显式 base 在 full 是 CAS 冲突，在 current_only 是门禁拒绝——
    // 两档都不得发生副作用。
    match fs.capabilities().revision_chain {
        holtfs_core::RevisionChain::Full => {
            ensure!(
                stale_cas.is_err_and(|error| error.code == ErrorCode::Conflict),
                "{label}: L1 adopt ignored a stale CAS base"
            );
        }
        holtfs_core::RevisionChain::CurrentOnly => {
            ensure!(
                stale_cas.is_err_and(|error| error.code == ErrorCode::Unsupported),
                "{label}: L1 adopt accepted an explicit CAS base on current_only"
            );
        }
    }
    Ok(())
}

pub(crate) async fn l1_adopt_error_contract(
    fs: &WorkspaceFs,
    borrowed_key: &str,
    label: &str,
) -> Result<()> {
    let mismatch = fs
        .adopt(
            &path("/bad-declare.bin")?,
            borrowed_key,
            AdoptMode::Declare {
                sha256: migration_checksum("matrix borrowed bytes"),
                size_bytes: 1,
            },
            WriteOpts::new(),
        )
        .await;
    ensure!(
        mismatch.is_err_and(|error| error.code == ErrorCode::Conflict),
        "{label}: L1 declared size mismatch was not rejected"
    );
    ensure!(
        fs.stat(&path("/bad-declare.bin")?)
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: failed adopt published a node"
    );
    for (index, key) in ["content/reserved", "staging/reserved"]
        .into_iter()
        .enumerate()
    {
        ensure!(
            fs.adopt(
                &path(&format!("/reserved-adopt-{index}.bin"))?,
                key,
                AdoptMode::Verify,
                WriteOpts::new(),
            )
            .await
            .is_err_and(|error| error.code == ErrorCode::InvalidInput),
            "{label}: L1 adopt accepted reserved key {key}"
        );
    }
    Ok(())
}

pub(crate) async fn l1_adopt_contract(
    fs: &WorkspaceFs,
    storage: &StorageFixture,
    label: &str,
) -> Result<String> {
    let borrowed_key = storage.borrowed_key(&format!("imports/{}/existing.bin", Uuid::new_v4()));
    let body = Bytes::from_static(b"matrix borrowed bytes");
    // D-impl-4：borrowed 种子带外播种（`put(Borrowed)` 已被 §2.4 拒绝）——同时把
    //「borrowed 位于 managed prefix 之外」从隐式约定升级为显式结构（D-impl-2 前提）。
    storage
        .seed_borrowed(&borrowed_key, body.clone(), "application/octet-stream")
        .await
        .context("seed L1 borrowed object out of band")?;
    let body_size = u64::try_from(body.len()).context("borrowed object length")?;
    l1_adopt_replay_and_cas_contract(fs, &borrowed_key, body_size, label).await?;
    ensure!(
        fs.read(&path("/borrowed.bin")?)
            .await
            .context("L1 read borrowed object")?
            .data
            == body,
        "{label}: L1 borrowed content mismatch"
    );
    fs.adopt(
        &path("/borrowed-declared.bin")?,
        &borrowed_key,
        AdoptMode::Declare {
            sha256: migration_checksum("matrix borrowed bytes"),
            size_bytes: body_size,
        },
        WriteOpts::new().with_mime_type("application/octet-stream"),
    )
    .await
    .context("L1 declared adopt")?;
    ensure!(
        fs.read(&path("/borrowed-declared.bin")?)
            .await
            .context("L1 read declared borrowed object")?
            .data
            == body,
        "{label}: L1 declared borrowed content mismatch"
    );
    let declared_stat = fs
        .stat(&path("/borrowed-declared.bin")?)
        .await
        .context("L1 stat declared borrowed object")?;
    ensure!(
        declared_stat.integrity_status == Some(IntegrityStatus::Declared)
            && declared_stat.content_ownership == Some(ContentOwnership::Borrowed),
        "{label}: L1 stat lost declared/borrowed provenance"
    );
    l1_adopt_error_contract(fs, &borrowed_key, label).await?;
    Ok(borrowed_key)
}

pub(crate) async fn l1_successful_upload_contract(
    fs: &WorkspaceFs,
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<()> {
    let body = Bytes::from_static(b"matrix browser upload");
    let ticket = fs
        .request_upload(
            &path("/browser.bin")?,
            &migration_checksum("matrix browser upload"),
            u64::try_from(body.len()).context("browser upload length")?,
            "application/octet-stream",
            Duration::from_mins(5),
            WriteOpts::new().with_idempotency_key(format!("browser-{label}")),
        )
        .await
        .context("request L1 browser upload")?;
    let replayed_ticket = fs
        .request_upload(
            &path("/browser.bin")?,
            &migration_checksum("matrix browser upload"),
            u64::try_from(body.len()).context("replayed browser upload length")?,
            "application/octet-stream",
            Duration::from_mins(5),
            WriteOpts::new().with_idempotency_key(format!("browser-{label}")),
        )
        .await
        .context("replay L1 browser upload request")?;
    ensure!(
        replayed_ticket.upload_id == ticket.upload_id,
        "{label}: browser upload request did not replay"
    );
    let other_workspace_caps = capabilities_for(db.as_ref(), &*storage);
    let other_workspace = WorkspaceFs::new(
        db,
        storage.clone(),
        Uuid::new_v4(),
        Actor::agent("matrix-cross-workspace", label)?,
        RuntimeOptions::new(32, Limits::default())?,
        other_workspace_caps,
    )?;
    ensure!(
        other_workspace
            .finalize_upload(ticket.upload_id)
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: upload id crossed the workspace boundary"
    );
    send_presigned_upload(&ticket, body.clone()).await?;
    let (left, right) = tokio::join!(
        fs.finalize_upload(ticket.upload_id),
        fs.finalize_upload(ticket.upload_id)
    );
    let left = left.context("first concurrent L1 finalize")?;
    let right = right.context("second concurrent L1 finalize")?;
    ensure!(
        left.id == right.id,
        "{label}: concurrent L1 finalize returned different nodes"
    );
    ensure!(
        fs.finalize_upload(ticket.upload_id)
            .await
            .context("replay L1 finalize")?
            .id
            == left.id,
        "{label}: L1 finalize replay changed result"
    );
    ensure!(
        fs.read(&path("/browser.bin")?)
            .await
            .context("read finalized browser upload")?
            .data
            == body,
        "{label}: finalized browser content mismatch"
    );
    Ok(())
}

pub(crate) async fn l1_mismatched_upload_contract(fs: &WorkspaceFs, label: &str) -> Result<String> {
    let mismatch_body = Bytes::from_static(b"wrong browser bytes");
    let mismatch_ticket = fs
        .request_upload(
            &path("/browser-mismatch.bin")?,
            &"a".repeat(64),
            u64::try_from(mismatch_body.len()).context("mismatch upload length")?,
            "application/octet-stream",
            Duration::from_mins(5),
            WriteOpts::new(),
        )
        .await
        .context("request mismatched browser upload")?;
    send_presigned_upload(&mismatch_ticket, mismatch_body).await?;
    let mismatch = fs.finalize_upload(mismatch_ticket.upload_id).await;
    ensure!(
        mismatch.is_err_and(|error| {
            error.code == ErrorCode::Conflict
                && error.constraint.as_deref() == Some("expected_sha256")
        }),
        "{label}: browser hash mismatch was not rejected"
    );
    ensure!(
        fs.stat(&path("/browser-mismatch.bin")?)
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: browser hash mismatch published a revision"
    );

    let size_mismatch_body = Bytes::from_static(b"wrong-size-browser-bytes");
    let size_mismatch_ticket = fs
        .request_upload(
            &path("/browser-size-mismatch.bin")?,
            &migration_checksum("wrong-size-browser-bytes"),
            u64::try_from(size_mismatch_body.len())
                .context("size mismatch upload length")?
                .checked_add(1)
                .context("size mismatch upload length overflow")?,
            "application/octet-stream",
            Duration::from_mins(5),
            WriteOpts::new(),
        )
        .await
        .context("request size-mismatched browser upload")?;
    send_presigned_upload(&size_mismatch_ticket, size_mismatch_body).await?;
    let size_mismatch = fs.finalize_upload(size_mismatch_ticket.upload_id).await;
    ensure!(
        size_mismatch.is_err_and(|error| {
            error.code == ErrorCode::Conflict
                && error.constraint.as_deref() == Some("expected_size")
        }),
        "{label}: browser size mismatch was not rejected"
    );
    ensure!(
        fs.stat(&path("/browser-size-mismatch.bin")?)
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: browser size mismatch published a revision"
    );
    Ok(NewUpload::canonical_staging_key(
        fs.workspace_id(),
        mismatch_ticket.upload_id,
    ))
}

pub(crate) async fn l1_upload_contract(
    fs: &WorkspaceFs,
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<Option<String>> {
    if !storage.capabilities().presign_put {
        let error = fs
            .request_upload(
                &path("/browser.bin")?,
                &migration_checksum("matrix browser upload"),
                21,
                "application/octet-stream",
                Duration::from_mins(5),
                WriteOpts::new(),
            )
            .await;
        ensure!(
            error.is_err_and(|error| error.code == ErrorCode::Unsupported),
            "{label}: storage without presign PUT did not return unsupported"
        );
        return Ok(None);
    }

    l1_successful_upload_contract(fs, db, storage, label).await?;
    l1_mismatched_upload_contract(fs, label).await.map(Some)
}

pub(crate) async fn l1_expired_upload_gc_contract(
    fs: &WorkspaceFs,
    db: &dyn DbAdapter,
    storage: &dyn StorageAdapter,
    label: &str,
) -> Result<()> {
    let body = Bytes::from_static(b"expired pending upload");
    let upload_id = Uuid::new_v4();
    let staging_key = NewUpload::canonical_staging_key(fs.workspace_id(), upload_id);
    db.create_upload(
        NewUpload::builder()
            .id(upload_id)
            .workspace_id(fs.workspace_id())
            .path(path("/expired-pending-upload.bin")?)
            .staging_key(staging_key.clone())
            .expected_hash(migration_checksum("expired pending upload"))
            .expected_size(u64::try_from(body.len()).context("expired upload length")?)
            .mime_type("application/octet-stream".to_string())
            .expires_at(chrono::Utc::now() + chrono::Duration::milliseconds(10))
            .build(),
        op_ctx(),
    )
    .await
    .context("create expired L1 upload")?;
    storage
        .put(
            &ObjectLocator::managed(staging_key.clone()).context("managed locator")?,
            body,
            "application/octet-stream",
        )
        .await
        .context("put expired L1 upload object")?;
    tokio::time::sleep(Duration::from_millis(20)).await;
    ensure!(
        fs.finalize_upload(upload_id)
            .await
            .is_err_and(|error| error.code == ErrorCode::Conflict),
        "{label}: expired L1 upload was finalized"
    );
    ensure!(
        db.get_upload(upload_id, DbReadCtx::autonomous())
            .await
            .context("read expired L1 upload")?
            .status
            == UploadStatus::Aborted,
        "{label}: finalizing expired L1 upload did not persist terminal state"
    );
    let report = fs
        .gc_orphans(GcOptions::new(
            Duration::from_nanos(1),
            item_limit(2),
            false,
        )?)
        .await
        .context("collect expired L1 upload")?;
    ensure!(
        report.deleted_keys.contains(&staging_key),
        "{label}: GC did not delete expired upload staging data"
    );
    Ok(())
}

// 探测序列按执行序线性编排（fault 注入 → finalize → GC 收敛），拆分会割裂可见顺序。
#[allow(clippy::too_many_lines)]
pub(crate) async fn l1_cleanup_failure_gc_contract(
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<()> {
    let workspace_id = Uuid::new_v4();
    let upload_id = Uuid::new_v4();
    let staging_key = NewUpload::canonical_staging_key(workspace_id, upload_id);
    let failure_enabled = Arc::new(AtomicBool::new(true));
    let faulting_storage: Arc<dyn StorageAdapter> = Arc::new(DeleteFailureStorage {
        inner: storage.clone(),
        failed_key: staging_key.clone(),
        enabled: failure_enabled.clone(),
    });
    let fs = WorkspaceFs::new(
        db.clone(),
        faulting_storage,
        workspace_id,
        Actor::agent("matrix-cleanup-failure", label)?,
        RuntimeOptions::new(32, Limits::default())?,
        capabilities_for(db.as_ref(), &*storage),
    )?;
    let body = Bytes::from_static(b"cleanup failure upload");
    db.create_upload(
        NewUpload::builder()
            .id(upload_id)
            .workspace_id(workspace_id)
            .path(path("/cleanup-failure.bin")?)
            .staging_key(staging_key.clone())
            .expected_hash(migration_checksum("cleanup failure upload"))
            .expected_size(u64::try_from(body.len()).context("cleanup failure upload length")?)
            .mime_type("application/octet-stream".to_string())
            .expires_at(chrono::Utc::now() + chrono::Duration::minutes(5))
            .build(),
        op_ctx(),
    )
    .await
    .context("create cleanup-failure upload")?;
    storage
        .put(
            &ObjectLocator::managed(staging_key.clone()).context("managed locator")?,
            body.clone(),
            "application/octet-stream",
        )
        .await
        .context("put cleanup-failure upload")?;
    fs.finalize_upload(upload_id)
        .await
        .context("finalize despite staging cleanup failure")?;
    ensure!(
        fs.read(&path("/cleanup-failure.bin")?)
            .await
            .context("read upload committed before cleanup failure")?
            .data
            == body,
        "{label}: cleanup failure changed committed upload data"
    );
    storage
        .head(&ObjectLocator::managed(staging_key.clone()).context("managed locator")?)
        .await
        .context("staging cleanup failure did not retain its object")?;

    let mut orphan_keys = Vec::with_capacity(5);
    for index in 0..5 {
        let orphan_body = format!("cleanup-orphan-{label}-{index}-{}", Uuid::new_v4());
        let key = format!("content/{}", migration_checksum(&orphan_body));
        storage
            .put(
                &ObjectLocator::managed(key.clone()).context("managed locator")?,
                Bytes::from(orphan_body),
                "application/octet-stream",
            )
            .await
            .context("put multi-batch orphan")?;
        orphan_keys.push(key);
    }
    // 时钟粒度防御：grace=1ns 要求对象的 last_modified 严格早于 GC 采样时刻；
    // 粗粒度时钟下 put 与采样可能同 tick（对象被判为「太新」而跳过）。1ms 沉降
    // 保证「老对象」前提可靠成立（2026-09-30 实测间歇失败：5 orphan 缺 1，该 orphan
    // 未过 eligibility）。
    tokio::time::sleep(Duration::from_millis(1)).await;
    let first_report = fs
        .gc_orphans(GcOptions::new(
            Duration::from_nanos(1),
            item_limit(2),
            false,
        )?)
        .await
        .context("run partial-failure GC")?;
    ensure!(
        orphan_keys
            .iter()
            .all(|key| first_report.deleted_keys.contains(key)),
        "{label}: one deletion failure stopped later GC batches"
    );
    ensure!(
        first_report.failures.iter().any(|failure| {
            failure.key == staging_key && failure.error.code == ErrorCode::Backend
        }),
        "{label}: GC did not report the injected per-key deletion failure"
    );

    failure_enabled.store(false, Ordering::Relaxed);
    let converged = fs
        .gc_orphans(GcOptions::new(
            Duration::from_nanos(1),
            item_limit(2),
            false,
        )?)
        .await
        .context("rerun GC after delete recovery")?;
    ensure!(
        converged.deleted_keys.contains(&staging_key),
        "{label}: GC did not converge retained upload staging data"
    );
    Ok(())
}

pub(crate) async fn l1_gc_contract(
    fs: &WorkspaceFs,
    storage: &StorageFixture,
    borrowed_key: &str,
    pending_staging_key: Option<&str>,
    label: &str,
) -> Result<()> {
    let orphan_body = format!("orphan-{label}-{}", Uuid::new_v4());
    let orphan_key = format!("content/{}", migration_checksum(&orphan_body));
    let unmanaged_key = storage.borrowed_key(&format!("unmanaged/{}", Uuid::new_v4()));
    storage
        .adapter
        .put(
            &ObjectLocator::managed(orphan_key.clone()).context("managed locator")?,
            Bytes::from(orphan_body),
            "application/octet-stream",
        )
        .await
        .context("put L1 orphan object")?;
    // D-impl-4：managed 命名空间之外的对象同样带外播种（put 只接受 Managed locator）。
    storage
        .seed_borrowed(
            &unmanaged_key,
            Bytes::from_static(b"outside managed prefixes"),
            "application/octet-stream",
        )
        .await
        .context("seed unmanaged-prefix object out of band")?;
    // 同 l1_cleanup_failure_gc_contract 的时钟粒度防御：1ns grace 要求 put 严格早于
    // GC 采样时刻。
    tokio::time::sleep(Duration::from_millis(1)).await;
    let too_young = fs
        .gc_orphans(GcOptions::new(
            Duration::from_mins(1),
            item_limit(2),
            false,
        )?)
        .await
        .context("L1 GC grace check")?;
    ensure!(
        !too_young.deleted_keys.contains(&orphan_key),
        "{label}: L1 GC deleted an object inside its grace period"
    );
    storage
        .adapter
        .head(&ObjectLocator::managed(orphan_key.clone()).context("managed locator")?)
        .await
        .context("L1 grace check deleted its young orphan")?;
    let dry_run = fs
        .gc_orphans(GcOptions::new(
            Duration::from_nanos(1),
            item_limit(2),
            true,
        )?)
        .await
        .context("L1 GC dry run")?;
    ensure!(
        dry_run.would_delete_keys.contains(&orphan_key),
        "{label}: L1 GC dry run missed an orphan"
    );
    storage
        .adapter
        .head(&ObjectLocator::managed(orphan_key.clone()).context("managed locator")?)
        .await
        .context("L1 dry run deleted its orphan")?;
    let report = fs
        .gc_orphans(GcOptions::new(
            Duration::from_nanos(1),
            item_limit(2),
            false,
        )?)
        .await
        .context("L1 GC execute")?;
    ensure!(
        report.deleted_keys.contains(&orphan_key),
        "{label}: L1 GC did not delete its orphan"
    );
    ensure!(
        storage
            .adapter
            .head(&ObjectLocator::managed(orphan_key.clone()).context("managed locator")?)
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: L1 GC orphan still exists"
    );
    storage
        .adapter
        .head(&ObjectLocator::borrowed(borrowed_key.to_string()).context("borrowed locator")?)
        .await
        .context("L1 GC deleted borrowed content")?;
    if let Some(staging_key) = pending_staging_key {
        storage
            .adapter
            .head(&ObjectLocator::managed(staging_key.to_string()).context("managed locator")?)
            .await
            .context("L1 GC deleted a pending upload")?;
    }
    storage
        .adapter
        .head(&ObjectLocator::borrowed(unmanaged_key.clone()).context("borrowed locator")?)
        .await
        .context("L1 GC deleted an object outside managed prefixes")?;
    fs.read(&path("/p2-atomic/data.bin")?)
        .await
        .context("L1 GC deleted committed staged content")?;
    Ok(())
}

/// R1（0019 §5 / schema/0005 §4）：软删除 tombstone 的内容对象必须活过真实 GC——
/// remove → 超 grace 的真实 GC → restore 后字节与 hash 不变，含递归删除/恢复。
/// 全部四臂执行（full 由 revision 行引用承载同一不变量；current_only 由 tombstone
/// 节点行承载）——0022 Phase 3 的 seg1 重写以本套件为真实后端回归锚。
// 单次 + 递归两个变体线性编排（同套件既有 too_many_lines 论证）。
#[allow(clippy::too_many_lines)]
pub(crate) async fn l1_tombstone_gc_restore_contract(
    fs: &WorkspaceFs,
    storage: &dyn StorageAdapter,
    label: &str,
) -> Result<()> {
    // 128B > 矩阵 inline 阈值（32）——两档都落 external 对象。
    let body = Bytes::from(vec![0x5Au8; 128]);
    let expected_hash = migration_checksum(&"Z".repeat(128));
    let key = format!("content/{expected_hash}");
    fs.write(
        &path("/notes/gc-keep.bin")?,
        body.clone(),
        WriteOpts::new().with_mime_type("application/octet-stream"),
    )
    .await
    .context("write tombstone GC fixture")?;
    storage
        .head(&ObjectLocator::managed(key.clone()).context("managed locator")?)
        .await
        .context("external fixture object missing after write")?;
    // 时钟粒度防御（同 l1_cleanup_failure_gc_contract）：1ns grace 要求对象
    // last_modified 严格早于 GC 采样时刻。
    tokio::time::sleep(Duration::from_millis(1)).await;
    fs.remove(&path("/notes/gc-keep.bin")?, false)
        .await
        .context("remove tombstone GC fixture")?;
    let report = fs
        .gc_orphans(GcOptions::new(
            Duration::from_nanos(1),
            item_limit(2),
            false,
        )?)
        .await
        .context("GC with a tombstone reference")?;
    ensure!(
        !report.deleted_keys.contains(&key),
        "{label}: GC deleted content still referenced by a restorable tombstone"
    );
    storage
        .head(&ObjectLocator::managed(key.clone()).context("managed locator")?)
        .await
        .context("tombstone content was collected")?;
    fs.restore(&path("/notes/gc-keep.bin")?)
        .await
        .context("restore after GC")?;
    let restored = fs
        .read(&path("/notes/gc-keep.bin")?)
        .await
        .context("read restored content after GC")?;
    ensure!(
        restored.data == body,
        "{label}: restored bytes diverged from the first write"
    );
    let restored_stat = fs
        .stat(&path("/notes/gc-keep.bin")?)
        .await
        .context("stat restored content after GC")?;
    ensure!(
        restored_stat.size_bytes == 128,
        "{label}: restored size diverged"
    );

    // 递归变体：目录 + external 子节点整批删除，同一断言。
    fs.mkdir(&path("/gc-tree")?, false)
        .await
        .context("mkdir recursive GC fixture")?;
    let child_body = Bytes::from(vec![0x5Bu8; 128]);
    let child_key = format!("content/{}", migration_checksum(&"[".repeat(128)));
    fs.write(
        &path("/gc-tree/child.bin")?,
        child_body.clone(),
        WriteOpts::new().with_mime_type("application/octet-stream"),
    )
    .await
    .context("write recursive tombstone fixture")?;
    storage
        .head(&ObjectLocator::managed(child_key.clone()).context("managed locator")?)
        .await
        .context("recursive fixture object missing after write")?;
    tokio::time::sleep(Duration::from_millis(1)).await;
    fs.remove(&path("/gc-tree")?, true)
        .await
        .context("recursively remove the GC fixture tree")?;
    let report = fs
        .gc_orphans(GcOptions::new(
            Duration::from_nanos(1),
            item_limit(2),
            false,
        )?)
        .await
        .context("GC with a recursive tombstone reference")?;
    ensure!(
        !report.deleted_keys.contains(&child_key),
        "{label}: GC deleted content referenced by a recursively restorable tombstone"
    );
    storage
        .head(&ObjectLocator::managed(child_key.clone()).context("managed locator")?)
        .await
        .context("recursively tombstoned content was collected")?;
    fs.restore(&path("/gc-tree")?)
        .await
        .context("restore the recursive fixture tree")?;
    let restored_child = fs
        .read(&path("/gc-tree/child.bin")?)
        .await
        .context("read recursively restored content")?;
    ensure!(
        restored_child.data == child_body,
        "{label}: recursively restored bytes diverged"
    );
    Ok(())
}

pub(crate) async fn l1_p2_contract(
    fs: &WorkspaceFs,
    db: Arc<dyn DbAdapter>,
    storage: &StorageFixture,
    label: &str,
) -> Result<()> {
    l1_staging_contract(fs, label).await?;
    let borrowed_key = l1_adopt_contract(fs, storage, label).await?;
    l1_expired_upload_gc_contract(fs, &*db, &*storage.adapter, label).await?;
    let pending_staging_key =
        l1_upload_contract(fs, db.clone(), storage.adapter.clone(), label).await?;
    l1_cleanup_failure_gc_contract(db, storage.adapter.clone(), label).await?;
    l1_tombstone_gc_restore_contract(fs, &*storage.adapter, label).await?;
    l1_gc_contract(
        fs,
        storage,
        &borrowed_key,
        pending_staging_key.as_deref(),
        label,
    )
    .await
}
