//! P2 staging, upload, and object-reference state-machine contracts.

use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use holtfs_core::{
    DbAdapter, DbReadCtx, ErrorCode, NewRevision, NewUpload, NodeKind, ObjectLease, OpFilter,
    OpKind, RevisionChain, RevisionContent, RevisionStatus, StagedOp, StagingStatus, UploadStatus,
};
use uuid::Uuid;

use crate::support::*;

pub(crate) fn managed_external_revision(
    hash: &str,
    size: i64,
    mime_type: &str,
    base_revision_id: Option<Uuid>,
) -> NewRevision {
    NewRevision::new(
        base_revision_id,
        RevisionContent::External {
            content_key: format!("content/{hash}"),
        },
        hash.to_string(),
        size,
        mime_type.to_string(),
        RevisionStatus::Committed,
    )
}

pub(crate) async fn create_managed_reference(
    db: &dyn DbAdapter,
    workspace: Uuid,
    hash: &str,
) -> Result<()> {
    db.create_node(
        workspace,
        None,
        "committed-reference.bin",
        NodeKind::File,
        Some(managed_external_revision(
            hash,
            1,
            "application/octet-stream",
            None,
        )),
        op_ctx(),
    )
    .await
    .context("create committed GC reference")?;
    Ok(())
}

pub(crate) async fn append_staged_lifecycle(db: &dyn DbAdapter, session: Uuid) -> Result<()> {
    db.append_staged(
        session,
        Uuid::new_v4(),
        StagedOp::Move {
            source: path("/staged/hello.txt")?,
            destination: path("/staged/moved.txt")?,
        },
        op_ctx(),
    )
    .await
    .context("append staged move")?;
    db.append_staged(
        session,
        Uuid::new_v4(),
        StagedOp::Delete {
            path: path("/staged/moved.txt")?,
            recursive: false,
        },
        op_ctx(),
    )
    .await
    .context("append staged delete")?;
    db.append_staged(
        session,
        Uuid::new_v4(),
        StagedOp::Restore {
            path: path("/staged/moved.txt")?,
        },
        op_ctx(),
    )
    .await
    .context("append staged restore")?;
    Ok(())
}

pub(crate) async fn append_idempotent_staged_mkdir(
    db: &dyn DbAdapter,
    session_id: Uuid,
) -> Result<()> {
    let mkdir_id = Uuid::new_v4();
    let mkdir = StagedOp::Mkdir {
        path: path("/staged")?,
        parents: true,
    };
    let first_record = db
        .append_staged(session_id, mkdir_id, mkdir.clone(), op_ctx())
        .await
        .context("append staged mkdir")?;
    let replayed_record = db
        .append_staged(session_id, mkdir_id, mkdir, op_ctx())
        .await
        .context("replay staged mkdir")?;
    ensure!(
        first_record == replayed_record,
        "staged append replay changed result"
    );
    let changed_operation = db
        .append_staged(
            session_id,
            mkdir_id,
            StagedOp::Mkdir {
                path: path("/changed-staged-path")?,
                parents: true,
            },
            op_ctx(),
        )
        .await;
    ensure!(
        changed_operation.is_err_and(|error| error.code == ErrorCode::IdempotencyConflict),
        "staged append accepted changed payload under the same operation id"
    );
    Ok(())
}

