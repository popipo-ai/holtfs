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
    Actor, ByteStream, DbAdapter, ErrorCode, FsError, ObjectInfoStream, ObjectLocator, OpCtx,
    OssConfig, S3Config, StorageAdapter, StorageCaps, WorkspacePath,
};
use holtfs_db::{PostgresAdapter, SqliteAdapter};
use holtfs_storage::{LocalFsAdapter, MemoryAdapter, OssAdapter, S3Adapter};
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
    /// bound layout：renamed file_graph 表 + manifest 最小授权角色（0014/0018 P5）。
    PostgresBound,
}

impl fmt::Display for DbKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite => f.write_str("sqlite"),
            Self::Postgres => f.write_str("postgres"),
            Self::PostgresBound => f.write_str("postgres-bound"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum StorageKind {
    Memory,
    Local,
    S3,
    /// 0015 D6：真实 OSS 凭证列（无 HOLTFS_TEST_OSS_* 环境时整列跳过）。
    Oss,
}

impl fmt::Display for StorageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory => f.write_str("memory"),
            Self::Local => f.write_str("local"),
            Self::S3 => f.write_str("s3"),
            Self::Oss => f.write_str("oss"),
        }
    }
}

pub(crate) struct StorageFixture {
    pub(crate) adapter: Arc<dyn StorageAdapter>,
    pub(crate) host_seed: HostSeed,
    pub(crate) _local_root: Option<TempDir>,
}

/// 宿主视角的种子写入（0015）：borrowed 命名空间的对象由宿主自有渠道写入，
/// 不经 HoltFS storage port（port 对 borrowed 拒绝写——防线的另一面）。
pub(crate) enum HostSeed {
    Memory(MemoryAdapter),
    Local(std::path::PathBuf),
    S3 {
        endpoint: String,
    },
    /// OSS 宿主侧种子：裸 OpenDAL operator（宿主自有 client，不经 port）。
    Oss(opendal::Operator),
}

impl HostSeed {
    pub(crate) async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        match self {
            Self::Memory(adapter) => {
                adapter
                    .host_put(key, data, "application/octet-stream")
                    .await;
                Ok(())
            }
            Self::Local(root) => {
                let path = root.join(key);
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .context("create host seed parent")?;
                }
                tokio::fs::write(&path, &data)
                    .await
                    .context("write host seed object")
            }
            Self::S3 { endpoint } => {
                let endpoint = endpoint.parse().context("parse MinIO endpoint")?;
                let bucket = Bucket::new(endpoint, UrlStyle::Path, S3_BUCKET, S3_REGION)
                    .context("build host seed bucket request")?;
                let credentials = Credentials::new(S3_ACCESS_KEY, S3_SECRET_KEY);
                let action = bucket.put_object(Some(&credentials), key);
                let url = action.sign(Duration::from_mins(1));
                let response = reqwest::Client::new()
                    .put(url)
                    .body(data.to_vec())
                    .send()
                    .await
                    .context("send host seed PUT")?;
                if !response.status().is_success() {
                    bail!("host seed PUT failed with {}", response.status());
                }
                Ok(())
            }
            Self::Oss(operator) => operator
                .write(key, data.to_vec())
                .await
                .map(|_metadata| ())
                .map_err(|_error| anyhow::anyhow!("oss host seed PUT failed")),
        }
    }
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

    async fn put(&self, locator: &ObjectLocator, data: Bytes, mime: &str) -> Result<(), FsError> {
        self.inner.put(locator, data, mime).await
    }

    async fn get(
        &self,
        locator: &ObjectLocator,
        range: Option<Range<u64>>,
        max_bytes: NonZeroU64,
    ) -> Result<Bytes, FsError> {
        self.inner.get(locator, range, max_bytes).await
    }

    async fn head(&self, locator: &ObjectLocator) -> Result<holtfs_core::ObjectInfo, FsError> {
        self.inner.head(locator).await
    }

    async fn get_stream(&self, locator: &ObjectLocator) -> Result<ByteStream, FsError> {
        self.inner.get_stream(locator).await
    }

    fn list_stream(&self, prefix: &str) -> ObjectInfoStream {
        self.inner.list_stream(prefix)
    }

    async fn copy(&self, from: &ObjectLocator, to: &ObjectLocator) -> Result<(), FsError> {
        self.inner.copy(from, to).await
    }

    async fn presign_get(&self, locator: &ObjectLocator, ttl: Duration) -> Result<String, FsError> {
        self.inner.presign_get(locator, ttl).await
    }

    async fn presign_put(&self, locator: &ObjectLocator, ttl: Duration) -> Result<String, FsError> {
        self.inner.presign_put(locator, ttl).await
    }

    async fn delete(&self, locator: &ObjectLocator) -> Result<(), FsError> {
        if locator.key() == self.failed_key && self.enabled.load(Ordering::Relaxed) {
            return Err(FsError::new(
                ErrorCode::Backend,
                "injected storage delete failure",
            ));
        }
        self.inner.delete(locator).await
    }
}

