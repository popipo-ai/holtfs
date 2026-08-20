//! holtfs-schema — schema 契约与迁移（设计文档 §5，契约 `specs/schema/0001-contract.md`）。
//!
//! 本 crate 是**唯一允许执行 DDL 的地方**；`holtfs-db` 与 `holtfs-core` 对
//! provision 机制零感知——runtime 只读检查契约版本（[`schema_version`]）。
//!
//! 分层：
//! - [`migrate`] / [`status`] / [`verify`]：provision 与校验（本 crate）
//! - runtime 只读检查：[`schema_version`]（`holtfs-db` 在 `open()` 时调用）

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use holtfs_core::{Dialect, ErrorCode, FsError, validate_schema_name};
use sha2::{Digest, Sha256};
use sqlx::{AnyConnection, Executor as _, Row};

/// 当前 schema 契约版本（整数递增；runtime 要求 `max(schema_migrations.version) >=
/// SCHEMA_VERSION`）。
pub const SCHEMA_VERSION: i32 = 1;

/// PostgreSQL 方言的内嵌迁移（与契约 v1 逐字一致）。
pub const POSTGRES_0001: &str = include_str!("../migrations/postgres/0001_init.sql");

/// SQLite 方言的内嵌迁移（与契约 v1 逐字一致）。
pub const SQLITE_0001: &str = include_str!("../migrations/sqlite/0001_init.sql");

/// 迁移记账表名（不含 schema 前缀；PG 侧由 search_path 限定）。
const MIGRATIONS_TABLE: &str = "schema_migrations";

/// 一条迁移记录。
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct MigrationRow {
    /// 契约版本号。
    pub version: i32,
    /// 应用时间（数据库时钟）。
    pub applied_at: String,
    /// 迁移内容 sha256（hex），用于 drift 检测。
    pub checksum: String,
}

/// `status()` 的返回。
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct MigrationStatus {
    /// 已应用的迁移（version → 记录）。
    pub applied: BTreeMap<i32, MigrationRow>,
    /// 尚未应用的已知迁移版本。
    pub pending: Vec<i32>,
}

impl MigrationStatus {
    /// 当前 schema 版本（已应用的最大版本号；无迁移记录则为 0）。
    #[must_use]
    pub fn current_version(&self) -> i32 {
        self.applied.keys().next_back().copied().unwrap_or(0)
    }
}

fn dialect_sql(dialect: Dialect, version: i32) -> Result<&'static str, FsError> {
    match (dialect, version) {
        (Dialect::Postgres, 1) => Ok(POSTGRES_0001),
        (Dialect::Sqlite, 1) => Ok(SQLITE_0001),
        (d, v) => Err(FsError::new(
            ErrorCode::Internal,
            format!("no migration for dialect {} version {v}", d.as_str()),
        )),
    }
}

fn checksum(sql: &str) -> String {
    let mut h = Sha256::new();
    h.update(sql.as_bytes());
    hex::encode(h.finalize())
}

// sha2 的 Digest::finalize 输出是 GenericArray，hex 编码手写以避免多一个依赖。
mod hex {
    use std::fmt::Write as _;

    pub fn encode(bytes: impl AsRef<[u8]>) -> String {
        bytes.as_ref().iter().fold(String::new(), |mut acc, b| {
            let _ = write!(acc, "{b:02x}");
            acc
        })
    }
}

fn migrations_table_for(dialect: Dialect, schema: &str) -> String {
    match dialect {
        Dialect::Postgres => format!("{schema}.{MIGRATIONS_TABLE}"),
        Dialect::Sqlite => format!("holtfs_{MIGRATIONS_TABLE}"),
    }
}

fn validate_namespace(dialect: Dialect, schema: &str) -> Result<(), FsError> {
    if dialect == Dialect::Postgres {
        validate_schema_name(schema)?;
    }
    Ok(())
}

fn is_missing_table(error: &sqlx::Error, dialect: Dialect) -> bool {
    match error {
        sqlx::Error::Database(database) => match dialect {
            Dialect::Postgres => matches!(database.code().as_deref(), Some("42P01" | "3F000")),
            Dialect::Sqlite => database.message().contains("no such table"),
        },
        _ => false,
    }
}

fn backend_err(op: &str, e: impl std::fmt::Display) -> FsError {
    FsError::new(ErrorCode::Backend, format!("{op} failed: {e}")).with_retryable(true)
}