pub(crate) async fn db_v2_staging_commit_contract(db: &dyn DbAdapter) -> Result<()> {
    let workspace = Uuid::new_v4();
    let ttl = Duration::from_mins(5);
    let staging_ctx = || op_ctx().with_idempotency_key("v2-staging-session");
    let session = db
        .begin_staging(workspace, ttl, staging_ctx())
        .await
        .context("begin staging session")?;
    let replayed_session = db
        .begin_staging(workspace, ttl, staging_ctx())
        .await
        .context("replay staging session")?;
    ensure!(
        session == replayed_session,
        "staging begin replay changed result"
    );
    let changed_ttl = db
        .begin_staging(workspace, Duration::from_mins(6), staging_ctx())
        .await;
    ensure!(
        changed_ttl.is_err_and(|error| error.code == ErrorCode::IdempotencyConflict),
        "staging begin accepted a changed TTL under the same idempotency key"
    );

    append_idempotent_staged_mkdir(db, session.id).await?;
    db.append_staged(
        session.id,
        Uuid::new_v4(),
        StagedOp::Write {
            path: path("/staged/hello.txt")?,
            revision: NewRevision::inline_text("staged body", "text/plain"),
        },
        op_ctx(),
    )
    .await
    .context("append staged write")?;
    append_staged_lifecycle(db, session.id).await?;
    let hidden = db
        .resolve_path(
            workspace,
            &path("/staged/hello.txt")?,
            DbReadCtx::autonomous(),
        )
        .await;
    ensure!(
        hidden.is_err_and(|error| error.code == ErrorCode::NotFound),
        "open staged node was visible in the committed tree"
    );
    let (committed, replayed_commit) = tokio::join!(
        db.commit_staged(session.id, op_ctx()),
        db.commit_staged(session.id, op_ctx())
    );
    let committed = committed.context("commit staging session")?;
    let replayed_commit = replayed_commit.context("concurrent staging commit replay")?;
    ensure!(
        committed == replayed_commit,
        "concurrent staging commit replay changed result"
    );
    ensure!(
        db.commit_staged(session.id, op_ctx())
            .await
            .context("sequential staging commit replay")?
            == committed,
        "sequential staging commit replay changed result"
    );
    ensure!(
        committed.operations.len() == 5,
        "staging commit omitted operation results"
    );
    db.resolve_path(
        workspace,
        &path("/staged/moved.txt")?,
        DbReadCtx::autonomous(),
    )
    .await
    .context("resolve committed staged file")?;
    let operation_log = db
        .query_ops(workspace, OpFilter::new(), DbReadCtx::autonomous())
        .await
        .context("read staging operation log")?;
    ensure!(
        operation_log
            .iter()
            .filter(|entry| entry.op == OpKind::Commit)
            .count()
            == 1,
        "staging replay wrote more than one commit marker"
    );
    Ok(())
}

pub(crate) async fn db_v2_staging_rollback_contract(db: &dyn DbAdapter) -> Result<()> {
    let workspace = Uuid::new_v4();
    let ttl = Duration::from_mins(5);
    let atomic_file = db
        .create_node(
            workspace,
            None,
            "atomic-existing.txt",
            NodeKind::File,
            Some(NewRevision::inline_text("v1", "text/plain")),
            op_ctx(),
        )
        .await
        .context("create atomic rollback fixture")?;
    let original_revision = db
        .read_current(atomic_file.id, DbReadCtx::autonomous())
        .await
        .context("read atomic rollback base")?;
    let original_revision = expect_versioned_content(original_revision)?;
    db.write_content(
        atomic_file.id,
        NewRevision::inline_text("v2", "text/plain").with_base_revision(original_revision.id),
        op_ctx(),
    )
    .await
    .context("advance atomic rollback fixture")?;
    let rollback_session = db
        .begin_staging(workspace, ttl, op_ctx())
        .await
        .context("begin rollback staging session")?;
    db.append_staged(
        rollback_session.id,
        Uuid::new_v4(),
        StagedOp::Write {
            path: path("/must-rollback.txt")?,
            revision: NewRevision::inline_text("temporary", "text/plain"),
        },
        op_ctx(),
    )
    .await
    .context("append rollback first write")?;
    db.append_staged(
        rollback_session.id,
        Uuid::new_v4(),
        StagedOp::Write {
            path: path("/atomic-existing.txt")?,
            revision: NewRevision::inline_text("stale", "text/plain")
                .with_base_revision(original_revision.id),
        },
        op_ctx(),
    )
    .await
    .context("append rollback stale write")?;
    let log_count_before = db
        .query_ops(workspace, OpFilter::new(), DbReadCtx::autonomous())
        .await
        .context("count operation log before failed staging commit")?
        .len();
    let Err(stale) = db.commit_staged(rollback_session.id, op_ctx()).await else {
        bail!("stale staged commit unexpectedly succeeded");
    };
    ensure!(
        stale.code == ErrorCode::Conflict,
        "stale staged commit returned {}",
        stale.code
    );
    ensure!(
        db.resolve_path(
            workspace,
            &path("/must-rollback.txt")?,
            DbReadCtx::autonomous(),
        )
        .await
        .is_err_and(|error| error.code == ErrorCode::NotFound),
        "failed staging commit left a partial node"
    );
    let log_count_after = db
        .query_ops(workspace, OpFilter::new(), DbReadCtx::autonomous())
        .await
        .context("count operation log after failed staging commit")?
        .len();
    ensure!(
        log_count_before == log_count_after,
        "failed staging commit left partial operation logs"
    );
    ensure!(
        db.get_staging(rollback_session.id, DbReadCtx::autonomous())
            .await
            .context("read failed staging session")?
            .status
            == StagingStatus::Open,
        "failed staging commit changed the session state"
    );
    abort_staging_is_terminal(db, rollback_session.id).await?;
    Ok(())
}

