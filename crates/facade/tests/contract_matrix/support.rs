//! Shared fixtures and provisioning for the adapter contract matrix.
//!
//! Symlink escape for local storage remains covered only by
//! `holtfs-storage` zero-dep `tests/contract.rs`, not this matrix.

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
use holtfs_core::{
    Actor, ByteStream, DbAdapter, ErrorCode, FsError, ObjectInfoStream, OpCtx, S3Config,
    StorageAdapter, StorageCaps, WorkspacePath,
};
use holtfs_db::{PostgresAdapter, SqliteAdapter};
use holtfs_storage::{LocalFsAdapter, MemoryAdapter, S3Adapter};
use rusty_s3::{Bucket, Credentials, S3Action as _, UrlStyle};
use sha2::{Digest as _, Sha256};
use sqlx::{ConnectOptions as _, Executor as _, Row as _};
use tempfile::TempDir;
use uuid::Uuid;

pub(crate) const POSTGRES_PORT: u16 = 5432;
pub(crate) const MINIO_PORT: u16 = 9000;
pub(crate) const S3_ACCESS_KEY: &str = "minioadmin";
pub(crate) const S3_SECRET_KEY: &str = "minioadmin";
pub(crate) const S3_BUCKET: &str = "holtfs-contract";
pub(crate) const S3_REGION: &str = "us-east-1";

#[derive(Clone, Copy, Debug)]
pub(crate) enum DbKind {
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
pub(crate) enum StorageKind {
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

pub(crate) struct StorageFixture {
    pub(crate) adapter: Arc<dyn StorageAdapter>,
    pub(crate) _local_root: Option<TempDir>,
}

/// Fault-injection boundary for proving post-commit cleanup and GC convergence.
pub(crate) struct DeleteFailureStorage {
    pub(crate) inner: Arc<dyn StorageAdapter>,
    pub(crate) failed_key: String,
    pub(crate) enabled: Arc<AtomicBool>,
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

pub(crate) fn path(value: &str) -> Result<WorkspacePath> {
    WorkspacePath::new(value).with_context(|| format!("invalid test path {value}"))
}

pub(crate) fn op_ctx() -> OpCtx<'static> {
    OpCtx::autonomous(Actor::agent("contract-session", "contract-turn").expect("valid actor"))
}

pub(crate) fn idempotent_ctx(key: &str) -> OpCtx<'static> {
    op_ctx().with_idempotency_key(key)
}

pub(crate) fn byte_limit(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap_or(NonZeroU64::MIN)
}

pub(crate) fn item_limit(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).unwrap_or(NonZeroUsize::MIN)
}

pub(crate) async fn collect_storage_bytes(stream: ByteStream) -> Result<Bytes> {
    stream
        .try_fold(Vec::new(), |mut output, chunk| async move {
            output.extend_from_slice(&chunk);
            Ok(output)
        })
        .await
        .map(Bytes::from)
        .context("consume storage byte stream")
}

pub(crate) struct DbHandle {
    pub(crate) adapter: Arc<dyn DbAdapter>,
    pub(crate) url: String,
    /// PostgreSQL 的合同 schema 名；SQLite 固定为约定前缀 `"holtfs"`。
    pub(crate) schema: String,
}

pub(crate) fn migration_checksum(sql: &str) -> String {
    Sha256::digest(sql.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut encoded, byte| {
            let _ = write!(encoded, "{byte:02x}");
            encoded
        })
}

pub(crate) fn postgres_v1_fixture_migration(schema: &str) -> String {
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

pub(crate) async fn apply_postgres_v1_fixture(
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

pub(crate) async fn verify_postgres_v1_upgrade(postgres_url: &str) -> Result<()> {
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
        .context("upgrade PostgreSQL fixture from v1 to the current contract")?;
    ensure!(
        applied == [2, 3, 4],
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

    verify_postgres_name_integrity_constraint(&mut connection, &schema).await
}

/// 契约 v3：PG 侧的 `nodes_name_no_control_chars` 必须在 DB 层不可绕过，且被
/// `verify()` 核对（D3-3）——否则手工 DROP 后 doctor 不报 drift，纵深防御落空。
async fn verify_postgres_name_integrity_constraint(
    connection: &mut sqlx::AnyConnection,
    schema: &str,
) -> Result<()> {
    let insert = format!(
        "INSERT INTO {schema}.nodes (id, workspace_id, parent_id, name, kind) VALUES \
         (gen_random_uuid(), gen_random_uuid(), NULL, $1, 'directory')"
    );
    for name in ["a\nb", "a\tb", "a\u{7f}b", "a\u{1b}[31mb"] {
        let rejected = sqlx::query(&insert)
            .bind(name)
            .execute(&mut *connection)
            .await;
        ensure!(
            rejected.is_err(),
            "PostgreSQL must reject raw-SQL name {name:?} under contract v3"
        );
    }
    // 合法名仍必须写得进去——CHECK 不得过度收紧。
    sqlx::query(&insert)
        .bind("ordinary-name")
        .execute(&mut *connection)
        .await
        .context("contract v3 CHECK must still admit ordinary names")?;

    sqlx::query(&format!(
        "ALTER TABLE {schema}.nodes DROP CONSTRAINT nodes_name_no_control_chars"
    ))
    .execute(&mut *connection)
    .await
    .context("drop the v3 constraint to prove verify() detects its absence")?;
    let drifts = holtfs_schema::verify(connection, holtfs_core::Dialect::Postgres, schema)
        .await
        .context("verify after dropping the v3 constraint")?;
    ensure!(
        drifts
            .iter()
            .any(|drift| drift.contains("nodes_name_no_control_chars")),
        "verify() must report the dropped v3 constraint as drift, got: {drifts:?}"
    );
    Ok(())
}

pub(crate) async fn open_db(kind: DbKind, postgres_url: &str) -> Result<DbHandle> {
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

pub(crate) fn open_storage(
    kind: StorageKind,
    minio_endpoint: &str,
    case_id: Uuid,
) -> Result<StorageFixture> {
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

pub(crate) async fn create_minio_bucket(endpoint: &str) -> Result<()> {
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