/// 应用某方言的全部待执行迁移（幂等：`IF NOT EXISTS` + 版本行去重）。
///
/// `schema` 仅对 postgres 方言有意义（SQLite 无 schema 概念）。
pub async fn migrate(
    conn: &mut AnyConnection,
    dialect: Dialect,
    schema: &str,
) -> Result<Vec<i32>, FsError> {
    validate_namespace(dialect, schema)?;
    let mut applied = Vec::new();
    let current = schema_version(conn, dialect, schema).await?;
    for v in (current + 1)..=SCHEMA_VERSION {
        let sql = dialect_sql(dialect, v)?;
        let sum = checksum(sql);
        // 迁移文件的 `$CHECKSUM$` 占位符替换为内容哈希。
        // PG 方言按 §5.4 支持 schema 命名空间可配：DDL 内以规范名 `holtfs` 书写，
        // 迁移时整体替换为目标 schema（SQLite 无 schema 概念，此步为空操作）。
        let sql = sql.replace("$CHECKSUM$", &sum);
        let sql = substitute_schema(&sql, dialect, schema);
        for stmt in split_statements(&sql) {
            let res = conn.execute(stmt.as_str()).await;
            if let Err(e) = res {
                // CREATE EXTENSION 是可选加速（契约 §3.6）。并发迁移在同一实例上同时
                // 建扩展会撞 PG catalog 竞态（pg_extension_name_index duplicate key），
                // 该错误对 `IF NOT EXISTS` 语句安全忽略。
                let is_create_extension = stmt
                    .trim_start()
                    .to_uppercase()
                    .starts_with("CREATE EXTENSION");
                let is_concurrent_ext_dup = e.to_string().contains("pg_extension_name_index");
                if is_create_extension && is_concurrent_ext_dup {
                    tracing::warn!("concurrent CREATE EXTENSION race tolerated");
                } else {
                    return Err(backend_err("migrate statement", e));
                }
            }
        }
        applied.push(v);
        tracing::info!(
            version = v,
            dialect = dialect.as_str(),
            schema = schema,
            "applied migration"
        );
    }
    Ok(applied)
}

/// 把 PG 方言 DDL 里的规范 schema 名 `holtfs` 替换为目标命名空间。
/// 覆盖 `holtfs.`（限定引用）与 `SCHEMA holtfs`（建 schema 语句）两种形态。
/// SQLite 无 schema 概念，原样返回。
fn substitute_schema(sql: &str, dialect: Dialect, schema: &str) -> String {
    if dialect != Dialect::Postgres || schema == "holtfs" {
        return sql.to_string();
    }
    sql.replace("holtfs.", &format!("{schema}."))
        .replace("SCHEMA holtfs", &format!("SCHEMA {schema}"))
        .replace(
            "SCHEMA IF NOT EXISTS holtfs",
            &format!("SCHEMA IF NOT EXISTS {schema}"),
        )
}

/// 当前 schema 版本（无记账表或空表返回 0）。
pub async fn schema_version(
    conn: &mut AnyConnection,
    dialect: Dialect,
    schema: &str,
) -> Result<i32, FsError> {
    validate_namespace(dialect, schema)?;
    let table = migrations_table_for(dialect, schema);
    let q = format!("SELECT max(version) AS v FROM {table}");
    match conn.fetch_optional(q.as_str()).await {
        Ok(Some(row)) => row
            .try_get::<Option<i32>, _>("v")
            .map(Option::unwrap_or_default)
            .map_err(|e| backend_err("schema version read", e)),
        // 记账表不存在或空表 = 未迁移，版本为 0；其余数据库错误必须上抛。
        Ok(None) => Ok(0),
        Err(error) if is_missing_table(&error, dialect) => Ok(0),
        Err(error) => Err(backend_err("schema version query", error)),
    }
}

/// 只读检查 runtime 所需的最低 schema 版本。
///
/// 本函数不执行 DDL：缺少迁移表返回 `schema_missing`，版本过旧返回
/// `schema_version_too_old`，并给出 provisioning 提示。
pub async fn ensure_schema(
    conn: &mut AnyConnection,
    dialect: Dialect,
    schema: &str,
) -> Result<(), FsError> {
    let version = schema_version(conn, dialect, schema).await?;
    if version == 0 {
        return Err(
            FsError::new(ErrorCode::SchemaMissing, "schema contract is missing")
                .with_hint("run the schema migration command or provision contract v1 manually"),
        );
    }
    if version < SCHEMA_VERSION {
        return Err(FsError::new(
            ErrorCode::SchemaVersionTooOld,
            format!("schema version {version} is older than required version {SCHEMA_VERSION}"),
        )
        .with_hint("apply pending schema migrations before opening the filesystem"));
    }
    Ok(())
}