pub(crate) async fn abort_staging_is_terminal(db: &dyn DbAdapter, session_id: Uuid) -> Result<()> {
    db.abort_staged(session_id, op_ctx())
        .await
        .context("abort failed staging session")?;
    db.abort_staged(session_id, op_ctx())
        .await
        .context("replay staging abort")?;
    ensure!(
        db.commit_staged(session_id, op_ctx())
            .await
            .is_err_and(|error| error.code == ErrorCode::Conflict),
        "aborted staging session was committed"
    );
    Ok(())
}

pub(crate) async fn db_v2_staging_path_rollback_contract(db: &dyn DbAdapter) -> Result<()> {
    let workspace = Uuid::new_v4();
    let session = db
        .begin_staging(workspace, Duration::from_mins(5), op_ctx())
        .await
        .context("begin path-failure staging session")?;
    db.append_staged(
        session.id,
        Uuid::new_v4(),
        StagedOp::Write {
            path: path("/must-not-survive.txt")?,
            revision: NewRevision::inline_text("temporary", "text/plain"),
        },
        op_ctx(),
    )
    .await
    .context("append path rollback first write")?;
    db.append_staged(
        session.id,
        Uuid::new_v4(),
        StagedOp::Write {
            path: path("/missing/child.txt")?,
            revision: NewRevision::inline_text("unreachable", "text/plain"),
        },
        op_ctx(),
    )
    .await
    .context("append path rollback missing-parent write")?;
    let log_count_before = db
        .query_ops(workspace, OpFilter::new(), DbReadCtx::autonomous())
        .await
        .context("count operation log before path failure")?
        .len();
    let error = db
        .commit_staged(session.id, op_ctx())
        .await
        .expect_err("missing staged parent must fail the whole commit");
    ensure!(
        error.code == ErrorCode::NotFound && error.path.as_deref() == Some("/missing"),
        "missing staged parent returned an unstable structured error: {error:?}"
    );
    ensure!(
        db.resolve_path(
            workspace,
            &path("/must-not-survive.txt")?,
            DbReadCtx::autonomous(),
        )
        .await
        .is_err_and(|error| error.code == ErrorCode::NotFound),
        "path failure left a partial staged node"
    );
    ensure!(
        db.query_ops(workspace, OpFilter::new(), DbReadCtx::autonomous())
            .await
            .context("count operation log after path failure")?
            .len()
            == log_count_before,
        "path failure left partial operation logs"
    );
    ensure!(
        db.get_staging(session.id, DbReadCtx::autonomous())
            .await
            .context("read path-failure staging session")?
            .status
            == StagingStatus::Open,
        "path failure changed the staging session state"
    );
    db.abort_staged(session.id, op_ctx())
        .await
        .context("abort path-failure staging session")?;
    Ok(())
}

