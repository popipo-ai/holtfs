//! P2 lifecycle orchestration for persistent staging, browser uploads, borrowed objects, and GC.
//!
//! This module contains cross-port mechanisms that do not belong in either adapter. Database state
//! remains authoritative; storage operations are protected by pending rows, staged rows, or
//! expiring object leases until an atomic database commit makes the object reachable.

use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    num::NonZeroU64,
    time::Duration,
};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use uuid::Uuid;

use crate::{
    ErrorCode, FsError,
    capabilities::RevisionChain,
    fs::{WorkspaceFs, WriteOpts},
    ops,
    path::WorkspacePath,
    types::{
        AdoptMode, ContentOwnership, DbReadCtx, GcFailure, GcOptions, GcReport, IntegrityStatus,
        NewRevision, NewUpload, Node, ObjectLease, ObjectLocator, OpCtx, RevisionContent,
        RevisionStatus, StagedCommit, StagedOp, StagedOpRecord, StagingSessionInfo, StagingStatus,
        UploadRequest, UploadStatus, UploadTicket,
    },
};

/// A persisted multi-operation write session whose changes remain invisible until commit.
#[derive(Clone)]
pub struct StagingSession {
    fs: WorkspaceFs,
    session_id: Uuid,
    expires_at: DateTime<Utc>,
}