/// 迁移状态（已应用 + 待应用）。
pub async fn status(
    conn: &mut AnyConnection,
    dialect: Dialect,
    schema: &str,
) -> Result<MigrationStatus, FsError> {
    validate_namespace(dialect, schema)?;
    let table = migrations_table_for(dialect, schema);
    // `sqlx::Any` does not provide a portable direct decode from PostgreSQL
    // `TIMESTAMPTZ` into `String`; normalize the presentation type in SQL.
    let applied_at = match dialect {
        Dialect::Postgres => "applied_at::text AS applied_at",
        Dialect::Sqlite => "applied_at",
    };
    let q = format!("SELECT version, {applied_at}, checksum FROM {table} ORDER BY version");
    let rows = match conn.fetch_all(q.as_str()).await {
        Ok(rows) => rows,
        Err(error) if is_missing_table(&error, dialect) => Vec::new(),
        Err(error) => return Err(backend_err("status query", error)),
    };
    let mut applied = BTreeMap::new();
    for r in rows {
        let version: i32 = r
            .try_get("version")
            .map_err(|e| backend_err("status read", e))?;
        let applied_at: String = r
            .try_get("applied_at")
            .map_err(|e| backend_err("status read", e))?;
        let checksum: String = r
            .try_get("checksum")
            .map_err(|e| backend_err("status read", e))?;
        applied.insert(
            version,
            MigrationRow {
                version,
                applied_at,
                checksum,
            },
        );
    }
    let pending =
        ((applied.keys().next_back().copied().unwrap_or(0) + 1)..=SCHEMA_VERSION).collect();
    Ok(MigrationStatus { applied, pending })
}

/// 校验已应用迁移的 checksum 与内嵌 DDL 一致（drift 检测）。
///
/// 返回空 Vec = 无 drift；非空 = 逐条 drift 描述。
pub async fn verify(
    conn: &mut AnyConnection,
    dialect: Dialect,
    schema: &str,
) -> Result<Vec<String>, FsError> {
    validate_namespace(dialect, schema)?;
    let st = status(conn, dialect, schema).await?;
    let mut drifts = Vec::new();
    for (v, row) in &st.applied {
        let expected = checksum(dialect_sql(dialect, *v)?);
        if *row.checksum != expected {
            drifts.push(format!(
                "migration v{v}: checksum drift (db={}, expected={expected})",
                row.checksum
            ));
        }
    }
    drifts.extend(verify_schema_shape(conn, dialect, schema).await?);
    Ok(drifts)
}

#[derive(Clone, Copy)]
struct ExpectedColumn {
    table: &'static str,
    name: &'static str,
    postgres_type: &'static str,
    sqlite_type: &'static str,
}