pub(crate) async fn db_v2_staging_expiry_contract(db: &dyn DbAdapter) -> Result<()> {
    let workspace = Uuid::new_v4();
    let ttl = Duration::from_mins(5);
    let expiring_session = db
        .begin_staging(workspace, ttl, op_ctx())
        .await
        .context("begin expiring staging session")?;
    db.expire_staging(
        expiring_session.id,
        expiring_session.expires_at + chrono::Duration::seconds(1),
        op_ctx(),
    )
    .await
    .context("expire staging session")?;
    db.expire_staging(
        expiring_session.id,
        expiring_session.expires_at + chrono::Duration::seconds(2),
        op_ctx(),
    )
    .await
    .context("replay staging expiry")?;
    ensure!(
        db.get_staging(expiring_session.id, DbReadCtx::autonomous())
            .await
            .context("read expired staging session")?
            .status
            == StagingStatus::Aborted,
        "expired staging session did not become aborted"
    );
    ensure!(
        db.commit_staged(expiring_session.id, op_ctx())
            .await
            .is_err_and(|error| error.code == ErrorCode::Conflict),
        "expired staging session was committed"
    );
    Ok(())
}

pub(crate) async fn db_v2_upload_commit_contract(db: &dyn DbAdapter) -> Result<()> {
    let workspace = Uuid::new_v4();
    let expiry = chrono::Utc::now() + chrono::Duration::minutes(5);
    let hash = "c".repeat(64);
    let upload_id = Uuid::new_v4();
    let upload = NewUpload::builder()
        .id(upload_id)
        .workspace_id(workspace)
        .path(path("/uploaded.bin")?)
        .staging_key(NewUpload::canonical_staging_key(workspace, upload_id))
        .expected_hash(hash.clone())
        .expected_size(7)
        .mime_type("application/octet-stream".to_string())
        .expires_at(expiry)
        .build();
    let pending = db
        .create_upload(
            upload.clone(),
            op_ctx().with_idempotency_key("v2-upload-request"),
        )
        .await
        .context("create upload request")?;
    let replayed_upload = db
        .create_upload(upload, op_ctx().with_idempotency_key("v2-upload-request"))
        .await
        .context("replay upload request")?;
    ensure!(
        pending == replayed_upload,
        "upload request replay changed result"
    );
    let revision = managed_external_revision(&hash, 7, "application/octet-stream", None);
    let (upload_commit, replayed_upload_commit) = tokio::join!(
        db.commit_upload(upload_id, revision.clone(), op_ctx()),
        db.commit_upload(upload_id, revision, op_ctx()),
    );
    let upload_commit = upload_commit.context("commit upload request")?;
    let replayed_upload_commit = replayed_upload_commit.context("concurrent upload replay")?;
    ensure!(
        upload_commit == replayed_upload_commit,
        "upload commit replay changed result"
    );
    ensure!(
        db.get_upload(upload_id, DbReadCtx::autonomous())
            .await
            .context("read committed upload")?
            .status
            == UploadStatus::Committed,
        "upload request did not reach committed state"
    );
    Ok(())
}

