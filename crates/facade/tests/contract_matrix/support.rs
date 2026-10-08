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
    Actor, ByteStream, ContentWriteResult, CurrentContent, DbAdapter, ErrorCode, FsError,
    ObjectInfoStream, ObjectLocator, OpCtx, Revision, S3Config, StorageAdapter, StorageCaps,
    WorkspacePath,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DbKind {
    Sqlite,
    Postgres,
    /// bound layout：renamed file_graph 表 + manifest 最小授权角色（0014/0018 P5）。
    PostgresBound,
    /// bound current_only 档：renamed 单表（含内容列）+ 收窄 manifest 角色（0022 P5）。
    PostgresBoundCurrentOnly,
}

impl fmt::Display for DbKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite => f.write_str("sqlite"),
            Self::Postgres => f.write_str("postgres"),
            Self::PostgresBound => f.write_str("postgres-bound"),
            Self::PostgresBoundCurrentOnly => f.write_str("postgres-bound-current-only"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum StorageKind {
    Memory,
    Local,
    S3,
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

/// OSS 臂的 env 凭证（0023 D-impl-8）：长期 AK/SK 组 + STS 组（齐备时优先——CI
/// 推荐临时凭证）。存在性判断只看不空；任何日志/错误不回显值。
pub(crate) struct OssCredentials {
    endpoint: String,
    presign_endpoint: Option<String>,
    bucket: String,
    access_key_id: String,
    access_key_secret: String,
    security_token: Option<String>,
    borrowed_prefix: String,
}

impl OssCredentials {
    const REQUIRED_HINT: &'static str = concat!(
        "HOLTFS_TEST_OSS_ENDPOINT / HOLTFS_TEST_OSS_BUCKET / HOLTFS_TEST_OSS_ACCESS_KEY_ID / ",
        "HOLTFS_TEST_OSS_ACCESS_KEY_SECRET（或齐备的 HOLTFS_TEST_OSS_STS_* 三件套）"
    );

    /// 从 env 解析；endpoint/bucket 或凭证组不齐返回 `None`（调用方按
    /// `HOLTFS_REQUIRE_OSS` 决定显式跳过或 fail-closed）。
    pub(crate) fn from_env() -> Option<Self> {
        fn var(name: &str) -> Option<String> {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        }
        let (Some(endpoint), Some(bucket)) = (
            var("HOLTFS_TEST_OSS_ENDPOINT"),
            var("HOLTFS_TEST_OSS_BUCKET"),
        ) else {
            return None;
        };
        // STS 组齐备优先（CI 推荐临时凭证）；否则回落长期 AK/SK 组。
        let sts = (
            var("HOLTFS_TEST_OSS_STS_ACCESS_KEY_ID"),
            var("HOLTFS_TEST_OSS_STS_ACCESS_KEY_SECRET"),
            var("HOLTFS_TEST_OSS_STS_SECURITY_TOKEN"),
        );
        let (access_key_id, access_key_secret, security_token) = match sts {
            (Some(id), Some(secret), Some(token)) => (id, secret, Some(token)),
            _ => match (
                var("HOLTFS_TEST_OSS_ACCESS_KEY_ID"),
                var("HOLTFS_TEST_OSS_ACCESS_KEY_SECRET"),
            ) {
                (Some(id), Some(secret)) => (id, secret, None),
                _ => return None,
            },
        };
        Some(Self {
            endpoint,
            presign_endpoint: var("HOLTFS_TEST_OSS_PRESIGN_ENDPOINT"),
            bucket,
            access_key_id,
            access_key_secret,
            security_token,
            borrowed_prefix: var("HOLTFS_TEST_OSS_BORROWED_PREFIX")
                .unwrap_or_else(|| "holtfs-matrix-borrowed".to_string()),
        })
    }

    /// D-impl-8 收口：`HOLTFS_REQUIRE_OSS=1` 且无凭证 → fail-closed 红（防 secret
    /// 被删/过期后矩阵静默降级）；否则显式跳过（exit 绿 + 调用方打日志）。
    pub(crate) fn require_or_skip() -> Result<Option<Self>> {
        let require = std::env::var("HOLTFS_REQUIRE_OSS").is_ok_and(|value| value == "1");
        match (Self::from_env(), require) {
            (Some(credentials), _) => Ok(Some(credentials)),
            (None, true) => bail!(
                "HOLTFS_REQUIRE_OSS=1 but the OSS credentials are incomplete; set {}",
                Self::REQUIRED_HINT
            ),
            (None, false) => Ok(None),
        }
    }

    /// 每案独立的 OSS 配置（managed_prefix 走 `matrix/{case_id}`，同 S3 臂形状）。
    fn config(&self, case_id: Uuid) -> holtfs_core::OssConfig {
        let mut config = holtfs_core::OssConfig::builder()
            .endpoint(self.endpoint.clone())
            .bucket(self.bucket.clone())
            .access_key_id(self.access_key_id.clone())
            .access_key_secret(self.access_key_secret.clone())
            .managed_prefix(format!("matrix/{case_id}"))
            .build();
        config.presign_endpoint.clone_from(&self.presign_endpoint);
        config.security_token.clone_from(&self.security_token);
        config
    }
}

pub(crate) struct StorageFixture {
    pub(crate) adapter: Arc<dyn StorageAdapter>,
    seeder: BorrowedSeeder,
    /// borrowed 对象的 key 前缀（OSS 臂 = 凭证的 borrowed_prefix + `/`；其余臂空串）。
    /// borrowed RAM policy 按前缀授予只读，fixture 的 borrowed key 必须落在该前缀下。
    borrowed_prefix: String,
    _local_root: Option<TempDir>,
}

/// D-impl-4：borrowed 种子一律带外播种（port 的 `put(Borrowed)` 被 §2.4 拒绝）——
/// memory/s3 用 adapter 的 doc-hidden inherent seed；local 直接写 root 下文件。
enum BorrowedSeeder {
    Memory(MemoryAdapter),
    LocalFs(std::path::PathBuf),
    S3(Arc<S3Adapter>),
    Oss(Arc<OssAdapter>),
}

impl StorageFixture {
    /// 带外播种 borrowed 对象（位于 managed 命名空间之外——D-impl-2 回归的前提）。
    pub(crate) async fn seed_borrowed(&self, key: &str, data: Bytes, mime: &str) -> Result<()> {
        match &self.seeder {
            BorrowedSeeder::Memory(adapter) => adapter
                .seed_object(key, data, mime)
                .await
                .context("seed memory borrowed"),
            BorrowedSeeder::LocalFs(root) => {
                let path = root.join(key);
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .context("create local borrowed seed parent")?;
                }
                tokio::fs::write(&path, &data)
                    .await
                    .context("write local borrowed seed")
            }
            BorrowedSeeder::S3(adapter) => adapter
                .seed_object(key, data, mime)
                .await
                .context("seed s3 borrowed"),
            BorrowedSeeder::Oss(adapter) => adapter
                .seed_object(key, data, mime)
                .await
                .context("seed oss borrowed"),
        }
    }

    /// borrowed fixture 的完整 key（本臂 borrowed 前缀 + 相对 key；其余臂空串即原样）。
    pub(crate) fn borrowed_key(&self, key: &str) -> String {
        format!("{}{key}", self.borrowed_prefix)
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

    async fn put(&self, key: &ObjectLocator, data: Bytes, mime: &str) -> Result<(), FsError> {
        self.inner.put(key, data, mime).await
    }

    async fn get(
        &self,
        key: &ObjectLocator,
        range: Option<Range<u64>>,
        max_bytes: NonZeroU64,
    ) -> Result<Bytes, FsError> {
        self.inner.get(key, range, max_bytes).await
    }

    async fn head(&self, key: &ObjectLocator) -> Result<holtfs_core::ObjectInfo, FsError> {
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &ObjectLocator) -> Result<ByteStream, FsError> {
        self.inner.get_stream(key).await
    }

    fn list_stream(&self, prefix: &str) -> ObjectInfoStream {
        self.inner.list_stream(prefix)
    }

    async fn copy(&self, from: &ObjectLocator, to: &ObjectLocator) -> Result<(), FsError> {
        self.inner.copy(from, to).await
    }

    async fn presign_get(&self, key: &ObjectLocator, ttl: Duration) -> Result<String, FsError> {
        self.inner.presign_get(key, ttl).await
    }

    async fn presign_put(&self, key: &ObjectLocator, ttl: Duration) -> Result<String, FsError> {
        self.inner.presign_put(key, ttl).await
    }

    async fn delete(&self, key: &ObjectLocator) -> Result<(), FsError> {
        if key.key() == self.failed_key && self.enabled.load(Ordering::Relaxed) {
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

/// 由 adapter 绑定的档位与 storage 能力派生 capabilities（与 facade open 期合成同值）。
pub(crate) fn capabilities_for(
    db: &dyn DbAdapter,
    storage: &dyn StorageAdapter,
) -> holtfs_core::Capabilities {
    holtfs_core::Capabilities::new(
        db.revision_chain(),
        holtfs_core::PresignSupport::from(storage.capabilities()),
    )
}

/// full 档位的两态解包：本矩阵的既有臂全部携带 revision 链（0022 Phase 5 才引入
/// current_only 臂），Unversioned 分支在这些臂上不可达。
pub(crate) fn expect_versioned_content(content: CurrentContent) -> Result<Revision> {
    match content {
        CurrentContent::Versioned(revision) => Ok(revision),
        CurrentContent::Unversioned(_) => bail!("expected a versioned current content"),
    }
}

pub(crate) fn expect_versioned_write(result: ContentWriteResult) -> Result<Revision> {
    match result {
        ContentWriteResult::Versioned(revision) => Ok(revision),
        ContentWriteResult::Unversioned(_) => bail!("expected a versioned write result"),
    }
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
    /// 超级用户/管理连接 URL（CHECK 行为断言与载荷 sabotage 用；bound 臂的 `url`
    /// 是最小授权角色，不能 ASSERT 需要绕开列级授权的写入）。
    pub(crate) admin_url: String,
    /// PostgreSQL 的合同 schema 名；SQLite 固定为约定前缀 `"holtfs"`。
    pub(crate) schema: String,
    /// 本次 fixture 的 layout（managed 默认；bound 臂为 renamed 绑定）。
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
            let holtfs_core::FileGraphBinding::Full {
                nodes, revisions, ..
            } = graph
            else {
                panic!("PostgresBound is the full closure");
            };
            ConstraintNames {
                nodes: nodes.table.clone(),
                revisions: revisions.table.clone(),
                op_log: format!("{}.op_log", db.schema),
                node_name: nodes.columns.name.clone(),
                node_kind: nodes.columns.kind.clone(),
                node_created: nodes.columns.created_at.clone(),
                node_modified: nodes.columns.modified_at.clone(),
                rev_node_id: revisions.columns.node_id.clone(),
                rev_content_text: revisions.columns.content_text.clone(),
                rev_content_key: revisions.columns.content_key.clone(),
                rev_size: revisions.columns.size_bytes.clone(),
                rev_mime: revisions.columns.mime_type.clone(),
                rev_status: revisions.columns.status.clone(),
                insert_timestamps: false,
            }
        }
        DbKind::PostgresBoundCurrentOnly => {
            panic!("current_only has no revisions table; use current_only_constraint_names")
        }
    }
}

/// current_only 臂的物理命名视图：单表 17 列 + managed op_log（0022 P5；
/// `insert_timestamps=false` 的语义同 bound full 臂——最小授权角色不含时间列
/// INSERT 权限）。
pub(crate) struct CurrentOnlyConstraintNames {
    pub(crate) nodes: String,
    pub(crate) op_log: String,
    pub(crate) workspace_id: String,
    pub(crate) node_name: String,
    pub(crate) node_kind: String,
    pub(crate) current_revision_id: String,
    pub(crate) deleted_at: String,
    pub(crate) content_text: String,
    pub(crate) content_key: String,
    pub(crate) content_hash: String,
    pub(crate) size: String,
    pub(crate) mime: String,
    pub(crate) integrity: String,
    pub(crate) ownership: String,
}

pub(crate) fn current_only_constraint_names(db: &DbHandle) -> CurrentOnlyConstraintNames {
    let graph = db
        .layout
        .file_graph
        .as_ref()
        .expect("PostgresBoundCurrentOnly handle must carry a file_graph binding");
    let holtfs_core::FileGraphBinding::CurrentOnly { nodes } = graph else {
        panic!("PostgresBoundCurrentOnly is the single-table binding");
    };
    let c = &nodes.columns;
    CurrentOnlyConstraintNames {
        nodes: nodes.table.clone(),
        op_log: format!("{}.op_log", db.schema),
        workspace_id: c.workspace_id.clone(),
        node_name: c.name.clone(),
        node_kind: c.kind.clone(),
        current_revision_id: c.current_revision_id.clone(),
        deleted_at: c.deleted_at.clone(),
        content_text: c.content_text.clone(),
        content_key: c.content_key.clone(),
        content_hash: c.content_hash.clone(),
        size: c.size_bytes.clone(),
        mime: c.mime_type.clone(),
        integrity: c.integrity_status.clone(),
        ownership: c.content_ownership.clone(),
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
// 「同一 open_db 四种拓扑」的可视性。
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
                admin_url: url.clone(),
                url,
                schema: "holtfs".to_string(),
                layout: holtfs_core::DbLayout::default(),
            })
        }
        DbKind::PostgresBound => {
            let host_schema = format!("host_bound_{}", Uuid::new_v4().simple());
            let fixture = holtfs_schema::fixture::emit_file_graph_fixture(&host_schema)
                .context("emit bound file_graph fixture")?;
            open_bound_db(postgres_url, &fixture).await
        }
        DbKind::PostgresBoundCurrentOnly => {
            let host_schema = format!("host_bound_co_{}", Uuid::new_v4().simple());
            let fixture = holtfs_schema::fixture::emit_current_only_fixture(&host_schema)
                .context("emit bound current_only fixture")?;
            open_bound_db(postgres_url, &fixture).await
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
                admin_url: postgres_url.to_string(),
                url: postgres_url.to_string(),
                schema,
                layout: holtfs_core::DbLayout::default(),
            })
        }
    }
}