const EXPECTED_COLUMNS: &[ExpectedColumn] = &[
    ExpectedColumn {
        table: "workspaces",
        name: "id",
        postgres_type: "uuid",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "workspaces",
        name: "owner_id",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "workspaces",
        name: "name",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "workspaces",
        name: "metadata",
        postgres_type: "jsonb",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "workspaces",
        name: "created_at",
        postgres_type: "timestamp with time zone",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "nodes",
        name: "id",
        postgres_type: "uuid",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "nodes",
        name: "workspace_id",
        postgres_type: "uuid",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "nodes",
        name: "parent_id",
        postgres_type: "uuid",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "nodes",
        name: "name",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "nodes",
        name: "kind",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "nodes",
        name: "current_revision_id",
        postgres_type: "uuid",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "nodes",
        name: "deleted_at",
        postgres_type: "timestamp with time zone",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "nodes",
        name: "created_at",
        postgres_type: "timestamp with time zone",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "nodes",
        name: "modified_at",
        postgres_type: "timestamp with time zone",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "revisions",
        name: "id",
        postgres_type: "uuid",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "revisions",
        name: "node_id",
        postgres_type: "uuid",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "revisions",
        name: "base_revision_id",
        postgres_type: "uuid",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "revisions",
        name: "storage",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "revisions",
        name: "content_text",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "revisions",
        name: "content_key",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "revisions",
        name: "content_hash",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "revisions",
        name: "size_bytes",
        postgres_type: "bigint",
        sqlite_type: "INTEGER",
    },
    ExpectedColumn {
        table: "revisions",
        name: "mime_type",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "revisions",
        name: "status",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "revisions",
        name: "actor",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "revisions",
        name: "created_at",
        postgres_type: "timestamp with time zone",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "op_log",
        name: "log_id",
        postgres_type: "uuid",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "op_log",
        name: "workspace_id",
        postgres_type: "uuid",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "op_log",
        name: "node_id",
        postgres_type: "uuid",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "op_log",
        name: "op",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "op_log",
        name: "actor",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "op_log",
        name: "idempotency_key",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "op_log",
        name: "from_revision_id",
        postgres_type: "uuid",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "op_log",
        name: "to_revision_id",
        postgres_type: "uuid",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "op_log",
        name: "detail",
        postgres_type: "jsonb",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "op_log",
        name: "created_at",
        postgres_type: "timestamp with time zone",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "schema_migrations",
        name: "version",
        postgres_type: "integer",
        sqlite_type: "INTEGER",
    },
    ExpectedColumn {
        table: "schema_migrations",
        name: "applied_at",
        postgres_type: "timestamp with time zone",
        sqlite_type: "TEXT",
    },
    ExpectedColumn {
        table: "schema_migrations",
        name: "checksum",
        postgres_type: "text",
        sqlite_type: "TEXT",
    },
];

const SQLITE_REQUIRED_INDEXES: &[&str] = &[
    "nodes_uniq_parent",
    "nodes_uniq_root",
    "nodes_children_idx",
    "revisions_node_idx",
    "op_log_idem_idx",
    "op_log_ws_time_idx",
    "op_log_node_idx",
];

const POSTGRES_REQUIRED_INDEXES: &[&str] = &[
    "nodes_uniq_idx",
    "nodes_children_idx",
    "nodes_ws_idx",
    "revisions_node_idx",
    "revisions_content_trgm_idx",
    "op_log_idem_idx",
    "op_log_ws_time_idx",
    "op_log_node_idx",
];

async fn verify_schema_shape(
    conn: &mut AnyConnection,
    dialect: Dialect,
    schema: &str,
) -> Result<Vec<String>, FsError> {
    match dialect {
        Dialect::Postgres => verify_postgres_shape(conn, schema).await,
        Dialect::Sqlite => verify_sqlite_shape(conn).await,
    }
}

async fn verify_sqlite_shape(conn: &mut AnyConnection) -> Result<Vec<String>, FsError> {
    let mut actual_columns = BTreeSet::new();
    for table in [
        "workspaces",
        "nodes",
        "revisions",
        "op_log",
        "schema_migrations",
    ] {
        let physical = format!("holtfs_{table}");
        let query = format!("PRAGMA table_info('{physical}')");
        let rows = conn
            .fetch_all(query.as_str())
            .await
            .map_err(|error| backend_err("verify sqlite columns", error))?;
        for row in rows {
            let name: String = row
                .try_get("name")
                .map_err(|error| backend_err("verify sqlite column name", error))?;
            let sql_type: String = row
                .try_get("type")
                .map_err(|error| backend_err("verify sqlite column type", error))?;
            actual_columns.insert((table.to_string(), name, sql_type.to_ascii_uppercase()));
        }
    }
    let rows = conn
        .fetch_all("SELECT name FROM sqlite_master WHERE type='index'")
        .await
        .map_err(|error| backend_err("verify sqlite indexes", error))?;
    let mut indexes = BTreeSet::new();
    for row in rows {
        indexes.insert(
            row.try_get::<String, _>("name")
                .map_err(|error| backend_err("verify sqlite index name", error))?,
        );
    }
    Ok(shape_drifts(
        Dialect::Sqlite,
        &actual_columns,
        &indexes,
        SQLITE_REQUIRED_INDEXES,
    ))
}