pub(crate) async fn db_v2_upload_terminal_contract(db: &dyn DbAdapter) -> Result<()> {
    let workspace = Uuid::new_v4();
    let expiry = chrono::Utc::now() + chrono::Duration::minutes(5);
    let aborted_upload_id = Uuid::new_v4();
    db.create_upload(
        NewUpload::builder()
            .id(aborted_upload_id)
            .workspace_id(workspace)
            .path(path("/aborted-upload.bin")?)
            .staging_key(NewUpload::canonical_staging_key(
                workspace,
                aborted_upload_id,
            ))
            .expected_hash("a".repeat(64))
            .expected_size(1)
            .mime_type("application/octet-stream".to_string())
            .expires_at(expiry)
            .build(),
        op_ctx(),
    )
    .await
    .context("create abortable upload")?;
    db.abort_upload(aborted_upload_id, op_ctx())
        .await
        .context("abort upload")?;
    db.abort_upload(aborted_upload_id, op_ctx())
        .await
        .context("replay upload abort")?;
    ensure!(
        db.get_upload(aborted_upload_id, DbReadCtx::autonomous())
            .await
            .context("read aborted upload")?
            .status
            == UploadStatus::Aborted,
        "aborted upload did not reach aborted state"
    );
    ensure!(
        db.commit_upload(
            aborted_upload_id,
            managed_external_revision(&"a".repeat(64), 1, "application/octet-stream", None),
            op_ctx(),
        )
        .await
        .is_err_and(|error| error.code == ErrorCode::Conflict),
        "aborted upload was committed"
    );

    let expired_upload_id = Uuid::new_v4();
    db.create_upload(
        NewUpload::builder()
            .id(expired_upload_id)
            .workspace_id(workspace)
            .path(path("/expired-upload.bin")?)
            .staging_key(NewUpload::canonical_staging_key(
                workspace,
                expired_upload_id,
            ))
            .expected_hash("b".repeat(64))
            .expected_size(1)
            .mime_type("application/octet-stream".to_string())
            .expires_at(expiry)
            .build(),
        op_ctx(),
    )
    .await
    .context("create expiring upload")?;
    db.expire_upload(
        expired_upload_id,
        expiry + chrono::Duration::seconds(1),
        op_ctx(),
    )
    .await
    .context("expire upload")?;
    db.expire_upload(
        expired_upload_id,
        expiry + chrono::Duration::seconds(2),
        op_ctx(),
    )
    .await
    .context("replay upload expiry")?;
    ensure!(
        db.get_upload(expired_upload_id, DbReadCtx::autonomous())
            .await
            .context("read expired upload")?
            .status
            == UploadStatus::Aborted,
        "expired upload did not become aborted"
    );
    ensure!(
        db.commit_upload(
            expired_upload_id,
            managed_external_revision(&"b".repeat(64), 1, "application/octet-stream", None),
            op_ctx(),
        )
        .await
        .is_err_and(|error| error.code == ErrorCode::Conflict),
        "expired upload was committed"
    );
    Ok(())
}

pub(crate) async fn db_v2_upload_mismatch_contract(db: &dyn DbAdapter) -> Result<()> {
    let workspace = Uuid::new_v4();
    let expiry = chrono::Utc::now() + chrono::Duration::minutes(5);
    let mismatched_upload_id = Uuid::new_v4();
    db.create_upload(
        NewUpload::builder()
            .id(mismatched_upload_id)
            .workspace_id(workspace)
            .path(path("/mismatched-upload.bin")?)
            .staging_key(NewUpload::canonical_staging_key(
                workspace,
                mismatched_upload_id,
            ))
            .expected_hash("8".repeat(64))
            .expected_size(1)
            .mime_type("application/octet-stream".to_string())
            .expires_at(expiry)
            .build(),
        op_ctx(),
    )
    .await
    .context("create mismatched upload")?;
    let Err(mismatch) = db
        .commit_upload(
            mismatched_upload_id,
            managed_external_revision(&"9".repeat(64), 1, "application/octet-stream", None),
            op_ctx(),
        )
        .await
    else {
        bail!("mismatched upload finalize unexpectedly succeeded");
    };
    ensure!(
        mismatch.code == ErrorCode::Conflict,
        "mismatched upload finalize returned {}",
        mismatch.code
    );
    ensure!(
        db.get_upload(mismatched_upload_id, DbReadCtx::autonomous())
            .await
            .context("read mismatched upload")?
            .status
            == UploadStatus::Pending,
        "failed upload finalize changed the request state"
    );
    Ok(())
}