/// 两个 bound 臂共享的 provision：managed 协调表迁移 + fixture DDL + 最小授权角色
///（恰为 descriptor manifest，F5 的运行时证明）+ fingerprint claim + 受限角色连接。
async fn open_bound_db(
    postgres_url: &str,
    fixture: &holtfs_schema::fixture::BoundFixture,
) -> Result<DbHandle> {
    let managed_schema = format!("holtfs_bound_{}", Uuid::new_v4().simple());
    let role = format!("holtfs_bound_{}", Uuid::new_v4().simple());
    let mut connection = sqlx::any::AnyConnectOptions::from_str(postgres_url)
        .context("parse PostgreSQL bound contract URL")?
        .connect()
        .await
        .context("connect PostgreSQL bound contract database")?;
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
    for statement in &fixture.ddl {
        connection
            .execute(statement.as_str())
            .await
            .with_context(|| format!("execute bound fixture DDL: {statement}"))?;
    }
    for statement in [
        format!("CREATE ROLE {role} LOGIN PASSWORD 'holtfs-bound'"),
        format!("GRANT USAGE ON SCHEMA {managed_schema} TO {role}"),
        format!("GRANT ALL ON ALL TABLES IN SCHEMA {managed_schema} TO {role}"),
        // 0021 最小权限模板：control 对 runtime 只读（写 control = claim 权威）。
        format!("REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON {managed_schema}.control FROM {role}"),
        format!("GRANT USAGE ON SCHEMA {} TO {role}", fixture.host_schema),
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
        admin_url: postgres_url.to_string(),
        schema: managed_schema,
        layout: fixture.layout.clone(),
    })
}