async fn verify_postgres_shape(
    conn: &mut AnyConnection,
    schema: &str,
) -> Result<Vec<String>, FsError> {
    let rows = sqlx::query(
        "SELECT table_name::text AS table_name, column_name::text AS column_name, data_type::text \
         AS data_type FROM information_schema.columns WHERE table_schema=$1",
    )
    .bind(schema)
    .fetch_all(&mut *conn)
    .await
    .map_err(|error| backend_err("verify postgres columns", error))?;
    let mut actual_columns = BTreeSet::new();
    for row in rows {
        actual_columns.insert((
            row.try_get::<String, _>("table_name")
                .map_err(|error| backend_err("verify postgres table name", error))?,
            row.try_get::<String, _>("column_name")
                .map_err(|error| backend_err("verify postgres column name", error))?,
            row.try_get::<String, _>("data_type")
                .map_err(|error| backend_err("verify postgres column type", error))?,
        ));
    }
    let rows =
        sqlx::query("SELECT indexname::text AS indexname FROM pg_indexes WHERE schemaname=$1")
            .bind(schema)
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| backend_err("verify postgres indexes", error))?;
    let mut indexes = BTreeSet::new();
    for row in rows {
        indexes.insert(
            row.try_get::<String, _>("indexname")
                .map_err(|error| backend_err("verify postgres index name", error))?,
        );
    }
    let mut drifts = shape_drifts(
        Dialect::Postgres,
        &actual_columns,
        &indexes,
        POSTGRES_REQUIRED_INDEXES,
    );
    let constraint_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pg_constraint c JOIN pg_namespace n ON n.oid=c.connamespace \
         WHERE n.nspname=$1 AND c.conname='nodes_current_revision_fk')",
    )
    .bind(schema)
    .fetch_one(&mut *conn)
    .await
    .map_err(|error| backend_err("verify postgres constraints", error))?;
    if !constraint_exists {
        drifts.push("constraint nodes_current_revision_fk is missing".to_string());
    }
    Ok(drifts)
}

fn shape_drifts(
    dialect: Dialect,
    actual_columns: &BTreeSet<(String, String, String)>,
    actual_indexes: &BTreeSet<String>,
    required_indexes: &[&str],
) -> Vec<String> {
    let mut drifts = Vec::new();
    for column in EXPECTED_COLUMNS {
        let expected_type = match dialect {
            Dialect::Postgres => column.postgres_type,
            Dialect::Sqlite => column.sqlite_type,
        };
        if !actual_columns.contains(&(
            column.table.to_string(),
            column.name.to_string(),
            expected_type.to_string(),
        )) {
            drifts.push(format!(
                "column {}.{} is missing or has the wrong type (expected {expected_type})",
                column.table, column.name
            ));
        }
    }
    for index in required_indexes {
        if !actual_indexes.contains(*index) {
            drifts.push(format!("index {index} is missing"));
        }
    }
    drifts
}