impl fmt::Debug for StagingSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StagingSession")
            .field("session_id", &self.session_id)
            .field("workspace_id", &self.fs.ws)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl StagingSession {
    /// Stable persisted session identifier.
    #[must_use]
    pub fn id(&self) -> Uuid {
        self.session_id
    }

    /// Persisted commit deadline.
    #[must_use]
    pub fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// Read the current persisted state, including a replayable terminal result.
    pub async fn info(&self) -> Result<StagingSessionInfo, FsError> {
        let info = self
            .fs
            .db
            .get_staging(self.session_id, DbReadCtx::autonomous())
            .await?;
        if info.workspace_id != self.fs.ws {
            return Err(FsError::new(
                ErrorCode::Internal,
                "staging session belongs to a different workspace",
            ));
        }
        Ok(info)
    }

    /// Stage a complete file create/overwrite using the same content policy as [`WorkspaceFs`].
    ///
    /// current_only 档位的显式 `base_revision_id` 在任何副作用（lease/对象写入/
    /// staged 追加）之前返回 `unsupported`（0019 §4）。
    pub async fn write(
        &self,
        path: &WorkspacePath,
        content: Bytes,
        opts: WriteOpts,
    ) -> Result<StagedOpRecord, FsError> {
        self.fs.reject_explicit_base(&opts)?;
        self.ensure_open().await?;
        let revision = ops::prepare_write_revision(
            path,
            &content,
            &opts,
            self.fs.options.inline_threshold(),
            self.fs.options.max_file_size(),
        )?;
        self.append_write(path, content, revision).await
    }

    /// Stage an unambiguous text replacement and pin the observed committed revision as CAS base.
    pub async fn edit(
        &self,
        path: &WorkspacePath,
        old: &str,
        new: &str,
        opts: WriteOpts,
    ) -> Result<StagedOpRecord, FsError> {
        self.ensure_open().await?;
        let (content, opts) = self
            .fs
            .prepare_edit(path, old, new, opts, DbReadCtx::autonomous())
            .await?;
        let revision = ops::prepare_write_revision(
            path,
            &content,
            &opts,
            self.fs.options.inline_threshold(),
            self.fs.options.max_file_size(),
        )?;
        self.append_write(path, content, revision).await
    }

    /// Stage a directory creation.
    pub async fn mkdir(
        &self,
        path: &WorkspacePath,
        parents: bool,
    ) -> Result<StagedOpRecord, FsError> {
        self.append(StagedOp::Mkdir {
            path: path.clone(),
            parents,
        })
        .await
    }

    /// Stage a move or rename.
    pub async fn r#move(
        &self,
        source: &WorkspacePath,
        destination: &WorkspacePath,
    ) -> Result<StagedOpRecord, FsError> {
        self.append(StagedOp::Move {
            source: source.clone(),
            destination: destination.clone(),
        })
        .await
    }

    /// Stage a soft delete.
    pub async fn remove(
        &self,
        path: &WorkspacePath,
        recursive: bool,
    ) -> Result<StagedOpRecord, FsError> {
        self.append(StagedOp::Delete {
            path: path.clone(),
            recursive,
        })
        .await
    }

    /// Stage restoration of a soft-deleted node.
    pub async fn restore(&self, path: &WorkspacePath) -> Result<StagedOpRecord, FsError> {
        self.append(StagedOp::Restore { path: path.clone() }).await
    }

    /// Atomically publish all operations in ordinal order. Replays return the first result.
    pub async fn commit(&self) -> Result<StagedCommit, FsError> {
        self.ensure_open_or_committed().await?;
        self.fs
            .db
            .commit_staged(self.session_id, self.fs.write_context())
            .await
    }

    /// Abort an open session. Replaying an abort is a no-op.
    pub async fn abort(&self) -> Result<(), FsError> {
        self.fs
            .db
            .abort_staged(self.session_id, OpCtx::autonomous(self.fs.actor.clone()))
            .await
    }

    async fn append_write(
        &self,
        path: &WorkspacePath,
        content: Bytes,
        revision: NewRevision,
    ) -> Result<StagedOpRecord, FsError> {
        let lease_id = if let RevisionContent::External { content_key } = &revision.content {
            let lease_id = Uuid::new_v4();
            let now = Utc::now();
            let lease = ObjectLease::new(
                lease_id,
                self.fs.ws,
                content_key.clone(),
                self.expires_at,
                now,
            );
            self.fs
                .db
                .acquire_object_lease(lease, OpCtx::autonomous(self.fs.actor.clone()))
                .await?;
            self.fs
                .storage
                .put(
                    &ObjectLocator::managed(content_key.clone())?,
                    content,
                    &revision.mime_type,
                )
                .await?;
            Some(lease_id)
        } else {
            None
        };

        let result = self
            .append_after_open_check(StagedOp::Write {
                path: path.clone(),
                revision,
            })
            .await;
        if result.is_ok() {
            if let Some(lease_id) = lease_id {
                self.release_lease_after_publish(lease_id).await;
            }
        }
        result
    }

    async fn append(&self, operation: StagedOp) -> Result<StagedOpRecord, FsError> {
        self.ensure_open().await?;
        self.append_after_open_check(operation).await
    }

    async fn append_after_open_check(
        &self,
        operation: StagedOp,
    ) -> Result<StagedOpRecord, FsError> {
        self.fs
            .db
            .append_staged(
                self.session_id,
                Uuid::new_v4(),
                operation,
                OpCtx::autonomous(self.fs.actor.clone()),
            )
            .await
    }

    async fn ensure_open(&self) -> Result<(), FsError> {
        let info = self.info().await?;
        if info.status != StagingStatus::Open {
            return Err(FsError::new(
                ErrorCode::Conflict,
                format!("staging session {} is {}", self.session_id, info.status),
            ));
        }
        if info.expires_at <= Utc::now() {
            self.fs
                .db
                .expire_staging(
                    self.session_id,
                    Utc::now(),
                    OpCtx::autonomous(self.fs.actor.clone()),
                )
                .await?;
            return Err(FsError::new(
                ErrorCode::Conflict,
                format!("staging session {} has expired", self.session_id),
            ));
        }
        Ok(())
    }

    async fn ensure_open_or_committed(&self) -> Result<(), FsError> {
        let info = self.info().await?;
        match info.status {
            StagingStatus::Committed => Ok(()),
            StagingStatus::Aborted => Err(FsError::new(
                ErrorCode::Conflict,
                format!("staging session {} is aborted", self.session_id),
            )),
            StagingStatus::Open if info.expires_at > Utc::now() => Ok(()),
            StagingStatus::Open => {
                self.fs
                    .db
                    .expire_staging(
                        self.session_id,
                        Utc::now(),
                        OpCtx::autonomous(self.fs.actor.clone()),
                    )
                    .await?;
                Err(FsError::new(
                    ErrorCode::Conflict,
                    format!("staging session {} has expired", self.session_id),
                ))
            }
        }
    }

    async fn release_lease_after_publish(&self, lease_id: Uuid) {
        if let Err(error) = self
            .fs
            .db
            .release_object_lease(lease_id, OpCtx::autonomous(self.fs.actor.clone()))
            .await
        {
            tracing::warn!(
                lease_id = %lease_id,
                error_code = %error.code,
                "failed to release published staging object lease; expiry will converge it"
            );
        }
    }
}