pub(crate) fn open_storage(
    kind: StorageKind,
    minio_endpoint: &str,
    case_id: Uuid,
    oss: Option<&OssCredentials>,
) -> Result<StorageFixture> {
    match kind {
        StorageKind::Memory => {
            let adapter = MemoryAdapter::new();
            Ok(StorageFixture {
                adapter: Arc::new(adapter.clone()),
                seeder: BorrowedSeeder::Memory(adapter),
                borrowed_prefix: String::new(),
                _local_root: None,
            })
        }
        StorageKind::Local => {
            let root = tempfile::tempdir().context("create local storage contract root")?;
            let adapter = LocalFsAdapter::new(root.path());
            Ok(StorageFixture {
                adapter: Arc::new(adapter),
                seeder: BorrowedSeeder::LocalFs(root.path().to_path_buf()),
                borrowed_prefix: String::new(),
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
            let adapter = Arc::new(S3Adapter::new(&config).context("build S3 contract adapter")?);
            Ok(StorageFixture {
                adapter: adapter.clone(),
                seeder: BorrowedSeeder::S3(adapter),
                borrowed_prefix: String::new(),
                _local_root: None,
            })
        }
        StorageKind::Oss => {
            let credentials = oss.context("OSS storage kind requires resolved credentials")?;
            let adapter = Arc::new(
                OssAdapter::new(&credentials.config(case_id))
                    .context("build OSS contract adapter")?,
            );
            let borrowed_prefix = format!("{}/", credentials.borrowed_prefix.trim_matches('/'));
            Ok(StorageFixture {
                adapter: adapter.clone(),
                seeder: BorrowedSeeder::Oss(adapter),
                borrowed_prefix,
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
    // Chainguard 构建在打出 "API:" 日志后到 S3 网关可写之间仍有窗口
    //（XMinioServerNotInitialized 503）；有界重试收敛之。
    let client = reqwest::Client::new();
    let mut last_error: Option<String> = None;
    for _ in 0..20 {
        let url = bucket
            .create_bucket(&credentials)
            .sign(Duration::from_mins(1));
        let response = client
            .put(url)
            .send()
            .await
            .context("send MinIO create-bucket request")?;
        if response.status().is_success() {
            return Ok(());
        }
        let status = response.status();
        let body = response
            .text()
            .await
            .context("read MinIO create-bucket error")?;
        last_error = Some(format!("{status}: {body}"));
        if !body.contains("ServerNotInitialized") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    bail!(
        "MinIO create bucket failed with {}",
        last_error.unwrap_or_else(|| "unknown error".to_string())
    )
}