pub(crate) fn managed(key: &str) -> ObjectLocator {
    ObjectLocator::managed(key).expect("valid managed locator")
}

pub(crate) fn borrowed(key: &str) -> ObjectLocator {
    ObjectLocator::borrowed(key).expect("valid borrowed locator")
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
    /// 本次 fixture 的 layout（managed 默认；PostgresBound 为 renamed bound）。
    pub(crate) layout: holtfs_core::DbLayout,
}

/// check-constraints 套件的物理命名视图：managed 即 canonical；bound 取自 layout
/// 的 file_graph 映射（`insert_timestamps=false` 表示最小授权角色不含时间列
/// INSERT 权限，语句必须省略它们走 DB default）。
pub(crate) struct ConstraintNames {
    pub(crate) nodes: String,
    pub(crate) revisions: String,
    pub(crate) op_log: String,
    pub(crate) node_name: String,
    pub(crate) node_kind: String,
    pub(crate) node_created: String,
    pub(crate) node_modified: String,
    pub(crate) rev_node_id: String,
    pub(crate) rev_content_text: String,
    pub(crate) rev_content_key: String,
    pub(crate) rev_size: String,
    pub(crate) rev_mime: String,
    pub(crate) rev_status: String,
    pub(crate) insert_timestamps: bool,
}

pub(crate) fn constraint_names(kind: DbKind, db: &DbHandle) -> ConstraintNames {
    let canonical = |prefix: String| ConstraintNames {
        nodes: format!("{prefix}nodes"),
        revisions: format!("{prefix}revisions"),
        op_log: format!("{prefix}op_log"),
        node_name: "name".to_string(),
        node_kind: "kind".to_string(),
        node_created: "created_at".to_string(),
        node_modified: "modified_at".to_string(),
        rev_node_id: "node_id".to_string(),
        rev_content_text: "content_text".to_string(),
        rev_content_key: "content_key".to_string(),
        rev_size: "size_bytes".to_string(),
        rev_mime: "mime_type".to_string(),
        rev_status: "status".to_string(),
        insert_timestamps: true,
    };
    match kind {
        DbKind::Sqlite => canonical("holtfs_".to_string()),
        DbKind::Postgres => canonical(format!("{}.", db.schema)),
        DbKind::PostgresBound => {
            let graph = db
                .layout
                .file_graph
                .as_ref()
                .expect("PostgresBound handle must carry a file_graph binding");
            ConstraintNames {
                nodes: graph.nodes.table.clone(),
                revisions: graph.revisions.table.clone(),
                op_log: format!("{}.op_log", db.schema),
                node_name: graph.nodes.columns.name.clone(),
                node_kind: graph.nodes.columns.kind.clone(),
                node_created: graph.nodes.columns.created_at.clone(),
                node_modified: graph.nodes.columns.modified_at.clone(),
                rev_node_id: graph.revisions.columns.node_id.clone(),
                rev_content_text: graph.revisions.columns.content_text.clone(),
                rev_content_key: graph.revisions.columns.content_key.clone(),
                rev_size: graph.revisions.columns.size_bytes.clone(),
                rev_mime: graph.revisions.columns.mime_type.clone(),
                rev_status: graph.revisions.columns.status.clone(),
                insert_timestamps: false,
            }
        }
    }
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

// bound 臂的 provision（fixture DDL + 角色 + claim）与既有两臂同处，拆开会割裂
// 「同一 open_db 三种拓扑」的可视性。
#[allow(clippy::too_many_lines)]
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
                layout: holtfs_core::DbLayout::default(),
            })
        }
        DbKind::PostgresBound => {
            let managed_schema = format!("holtfs_bound_{}", Uuid::new_v4().simple());
            let host_schema = format!("host_bound_{}", Uuid::new_v4().simple());
            let role = format!("holtfs_bound_{}", Uuid::new_v4().simple());
            let mut connection = sqlx::any::AnyConnectOptions::from_str(postgres_url)
                .context("parse PostgreSQL bound contract URL")?
                .connect()
                .await
                .context("connect PostgreSQL bound contract database")?;
            // managed schema（协调表 + control）由迁移承载；bound fixture 由 descriptor 发射。
            holtfs_schema::migrate(
                &mut connection,
                holtfs_core::Dialect::Postgres,
                &managed_schema,
            )
            .await
            .context("migrate PostgreSQL bound managed schema")?;
            let drifts = holtfs_schema::verify(
                &mut connection,
                holtfs_core::Dialect::Postgres,
                &managed_schema,
            )
            .await
            .context("verify PostgreSQL bound managed schema")?;
            ensure!(
                drifts.is_empty(),
                "PostgreSQL bound schema drift: {drifts:?}"
            );
            let fixture = holtfs_schema::fixture::emit_file_graph_fixture(&host_schema)
                .context("emit bound file_graph fixture")?;
            for statement in &fixture.ddl {
                connection
                    .execute(statement.as_str())
                    .await
                    .with_context(|| format!("execute bound fixture DDL: {statement}"))?;
            }
            // 最小授权角色：恰为 descriptor manifest（F5 的运行时证明）。
            for statement in [
                format!("CREATE ROLE {role} LOGIN PASSWORD 'holtfs-bound'"),
                format!("GRANT USAGE ON SCHEMA {managed_schema} TO {role}"),
                format!("GRANT ALL ON ALL TABLES IN SCHEMA {managed_schema} TO {role}"),
                format!("GRANT USAGE ON SCHEMA {host_schema} TO {role}"),
            ] {
                connection.execute(statement.as_str()).await?;
            }
            for statement in fixture.grant_sql(&role) {
                connection.execute(statement.as_str()).await?;
            }
            let validated = fixture.layout.validate(holtfs_core::Dialect::Postgres)?;
            holtfs_schema::bound::claim_layout_fingerprint(
                &mut connection,
                holtfs_core::Dialect::Postgres,
                &managed_schema,
                &validated,
            )
            .await
            .context("claim bound layout fingerprint")?;
            let limited_url = postgres_url.replacen(
                "postgres://postgres:postgres@",
                &format!("postgres://{role}:holtfs-bound@"),
                1,
            );
            let adapter = PostgresAdapter::connect_with_layout(
                &limited_url,
                &managed_schema,
                std::num::NonZeroU32::new(10).unwrap_or(std::num::NonZeroU32::MIN),
                &fixture.layout,
            )
            .await
            .context("connect PostgreSQL bound adapter")?;
            Ok(DbHandle {
                adapter: Arc::new(adapter),
                url: limited_url,
                schema: managed_schema,
                layout: fixture.layout,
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
                layout: holtfs_core::DbLayout::default(),
            })
        }
    }
}

