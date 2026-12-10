//! HoltFS unified entry-point facade.
//!
//! [`open`] performs a read-only schema contract check before constructing adapters. The optional
//! `migrate` feature adds [`open_with_migration`] as an explicit provisioning convenience; core and
//! adapter crates remain unaware of DDL.

#![forbid(unsafe_code)]

use std::{num::NonZeroU32, sync::Arc};

pub use holtfs_core::*;
pub use holtfs_db::{PgRpcAdapter, PostgresAdapter, SqliteAdapter};
pub use holtfs_shell::*;
pub use holtfs_storage::{LocalFsAdapter, MemoryAdapter, OssAdapter, S3Adapter};
use sqlx::Connection as _;

/// Open a workspace after a read-only schema v2 contract check.
///
/// This function never executes DDL. Missing or old contracts return `schema_missing` or
/// `schema_version_too_old` and must be provisioned separately.
pub async fn open(
    config: FsConfig,
    workspace: uuid::Uuid,
    actor: Actor,
) -> Result<WorkspaceFs, FsError> {
    open_inner(config, workspace, actor, Provisioning::ReadOnly).await
}

/// Apply all pending migrations, verify the contract, and return an opened workspace.
#[cfg(feature = "migrate")]
pub async fn open_with_migration(
    config: FsConfig,
    workspace: uuid::Uuid,
    actor: Actor,
) -> Result<WorkspaceFs, FsError> {
    open_inner(config, workspace, actor, Provisioning::Migrate).await
}

#[derive(Clone, Copy, Debug)]
enum Provisioning {
    ReadOnly,
    #[cfg(feature = "migrate")]
    Migrate,
}

#[cfg(feature = "migrate")]
impl Provisioning {
    async fn apply(
        self,
        connection: &mut sqlx::AnyConnection,
        dialect: Dialect,
        schema: &str,
    ) -> Result<(), FsError> {
        match self {
            Self::ReadOnly => Ok(()),
            Self::Migrate => {
                holtfs_schema::migrate(connection, dialect, schema).await?;
                Ok(())
            }
        }
    }
}

#[cfg(not(feature = "migrate"))]
impl Provisioning {
    async fn apply(
        self,
        _connection: &mut sqlx::AnyConnection,
        _dialect: Dialect,
        _schema: &str,
    ) -> Result<(), FsError> {
        match self {
            Self::ReadOnly => Ok(()),
        }
    }
}

async fn open_inner(
    config: FsConfig,
    workspace: uuid::Uuid,
    actor: Actor,
    provisioning: Provisioning,
) -> Result<WorkspaceFs, FsError> {
    config.validate()?;
    let dialect = database_dialect(&config.db.url)?;
    reject_isolated_memory_database(&config.db.url, dialect)?;
    sqlx::any::install_default_drivers();
    let mut connection = sqlx::AnyConnection::connect(&config.db.url)
        .await
        .map_err(|_| {
            FsError::new(
                ErrorCode::Backend,
                "failed to connect for schema validation",
            )
            .with_retryable(true)
        })?;

    provisioning
        .apply(&mut connection, dialect, &config.db.schema)
        .await?;
    let validated = config.db.layout.validate(dialect)?;
    // claim 归 provision 动作（schema/0004 D4-3）：`holtfs migrate up` 与等价的
    // `open_with_migration` 都执行 fingerprint claim；open/doctor 只读比对。
    #[cfg(feature = "migrate")]
    if matches!(provisioning, Provisioning::Migrate) && validated.is_bound() {
        holtfs_schema::bound::claim_layout_fingerprint(
            &mut connection,
            dialect,
            &config.db.schema,
            &validated,
        )
        .await?;
    }
    holtfs_schema::ensure_schema(&mut connection, dialect, &config.db.schema).await?;
    // bound open 门禁（0014 §7.1 / ADR-0011）：layout 含 bound 绑定时 fail-closed——
    // fingerprint、catalog（relkind/RLS/trigger/约束/列形状）、privilege（列级最小授权）。
    if validated.is_bound() {
        holtfs_schema::bound::check_bound_open_gates(
            &mut connection,
            &validated,
            &config.db.schema,
        )
        .await?;
    }

    // Keep the validation connection alive while the adapter pool connects. Named SQLite shared
    // memory databases only survive while at least one connection remains open.
    let filesystem = assemble(
        &config,
        dialect,
        workspace,
        actor,
        validated.revision_chain(),
    )
    .await;
    drop(connection);
    filesystem
}

