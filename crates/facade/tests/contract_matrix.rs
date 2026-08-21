//! 完整 adapter 契约矩阵。
//!
//! 同一套 DB、storage 与 L1 行为断言跑遍
//! db{sqlite,postgres} × storage{memory,local,s3} 六种组合。测试用
//! testcontainers 启动固定 PostgreSQL 17 与 MinIO 镜像，因此默认忽略；CI 与本地
//! `make test-contract` 显式运行，Docker 不可用时直接失败。

use std::{
    fmt,
    fmt::Write as _,
    num::{NonZeroU64, NonZeroUsize},
    ops::Range,
    str::FromStr as _,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use futures::TryStreamExt as _;
use holtfs::{Shell, ShellExecution};
use holtfs_core::{
    Actor, AdoptMode, ByteStream, ContentOwnership, DbAdapter, DbReadCtx, ErrorCode, FsError,
    GcOptions, IntegrityStatus, Limits, NewRevision, NewUpload, NodeKind, ObjectInfoStream,
    ObjectLease, OpCtx, OpFilter, OpKind, RevisionContent, RevisionStatus, RuntimeOptions,
    S3Config, StagedOp, StagingStatus, StorageAdapter, StorageCaps, UploadStatus, WorkspaceFs,
    WorkspacePath, WriteOpts,
};
use holtfs_db::{PostgresAdapter, SqliteAdapter};
use holtfs_storage::{LocalFsAdapter, MemoryAdapter, S3Adapter};
use rusty_s3::{Bucket, Credentials, S3Action as _, UrlStyle};
use sha2::{Digest as _, Sha256};
use sqlx::{ConnectOptions as _, Executor as _, Row as _};
use tempfile::TempDir;
use testcontainers_modules::{
    minio::MinIO,
    postgres::Postgres,
    testcontainers::{ImageExt as _, runners::AsyncRunner as _},
};
use uuid::Uuid;

const POSTGRES_PORT: u16 = 5432;
const MINIO_PORT: u16 = 9000;
const S3_ACCESS_KEY: &str = "minioadmin";
const S3_SECRET_KEY: &str = "minioadmin";
const S3_BUCKET: &str = "holtfs-contract";
const S3_REGION: &str = "us-east-1";

#[derive(Clone, Copy, Debug)]
enum DbKind {
    Sqlite,
    Postgres,
}

impl fmt::Display for DbKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite => f.write_str("sqlite"),
            Self::Postgres => f.write_str("postgres"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum StorageKind {
    Memory,
    Local,
    S3,
}

impl fmt::Display for StorageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory => f.write_str("memory"),
            Self::Local => f.write_str("local"),
            Self::S3 => f.write_str("s3"),
        }
    }
}

struct StorageFixture {
    adapter: Arc<dyn StorageAdapter>,
    _local_root: Option<TempDir>,
}

/// Fault-injection boundary for proving post-commit cleanup and GC convergence.
struct DeleteFailureStorage {
    inner: Arc<dyn StorageAdapter>,
    failed_key: String,
    enabled: Arc<AtomicBool>,
}

impl fmt::Debug for DeleteFailureStorage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeleteFailureStorage")
            .field("failed_key", &self.failed_key)
            .field("enabled", &self.enabled.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl StorageAdapter for DeleteFailureStorage {
    fn capabilities(&self) -> StorageCaps {
        self.inner.capabilities()
    }

    async fn put(&self, key: &str, data: Bytes, mime: &str) -> Result<(), FsError> {
        self.inner.put(key, data, mime).await
    }

    async fn get(
        &self,
        key: &str,
        range: Option<Range<u64>>,
        max_bytes: NonZeroU64,
    ) -> Result<Bytes, FsError> {
        self.inner.get(key, range, max_bytes).await
    }

    async fn head(&self, key: &str) -> Result<holtfs_core::ObjectInfo, FsError> {
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &str) -> Result<ByteStream, FsError> {
        self.inner.get_stream(key).await
    }

    fn list_stream(&self, prefix: &str) -> ObjectInfoStream {
        self.inner.list_stream(prefix)
    }

    async fn copy(&self, from: &str, to: &str) -> Result<(), FsError> {
        self.inner.copy(from, to).await
    }

    async fn presign_get(&self, key: &str, ttl: Duration) -> Result<String, FsError> {
        self.inner.presign_get(key, ttl).await
    }

    async fn presign_put(&self, key: &str, ttl: Duration) -> Result<String, FsError> {
        self.inner.presign_put(key, ttl).await
    }

    async fn delete(&self, key: &str) -> Result<(), FsError> {
        if key == self.failed_key && self.enabled.load(Ordering::Relaxed) {
            return Err(FsError::new(
                ErrorCode::Backend,
                "injected storage delete failure",
            ));
        }
        self.inner.delete(key).await
    }
}

fn path(value: &str) -> Result<WorkspacePath> {
    WorkspacePath::new(value).with_context(|| format!("invalid test path {value}"))
}

fn op_ctx() -> OpCtx<'static> {
    OpCtx::autonomous(Actor::agent("contract-session", "contract-turn"))
}

fn idempotent_ctx(key: &str) -> OpCtx<'static> {
    op_ctx().with_idempotency_key(key)
}

fn byte_limit(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap_or(NonZeroU64::MIN)
}

fn item_limit(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).unwrap_or(NonZeroUsize::MIN)
}

async fn collect_storage_bytes(stream: ByteStream) -> Result<Bytes> {
    stream
        .try_fold(Vec::new(), |mut output, chunk| async move {
            output.extend_from_slice(&chunk);
            Ok(output)
        })
        .await
        .map(Bytes::from)
        .context("consume storage byte stream")
}

struct DbHandle {
    adapter: Arc<dyn DbAdapter>,
    url: String,
    /// PostgreSQL 的合同 schema 名；SQLite 固定为约定前缀 `"holtfs"`。
    schema: String,
}

fn migration_checksum(sql: &str) -> String {
    Sha256::digest(sql.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut encoded, byte| {
            let _ = write!(encoded, "{byte:02x}");
            encoded
        })
}

fn postgres_v1_fixture_migration(schema: &str) -> String {
    let checksum = migration_checksum(holtfs_schema::POSTGRES_0001);
    holtfs_schema::POSTGRES_0001
        .replace("$CHECKSUM$", &checksum)
        .replace(
            "SCHEMA IF NOT EXISTS holtfs",
            &format!("SCHEMA IF NOT EXISTS {schema}"),
        )
        .replace("SCHEMA holtfs", &format!("SCHEMA {schema}"))
        .replace("holtfs.", &format!("{schema}."))
}