impl WorkspaceFs {
    /// Create a persistent multi-operation session.
    pub async fn stage(
        &self,
        ttl: Duration,
        idempotency_key: Option<&str>,
    ) -> Result<StagingSession, FsError> {
        if ttl.is_zero() {
            return Err(
                FsError::new(ErrorCode::InvalidInput, "staging TTL must be non-zero")
                    .with_constraint("staging_ttl"),
            );
        }
        if ttl > self.options.limits().staging_ttl {
            return Err(FsError::new(
                ErrorCode::QuotaExceeded,
                "requested staging TTL exceeds the configured staging_ttl limit",
            )
            .with_constraint("staging_ttl"));
        }
        let mut context = OpCtx::autonomous(self.actor.clone());
        if let Some(key) = idempotency_key {
            context = context.with_idempotency_key(key);
        }
        let info = self.db.begin_staging(self.ws, ttl, context).await?;
        Ok(StagingSession {
            fs: self.clone(),
            session_id: info.id,
            expires_at: info.expires_at,
        })
    }

    /// Attach to an already persisted session, including one in a terminal state.
    ///
    /// The database is authoritative for session state, so a handle can always be rebuilt from
    /// a session id. Callers that cache handles rely on this to keep replaying `commit` / `abort`
    /// and reading `info` after dropping their cache entry.
    pub async fn attach_staging(&self, session_id: Uuid) -> Result<StagingSession, FsError> {
        let info = self
            .db
            .get_staging(session_id, DbReadCtx::autonomous())
            .await?;
        if info.workspace_id != self.ws {
            return Err(FsError::not_found(format!("staging session {session_id}")));
        }
        Ok(StagingSession {
            fs: self.clone(),
            session_id: info.id,
            expires_at: info.expires_at,
        })
    }