/// 0015 D6：真实 OSS 凭证（CI secret；缺任一必填项则整列跳过）。
pub(crate) fn oss_test_config() -> Option<OssConfig> {
    let read = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let (Some(endpoint), Some(bucket), Some(access_key_id), Some(access_key_secret)) = (
        read("HOLTFS_TEST_OSS_ENDPOINT"),
        read("HOLTFS_TEST_OSS_BUCKET"),
        read("HOLTFS_TEST_OSS_ACCESS_KEY_ID"),
        read("HOLTFS_TEST_OSS_ACCESS_KEY_SECRET"),
    ) else {
        eprintln!("matrix oss column skipped: HOLTFS_TEST_OSS_* credentials are not fully set");
        return None;
    };
    Some(
        OssConfig::builder()
            .endpoint(endpoint)
            .bucket(bucket)
            .access_key_id(access_key_id)
            .access_key_secret(access_key_secret)
            .presign_endpoint(read("HOLTFS_TEST_OSS_PRESIGN_ENDPOINT"))
            .security_token(read("HOLTFS_TEST_OSS_SECURITY_TOKEN"))
            .managed_prefix("holtfs-matrix".to_string())
            .build(),
    )
}

pub(crate) fn open_storage(
    kind: StorageKind,
    minio_endpoint: &str,
    oss_config: Option<&OssConfig>,
    case_id: Uuid,
) -> Result<StorageFixture> {
    match kind {
        StorageKind::Memory => {
            let adapter = MemoryAdapter::new();
            Ok(StorageFixture {
                adapter: Arc::new(adapter.clone()),
                host_seed: HostSeed::Memory(adapter),
                _local_root: None,
            })
        }
        StorageKind::Local => {
            let root = tempfile::tempdir().context("create local storage contract root")?;
            let adapter = LocalFsAdapter::new(root.path());
            Ok(StorageFixture {
                adapter: Arc::new(adapter),
                host_seed: HostSeed::Local(root.path().to_path_buf()),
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
                host_seed: HostSeed::S3 {
                    endpoint: minio_endpoint.to_string(),
                },
                _local_root: None,
            })
        }
        StorageKind::Oss => {
            let base = oss_config.context("oss column requires HOLTFS_TEST_OSS_* env")?;
            let config = OssConfig::builder()
                .endpoint(base.endpoint.clone())
                .bucket(base.bucket.clone())
                .access_key_id(base.access_key_id.clone())
                .access_key_secret(base.access_key_secret.clone())
                .presign_endpoint(base.presign_endpoint.clone())
                .security_token(base.security_token.clone())
                .managed_prefix(format!("{}/{case_id}", base.managed_prefix))
                .addressing_style(base.addressing_style)
                .presign_addressing_style(base.presign_addressing_style)
                .build();
            let adapter = OssAdapter::new(&config).context("build OSS contract adapter")?;
            let host_operator = holtfs_storage::oss::build_raw_oss_operator(&config)
                .context("build OSS host channel")?;
            Ok(StorageFixture {
                adapter: Arc::new(adapter),
                host_seed: HostSeed::Oss(host_operator),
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