async fn assemble(
    config: &FsConfig,
    dialect: Dialect,
    workspace: uuid::Uuid,
    actor: Actor,
    revision_chain: RevisionChain,
) -> Result<WorkspaceFs, FsError> {
    let pool_size = NonZeroU32::new(config.db.pool_size).ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "validated database pool size unexpectedly became zero",
        )
        .with_constraint("database_pool_size")
    })?;
    let db: Arc<dyn DbAdapter> = match dialect {
        Dialect::Postgres => Arc::new(
            PostgresAdapter::connect_with_layout(
                &config.db.url,
                &config.db.schema,
                pool_size,
                &config.db.layout,
            )
            .await
            .map_err(|error| adapter_open_error("PostgreSQL", &error))?,
        ),
        Dialect::Sqlite => Arc::new(
            SqliteAdapter::connect_with_pool_size(&config.db.url, pool_size)
                .await
                .map_err(|error| adapter_open_error("SQLite", &error))?,
        ),
    };
    let storage = build_storage(&config.storage)?;
    // 0019 §6 / 0022 D-impl-6：open 期由 ValidatedLayout 档位 + storage 能力合成
    // capabilities，一次合成、热路径直读。
    let capabilities =
        Capabilities::new(revision_chain, PresignSupport::from(storage.capabilities()));
    WorkspaceFs::new(
        db,
        storage,
        workspace,
        actor,
        config.runtime_options()?,
        capabilities,
    )
}

/// Construct the configured storage adapter without opening the database.
///
/// Diagnostics use this entry point so concrete adapter selection remains centralized in the
/// facade while storage health can still be checked when the database is unavailable.
pub fn build_storage(config: &StorageConfig) -> Result<Arc<dyn StorageAdapter>, FsError> {
    let storage: Arc<dyn StorageAdapter> = match &config.backend {
        StorageBackend::Memory => Arc::new(MemoryAdapter::new()),
        StorageBackend::LocalFs { root } => Arc::new(LocalFsAdapter::new(root)),
        StorageBackend::S3(s3) => Arc::new(S3Adapter::new(s3).map_err(|error| {
            FsError::new(error.code, "invalid S3 storage configuration")
                .with_retryable(error.retryable)
        })?),
        StorageBackend::Oss(oss) => Arc::new(OssAdapter::new(oss).map_err(|error| {
            FsError::new(error.code, "invalid OSS storage configuration")
                .with_retryable(error.retryable)
        })?),
        _ => {
            return Err(FsError::new(
                ErrorCode::Unsupported,
                "this facade version does not support the configured storage backend",
            ));
        }
    };
    Ok(storage)
}

fn adapter_open_error(adapter: &'static str, error: &FsError) -> FsError {
    FsError::new(
        error.code,
        format!("failed to initialize {adapter} adapter"),
    )
    .with_retryable(error.retryable)
}

fn reject_isolated_memory_database(url: &str, dialect: Dialect) -> Result<(), FsError> {
    if dialect == Dialect::Sqlite && matches!(url, "sqlite::memory:" | "sqlite://:memory:") {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "facade open cannot share an isolated SQLite :memory: database across its schema and \
             adapter connections",
        )
        .with_constraint("database_url")
        .with_hint("use a named SQLite URI with mode=memory&cache=shared, or a file-backed URL"));
    }
    Ok(())
}