    /// Persist a browser-upload request and return its presigned PUT authorization.
    ///
    /// current_only 档位的显式 `base_revision_id` 在任何副作用（pending 行插入、
    /// URL 签发）之前返回 `unsupported`（0019 §4）。
    #[allow(clippy::too_many_arguments)]
    pub async fn request_upload(
        &self,
        path: &WorkspacePath,
        expected_sha256: &str,
        expected_size: u64,
        mime_type: &str,
        ttl: Duration,
        opts: WriteOpts,
    ) -> Result<UploadTicket, FsError> {
        self.reject_explicit_base(&opts)?;
        if opts
            .mime_type
            .as_deref()
            .is_some_and(|option_mime| option_mime != mime_type)
        {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "request_upload mime_type conflicts with WriteOpts.mime_type",
            ));
        }
        if expected_size > self.options.max_file_size().get() {
            return Err(FsError::new(
                ErrorCode::QuotaExceeded,
                format!(
                    "expected upload size {expected_size} exceeds the {}-byte max_file_size limit",
                    self.options.max_file_size().get()
                ),
            )
            .with_path(path.as_str())
            .with_constraint("max_file_size"));
        }
        if ttl > self.options.limits().upload_ttl {
            return Err(FsError::new(
                ErrorCode::QuotaExceeded,
                "requested upload TTL exceeds the configured upload_ttl limit",
            )
            .with_constraint("upload_ttl"));
        }
        if !self.storage.capabilities().presign_put {
            return Err(FsError::unsupported(
                "request_upload (presign PUT)",
                "current storage backend",
            ));
        }

        let now = Utc::now();
        let expires_at = future_deadline(now, ttl, "upload_ttl")?;
        let upload_id = Uuid::new_v4();
        let upload = NewUpload {
            id: upload_id,
            workspace_id: self.ws,
            path: path.clone(),
            staging_key: NewUpload::canonical_staging_key(self.ws, upload_id),
            expected_hash: expected_sha256.to_string(),
            expected_size,
            mime_type: mime_type.to_string(),
            base_revision_id: opts.base_revision_id,
            expires_at,
        };
        upload.validate()?;
        let mut context = OpCtx::autonomous(self.actor.clone());
        if let Some(key) = opts.idempotency_key {
            context = context.with_idempotency_key(key);
        }
        let request = self.db.create_upload(upload, context).await?;
        let remaining = remaining_ttl(request.expires_at, Utc::now(), "upload_ttl")?;
        let url = self
            .storage
            .presign_put(
                &ObjectLocator::managed(request.staging_key.clone())?,
                remaining,
            )
            .await?;
        Ok(UploadTicket::new(
            request.id,
            url,
            BTreeMap::new(),
            request.expires_at,
        ))
    }

    /// Verify and atomically publish a browser-upload request.
    pub async fn finalize_upload(&self, upload_id: Uuid) -> Result<Node, FsError> {
        let request = self.load_upload_for_workspace(upload_id).await?;
        if request.expected_size > self.options.max_file_size().get() {
            return Err(FsError::new(
                ErrorCode::QuotaExceeded,
                "persisted upload exceeds the configured max_file_size limit",
            )
            .with_path(request.path.as_str())
            .with_constraint("max_file_size"));
        }
        match request.status {
            UploadStatus::Committed => return self.upload_result_node(&request).await,
            UploadStatus::Aborted => {
                return Err(FsError::new(
                    ErrorCode::Conflict,
                    format!("upload request {upload_id} is aborted"),
                ));
            }
            UploadStatus::Pending => {}
        }
        if request.expires_at <= Utc::now() {
            self.db
                .expire_upload(upload_id, Utc::now(), OpCtx::autonomous(self.actor.clone()))
                .await?;
            return Err(FsError::new(
                ErrorCode::Conflict,
                format!("upload request {upload_id} has expired"),
            ));
        }

        let content_key = match self.verify_upload_object(&request).await {
            Ok(content_key) => content_key,
            Err(error) => return self.recover_upload_race(upload_id, error).await,
        };
        self.publish_verified_upload(&request, content_key).await
    }

    async fn verify_upload_object(&self, request: &UploadRequest) -> Result<String, FsError> {
        let staging = ObjectLocator::managed(request.staging_key.clone())?;
        let object = self.storage.head(&staging).await?;
        if object.size_bytes != request.expected_size {
            return Err(FsError::new(
                ErrorCode::Conflict,
                format!(
                    "uploaded object size {} does not match expected size {}",
                    object.size_bytes, request.expected_size
                ),
            )
            .with_constraint("expected_size"));
        }
        let stream = self.storage.get_stream(&staging).await?;
        let digest = ops::digest_stream(stream, stream_limit(request.expected_size)).await?;
        if digest.size_bytes != request.expected_size {
            return Err(FsError::new(
                ErrorCode::Conflict,
                "uploaded object size changed during verification",
            )
            .with_constraint("expected_size"));
        }
        if digest.sha256 != request.expected_hash {
            return Err(FsError::new(
                ErrorCode::Conflict,
                "uploaded object sha256 does not match the declared digest",
            )
            .with_constraint("expected_sha256"));
        }
        Ok(format!("content/{}", request.expected_hash))
    }

    async fn publish_verified_upload(
        &self,
        request: &UploadRequest,
        content_key: String,
    ) -> Result<Node, FsError> {
        let lease_id = Uuid::new_v4();
        let now = Utc::now();
        let lease_expires_at = request.expires_at.max(ops::object_lease_deadline(now)?);
        self.db
            .acquire_object_lease(
                ObjectLease::new(
                    lease_id,
                    self.ws,
                    content_key.clone(),
                    lease_expires_at,
                    now,
                ),
                OpCtx::autonomous(self.actor.clone()),
            )
            .await?;
        let copy_from = ObjectLocator::managed(request.staging_key.clone())?;
        let copy_to = ObjectLocator::managed(content_key.clone())?;
        if let Err(error) = self.storage.copy(&copy_from, &copy_to).await {
            let recovered = self.recover_upload_race(request.id, error).await;
            if recovered.is_ok() {
                self.release_upload_lease(lease_id).await;
            }
            return recovered;
        }

        let size_bytes = i64::try_from(request.expected_size).map_err(|_| {
            FsError::new(
                ErrorCode::InvalidInput,
                "upload size exceeds the supported i64 range",
            )
        })?;
        let revision = NewRevision::new(
            request.base_revision_id,
            RevisionContent::External {
                content_key: content_key.clone(),
            },
            request.expected_hash.clone(),
            size_bytes,
            request.mime_type.clone(),
            RevisionStatus::Committed,
        );
        let committed = self
            .db
            .commit_upload(request.id, revision, self.write_context())
            .await?;
        self.release_upload_lease(lease_id).await;
        if let Err(error) = self.storage.delete(&copy_from).await {
            tracing::warn!(
                upload_id = %request.id,
                staging_key = %request.staging_key,
                error_code = %error.code,
                "upload committed but staging object cleanup failed; GC will converge it"
            );
        }
        // schema/0005 §3.3：current_only 返回 envelope 中的首次 Node 快照；
        // full 按既有路径回读当前节点。
        match committed.current_only_result {
            Some(receipt) => {
                receipt.validate()?;
                Ok(receipt.node)
            }
            None => {
                self.db
                    .get_node(self.ws, committed.commit.node_id, DbReadCtx::autonomous())
                    .await
            }
        }
    }

    /// Register a caller-owned external object without copying it.
    pub async fn adopt(
        &self,
        path: &WorkspacePath,
        key: &str,
        mode: AdoptMode,
        opts: WriteOpts,
    ) -> Result<Node, FsError> {
        // T2 门禁（在任何副作用前）：current_only 不接受显式 base。
        self.reject_explicit_base(&opts)?;
        mode.validate()?;
        reject_reserved_borrowed_key(key)?;

        let mut context = self.write_context();
        if let Some(idempotency_key) = opts.idempotency_key.clone() {
            context = context.with_idempotency_key(idempotency_key);
        }
        let borrowed = ObjectLocator::borrowed(key.to_string())?;
        let object = self.storage.head(&borrowed).await?;
        if object.size_bytes > self.options.max_file_size().get() {
            return Err(FsError::new(
                ErrorCode::QuotaExceeded,
                format!(
                    "adopted object size {} exceeds the {}-byte max_file_size limit",
                    object.size_bytes,
                    self.options.max_file_size().get()
                ),
            )
            .with_path(path.as_str())
            .with_constraint("max_file_size"));
        }
        let object_size = i64::try_from(object.size_bytes).map_err(|_| {
            FsError::new(
                ErrorCode::InvalidInput,
                "adopted object size exceeds the supported i64 range",
            )
        })?;
        let (hash, size_bytes, integrity) = match mode {
            AdoptMode::Verify => {
                let stream = self.storage.get_stream(&borrowed).await?;
                let digest = ops::digest_stream(stream, self.options.max_file_size()).await?;
                if digest.size_bytes != object.size_bytes {
                    return Err(FsError::new(
                        ErrorCode::Conflict,
                        "adopted object size changed during verification",
                    )
                    .with_constraint("adopt_size"));
                }
                (digest.sha256, object_size, IntegrityStatus::Verified)
            }
            AdoptMode::Declare { sha256, size_bytes } => {
                if object.size_bytes != size_bytes {
                    return Err(FsError::new(
                        ErrorCode::Conflict,
                        format!(
                            "adopted object size {} does not match declared size {size_bytes}",
                            object.size_bytes
                        ),
                    )
                    .with_constraint("adopt_size"));
                }
                (sha256, object_size, IntegrityStatus::Declared)
            }
        };
        let revision = NewRevision::new(
            opts.base_revision_id,
            RevisionContent::External {
                content_key: key.to_string(),
            },
            hash,
            size_bytes,
            opts.mime_type.unwrap_or_else(|| ops::guess_mime(path)),
            RevisionStatus::Committed,
        )
        .with_provenance(integrity, ContentOwnership::Borrowed);
        revision.validate_committed()?;
        ops::configure_file_write_idempotency(&mut context, self.ws, path, &revision);
        // D-impl-10：current_only 的有键请求在目标路径解析前预查首次回执（命中即
        // 返回首次快照，不重放写入）。
        if self.db.revision_chain() == RevisionChain::CurrentOnly
            && let (Some(key), Some(fingerprint)) = (
                context.idempotency_key.as_deref(),
                context.semantic_fingerprint(),
            )
            && let Some(node) = self
                .db
                .lookup_write_result(self.ws, key, fingerprint, DbReadCtx::autonomous())
                .await?
        {
            return Ok(node);
        }
        let target = ops::resolve_write_target(&*self.db, self.ws, path, &mut context).await?;
        ops::apply_write_target(&*self.db, self.ws, target, revision, context).await
    }

    /// Stream both managed prefixes and remove old objects that have no live DB reference.
    pub async fn gc_orphans(&self, options: GcOptions) -> Result<GcReport, FsError> {
        options.validate()?;
        if !self.storage.capabilities().list {
            return Err(FsError::unsupported(
                "gc_orphans (object listing)",
                "current storage backend",
            ));
        }
        let grace = chrono::TimeDelta::from_std(options.grace_period).map_err(|_| {
            FsError::new(
                ErrorCode::InvalidInput,
                "GC grace period exceeds the supported timestamp range",
            )
            .with_constraint("orphan_grace")
        })?;
        let now = Utc::now();
        let cutoff = now.checked_sub_signed(grace).ok_or_else(|| {
            FsError::new(
                ErrorCode::InvalidInput,
                "GC grace period underflows the supported timestamp range",
            )
            .with_constraint("orphan_grace")
        })?;
        let mut state = GcState::default();
        let mut batch = Vec::with_capacity(options.batch_size.get());

        for prefix in ["content/", "staging/"] {
            let mut stream = self.storage.list_stream(prefix);
            while let Some(item) = stream.next().await {
                let object = item?;
                if !object.key.starts_with(prefix) {
                    return Err(FsError::new(
                        ErrorCode::Backend,
                        format!(
                            "storage listing for {prefix:?} returned out-of-prefix key {:?}",
                            object.key
                        ),
                    ));
                }
                state.scanned_objects = checked_increment(state.scanned_objects, "GC scan count")?;
                if object.last_modified <= cutoff {
                    state.eligible_objects =
                        checked_increment(state.eligible_objects, "GC eligible count")?;
                    batch.push(object.key);
                    if batch.len() == options.batch_size.get() {
                        self.process_gc_batch(&options, now, &mut batch, &mut state)
                            .await?;
                    }
                }
            }
        }
        self.process_gc_batch(&options, now, &mut batch, &mut state)
            .await?;
        Ok(state.into_report())
    }

    /// Build GC options from the validated runtime defaults.
    pub fn default_gc_options(&self, dry_run: bool) -> Result<GcOptions, FsError> {
        let batch_size = std::num::NonZeroUsize::new(self.options.limits().gc_batch_size)
            .ok_or_else(|| {
                FsError::new(
                    ErrorCode::Internal,
                    "validated gc_batch_size unexpectedly became zero",
                )
                .with_constraint("gc_batch_size")
            })?;
        GcOptions::new(self.options.limits().orphan_grace, batch_size, dry_run)
    }

    async fn process_gc_batch(
        &self,
        options: &GcOptions,
        now: DateTime<Utc>,
        batch: &mut Vec<String>,
        state: &mut GcState,
    ) -> Result<(), FsError> {
        if batch.is_empty() {
            return Ok(());
        }
        let protected: HashSet<String> = self
            .db
            .referenced_object_keys(batch, now, DbReadCtx::autonomous())
            .await?
            .into_iter()
            .collect();
        for key in batch.drain(..) {
            if protected.contains(&key) {
                state.protected_objects =
                    checked_increment(state.protected_objects, "GC protected count")?;
            } else if options.dry_run {
                state.would_delete_keys.push(key);
            } else if let Err(error) = self
                .storage
                .delete(&ObjectLocator::managed(key.clone())?)
                .await
            {
                state.failures.push(GcFailure::new(key, error));
            } else {
                state.deleted_keys.push(key);
            }
        }
        Ok(())
    }

    async fn load_upload_for_workspace(&self, upload_id: Uuid) -> Result<UploadRequest, FsError> {
        let request = self
            .db
            .get_upload(upload_id, DbReadCtx::autonomous())
            .await?;
        if request.workspace_id != self.ws {
            return Err(FsError::not_found(format!("upload request {upload_id}")));
        }
        Ok(request)
    }

    async fn upload_result_node(&self, request: &UploadRequest) -> Result<Node, FsError> {
        let result = request.result.as_ref().ok_or_else(|| {
            FsError::new(
                ErrorCode::Internal,
                "committed upload request has no persisted result",
            )
        })?;
        // schema/0005 §3.3：current_only 的回放/竞争恢复返回 envelope 中的首次
        // Node 快照，不回读当前行；快照缺失/版本未知是 internal。
        if let Some(receipt) = &result.current_only_result {
            receipt.validate()?;
            return Ok(receipt.node.clone());
        }
        self.db
            .get_node(self.ws, result.commit.node_id, DbReadCtx::autonomous())
            .await
    }

    async fn recover_upload_race(
        &self,
        upload_id: Uuid,
        original_error: FsError,
    ) -> Result<Node, FsError> {
        match self.load_upload_for_workspace(upload_id).await {
            Ok(request) if request.status == UploadStatus::Committed => {
                self.upload_result_node(&request).await
            }
            Ok(_) | Err(_) => Err(original_error),
        }
    }

    async fn release_upload_lease(&self, lease_id: Uuid) {
        if let Err(error) = self
            .db
            .release_object_lease(lease_id, OpCtx::autonomous(self.actor.clone()))
            .await
        {
            tracing::warn!(
                lease_id = %lease_id,
                error_code = %error.code,
                "failed to release committed upload lease; expiry will converge it"
            );
        }
    }
}