/// 将迁移文件按分号切分为独立语句（跳过注释行与空行）。
///
/// 契约 DDL 内无存储过程/触发器/函数，分号不出现于字符串字面量或 dollar-quoting
/// 中，简单切分即可。若未来迁移含过程体，此函数需升级为语法感知切分。
fn split_statements(sql: &str) -> Vec<String> {
    sql.split(';')
        .map(|s| {
            s.lines()
                .filter(|l| !l.trim_start().starts_with("--"))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use sqlx::Connection as _;

    use super::*;

    async fn sqlite_conn() -> AnyConnection {
        sqlx::any::install_default_drivers();
        // 直连内存库，不走连接池（AnyConnection 实现 Connection）。
        AnyConnection::connect("sqlite::memory:")
            .await
            .expect("connect sqlite memory")
    }

    #[tokio::test]
    async fn sqlite_migrate_is_idempotent_and_verifies() {
        let mut conn = sqlite_conn().await;
        conn.execute("PRAGMA foreign_keys = ON").await.unwrap();

        let first = migrate(&mut conn, Dialect::Sqlite, "holtfs")
            .await
            .expect("migrate 1");
        assert_eq!(first, vec![1]);
        let second = migrate(&mut conn, Dialect::Sqlite, "holtfs")
            .await
            .expect("migrate 2");
        assert!(second.is_empty(), "second migrate must be a no-op");

        let v = schema_version(&mut conn, Dialect::Sqlite, "holtfs")
            .await
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);

        let drifts = verify(&mut conn, Dialect::Sqlite, "holtfs").await.unwrap();
        assert!(drifts.is_empty(), "no drift expected: {drifts:?}");

        let st = status(&mut conn, Dialect::Sqlite, "holtfs").await.unwrap();
        assert_eq!(st.current_version(), 1);
        assert!(st.pending.is_empty());
        ensure_schema(&mut conn, Dialect::Sqlite, "holtfs")
            .await
            .expect("migrated schema is accepted");
    }

    #[tokio::test]
    async fn ensure_schema_reports_missing_contract() {
        let mut conn = sqlite_conn().await;
        let error = ensure_schema(&mut conn, Dialect::Sqlite, "holtfs")
            .await
            .expect_err("empty database must fail the runtime check");
        assert_eq!(error.code, ErrorCode::SchemaMissing);
    }

    #[tokio::test]
    async fn sqlite_verify_detects_drift() {
        let mut conn = sqlite_conn().await;
        conn.execute("PRAGMA foreign_keys = ON").await.unwrap();
        migrate(&mut conn, Dialect::Sqlite, "holtfs").await.unwrap();
        // 人为删除契约列；迁移记账 checksum 不变，verify 仍必须检查真实结构。
        conn.execute("ALTER TABLE holtfs_workspaces DROP COLUMN owner_id")
            .await
            .unwrap();
        let drifts = verify(&mut conn, Dialect::Sqlite, "holtfs").await.unwrap();
        assert_eq!(drifts.len(), 1);
        assert!(drifts[0].contains("column workspaces.owner_id"));
    }

    #[tokio::test]
    async fn sqlite_verify_detects_checksum_drift() {
        let mut conn = sqlite_conn().await;
        migrate(&mut conn, Dialect::Sqlite, "holtfs").await.unwrap();
        conn.execute("UPDATE holtfs_schema_migrations SET checksum='deadbeef' WHERE version=1")
            .await
            .unwrap();
        let drifts = verify(&mut conn, Dialect::Sqlite, "holtfs").await.unwrap();
        assert!(drifts.iter().any(|drift| drift.contains("checksum drift")));
    }

    #[tokio::test]
    async fn postgres_schema_identifier_is_validated_before_sql() {
        let mut conn = sqlite_conn().await;
        let error = migrate(&mut conn, Dialect::Postgres, "x; DROP SCHEMA x")
            .await
            .expect_err("SQL fragment must be rejected before database access");
        assert_eq!(error.code, ErrorCode::InvalidInput);
    }

    #[tokio::test]
    async fn sqlite_contract_behavior_assertions() {
        // 契约 §3.2 行为断言（SQLite 方言）：同级唯一、软删重建、活行拦截。
        let mut conn = sqlite_conn().await;
        conn.execute("PRAGMA foreign_keys = ON").await.unwrap();
        migrate(&mut conn, Dialect::Sqlite, "holtfs").await.unwrap();

        let ins = "INSERT INTO holtfs_nodes \
                   (id,workspace_id,parent_id,name,kind,created_at,modified_at) VALUES \
                   (?,?,NULL,?,'directory','2026-08-15T00:00:00Z','2026-08-15T00:00:00Z')";
        sqlx::query(ins)
            .bind("d1")
            .bind("ws1")
            .bind("docs")
            .execute(&mut conn)
            .await
            .unwrap();
        // 根级重复 → UNIQUE
        let dup = sqlx::query(ins)
            .bind("d2")
            .bind("ws1")
            .bind("docs")
            .execute(&mut conn)
            .await;
        assert!(dup.is_err(), "root dup must be rejected");
        // 软删后重建 → ok
        conn.execute("UPDATE holtfs_nodes SET deleted_at='2026-08-15T01:00:00Z' WHERE id='d1'")
            .await
            .unwrap();
        sqlx::query(ins)
            .bind("d3")
            .bind("ws1")
            .bind("docs")
            .execute(&mut conn)
            .await
            .unwrap();
        // 活行拦截
        let live = sqlx::query(ins)
            .bind("d4")
            .bind("ws1")
            .bind("docs")
            .execute(&mut conn)
            .await;
        assert!(live.is_err(), "live row must still block");
    }

    #[test]
    fn checksum_is_stable() {
        assert_eq!(checksum(POSTGRES_0001).len(), 64);
        assert_ne!(checksum(POSTGRES_0001), checksum(SQLITE_0001));
    }

    #[test]
    fn split_statements_skips_comments_and_empty() {
        let stmts = split_statements("-- c\nCREATE TABLE a(x);\n\n-- d\nCREATE TABLE b(y);");
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].starts_with("CREATE TABLE a"));
    }
}