pub(crate) async fn assert_reference_expiry_contract(
    db: &dyn DbAdapter,
    candidates: &[String],
    lease: &ObjectLease,
    session_expires_at: chrono::DateTime<chrono::Utc>,
    upload_expires_at: chrono::DateTime<chrono::Utc>,
    committed_hash: &str,
) -> Result<()> {
    let after_lease_expiry = db
        .referenced_object_keys(
            candidates,
            lease.expires_at + chrono::Duration::seconds(1),
            DbReadCtx::autonomous(),
        )
        .await
        .context("query protected keys after lease expiry")?;
    ensure!(
        !after_lease_expiry.contains(&lease.content_key),
        "expired object lease still protected its key"
    );
    let after_request_expiry =
        session_expires_at.max(upload_expires_at) + chrono::Duration::seconds(1);
    let terminal_protected = db
        .referenced_object_keys(candidates, after_request_expiry, DbReadCtx::autonomous())
        .await
        .context("query protected keys after request expiry")?;
    ensure!(
        terminal_protected == vec![format!("content/{committed_hash}")],
        "expired staging/upload requests still protected keys: {terminal_protected:?}"
    );
    Ok(())
}

pub(crate) async fn db_v2_reference_contract(db: &dyn DbAdapter) -> Result<()> {
    let workspace = Uuid::new_v4();
    let expiry = chrono::Utc::now() + chrono::Duration::minutes(5);
    let ttl = Duration::from_mins(5);
    let hash = "c".repeat(64);
    create_managed_reference(db, workspace, &hash).await?;
    let staged_hash = "d".repeat(64);
    let protected_session = db
        .begin_staging(workspace, ttl, op_ctx())
        .await
        .context("begin GC-protected staging session")?;
    db.append_staged(
        protected_session.id,
        Uuid::new_v4(),
        StagedOp::Write {
            path: path("/protected.bin")?,
            revision: managed_external_revision(&staged_hash, 1, "application/octet-stream", None),
        },
        op_ctx(),
    )
    .await
    .context("append GC-protected staged object")?;
    let pending_upload_id = Uuid::new_v4();
    let pending_upload = NewUpload::builder()
        .id(pending_upload_id)
        .workspace_id(workspace)
        .path(path("/pending.bin")?)
        .staging_key(NewUpload::canonical_staging_key(
            workspace,
            pending_upload_id,
        ))
        .expected_hash("f".repeat(64))
        .expected_size(1)
        .mime_type("application/octet-stream".to_string())
        .expires_at(expiry)
        .build();
    let pending_upload = db
        .create_upload(pending_upload, op_ctx())
        .await
        .context("create GC-protected pending upload")?;
    let lease_hash = "e".repeat(64);
    let lease_created = chrono::Utc::now();
    let lease = ObjectLease::new(
        Uuid::new_v4(),
        workspace,
        format!("content/{lease_hash}"),
        lease_created + chrono::Duration::minutes(2),
        lease_created,
    );
    db.acquire_object_lease(lease.clone(), op_ctx())
        .await
        .context("acquire object lease")?;
    db.acquire_object_lease(lease.clone(), op_ctx())
        .await
        .context("replay object lease acquisition")?;
    let candidates = vec![
        format!("content/{hash}"),
        format!("content/{staged_hash}"),
        pending_upload.staging_key.clone(),
        lease.content_key.clone(),
        "content/orphan".to_string(),
    ];
    let protected = db
        .referenced_object_keys(&candidates, chrono::Utc::now(), DbReadCtx::autonomous())
        .await
        .context("query protected object keys")?;
    let expected_protected = vec![
        format!("content/{hash}"),
        format!("content/{staged_hash}"),
        lease.content_key.clone(),
        pending_upload.staging_key.clone(),
    ];
    ensure!(
        protected == expected_protected,
        "reference query returned {protected:?}"
    );
    assert_reference_expiry_contract(
        db,
        &candidates,
        &lease,
        protected_session.expires_at,
        pending_upload.expires_at,
        &hash,
    )
    .await?;
    db.release_object_lease(lease.id, op_ctx())
        .await
        .context("release object lease")?;
    db.release_object_lease(lease.id, op_ctx())
        .await
        .context("replay object lease release")?;
    Ok(())
}