#[derive(Default)]
struct GcState {
    scanned_objects: u64,
    eligible_objects: u64,
    protected_objects: u64,
    deleted_keys: Vec<String>,
    would_delete_keys: Vec<String>,
    failures: Vec<GcFailure>,
}

impl GcState {
    fn into_report(self) -> GcReport {
        GcReport::builder()
            .scanned_objects(self.scanned_objects)
            .eligible_objects(self.eligible_objects)
            .protected_objects(self.protected_objects)
            .deleted_keys(self.deleted_keys)
            .would_delete_keys(self.would_delete_keys)
            .failures(self.failures)
            .build()
    }
}

fn future_deadline(
    now: DateTime<Utc>,
    ttl: Duration,
    constraint: &'static str,
) -> Result<DateTime<Utc>, FsError> {
    if ttl.is_zero() {
        return Err(
            FsError::new(ErrorCode::InvalidInput, "TTL must be non-zero")
                .with_constraint(constraint),
        );
    }
    let delta = chrono::TimeDelta::from_std(ttl).map_err(|_| {
        FsError::new(
            ErrorCode::InvalidInput,
            "TTL exceeds the supported timestamp range",
        )
        .with_constraint(constraint)
    })?;
    now.checked_add_signed(delta).ok_or_else(|| {
        FsError::new(
            ErrorCode::InvalidInput,
            "TTL overflows the supported timestamp range",
        )
        .with_constraint(constraint)
    })
}

fn remaining_ttl(
    expires_at: DateTime<Utc>,
    now: DateTime<Utc>,
    constraint: &'static str,
) -> Result<Duration, FsError> {
    expires_at
        .signed_duration_since(now)
        .to_std()
        .ok()
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| {
            FsError::new(ErrorCode::Conflict, "authorization has expired")
                .with_constraint(constraint)
        })
}

fn stream_limit(expected_size: u64) -> NonZeroU64 {
    NonZeroU64::new(expected_size).unwrap_or(NonZeroU64::MIN)
}

fn reject_reserved_borrowed_key(key: &str) -> Result<(), FsError> {
    if crate::types::is_reserved_object_key(key) {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "adopt key cannot use the reserved content/ or staging/ prefix",
        ));
    }
    Ok(())
}

fn checked_increment(value: u64, subject: &'static str) -> Result<u64, FsError> {
    value.checked_add(1).ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            format!("{subject} exceeds the supported u64 range"),
        )
    })
}