async fn apply_postgres_v1_fixture(
    connection: &mut sqlx::AnyConnection,
    schema: &str,
) -> Result<String> {
    for statement in postgres_v1_fixture_migration(schema)
        .split(';')
        .map(|part| {
            part.lines()
                .filter(|line| !line.trim_start().starts_with("--"))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .map(|statement| statement.trim().to_string())
        .filter(|statement| !statement.is_empty())
    {
        (&mut *connection)
            .execute(statement.as_str())
            .await
            .context("apply PostgreSQL v1 fixture migration")?;
    }

    let workspace_id = Uuid::new_v4().to_string();
    let node_id = Uuid::new_v4().to_string();
    let revision_id = Uuid::new_v4().to_string();
    sqlx::query(&format!(
        "INSERT INTO {schema}.workspaces (id,name) VALUES ($1::uuid,'upgrade-fixture')"
    ))
    .bind(workspace_id.as_str())
    .execute(&mut *connection)
    .await
    .context("insert PostgreSQL v1 workspace fixture")?;
    sqlx::query(&format!(
        "INSERT INTO {schema}.nodes (id,workspace_id,name,kind) VALUES \
         ($1::uuid,$2::uuid,'legacy.txt','file')"
    ))
    .bind(node_id.as_str())
    .bind(workspace_id.as_str())
    .execute(&mut *connection)
    .await
    .context("insert PostgreSQL v1 node fixture")?;
    sqlx::query(&format!(
        "INSERT INTO {schema}.revisions \
         (id,node_id,storage,content_text,content_hash,size_bytes,mime_type,status) VALUES \
         ($1::uuid,$2::uuid,'inline','legacy','\
         c49fea7425fa7f8699897a97c159c6690267d9003bb78c53cd781c530af100e1',6,'text/plain','\
         committed')"
    ))
    .bind(revision_id.as_str())
    .bind(node_id.as_str())
    .execute(&mut *connection)
    .await
    .context("insert PostgreSQL v1 revision fixture")?;
    sqlx::query(&format!(
        "UPDATE {schema}.nodes SET current_revision_id=$1::uuid WHERE id=$2::uuid"
    ))
    .bind(revision_id.as_str())
    .bind(node_id.as_str())
    .execute(&mut *connection)
    .await
    .context("link PostgreSQL v1 revision fixture")?;
    Ok(revision_id)
}

async fn verify_postgres_v1_upgrade(postgres_url: &str) -> Result<()> {
    sqlx::any::install_default_drivers();
    let schema = format!("holtfs_upgrade_{}", Uuid::new_v4().simple());
    let mut connection = sqlx::any::AnyConnectOptions::from_str(postgres_url)
        .context("parse PostgreSQL upgrade URL")?
        .connect()
        .await
        .context("connect PostgreSQL upgrade database")?;
    let revision_id = apply_postgres_v1_fixture(&mut connection, &schema).await?;

    let old_version =
        holtfs_schema::ensure_schema(&mut connection, holtfs_core::Dialect::Postgres, &schema)
            .await
            .expect_err("runtime must reject PostgreSQL contract v1");
    ensure!(
        old_version.code == ErrorCode::SchemaVersionTooOld,
        "unexpected v1 runtime error: {old_version:?}"
    );
    let applied = holtfs_schema::migrate(&mut connection, holtfs_core::Dialect::Postgres, &schema)
        .await
        .context("upgrade PostgreSQL fixture from v1 to v2")?;
    ensure!(
        applied == [2],
        "unexpected PostgreSQL upgrade plan: {applied:?}"
    );
    let row = sqlx::query(&format!(
        "SELECT integrity_status, content_ownership FROM {schema}.revision_metadata WHERE \
         revision_id=$1::uuid"
    ))
    .bind(revision_id.as_str())
    .fetch_one(&mut connection)
    .await
    .context("read PostgreSQL revision metadata backfill")?;
    ensure!(
        row.try_get::<String, _>("integrity_status")? == "verified"
            && row.try_get::<String, _>("content_ownership")? == "managed",
        "PostgreSQL revision metadata backfill is incorrect"
    );
    let drifts = holtfs_schema::verify(&mut connection, holtfs_core::Dialect::Postgres, &schema)
        .await
        .context("verify upgraded PostgreSQL schema")?;
    ensure!(drifts.is_empty(), "upgraded PostgreSQL drift: {drifts:?}");
    Ok(())
}

async fn open_db(kind: DbKind, postgres_url: &str) -> Result<DbHandle> {
    sqlx::any::install_default_drivers();
    match kind {
        DbKind::Sqlite => {
            let url = format!(
                "sqlite:file:contract_{}?mode=memory&cache=shared",
                Uuid::new_v4().simple()
            );
            let mut connection = sqlx::any::AnyConnectOptions::from_str(&url)
                .context("parse SQLite contract URL")?
                .connect()
                .await
                .context("connect SQLite contract database")?;
            holtfs_schema::migrate(&mut connection, holtfs_core::Dialect::Sqlite, "holtfs")
                .await
                .context("migrate SQLite contract database")?;
            let drifts =
                holtfs_schema::verify(&mut connection, holtfs_core::Dialect::Sqlite, "holtfs")
                    .await
                    .context("verify SQLite contract database")?;
            ensure!(drifts.is_empty(), "SQLite schema drift: {drifts:?}");
            let adapter = SqliteAdapter::connect(&url)
                .await
                .context("connect SQLite adapter")?;
            Ok(DbHandle {
                adapter: Arc::new(adapter),
                url,
                schema: "holtfs".to_string(),
            })
        }
        DbKind::Postgres => {
            let schema = format!("holtfs_contract_{}", Uuid::new_v4().simple());
            let mut connection = sqlx::any::AnyConnectOptions::from_str(postgres_url)
                .context("parse PostgreSQL contract URL")?
                .connect()
                .await
                .context("connect PostgreSQL contract database")?;
            holtfs_schema::migrate(&mut connection, holtfs_core::Dialect::Postgres, &schema)
                .await
                .context("migrate PostgreSQL contract schema")?;
            let drifts =
                holtfs_schema::verify(&mut connection, holtfs_core::Dialect::Postgres, &schema)
                    .await
                    .context("verify PostgreSQL contract schema")?;
            ensure!(drifts.is_empty(), "PostgreSQL schema drift: {drifts:?}");
            let adapter = PostgresAdapter::connect(postgres_url, &schema)
                .await
                .context("connect PostgreSQL adapter")?;
            Ok(DbHandle {
                adapter: Arc::new(adapter),
                url: postgres_url.to_string(),
                schema,
            })
        }
    }
}

fn open_storage(kind: StorageKind, minio_endpoint: &str, case_id: Uuid) -> Result<StorageFixture> {
    match kind {
        StorageKind::Memory => Ok(StorageFixture {
            adapter: Arc::new(MemoryAdapter::new()),
            _local_root: None,
        }),
        StorageKind::Local => {
            let root = tempfile::tempdir().context("create local storage contract root")?;
            let adapter = LocalFsAdapter::new(root.path());
            Ok(StorageFixture {
                adapter: Arc::new(adapter),
                _local_root: Some(root),
            })
        }
        StorageKind::S3 => {
            let config = S3Config::builder()
                .endpoint(minio_endpoint)
                .region(S3_REGION)
                .bucket(S3_BUCKET)
                .access_key_id(S3_ACCESS_KEY)
                .secret_access_key(S3_SECRET_KEY)
                .prefix(format!("matrix/{case_id}"))
                .build();
            let adapter = S3Adapter::new(&config).context("build S3 contract adapter")?;
            Ok(StorageFixture {
                adapter: Arc::new(adapter),
                _local_root: None,
            })
        }
    }
}

async fn create_minio_bucket(endpoint: &str) -> Result<()> {
    let endpoint = endpoint.parse().context("parse MinIO endpoint")?;
    let bucket = Bucket::new(endpoint, UrlStyle::Path, S3_BUCKET, S3_REGION)
        .context("build MinIO bucket request")?;
    let credentials = Credentials::new(S3_ACCESS_KEY, S3_SECRET_KEY);
    let url = bucket
        .create_bucket(&credentials)
        .sign(Duration::from_mins(1));
    let response = reqwest::Client::new()
        .put(url)
        .send()
        .await
        .context("send MinIO create-bucket request")?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response
            .text()
            .await
            .context("read MinIO create-bucket error")?;
        bail!("MinIO create bucket failed with {status}: {body}");
    }
    Ok(())
}

#[derive(Debug)]
struct DbFixture {
    workspace: Uuid,
    docs_id: Uuid,
    file_id: Uuid,
    first_revision_id: Uuid,
}

async fn provision_db_fixture(db: &dyn DbAdapter) -> Result<DbFixture> {
    let workspace = Uuid::new_v4();
    let docs = db
        .create_node(workspace, None, "docs", NodeKind::Directory, None, op_ctx())
        .await
        .context("create contract directory")?;
    let file = db
        .create_node(
            workspace,
            Some(docs.id),
            "contract.md",
            NodeKind::File,
            Some(NewRevision::inline_text(
                "first line\nSearch Target",
                "text/markdown",
            )),
            op_ctx(),
        )
        .await
        .context("create contract file")?;
    let first = db
        .read_current(file.id, DbReadCtx::autonomous())
        .await
        .context("read first revision")?;
    Ok(DbFixture {
        workspace,
        docs_id: docs.id,
        file_id: file.id,
        first_revision_id: first.id,
    })
}

// 单函数保持“树命名空间不变量”作为同一后端无关契约叙事，避免拆分后遗漏任一方言。
#[allow(clippy::too_many_lines)]
async fn db_namespace_contract(db: &dyn DbAdapter, fixture: &DbFixture) -> Result<()> {
    let Err(duplicate) = db
        .create_node(
            fixture.workspace,
            None,
            "docs",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
    else {
        bail!("duplicate directory unexpectedly succeeded");
    };
    ensure!(
        duplicate.code == ErrorCode::AlreadyExists,
        "duplicate name returned {}",
        duplicate.code
    );

    let Err(duplicate_child) = db
        .create_node(
            fixture.workspace,
            Some(fixture.docs_id),
            "contract.md",
            NodeKind::File,
            Some(NewRevision::inline_text("duplicate", "text/markdown")),
            op_ctx(),
        )
        .await
    else {
        bail!("duplicate child unexpectedly succeeded");
    };
    ensure!(
        duplicate_child.code == ErrorCode::AlreadyExists,
        "duplicate child returned {}",
        duplicate_child.code
    );
    db.create_node(
        fixture.workspace,
        None,
        "contract.md",
        NodeKind::File,
        Some(NewRevision::inline_text("root", "text/markdown")),
        op_ctx(),
    )
    .await
    .context("allow same name under another parent")?;
    let other_workspace = Uuid::new_v4();
    let other_docs = db
        .create_node(
            other_workspace,
            None,
            "docs",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
        .context("allow same root name in another workspace")?;

    let Err(file_without_revision) = db
        .create_node(
            fixture.workspace,
            Some(fixture.docs_id),
            "empty-file",
            NodeKind::File,
            None,
            op_ctx(),
        )
        .await
    else {
        bail!("file without initial revision unexpectedly succeeded");
    };
    ensure!(
        file_without_revision.code == ErrorCode::InvalidInput,
        "file without revision returned {}",
        file_without_revision.code
    );
    let Err(child_of_file) = db
        .create_node(
            fixture.workspace,
            Some(fixture.file_id),
            "child",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
    else {
        bail!("child under file unexpectedly succeeded");
    };
    ensure!(
        child_of_file.code == ErrorCode::WrongKind,
        "child under file returned {}",
        child_of_file.code
    );
    let Err(cross_workspace_parent) = db
        .create_node(
            fixture.workspace,
            Some(other_docs.id),
            "cross-workspace",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
    else {
        bail!("cross-workspace parent unexpectedly succeeded");
    };
    ensure!(
        cross_workspace_parent.code == ErrorCode::InvalidInput,
        "cross-workspace parent returned {}",
        cross_workspace_parent.code
    );

    let resolved = db
        .resolve_path(
            fixture.workspace,
            &path("/docs/contract.md")?,
            DbReadCtx::autonomous(),
        )
        .await
        .context("resolve contract path")?;
    ensure!(
        resolved.id == fixture.file_id,
        "resolved the wrong contract file"
    );
    let Err(missing) = db
        .resolve_path(
            fixture.workspace,
            &path("/docs/missing.md")?,
            DbReadCtx::autonomous(),
        )
        .await
    else {
        bail!("missing path unexpectedly resolved");
    };
    ensure!(
        missing.code == ErrorCode::NotFound,
        "missing path returned {}",
        missing.code
    );

    let idempotent_dir = db
        .create_node(
            fixture.workspace,
            None,
            "idempotent-dir",
            NodeKind::Directory,
            None,
            idempotent_ctx("create-directory"),
        )
        .await
        .context("create idempotent directory")?;
    let replayed_dir = db
        .create_node(
            fixture.workspace,
            None,
            "idempotent-dir",
            NodeKind::Directory,
            None,
            idempotent_ctx("create-directory"),
        )
        .await
        .context("replay idempotent directory create")?;
    ensure!(
        idempotent_dir.id == replayed_dir.id,
        "create replay changed node identity"
    );
    db.move_node(idempotent_dir.id, None, "idempotent-dir-renamed", op_ctx())
        .await
        .context("mutate idempotent create result")?;
    let historical_dir = db
        .create_node(
            fixture.workspace,
            None,
            "idempotent-dir",
            NodeKind::Directory,
            None,
            idempotent_ctx("create-directory"),
        )
        .await
        .context("replay create after later mutation")?;
    ensure!(
        historical_dir == idempotent_dir,
        "create replay did not return the original node snapshot"
    );
    Ok(())
}

async fn db_revision_contract(db: &dyn DbAdapter, fixture: &DbFixture) -> Result<()> {
    let first = db
        .read_revision(fixture.first_revision_id, DbReadCtx::autonomous())
        .await
        .context("read initial revision provenance")?;
    ensure!(
        first.integrity_status == IntegrityStatus::Verified
            && first.content_ownership == ContentOwnership::Managed,
        "ordinary revision did not default to verified+managed"
    );

    let idempotent_ctx = || op_ctx().with_idempotency_key("contract-write");
    let second = db
        .write_revision(
            fixture.file_id,
            NewRevision::inline_text("second line\nSearch Target", "text/markdown")
                .with_base_revision(fixture.first_revision_id),
            idempotent_ctx(),
        )
        .await
        .context("write second revision")?;
    let replay = db
        .write_revision(
            fixture.file_id,
            NewRevision::inline_text("second line\nSearch Target", "text/markdown")
                .with_base_revision(fixture.first_revision_id),
            idempotent_ctx(),
        )
        .await
        .context("replay idempotent revision")?;
    ensure!(second.id == replay.id, "idempotent replay changed result");

    let Err(conflict) = db
        .write_revision(
            fixture.file_id,
            NewRevision::inline_text("different", "text/markdown")
                .with_base_revision(fixture.first_revision_id),
            idempotent_ctx(),
        )
        .await
    else {
        bail!("idempotency conflict unexpectedly succeeded");
    };
    ensure!(
        conflict.code == ErrorCode::IdempotencyConflict,
        "changed idempotent request returned {}",
        conflict.code
    );
    let Err(stale) = db
        .write_revision(
            fixture.file_id,
            NewRevision::inline_text("stale", "text/markdown")
                .with_base_revision(fixture.first_revision_id),
            op_ctx(),
        )
        .await
    else {
        bail!("stale CAS write unexpectedly succeeded");
    };
    ensure!(
        stale.code == ErrorCode::Conflict,
        "stale CAS write returned {}",
        stale.code
    );

    let borrowed = NewRevision::new(
        None,
        RevisionContent::External {
            content_key: "imports/existing.bin".to_string(),
        },
        "b".repeat(64),
        11,
        "application/octet-stream".to_string(),
        RevisionStatus::Committed,
    )
    .with_provenance(IntegrityStatus::Declared, ContentOwnership::Borrowed);
    let borrowed_node = db
        .create_node(
            fixture.workspace,
            Some(fixture.docs_id),
            "borrowed.bin",
            NodeKind::File,
            Some(borrowed),
            op_ctx(),
        )
        .await
        .context("create borrowed revision")?;
    let borrowed_read = db
        .read_current(borrowed_node.id, DbReadCtx::autonomous())
        .await
        .context("read borrowed revision provenance")?;
    ensure!(
        borrowed_read.integrity_status == IntegrityStatus::Declared
            && borrowed_read.content_ownership == ContentOwnership::Borrowed,
        "borrowed revision provenance was not persisted"
    );
    Ok(())
}

async fn db_search_and_log_contract(db: &dyn DbAdapter, fixture: &DbFixture) -> Result<()> {
    let found = db
        .find(
            fixture.workspace,
            Some(fixture.docs_id),
            "*.md",
            NonZeroU64::new(100).unwrap_or(NonZeroU64::MIN),
            DbReadCtx::autonomous(),
        )
        .await
        .context("find contract file")?;
    ensure!(found.len() == 1, "find returned {} entries", found.len());
    ensure!(
        found
            .first()
            .is_some_and(|entry| entry.path.as_str() == "/docs/contract.md"),
        "find returned the wrong path"
    );
    let wrong_case = db
        .find(
            fixture.workspace,
            Some(fixture.docs_id),
            "*.MD",
            NonZeroU64::new(100).unwrap_or(NonZeroU64::MIN),
            DbReadCtx::autonomous(),
        )
        .await
        .context("case-sensitive find")?;
    ensure!(wrong_case.is_empty(), "find glob was not case-sensitive");
    let directory = db
        .find(
            fixture.workspace,
            None,
            "docs",
            NonZeroU64::new(100).unwrap_or(NonZeroU64::MIN),
            DbReadCtx::autonomous(),
        )
        .await
        .context("find directory by basename")?;
    ensure!(
        directory
            .first()
            .is_some_and(|entry| entry.node.kind == NodeKind::Directory),
        "find omitted matching directories"
    );
    let grep = db
        .grep(
            fixture.workspace,
            Some(fixture.docs_id),
            "SECOND",
            true,
            NonZeroU64::new(100).unwrap_or(NonZeroU64::MIN),
            DbReadCtx::autonomous(),
        )
        .await
        .context("grep contract file")?;
    ensure!(grep.len() == 1, "grep returned {} entries", grep.len());
    ensure!(
        grep.first().is_some_and(|hit| {
            hit.path.as_str() == "/docs/contract.md"
                && hit.line_number == 1
                && hit.line == "second line"
        }),
        "grep returned the wrong line"
    );

    let ops = db
        .query_ops(
            fixture.workspace,
            OpFilter::new().with_node(fixture.file_id),
            DbReadCtx::autonomous(),
        )
        .await
        .context("query contract op log")?;
    ensure!(
        ops.len() == 2,
        "expected create + write op, got {}",
        ops.len()
    );
    Ok(())
}

// move/delete/restore 的状态转换共用一个 fixture，顺序本身就是被测契约。
#[allow(clippy::too_many_lines)]
async fn db_move_and_delete_contract(db: &dyn DbAdapter, fixture: &DbFixture) -> Result<()> {
    let archive = db
        .create_node(
            fixture.workspace,
            None,
            "archive",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
        .context("create archive directory")?;
    let archive_child = db
        .create_node(
            fixture.workspace,
            Some(archive.id),
            "child",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
        .context("create archive child directory")?;
    let Err(cycle) = db
        .move_node(archive.id, Some(archive_child.id), "archive", op_ctx())
        .await
    else {
        bail!("moving a directory into its child unexpectedly succeeded");
    };
    ensure!(
        cycle.code == ErrorCode::InvalidInput,
        "move cycle returned {}",
        cycle.code
    );
    let moved = db
        .move_node(
            fixture.file_id,
            Some(archive.id),
            "moved.md",
            idempotent_ctx("move-contract"),
        )
        .await
        .context("move contract file")?;
    ensure!(
        moved.parent_id == Some(archive.id) && moved.name == "moved.md",
        "move returned wrong metadata"
    );
    let replayed_move = db
        .move_node(
            fixture.file_id,
            Some(archive.id),
            "moved.md",
            idempotent_ctx("move-contract"),
        )
        .await
        .context("replay contract move")?;
    ensure!(
        replayed_move.id == moved.id,
        "move replay changed node identity"
    );
    db.move_node(fixture.file_id, Some(archive.id), "later-name.md", op_ctx())
        .await
        .context("mutate node after idempotent move")?;
    let historical_move = db
        .move_node(
            fixture.file_id,
            Some(archive.id),
            "moved.md",
            idempotent_ctx("move-contract"),
        )
        .await
        .context("replay move after later mutation")?;
    ensure!(
        historical_move == moved,
        "move replay did not return the original node snapshot"
    );
    db.move_node(fixture.file_id, Some(archive.id), "moved.md", op_ctx())
        .await
        .context("restore current node name after replay check")?;
    let moved_resolved = db
        .resolve_path(
            fixture.workspace,
            &path("/archive/moved.md")?,
            DbReadCtx::autonomous(),
        )
        .await
        .context("resolve moved contract file")?;
    ensure!(
        moved_resolved.id == fixture.file_id,
        "move changed node identity"
    );

    db.soft_delete(archive_child.id, false, op_ctx())
        .await
        .context("delete child before recursive parent batch")?;

    let Err(not_empty) = db.soft_delete(archive.id, false, op_ctx()).await else {
        bail!("non-recursive delete of non-empty directory unexpectedly succeeded");
    };
    ensure!(
        not_empty.code == ErrorCode::NotEmpty,
        "non-recursive delete returned {}",
        not_empty.code
    );
    let deleted = db
        .soft_delete(archive.id, true, idempotent_ctx("delete-archive"))
        .await
        .context("recursively soft-delete archive")?;
    ensure!(
        deleted >= 2,
        "recursive delete affected only {deleted} node(s)"
    );
    let replayed_delete = db
        .soft_delete(archive.id, true, idempotent_ctx("delete-archive"))
        .await
        .context("replay recursive archive delete")?;
    ensure!(
        replayed_delete == deleted,
        "delete replay changed affected count"
    );
    let Err(deleted_path) = db
        .resolve_path(
            fixture.workspace,
            &path("/archive/moved.md")?,
            DbReadCtx::autonomous(),
        )
        .await
    else {
        bail!("soft-deleted path unexpectedly resolved");
    };
    ensure!(
        deleted_path.code == ErrorCode::NotFound,
        "soft-deleted path returned {}",
        deleted_path.code
    );
    db.restore(archive.id, idempotent_ctx("restore-archive"))
        .await
        .context("restore archive directory")?;
    db.restore(archive.id, idempotent_ctx("restore-archive"))
        .await
        .context("replay archive restore")?;
    db.resolve_path(
        fixture.workspace,
        &path("/archive")?,
        DbReadCtx::autonomous(),
    )
    .await
    .context("resolve restored archive directory")?;
    db.resolve_path(
        fixture.workspace,
        &path("/archive/moved.md")?,
        DbReadCtx::autonomous(),
    )
    .await
    .context("restore recursively deleted descendants")?;
    let independently_deleted = db
        .resolve_path(
            fixture.workspace,
            &path("/archive/child")?,
            DbReadCtx::autonomous(),
        )
        .await;
    ensure!(
        independently_deleted.is_err_and(|error| error.code == ErrorCode::NotFound),
        "restore revived a child deleted before the parent batch"
    );
    Ok(())
}

async fn db_name_reuse_contract(db: &dyn DbAdapter, fixture: &DbFixture) -> Result<()> {
    let disposable = db
        .create_node(
            fixture.workspace,
            Some(fixture.docs_id),
            "reusable.md",
            NodeKind::File,
            Some(NewRevision::inline_text("first", "text/markdown")),
            op_ctx(),
        )
        .await
        .context("create disposable file")?;
    db.soft_delete(disposable.id, false, op_ctx())
        .await
        .context("soft-delete disposable file")?;
    db.create_node(
        fixture.workspace,
        Some(fixture.docs_id),
        "reusable.md",
        NodeKind::File,
        Some(NewRevision::inline_text("second", "text/markdown")),
        op_ctx(),
    )
    .await
    .context("reuse name after soft-delete")?;
    Ok(())
}

async fn db_concurrency_contract(db: &dyn DbAdapter) -> Result<()> {
    let workspace = Uuid::new_v4();
    let first = db.create_node(
        workspace,
        None,
        "race.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("same", "text/plain")),
        op_ctx(),
    );
    let second = db.create_node(
        workspace,
        None,
        "race.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("same", "text/plain")),
        op_ctx(),
    );
    let (first, second) = tokio::join!(first, second);
    let results = [first, second];
    ensure!(
        results.iter().filter(|result| result.is_ok()).count() == 1,
        "concurrent same-name create did not have exactly one winner: {results:?}"
    );
    ensure!(
        results.iter().any(|result| result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::AlreadyExists)),
        "concurrent same-name loser did not return already_exists: {results:?}"
    );

    let first = db.create_node(
        workspace,
        None,
        "idempotent-race.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("same", "text/plain")),
        idempotent_ctx("concurrent-idempotency"),
    );
    let second = db.create_node(
        workspace,
        None,
        "idempotent-race.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("same", "text/plain")),
        idempotent_ctx("concurrent-idempotency"),
    );
    let (first, second) = tokio::join!(first, second);
    let first = first.context("first concurrent idempotent create")?;
    let second = second.context("concurrent idempotent replay")?;
    ensure!(
        first.id == second.id,
        "concurrent idempotent requests returned different nodes"
    );

    let root = db
        .create_node(
            workspace,
            None,
            "delete-create-race",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
        .context("create delete/create race root")?;
    let deleting = db.soft_delete(root.id, true, op_ctx());
    let creating = db.create_node(
        workspace,
        Some(root.id),
        "late-child.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("late", "text/plain")),
        op_ctx(),
    );
    let (deleted, created) = tokio::join!(deleting, creating);
    deleted.context("recursive delete in create race")?;
    if let Err(error) = created {
        ensure!(
            error.code == ErrorCode::NotFound,
            "create/delete race returned unexpected create error: {error}"
        );
    }
    let live_child = db
        .resolve_path(
            workspace,
            &path("/delete-create-race/late-child.txt")?,
            DbReadCtx::autonomous(),
        )
        .await;
    ensure!(
        live_child.is_err_and(|error| error.code == ErrorCode::NotFound),
        "concurrent recursive delete left a live child under a deleted parent"
    );
    Ok(())
}

/// 契约 §3.2–§3.4 的 CHECK 约束是应用层验证之下的最后防线（P1 exit gate 1.1 的
/// 行为断言）。这里绕过全部应用层验证，直接用原始 SQL 断言双方言都拒绝非法行；
/// 合法行作为正对照必须被接受。
#[allow(clippy::too_many_lines)] // 每个 CHECK 用例显式展示完整 SQL，便于对照契约逐条审计
async fn db_check_constraints_contract(kind: DbKind, db: &DbHandle) -> Result<()> {
    const OK_HASH: &str = "c49fea7425fa7f8699897a97c159c6690267d9003bb78c53cd781c530af100e1";
    // SQLite 的时间列是无默认值 TEXT NOT NULL；PG 侧字符串字面量可隐式转为 TIMESTAMPTZ。
    const TS: &str = "'2026-01-01T00:00:00Z'";
    sqlx::any::install_default_drivers();
    let mut connection = sqlx::any::AnyConnectOptions::from_str(&db.url)
        .context("parse contract database URL")?
        .connect()
        .await
        .context("connect for CHECK constraint assertions")?;
    let (nodes, revisions, op_log) = match kind {
        DbKind::Sqlite => (
            "holtfs_nodes".to_string(),
            "holtfs_revisions".to_string(),
            "holtfs_op_log".to_string(),
        ),
        DbKind::Postgres => (
            format!("{}.nodes", db.schema),
            format!("{}.revisions", db.schema),
            format!("{}.op_log", db.schema),
        ),
    };
    let render_id = |id: Uuid| match kind {
        DbKind::Sqlite => format!("'{id}'"),
        DbKind::Postgres => format!("'{id}'::uuid"),
    };
    let workspace = Uuid::new_v4();
    let node = Uuid::new_v4();
    sqlx::query(&format!(
        "INSERT INTO {nodes} (id,workspace_id,name,kind,created_at,modified_at) VALUES \
         ({},{},'ok.txt','file',{TS},{TS})",
        render_id(node),
        render_id(workspace),
    ))
    .execute(&mut connection)
    .await
    .context("insert valid node for CHECK assertions")?;
    // 正对照：合法 revision 与 op_log 行必须被接受
    sqlx::query(&format!(
        "INSERT INTO {revisions} \
         (id,node_id,storage,content_text,content_hash,size_bytes,mime_type,created_at) VALUES \
         ({},{},'inline','ok','{OK_HASH}',2,'text/plain',{TS})",
        render_id(Uuid::new_v4()),
        render_id(node),
    ))
    .execute(&mut connection)
    .await
    .context("insert valid revision for CHECK assertions")?;
    sqlx::query(&format!(
        "INSERT INTO {op_log} (log_id,workspace_id,op,created_at) VALUES ({},{},'mkdir',{TS})",
        render_id(Uuid::new_v4()),
        render_id(workspace),
    ))
    .execute(&mut connection)
    .await
    .context("insert valid op log row for CHECK assertions")?;

    let overlong = "x".repeat(256);
    let insert_node = |name_sql: String| {
        format!(
            "INSERT INTO {nodes} (id,workspace_id,name,kind,created_at,modified_at) VALUES \
             ({},{},{name_sql},'file',{TS},{TS})",
            render_id(Uuid::new_v4()),
            render_id(workspace),
        )
    };
    let insert_revision = |storage: &str, content_text: &str, content_key: &str, size: &str| {
        format!(
            "INSERT INTO {revisions} \
             (id,node_id,storage,content_text,content_key,content_hash,size_bytes,mime_type,\
             created_at) VALUES \
             ({},{},'{storage}',{content_text},{content_key},'{OK_HASH}',{size},'text/plain',{TS})",
            render_id(Uuid::new_v4()),
            render_id(node),
        )
    };
    let cases: Vec<(String, String)> = vec![
        (
            "name containing slash".to_string(),
            insert_node("'a/b'".to_string()),
        ),
        ("empty name".to_string(), insert_node("''".to_string())),
        ("dot name".to_string(), insert_node("'.'".to_string())),
        ("dot-dot name".to_string(), insert_node("'..'".to_string())),
        (
            "name over 255 bytes".to_string(),
            insert_node(format!("'{overlong}'")),
        ),
        ("invalid kind".to_string(), {
            format!(
                "INSERT INTO {nodes} (id,workspace_id,name,kind,created_at,modified_at) VALUES \
                 ({},{},'kind.txt','blob',{TS},{TS})",
                render_id(Uuid::new_v4()),
                render_id(workspace),
            )
        }),
        (
            "inline revision without content_text".to_string(),
            insert_revision("inline", "NULL", "NULL", "1"),
        ),
        (
            "inline revision carrying content_key".to_string(),
            insert_revision("inline", "'x'", "'content/ab'", "1"),
        ),
        (
            "external revision without content_key".to_string(),
            insert_revision("external", "NULL", "NULL", "1"),
        ),
        (
            "negative size_bytes".to_string(),
            insert_revision("inline", "'x'", "NULL", "-1"),
        ),
        ("invalid revision status".to_string(), {
            format!(
                "INSERT INTO {revisions} \
                 (id,node_id,storage,content_text,content_hash,size_bytes,mime_type,status,\
                 created_at) VALUES ({},{},'inline','x','{OK_HASH}',1,'text/plain','bogus',{TS})",
                render_id(Uuid::new_v4()),
                render_id(node),
            )
        }),
        ("invalid op_log op".to_string(), {
            format!(
                "INSERT INTO {op_log} (log_id,workspace_id,op,created_at) VALUES \
                 ({},{},'frobnicate',{TS})",
                render_id(Uuid::new_v4()),
                render_id(workspace),
            )
        }),
    ];
    for (label, statement) in cases {
        let result = sqlx::query(&statement).execute(&mut connection).await;
        let Err(error) = result else {
            bail!("{kind} accepted a row violating CHECK: {label}");
        };
        ensure!(
            error.to_string().to_lowercase().contains("check"),
            "{kind} rejected {label} for an unexpected reason: {error}"
        );
    }

    // name 内 NUL：SQLite 由 CHECK（instr(name, char(0))=0）拒绝；PG 的 TEXT 类型
    // 在协议层就不接受 0x00——两侧都必须失败，但失败层次不同，故只断言 is_err。
    let nul_statement = match kind {
        DbKind::Sqlite => format!(
            "INSERT INTO {nodes} (id,workspace_id,name,kind,created_at,modified_at) VALUES \
             (?,?,?,'file',{TS},{TS})"
        ),
        DbKind::Postgres => format!(
            "INSERT INTO {nodes} (id,workspace_id,name,kind,created_at,modified_at) VALUES \
             ($1::uuid,$2::uuid,$3,{TS},{TS})"
        ),
    };
    let result = sqlx::query(&nul_statement)
        .bind(Uuid::new_v4().to_string())
        .bind(workspace.to_string())
        .bind("bad\0name")
        .execute(&mut connection)
        .await;
    ensure!(
        result.is_err(),
        "{kind} accepted a node name containing NUL"
    );
    Ok(())
}

async fn db_contract(db: &dyn DbAdapter) -> Result<()> {
    let fixture = provision_db_fixture(db).await?;
    db_namespace_contract(db, &fixture).await?;
    db_revision_contract(db, &fixture).await?;
    db_search_and_log_contract(db, &fixture).await?;
    db_move_and_delete_contract(db, &fixture).await?;
    db_name_reuse_contract(db, &fixture).await?;
    db_concurrency_contract(db).await?;
    db_v2_state_machine_contract(db).await
}

fn managed_external_revision(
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

async fn create_managed_reference(db: &dyn DbAdapter, workspace: Uuid, hash: &str) -> Result<()> {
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

async fn append_staged_lifecycle(db: &dyn DbAdapter, session: Uuid) -> Result<()> {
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

async fn append_idempotent_staged_mkdir(db: &dyn DbAdapter, session_id: Uuid) -> Result<()> {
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

async fn db_v2_staging_commit_contract(db: &dyn DbAdapter) -> Result<()> {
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

async fn db_v2_staging_rollback_contract(db: &dyn DbAdapter) -> Result<()> {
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
    db.write_revision(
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

async fn abort_staging_is_terminal(db: &dyn DbAdapter, session_id: Uuid) -> Result<()> {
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

async fn db_v2_staging_path_rollback_contract(db: &dyn DbAdapter) -> Result<()> {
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

async fn db_v2_staging_expiry_contract(db: &dyn DbAdapter) -> Result<()> {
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

async fn db_v2_upload_commit_contract(db: &dyn DbAdapter) -> Result<()> {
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

async fn db_v2_upload_terminal_contract(db: &dyn DbAdapter) -> Result<()> {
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

async fn db_v2_upload_mismatch_contract(db: &dyn DbAdapter) -> Result<()> {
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

async fn assert_reference_expiry_contract(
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

async fn db_v2_reference_contract(db: &dyn DbAdapter) -> Result<()> {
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

async fn db_v2_reference_batch_contract(db: &dyn DbAdapter) -> Result<()> {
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

async fn db_v2_state_machine_contract(db: &dyn DbAdapter) -> Result<()> {
    db_v2_staging_commit_contract(db).await?;
    db_v2_staging_rollback_contract(db).await?;
    db_v2_staging_path_rollback_contract(db).await?;
    db_v2_staging_expiry_contract(db).await?;
    db_v2_upload_commit_contract(db).await?;
    db_v2_upload_terminal_contract(db).await?;
    db_v2_upload_mismatch_contract(db).await?;
    db_v2_reference_contract(db).await?;
    db_v2_reference_batch_contract(db).await
}

async fn storage_read_contract(
    storage: &dyn StorageAdapter,
    label: &str,
    key: &str,
) -> Result<Bytes> {
    storage
        .put(
            key,
            Bytes::from_static(b"0123456789"),
            "application/octet-stream",
        )
        .await
        .with_context(|| format!("{label}: put object"))?;
    let full = storage
        .get(key, None, byte_limit(64))
        .await
        .with_context(|| format!("{label}: get object"))?;
    ensure!(&full[..] == b"0123456789", "{label}: full read mismatch");
    let range = storage
        .get(key, Some(2..6), byte_limit(4))
        .await
        .with_context(|| format!("{label}: range read"))?;
    ensure!(&range[..] == b"2345", "{label}: range read mismatch");
    let bounded = storage.get(key, None, byte_limit(9)).await;
    ensure!(
        bounded.is_err_and(|error| error.code == ErrorCode::QuotaExceeded),
        "{label}: bounded get did not return quota_exceeded"
    );
    let head = storage
        .head(key)
        .await
        .with_context(|| format!("{label}: head object"))?;
    ensure!(head.key == key, "{label}: head returned wrong logical key");
    ensure!(head.size_bytes == 10, "{label}: head returned wrong size");
    ensure!(
        head.last_modified.timestamp() > 0,
        "{label}: head returned invalid last-modified"
    );
    let streamed = collect_storage_bytes(
        storage
            .get_stream(key)
            .await
            .with_context(|| format!("{label}: open byte stream"))?,
    )
    .await?;
    ensure!(streamed == full, "{label}: streamed bytes mismatch");
    Ok(full)
}

async fn storage_copy_and_list_contract(
    storage: &dyn StorageAdapter,
    label: &str,
    key: &str,
    copy_key: &str,
    source: &Bytes,
) -> Result<()> {
    storage
        .put(
            copy_key,
            Bytes::from_static(b"old"),
            "application/octet-stream",
        )
        .await
        .with_context(|| format!("{label}: seed copy destination"))?;
    storage
        .copy(key, copy_key)
        .await
        .with_context(|| format!("{label}: copy object"))?;
    let copied = storage
        .get(copy_key, None, byte_limit(64))
        .await
        .with_context(|| format!("{label}: read copied object"))?;
    ensure!(copied == source, "{label}: copied bytes mismatch");
    storage
        .copy(key, key)
        .await
        .with_context(|| format!("{label}: same-key copy"))?;
    let missing_copy = storage.copy(&format!("{key}.missing"), copy_key).await;
    ensure!(
        missing_copy.is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: missing copy source did not return not_found"
    );
    let prefix = key.rsplit_once('/').map_or(key, |(value, _name)| value);
    let infos: Vec<_> = storage
        .list_stream(prefix)
        .try_collect()
        .await
        .with_context(|| format!("{label}: stream object metadata"))?;
    ensure!(
        infos
            .iter()
            .any(|info| info.key == key && info.size_bytes == 10),
        "{label}: list stream did not return source metadata: {infos:?}"
    );
    ensure!(
        infos
            .iter()
            .any(|info| info.key == copy_key && info.size_bytes == 10),
        "{label}: list stream did not return copy metadata: {infos:?}"
    );
    let listed = storage
        .list(prefix, item_limit(10))
        .await
        .with_context(|| format!("{label}: list objects"))?;
    ensure!(
        listed.iter().any(|listed_key| listed_key == key),
        "{label}: list did not return {key}: {listed:?}"
    );
    let partial_prefix = format!("{prefix}/pay");
    let partial = storage
        .list(&partial_prefix, item_limit(10))
        .await
        .with_context(|| format!("{label}: partial-prefix list"))?;
    ensure!(
        partial.iter().any(|listed_key| listed_key == key),
        "{label}: partial-prefix list did not return {key}: {partial:?}"
    );
    let bounded_list = storage.list(prefix, item_limit(1)).await;
    ensure!(
        bounded_list.is_err_and(|error| error.code == ErrorCode::QuotaExceeded),
        "{label}: bounded list did not return quota_exceeded"
    );
    Ok(())
}

async fn storage_boundary_contract(
    storage: &dyn StorageAdapter,
    label: &str,
    key: &str,
    copy_key: &str,
) -> Result<()> {
    for invalid in ["/absolute", "../escape", "a/./b", "a//b", "nul\0key"] {
        let Err(error) = storage
            .put(
                invalid,
                Bytes::from_static(b"x"),
                "application/octet-stream",
            )
            .await
        else {
            bail!("{label}: invalid key {invalid:?} unexpectedly succeeded");
        };
        ensure!(
            error.code == ErrorCode::InvalidPath,
            "{label}: invalid key returned {}",
            error.code
        );
    }

    let presign = storage.presign_get(key, Duration::from_mins(1)).await;
    if storage.capabilities().presign_get {
        let url = presign.with_context(|| format!("{label}: presign GET"))?;
        ensure!(url.starts_with("http"), "{label}: malformed presign URL");
    } else {
        let Err(error) = presign else {
            bail!("{label}: presign unexpectedly succeeded");
        };
        ensure!(
            error.code == ErrorCode::Unsupported,
            "{label}: unsupported presign returned {}",
            error.code
        );
    }

    storage
        .delete(key)
        .await
        .with_context(|| format!("{label}: delete object"))?;
    ensure!(
        storage.get(key, None, byte_limit(64)).await.is_err(),
        "{label}: deleted object remained readable"
    );
    storage
        .delete(copy_key)
        .await
        .with_context(|| format!("{label}: delete copied object"))?;
    Ok(())
}

async fn storage_contract(storage: &dyn StorageAdapter, label: &str) -> Result<()> {
    let key = format!("contract/{}/payload.bin", Uuid::new_v4());
    let copy_key = key.replace("payload.bin", "payload-copy.bin");
    let source = storage_read_contract(storage, label, &key).await?;
    storage_copy_and_list_contract(storage, label, &key, &copy_key, &source).await?;
    storage_boundary_contract(storage, label, &key, &copy_key).await
}

async fn l1_inline_contract(fs: &WorkspaceFs, label: &str) -> Result<Uuid> {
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
    let first_revision = first_stat
        .current_revision_id
        .context("L1 stat omitted current revision")?;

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

async fn l1_version_contract(fs: &WorkspaceFs, label: &str, first_revision: Uuid) -> Result<()> {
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

async fn l1_external_contract(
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

async fn l1_search_move_and_audit_contract(fs: &WorkspaceFs, label: &str) -> Result<()> {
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

async fn l1_error_contract(fs: &WorkspaceFs, label: &str) -> Result<()> {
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

async fn send_presigned_upload(ticket: &holtfs_core::UploadTicket, body: Bytes) -> Result<()> {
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

async fn l1_staging_contract(fs: &WorkspaceFs, label: &str) -> Result<()> {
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

async fn l1_adopt_replay_and_cas_contract(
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
    ensure!(
        stale_cas.is_err_and(|error| error.code == ErrorCode::Conflict),
        "{label}: L1 adopt ignored a stale CAS base"
    );
    Ok(())
}

async fn l1_adopt_error_contract(fs: &WorkspaceFs, borrowed_key: &str, label: &str) -> Result<()> {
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

async fn l1_adopt_contract(
    fs: &WorkspaceFs,
    storage: &dyn StorageAdapter,
    label: &str,
) -> Result<String> {
    let borrowed_key = format!("imports/{}/existing.bin", Uuid::new_v4());
    let body = Bytes::from_static(b"matrix borrowed bytes");
    storage
        .put(&borrowed_key, body.clone(), "application/octet-stream")
        .await
        .context("put L1 borrowed object")?;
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

async fn l1_successful_upload_contract(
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
    let other_workspace = WorkspaceFs::new(
        db,
        storage.clone(),
        Uuid::new_v4(),
        Actor::agent("matrix-cross-workspace", label),
        RuntimeOptions::new(32, Limits::default())?,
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

async fn l1_mismatched_upload_contract(fs: &WorkspaceFs, label: &str) -> Result<String> {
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

async fn l1_upload_contract(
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

async fn l1_expired_upload_gc_contract(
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
        .put(&staging_key, body, "application/octet-stream")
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

async fn l1_cleanup_failure_gc_contract(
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
        Actor::agent("matrix-cleanup-failure", label),
        RuntimeOptions::new(32, Limits::default())?,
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
        .put(&staging_key, body.clone(), "application/octet-stream")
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
        .head(&staging_key)
        .await
        .context("staging cleanup failure did not retain its object")?;

    let mut orphan_keys = Vec::with_capacity(5);
    for index in 0..5 {
        let orphan_body = format!("cleanup-orphan-{label}-{index}-{}", Uuid::new_v4());
        let key = format!("content/{}", migration_checksum(&orphan_body));
        storage
            .put(&key, Bytes::from(orphan_body), "application/octet-stream")
            .await
            .context("put multi-batch orphan")?;
        orphan_keys.push(key);
    }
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

async fn l1_gc_contract(
    fs: &WorkspaceFs,
    storage: &dyn StorageAdapter,
    borrowed_key: &str,
    pending_staging_key: Option<&str>,
    label: &str,
) -> Result<()> {
    let orphan_body = format!("orphan-{label}-{}", Uuid::new_v4());
    let orphan_key = format!("content/{}", migration_checksum(&orphan_body));
    let unmanaged_key = format!("unmanaged/{}", Uuid::new_v4());
    storage
        .put(
            &orphan_key,
            Bytes::from(orphan_body),
            "application/octet-stream",
        )
        .await
        .context("put L1 orphan object")?;
    storage
        .put(
            &unmanaged_key,
            Bytes::from_static(b"outside managed prefixes"),
            "application/octet-stream",
        )
        .await
        .context("put unmanaged-prefix object")?;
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
        .head(&orphan_key)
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
        .head(&orphan_key)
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
            .head(&orphan_key)
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: L1 GC orphan still exists"
    );
    storage
        .head(borrowed_key)
        .await
        .context("L1 GC deleted borrowed content")?;
    if let Some(staging_key) = pending_staging_key {
        storage
            .head(staging_key)
            .await
            .context("L1 GC deleted a pending upload")?;
    }
    storage
        .head(&unmanaged_key)
        .await
        .context("L1 GC deleted an object outside managed prefixes")?;
    fs.read(&path("/p2-atomic/data.bin")?)
        .await
        .context("L1 GC deleted committed staged content")?;
    Ok(())
}

async fn l1_p2_contract(
    fs: &WorkspaceFs,
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<()> {
    l1_staging_contract(fs, label).await?;
    let borrowed_key = l1_adopt_contract(fs, &*storage, label).await?;
    l1_expired_upload_gc_contract(fs, &*db, &*storage, label).await?;
    let pending_staging_key = l1_upload_contract(fs, db.clone(), storage.clone(), label).await?;
    l1_cleanup_failure_gc_contract(db, storage.clone(), label).await?;
    l1_gc_contract(
        fs,
        &*storage,
        &borrowed_key,
        pending_staging_key.as_deref(),
        label,
    )
    .await
}

async fn l1_contract(
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<()> {
    let workspace_id = Uuid::new_v4();
    let fs = WorkspaceFs::new(
        db.clone(),
        storage.clone(),
        workspace_id,
        Actor::agent("matrix-session", label),
        RuntimeOptions::new(32, Limits::default())?,
    )?;
    let first_revision = l1_inline_contract(&fs, label).await?;
    l1_version_contract(&fs, label, first_revision).await?;
    l1_external_contract(&fs, &*storage, label).await?;
    l1_search_move_and_audit_contract(&fs, label).await?;
    l1_error_contract(&fs, label).await?;
    l1_limits_contract(db.clone(), storage.clone(), label).await?;
    l1_p2_contract(&fs, db, storage, label).await
}

fn shell_error(execution: &ShellExecution, label: &str) -> Result<FsError> {
    FsError::from_json_line(&execution.stderr)
        .with_context(|| format!("{label}: shell stderr was not one structured JSON error"))
}

async fn shell_success(shell: &Shell, source: &str, label: &str) -> Result<Bytes> {
    let execution = shell.exec(source).await;
    ensure!(
        execution.status == 0 && execution.stderr.is_empty(),
        "{label}: shell source {source:?} failed with status {}: {}",
        execution.status,
        execution.stderr
    );
    Ok(execution.stdout)
}

async fn shell_read_contract(shell: &Shell, fs: &WorkspaceFs, label: &str) -> Result<Uuid> {
    shell_success(shell, "mkdir -p -- /shell/sub", label).await?;
    shell_success(shell, "echo alpha > /shell/a.txt", label).await?;
    let initial_revision = fs
        .stat(&path("/shell/a.txt")?)
        .await?
        .current_revision_id
        .context("shell initial revision")?;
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

async fn shell_write_history_contract(
    shell: &Shell,
    initial_revision: Uuid,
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

async fn shell_capability_and_control_contract(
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

async fn shell_contract(
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<()> {
    let fs = WorkspaceFs::new(
        db,
        storage.clone(),
        Uuid::new_v4(),
        Actor::agent("matrix-shell", label),
        RuntimeOptions::new(32, Limits::default())?,
    )?;
    let shell = Shell::new(fs.clone());
    ensure!(shell.commands().len() == 18, "{label}: incomplete registry");
    let initial_revision = shell_read_contract(&shell, &fs, label).await?;
    shell_write_history_contract(&shell, initial_revision, label).await?;
    shell_capability_and_control_contract(&shell, &*storage, label).await
}

async fn l1_limits_contract(
    db: Arc<dyn DbAdapter>,
    storage: Arc<dyn StorageAdapter>,
    label: &str,
) -> Result<()> {
    l1_file_and_direct_node_limits(db.clone(), storage.clone(), label).await?;
    l1_staged_node_limit(db.clone(), storage.clone(), label).await?;
    l1_search_limits(db, storage, label).await
}

async fn l1_concurrent_node_limit_contract(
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

async fn l1_file_and_direct_node_limits(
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

async fn l1_staged_node_limit(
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

async fn l1_search_limits(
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

async fn scoped_savepoint_body(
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

async fn host_transaction_contract(kind: DbKind, handle: &DbHandle, label: &str) -> Result<()> {
    use sqlx::Connection as _;

    let fs = WorkspaceFs::new(
        handle.adapter.clone(),
        Arc::new(MemoryAdapter::new()),
        Uuid::new_v4(),
        Actor::agent("matrix-host-tx", label),
        RuntimeOptions::new(64 * 1024, Limits::default())?,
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
        DbKind::Postgres => {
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
    Ok(())
}

async fn run_case(
    db_kind: DbKind,
    storage_kind: StorageKind,
    postgres_url: &str,
    minio_endpoint: &str,
) -> Result<()> {
    let label = format!("{db_kind}+{storage_kind}");
    let db = open_db(db_kind, postgres_url)
        .await
        .with_context(|| format!("{label}: provision database"))?;
    let storage = open_storage(storage_kind, minio_endpoint, Uuid::new_v4())
        .with_context(|| format!("{label}: provision storage"))?;
    db_contract(&*db.adapter)
        .await
        .with_context(|| format!("{label}: DB contract"))?;
    db_check_constraints_contract(db_kind, &db)
        .await
        .with_context(|| format!("{label}: DB CHECK constraint contract"))?;
    storage_contract(&*storage.adapter, &label)
        .await
        .with_context(|| format!("{label}: storage contract"))?;
    host_transaction_contract(db_kind, &db, &label)
        .await
        .with_context(|| format!("{label}: host transaction contract"))?;
    l1_contract(db.adapter.clone(), storage.adapter.clone(), &label)
        .await
        .with_context(|| format!("{label}: L1 contract"))?;
    shell_contract(db.adapter, storage.adapter.clone(), &label)
        .await
        .with_context(|| format!("{label}: shell contract"))?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker; run `make test-contract`"]
async fn all_six_adapter_combinations() -> Result<()> {
    let postgres = Postgres::default()
        .with_tag("17.6-alpine")
        .start()
        .await
        .context("start PostgreSQL 17 testcontainer")?;
    let postgres_host = postgres
        .get_host()
        .await
        .context("resolve PostgreSQL testcontainer host")?;
    let postgres_port = postgres
        .get_host_port_ipv4(POSTGRES_PORT)
        .await
        .context("resolve PostgreSQL testcontainer port")?;
    let postgres_url =
        format!("postgres://postgres:postgres@{postgres_host}:{postgres_port}/postgres");
    verify_postgres_v1_upgrade(&postgres_url).await?;

    let minio = MinIO::default()
        .with_env_var("MINIO_ROOT_USER", S3_ACCESS_KEY)
        .with_env_var("MINIO_ROOT_PASSWORD", S3_SECRET_KEY)
        .start()
        .await
        .context("start MinIO testcontainer")?;
    let minio_host = minio
        .get_host()
        .await
        .context("resolve MinIO testcontainer host")?;
    let minio_port = minio
        .get_host_port_ipv4(MINIO_PORT)
        .await
        .context("resolve MinIO testcontainer port")?;
    let minio_endpoint = format!("http://{minio_host}:{minio_port}");
    create_minio_bucket(&minio_endpoint).await?;

    for db_kind in [DbKind::Sqlite, DbKind::Postgres] {
        for storage_kind in [StorageKind::Memory, StorageKind::Local, StorageKind::S3] {
            run_case(db_kind, storage_kind, &postgres_url, &minio_endpoint).await?;
        }
    }
    Ok(())
}