pub(crate) async fn db_v2_reference_batch_contract(db: &dyn DbAdapter) -> Result<()> {
    // 空批直接返回空结果（不触库也是合法实现——契约只约束结果形状）
    let empty = db
        .referenced_object_keys(&[], chrono::Utc::now(), DbReadCtx::autonomous())
        .await
        .context("query empty object-reference batch")?;
    ensure!(empty.is_empty(), "empty batch returned {empty:?}");
    let oversized = (0..=256)
        .map(|index| format!("content/{index:064x}"))
        .collect::<Vec<_>>();
    let Err(error) = db
        .referenced_object_keys(&oversized, chrono::Utc::now(), DbReadCtx::autonomous())
        .await
    else {
        bail!("oversized object-reference batch unexpectedly succeeded");
    };
    ensure!(
        error.code == ErrorCode::InvalidInput,
        "oversized object-reference batch returned {}",
        error.code
    );
    Ok(())
}

/// current_only：staged write 的显式 base 在 append 时即结构化拒绝（schema/0005 §3.3
/// 的双层校验之 adapter 层）；拒绝不污染会话——其余 op 照常原子提交。
pub(crate) async fn db_v2_staging_explicit_base_rejected_contract(
    db: &dyn DbAdapter,
) -> Result<()> {
    let workspace = Uuid::new_v4();
    let session = db
        .begin_staging(workspace, Duration::from_mins(5), op_ctx())
        .await
        .context("begin current_only staging session")?;
    let Err(explicit_base) = db
        .append_staged(
            session.id,
            Uuid::new_v4(),
            StagedOp::Write {
                path: path("/staged-with-base.txt")?,
                revision: NewRevision::inline_text("pinned", "text/plain")
                    .with_base_revision(Uuid::new_v4()),
            },
            op_ctx(),
        )
        .await
    else {
        bail!("current_only staged write with an explicit base unexpectedly succeeded");
    };
    ensure!(
        explicit_base.code == ErrorCode::Unsupported,
        "current_only staged write with base returned {}",
        explicit_base.code
    );
    db.append_staged(
        session.id,
        Uuid::new_v4(),
        StagedOp::Mkdir {
            path: path("/staged-ok")?,
            parents: false,
        },
        op_ctx(),
    )
    .await
    .context("append after a rejected staged write")?;
    let committed = db
        .commit_staged(session.id, op_ctx())
        .await
        .context("commit after a rejected staged write")?;
    ensure!(
        committed.operations.len() == 1,
        "rejected staged write polluted the commit"
    );
    db.resolve_path(workspace, &path("/staged-ok")?, DbReadCtx::autonomous())
        .await
        .context("resolve the committed staged directory")?;
    Ok(())
}

pub(crate) async fn db_v2_state_machine_contract(db: &dyn DbAdapter) -> Result<()> {
    db_v2_staging_commit_contract(db).await?;
    // 0022 Phase 5：stale-CAS 回滚是 revision 链语义，只在 full 执行；current_only
    // 用等长的「显式 base 拒绝 + 会话不受污染」断言替代（0019 §7：不整组跳过）。
    match db.revision_chain() {
        RevisionChain::Full => db_v2_staging_rollback_contract(db).await?,
        RevisionChain::CurrentOnly => db_v2_staging_explicit_base_rejected_contract(db).await?,
    }
    db_v2_staging_path_rollback_contract(db).await?;
    db_v2_staging_expiry_contract(db).await?;
    db_v2_upload_commit_contract(db).await?;
    db_v2_upload_terminal_contract(db).await?;
    db_v2_upload_mismatch_contract(db).await?;
    db_v2_reference_contract(db).await?;
    db_v2_reference_batch_contract(db).await
}
