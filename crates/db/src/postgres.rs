//! PostgreSQL 后端的 `DbAdapter` 实现。
//!
//! 约束（契约 §5 / AGENTS.md 规则 3、4）：
//! - 不含迁移逻辑——假设契约已满足（PG ≥ 15，`NULLS NOT DISTINCT`），永不执行 DDL；
//! - 全异步（sqlx `PgPool`，无 `block_on`）；
//! - 单 op 写入与 staging/upload 终态转换均保持各自的事务原子性；
//! - `OpCtx.tx` 为 `Some` 时加入宿主事务（downcast 到 `PgConnection`， 方言不匹配返回
//!   `dialect_mismatch`）。
//!
//! 与 SQLite 实现的差异仅在方言层：`$n` 占位符、原生 UUID/TIMESTAMPTZ/JSONB、
//! `position()` 子串函数、`INSERT ... RETURNING`。

use std::{
    any::Any,
    collections::HashSet,
    fmt::Write as _,
    ops::{Deref, DerefMut},
};

use async_trait::async_trait;
use holtfs_core::{
    Actor, ContentOwnership, DbAdapter, DbReadCtx, Dialect, ErrorCode, FsError, GrepHit,
    IntegrityStatus, NewRevision, NewUpload, Node, NodeEntry, NodeKind, ObjectLease, OpCtx,
    OpEntry, OpFilter, OpKind, Revision, RevisionContent, RevisionStatus, StagedCommit, StagedOp,
    StagedOpRecord, StagingSessionInfo, StagingStatus, Storage, UploadCommit, UploadRequest,
    UploadStatus, WorkspacePath, validate_name_glob, validate_schema_name,
};
use sqlx::{
    Connection as _, Postgres, QueryBuilder, Row as _,
    pool::PoolConnection,
    postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgRow},
};
use uuid::Uuid;

use crate::error::map_db_err;

/// PostgreSQL `DbAdapter`。
#[derive(Debug)]
pub struct PostgresAdapter {
    pool: PgPool,
    /// schema 命名空间（默认 `holtfs`，§5.4 可配）。
    schema: String,
}

impl PostgresAdapter {
    /// 建立连接池。`schema` 默认 `holtfs`；`NULLS NOT DISTINCT` 要求 PG ≥ 15
    ///（由 `doctor` 检测，此处不强制）。
    pub async fn connect(url: &str, schema: &str) -> Result<Self, FsError> {
        Self::connect_with_pool_size(
            url,
            schema,
            std::num::NonZeroU32::new(10).unwrap_or(std::num::NonZeroU32::MIN),
        )
        .await
    }

    /// Establish a connection pool with an explicit non-zero size.
    pub async fn connect_with_pool_size(
        url: &str,
        schema: &str,
        pool_size: std::num::NonZeroU32,
    ) -> Result<Self, FsError> {
        validate_schema_name(schema)?;
        let opts: PgConnectOptions = url
            .parse()
            .map_err(|e| FsError::new(ErrorCode::InvalidInput, format!("invalid pg url: {e}")))?;
        let pool = PgPoolOptions::new()
            .max_connections(pool_size.get())
            .connect_with(opts)
            .await
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("connect postgres: {e}")))?;
        Ok(Self {
            pool,
            schema: schema.to_string(),
        })
    }

    /// 引用既有连接池（宿主复用）。
    pub fn from_pool(pool: PgPool, schema: &str) -> Result<Self, FsError> {
        validate_schema_name(schema)?;
        Ok(Self {
            pool,
            schema: schema.to_string(),
        })
    }

    /// 带 schema 前缀的表名（`holtfs.nodes` 等）。
    fn t(&self, table: &str) -> String {
        format!("{}.{table}", self.schema)
    }
}

async fn pg_ws_of(
    conn: &mut sqlx::postgres::PgConnection,
    nodes: &str,
    node: Uuid,
) -> Result<Uuid, FsError> {
    let row = sqlx::query(&format!("SELECT workspace_id FROM {nodes} WHERE id=$1"))
        .bind(node)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| map_db_err("ws_of", &e))?;
    let Some(row) = row else {
        return Err(FsError::not_found(format!("node {node}")));
    };
    row.try_get("workspace_id")
        .map_err(|e| map_db_err("ws_of read", &e))
}

/// 同一 workspace 的幂等键在事务级串行化，避免并发请求都通过“尚无日志”的
/// 预检查后各自执行副作用。锁只在提供幂等键时获取，并随自治/宿主事务释放。
async fn lock_postgres_idempotency(
    conn: &mut sqlx::postgres::PgConnection,
    workspace_id: Uuid,
    key: Option<&str>,
) -> Result<(), FsError> {
    let Some(key) = key else {
        return Ok(());
    };
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("{workspace_id}:{key}"))
        .execute(&mut *conn)
        .await
        .map_err(|error| map_db_err("lock idempotency key", &error))?;
    Ok(())
}

/// 同一 workspace 的树结构变更串行化。父节点校验与 recursive CTE 必须共享
/// 一个事务边界，否则 create/move 可能在 delete 的快照之后插入存活后代。
async fn lock_postgres_workspace_tree(
    conn: &mut sqlx::postgres::PgConnection,
    workspace_id: Uuid,
) -> Result<(), FsError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("tree:{workspace_id}"))
        .execute(&mut *conn)
        .await
        .map_err(|error| map_db_err("lock workspace tree", &error))?;
    Ok(())
}

async fn validate_postgres_parent(
    conn: &mut sqlx::postgres::PgConnection,
    nodes: &str,
    workspace_id: Uuid,
    parent_id: Option<Uuid>,
) -> Result<(), FsError> {
    let Some(parent_id) = parent_id else {
        return Ok(());
    };
    let row = sqlx::query(&format!(
        "SELECT workspace_id, kind FROM {nodes}
          WHERE id=$1 AND deleted_at IS NULL FOR UPDATE"
    ))
    .bind(parent_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| map_db_err("validate parent", &e))?;
    let Some(row) = row else {
        return Err(FsError::not_found(format!("parent node {parent_id}")));
    };
    let parent_workspace: Uuid = row
        .try_get("workspace_id")
        .map_err(|e| map_db_err("validate parent workspace", &e))?;
    if parent_workspace != workspace_id {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "parent node belongs to another workspace",
        ));
    }
    let kind: String = row
        .try_get("kind")
        .map_err(|e| map_db_err("validate parent kind", &e))?;
    if kind != NodeKind::Directory.as_str() {
        return Err(FsError::new(
            ErrorCode::WrongKind,
            format!("parent node {parent_id} is not a directory"),
        ));
    }
    Ok(())
}

async fn enforce_postgres_node_limit(
    conn: &mut sqlx::postgres::PgConnection,
    nodes: &str,
    workspace_id: Uuid,
    limit: Option<std::num::NonZeroU64>,
) -> Result<(), FsError> {
    let Some(limit) = limit else {
        return Ok(());
    };
    let count: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM {nodes} WHERE workspace_id=$1"
    ))
    .bind(workspace_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(|error| map_db_err("count workspace nodes", &error))?;
    let count = u64::try_from(count).map_err(|_| {
        FsError::new(
            ErrorCode::Internal,
            "database returned a negative node count",
        )
    })?;
    if count >= limit.get() {
        return Err(FsError::new(
            ErrorCode::QuotaExceeded,
            format!(
                "workspace node count {count} reached the configured limit {}",
                limit.get()
            ),
        )
        .with_constraint("max_nodes_per_workspace"));
    }
    Ok(())
}

async fn validate_postgres_move_target(
    conn: &mut sqlx::postgres::PgConnection,
    nodes: &str,
    workspace_id: Uuid,
    node_id: Uuid,
    parent_id: Option<Uuid>,
) -> Result<(), FsError> {
    validate_postgres_parent(conn, nodes, workspace_id, parent_id).await?;
    let Some(parent_id) = parent_id else {
        return Ok(());
    };
    let is_descendant: bool = sqlx::query_scalar(&format!(
        "WITH RECURSIVE sub AS (
             SELECT id FROM {nodes} WHERE id=$1
             UNION ALL
             SELECT child.id FROM {nodes} child JOIN sub ON child.parent_id=sub.id
         ) SELECT EXISTS(SELECT 1 FROM sub WHERE id=$2)"
    ))
    .bind(node_id)
    .bind(parent_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| map_db_err("validate move cycle", &e))?;
    if is_descendant {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "cannot move a directory into itself or its descendant",
        ));
    }
    Ok(())
}

/// 写操作所用的连接：自治模式持有 adapter 自己的事务；宿主模式重借调用方连接。
/// 两种形态实现同一 `Deref<Target = PgConnection>`，使写路径只维护一份 SQL。
enum PostgresWriteConnection<'a> {
    Autonomous(sqlx::Transaction<'a, sqlx::Postgres>),
    Host(sqlx::Transaction<'a, sqlx::Postgres>),
}

impl<'a> PostgresWriteConnection<'a> {
    async fn begin(
        pool: &'a PgPool,
        host: Option<&'a mut (dyn Any + Send)>,
    ) -> Result<Self, FsError> {
        if let Some(host) = host {
            let actual = if host.is::<sqlx::sqlite::SqliteConnection>() {
                "sqlite"
            } else {
                "unknown"
            };
            let connection = host
                .downcast_mut::<sqlx::postgres::PgConnection>()
                .ok_or_else(|| FsError::dialect_mismatch(Dialect::Postgres, actual))?;
            return connection
                .begin()
                .await
                .map(Self::Host)
                .map_err(|error| map_db_err("begin host savepoint", &error));
        }
        pool.begin()
            .await
            .map(Self::Autonomous)
            .map_err(|e| map_db_err("begin", &e))
    }

    async fn commit(self) -> Result<(), FsError> {
        match self {
            Self::Autonomous(tx) | Self::Host(tx) => {
                tx.commit().await.map_err(|e| map_db_err("commit", &e))
            }
        }
    }
}

impl Deref for PostgresWriteConnection<'_> {
    type Target = sqlx::postgres::PgConnection;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Autonomous(tx) => tx,
            Self::Host(conn) => conn,
        }
    }
}

impl DerefMut for PostgresWriteConnection<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Autonomous(tx) => tx,
            Self::Host(conn) => conn,
        }
    }
}

/// 读操作所用的连接。事务内读取必须复用宿主连接，才能看见未提交的前序写入。
enum PostgresReadConnection<'a> {
    Pooled(PoolConnection<sqlx::Postgres>),
    Host(&'a mut sqlx::postgres::PgConnection),
}

impl<'a> PostgresReadConnection<'a> {
    async fn acquire(
        pool: &PgPool,
        host: Option<&'a mut (dyn Any + Send)>,
    ) -> Result<Self, FsError> {
        if let Some(host) = host {
            let actual = if host.is::<sqlx::sqlite::SqliteConnection>() {
                "sqlite"
            } else {
                "unknown"
            };
            return host
                .downcast_mut::<sqlx::postgres::PgConnection>()
                .map(Self::Host)
                .ok_or_else(|| FsError::dialect_mismatch(Dialect::Postgres, actual));
        }
        pool.acquire()
            .await
            .map(Self::Pooled)
            .map_err(|e| map_db_err("acquire read connection", &e))
    }
}

impl Deref for PostgresReadConnection<'_> {
    type Target = sqlx::postgres::PgConnection;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Pooled(conn) => conn,
            Self::Host(conn) => conn,
        }
    }
}

impl DerefMut for PostgresReadConnection<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Pooled(conn) => conn,
            Self::Host(conn) => conn,
        }
    }
}

// ---------- 行映射 ----------

fn row_to_node(r: &PgRow) -> Result<Node, FsError> {
    let kind_str: String = r.try_get("kind").map_err(|e| map_db_err("read kind", &e))?;
    Ok(Node::new(
        r.try_get("id").map_err(|e| map_db_err("read id", &e))?,
        r.try_get("workspace_id")
            .map_err(|e| map_db_err("read ws", &e))?,
        r.try_get("parent_id")
            .map_err(|e| map_db_err("read parent_id", &e))?,
        r.try_get("name").map_err(|e| map_db_err("read name", &e))?,
        NodeKind::try_from(kind_str.as_str())?,
        r.try_get("current_revision_id")
            .map_err(|e| map_db_err("read cur_rev", &e))?,
        r.try_get("deleted_at")
            .map_err(|e| map_db_err("read deleted_at", &e))?,
        r.try_get("created_at")
            .map_err(|e| map_db_err("read created_at", &e))?,
        r.try_get("modified_at")
            .map_err(|e| map_db_err("read modified_at", &e))?,
    ))
}

fn row_to_revision(r: &PgRow) -> Result<Revision, FsError> {
    let storage_str: String = r
        .try_get("storage")
        .map_err(|e| map_db_err("read storage", &e))?;
    let storage = Storage::try_from(storage_str.as_str())?;
    let content = match storage {
        Storage::Inline => RevisionContent::Inline {
            text: r
                .try_get::<Option<String>, _>("content_text")
                .map_err(|e| map_db_err("read content_text", &e))?
                .ok_or_else(|| {
                    FsError::new(
                        ErrorCode::Internal,
                        "inline revision is missing content_text",
                    )
                })?,
        },
        Storage::External => RevisionContent::External {
            content_key: r
                .try_get::<Option<String>, _>("content_key")
                .map_err(|e| map_db_err("read content_key", &e))?
                .ok_or_else(|| {
                    FsError::new(
                        ErrorCode::Internal,
                        "external revision is missing content_key",
                    )
                })?,
        },
    };
    let status_str: String = r
        .try_get("status")
        .map_err(|e| map_db_err("read status", &e))?;
    let integrity_status = optional_postgres_text(r, "integrity_status")?
        .map_or(Ok(IntegrityStatus::Verified), |value| {
            IntegrityStatus::try_from(value.as_str())
        })?;
    let content_ownership = optional_postgres_text(r, "content_ownership")?
        .map_or(Ok(ContentOwnership::Managed), |value| {
            ContentOwnership::try_from(value.as_str())
        })?;
    Ok(Revision::new(
        r.try_get("id").map_err(|e| map_db_err("read id", &e))?,
        r.try_get("node_id")
            .map_err(|e| map_db_err("read node_id", &e))?,
        r.try_get("base_revision_id")
            .map_err(|e| map_db_err("read base_rev", &e))?,
        content,
        r.try_get("content_hash")
            .map_err(|e| map_db_err("read hash", &e))?,
        r.try_get("size_bytes")
            .map_err(|e| map_db_err("read size", &e))?,
        r.try_get("mime_type")
            .map_err(|e| map_db_err("read mime", &e))?,
        RevisionStatus::try_from(status_str.as_str())?,
        r.try_get("actor")
            .map_err(|e| map_db_err("read actor", &e))?,
        r.try_get("created_at")
            .map_err(|e| map_db_err("read created_at", &e))?,
    )
    .with_provenance(integrity_status, content_ownership))
}

fn optional_postgres_text(row: &PgRow, column: &str) -> Result<Option<String>, FsError> {
    row.try_get(column)
        .map_err(|error| map_db_err("read revision metadata", &error))
}

fn row_to_opentry(r: &PgRow) -> Result<OpEntry, FsError> {
    let op_str: String = r.try_get("op").map_err(|e| map_db_err("read op", &e))?;
    Ok(OpEntry::new(
        r.try_get("log_id")
            .map_err(|e| map_db_err("read log_id", &e))?,
        r.try_get("workspace_id")
            .map_err(|e| map_db_err("read ws", &e))?,
        r.try_get("node_id")
            .map_err(|e| map_db_err("read node_id", &e))?,
        OpKind::try_from(op_str.as_str())?,
        r.try_get("actor")
            .map_err(|e| map_db_err("read actor", &e))?,
        r.try_get("idempotency_key")
            .map_err(|e| map_db_err("read idem", &e))?,
        r.try_get("from_revision_id")
            .map_err(|e| map_db_err("read from_rev", &e))?,
        r.try_get("to_revision_id")
            .map_err(|e| map_db_err("read to_rev", &e))?,
        r.try_get("detail")
            .map_err(|e| map_db_err("read detail", &e))?,
        r.try_get("created_at")
            .map_err(|e| map_db_err("read created_at", &e))?,
    ))
}

fn decode_postgres_json<T: serde::de::DeserializeOwned>(
    value: serde_json::Value,
    field: &str,
) -> Result<T, FsError> {
    serde_json::from_value(value).map_err(|error| {
        FsError::new(
            ErrorCode::Internal,
            format!("invalid {field} JSON in database: {error}"),
        )
    })
}

fn row_to_staging_session(row: &PgRow) -> Result<StagingSessionInfo, FsError> {
    let result = row
        .try_get::<Option<serde_json::Value>, _>("result")
        .map_err(|error| map_db_err("read staging result", &error))?
        .map(|value| decode_postgres_json::<StagedCommit>(value, "staging result"))
        .transpose()?;
    let mut session = StagingSessionInfo::builder()
        .id(row
            .try_get("id")
            .map_err(|error| map_db_err("read staging id", &error))?)
        .workspace_id(
            row.try_get("workspace_id")
                .map_err(|error| map_db_err("read staging workspace", &error))?,
        )
        .status(StagingStatus::try_from(
            row.try_get::<String, _>("status")
                .map_err(|error| map_db_err("read staging status", &error))?
                .as_str(),
        )?)
        .request_fingerprint(
            row.try_get("request_fingerprint")
                .map_err(|error| map_db_err("read staging fingerprint", &error))?,
        )
        .expires_at(
            row.try_get("expires_at")
                .map_err(|error| map_db_err("read staging expiry", &error))?,
        )
        .created_at(
            row.try_get("created_at")
                .map_err(|error| map_db_err("read staging creation", &error))?,
        )
        .build();
    session.actor = row
        .try_get::<Option<String>, _>("actor")
        .map_err(|error| map_db_err("read staging actor", &error))?
        .map(Actor::raw);
    session.idempotency_key = row
        .try_get("idempotency_key")
        .map_err(|error| map_db_err("read staging idempotency key", &error))?;
    session.result = result;
    session.finalized_at = row
        .try_get("finalized_at")
        .map_err(|error| map_db_err("read staging finalized time", &error))?;
    session.validate()?;
    Ok(session)
}

fn row_to_staged_op(row: &PgRow) -> Result<StagedOpRecord, FsError> {
    let payload = row
        .try_get::<serde_json::Value, _>("payload")
        .map_err(|error| map_db_err("read staged payload", &error))?;
    let mut record = StagedOpRecord::builder()
        .op_id(
            row.try_get("op_id")
                .map_err(|error| map_db_err("read staged op id", &error))?,
        )
        .session_id(
            row.try_get("session_id")
                .map_err(|error| map_db_err("read staged session id", &error))?,
        )
        .ordinal(
            row.try_get::<i64, _>("ordinal")
                .map_err(|error| map_db_err("read staged ordinal", &error))?
                .try_into()
                .map_err(|error| {
                    FsError::new(
                        ErrorCode::Internal,
                        format!("invalid staged ordinal in database: {error}"),
                    )
                })?,
        )
        .operation(decode_postgres_json(payload, "staged payload")?)
        .request_fingerprint(
            row.try_get("request_fingerprint")
                .map_err(|error| map_db_err("read staged fingerprint", &error))?,
        )
        .created_at(
            row.try_get("created_at")
                .map_err(|error| map_db_err("read staged creation", &error))?,
        )
        .build();
    record.content_key = row
        .try_get("content_key")
        .map_err(|error| map_db_err("read staged content key", &error))?;
    record.validate()?;
    Ok(record)
}

fn row_to_upload_request(row: &PgRow) -> Result<UploadRequest, FsError> {
    let result = row
        .try_get::<Option<serde_json::Value>, _>("result")
        .map_err(|error| map_db_err("read upload result", &error))?
        .map(|value| decode_postgres_json::<UploadCommit>(value, "upload result"))
        .transpose()?;
    let expected_size = row
        .try_get::<i64, _>("expected_size")
        .map_err(|error| map_db_err("read upload size", &error))?
        .try_into()
        .map_err(|error| {
            FsError::new(
                ErrorCode::Internal,
                format!("invalid upload size in database: {error}"),
            )
        })?;
    let path: String = row
        .try_get("path")
        .map_err(|error| map_db_err("read upload path", &error))?;
    let mut request = UploadRequest::builder()
        .id(row
            .try_get("id")
            .map_err(|error| map_db_err("read upload id", &error))?)
        .workspace_id(
            row.try_get("workspace_id")
                .map_err(|error| map_db_err("read upload workspace", &error))?,
        )
        .path(WorkspacePath::new(&path)?)
        .staging_key(
            row.try_get("staging_key")
                .map_err(|error| map_db_err("read upload staging key", &error))?,
        )
        .expected_hash(
            row.try_get("expected_hash")
                .map_err(|error| map_db_err("read upload hash", &error))?,
        )
        .expected_size(expected_size)
        .mime_type(
            row.try_get("mime_type")
                .map_err(|error| map_db_err("read upload MIME", &error))?,
        )
        .status(UploadStatus::try_from(
            row.try_get::<String, _>("status")
                .map_err(|error| map_db_err("read upload status", &error))?
                .as_str(),
        )?)
        .request_fingerprint(
            row.try_get("request_fingerprint")
                .map_err(|error| map_db_err("read upload fingerprint", &error))?,
        )
        .expires_at(
            row.try_get("expires_at")
                .map_err(|error| map_db_err("read upload expiry", &error))?,
        )
        .created_at(
            row.try_get("created_at")
                .map_err(|error| map_db_err("read upload creation", &error))?,
        )
        .build();
    request.base_revision_id = row
        .try_get("base_revision_id")
        .map_err(|error| map_db_err("read upload base revision", &error))?;
    request.actor = row
        .try_get::<Option<String>, _>("actor")
        .map_err(|error| map_db_err("read upload actor", &error))?
        .map(Actor::raw);
    request.idempotency_key = row
        .try_get("idempotency_key")
        .map_err(|error| map_db_err("read upload idempotency key", &error))?;
    request.result = result;
    request.finalized_at = row
        .try_get("finalized_at")
        .map_err(|error| map_db_err("read upload finalized time", &error))?;
    request.validate()?;
    Ok(request)
}

// ---------- 写路径辅助 ----------

fn fingerprint(pairs: &[(&str, &str)]) -> String {
    let fields = pairs
        .iter()
        .map(|(key, value)| {
            (
                (*key).to_string(),
                serde_json::Value::String((*value).to_string()),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    serde_json::Value::Object(fields).to_string()
}

#[derive(Debug)]
struct IdemReplay {
    node_id: Option<Uuid>,
    revision_id: Option<Uuid>,
    detail: serde_json::Value,
}

fn replay_node_snapshot(replay: &IdemReplay) -> Result<Option<Node>, FsError> {
    replay
        .detail
        .get("result_node")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| {
            FsError::new(
                ErrorCode::Internal,
                format!("invalid node snapshot in idempotency record: {error}"),
            )
        })
}

/// 幂等检查（PG 侧在事务内用 `&mut PgConnection`）。
async fn idem_check(
    conn: &mut sqlx::postgres::PgConnection,
    ws: Uuid,
    key: Option<&str>,
    fp: &str,
    op_log_table: &str,
) -> Result<Option<IdemReplay>, FsError> {
    let Some(key) = key else { return Ok(None) };
    let row = sqlx::query(&format!(
        "SELECT node_id, to_revision_id, detail FROM {op_log_table}
         WHERE workspace_id=$1 AND idempotency_key=$2 ORDER BY created_at DESC, log_id DESC LIMIT 1"
    ))
    .bind(ws)
    .bind(key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| map_db_err("idem_check", &e))?;
    let Some(row) = row else { return Ok(None) };
    let detail: serde_json::Value = row
        .try_get("detail")
        .map_err(|e| map_db_err("idem detail", &e))?;
    let stored_fp = detail
        .get("request_fingerprint")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if stored_fp != fp {
        return Err(FsError::idempotency_conflict(key));
    }
    let node_id = row
        .try_get("node_id")
        .map_err(|e| map_db_err("idem node", &e))?;
    let revision_id = row
        .try_get("to_revision_id")
        .map_err(|e| map_db_err("idem rev", &e))?;
    Ok(Some(IdemReplay {
        node_id,
        revision_id,
        detail,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn log_op(
    conn: &mut sqlx::postgres::PgConnection,
    ws: Uuid,
    node_id: Option<Uuid>,
    op: &str,
    actor: &str,
    idem: Option<&str>,
    from_rev: Option<Uuid>,
    to_rev: Option<Uuid>,
    detail: serde_json::Value,
    op_log_table: &str,
) -> Result<(), FsError> {
    sqlx::query(&format!(
        "INSERT INTO {op_log_table} \
         (log_id,workspace_id,node_id,op,actor,idempotency_key,from_revision_id,to_revision_id,\
         detail,created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,now())"
    ))
    .bind(Uuid::now_v7())
    .bind(ws)
    .bind(node_id)
    .bind(op)
    .bind(actor)
    .bind(idem)
    .bind(from_rev)
    .bind(to_rev)
    .bind(detail)
    .execute(&mut *conn)
    .await
    .map_err(|e| map_db_err("log_op", &e))?;
    Ok(())
}

// ---------- DbAdapter 实现 ----------

// 与 SQLite 实现同构；差异仅在方言层（占位符/原生类型/锁/RETURNING）。
// impl 覆盖 P1 文件树语义与 P2 状态机；每个方法都显式展示自己的事务、锁、
// 幂等和 op-log 边界，拆成多个同 trait impl 不被 Rust 允许，故允许 too_many_lines。
#[allow(clippy::too_many_lines)]
#[async_trait]
impl DbAdapter for PostgresAdapter {
    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    async fn resolve_path(
        &self,
        ws: Uuid,
        path: &WorkspacePath,
        ctx: DbReadCtx<'_>,
    ) -> Result<Node, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        self.resolve_path_impl(&mut conn, ws, path, false).await
    }

    async fn resolve_path_any(
        &self,
        ws: Uuid,
        path: &WorkspacePath,
        ctx: DbReadCtx<'_>,
    ) -> Result<Node, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        self.resolve_path_impl(&mut conn, ws, path, true).await
    }

    async fn get_node(&self, ws: Uuid, id: Uuid, ctx: DbReadCtx<'_>) -> Result<Node, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let nodes = self.t("nodes");
        let row = sqlx::query(&format!(
            "SELECT * FROM {nodes} WHERE workspace_id=$1 AND id=$2 AND deleted_at IS NULL"
        ))
        .bind(ws)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| map_db_err("get_node", &e))?;
        let Some(row) = row else {
            return Err(FsError::not_found(format!("node {id}")));
        };
        row_to_node(&row)
    }

    async fn list_children(
        &self,
        ws: Uuid,
        parent: Option<Uuid>,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<NodeEntry>, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let nodes = self.t("nodes");
        let sql = match parent {
            None => format!(
                "SELECT * FROM {nodes} WHERE workspace_id=$1 AND parent_id IS NULL AND deleted_at \
                 IS NULL ORDER BY name"
            ),
            Some(_) => format!(
                "SELECT * FROM {nodes} WHERE workspace_id=$1 AND parent_id=$2 AND deleted_at IS \
                 NULL ORDER BY name"
            ),
        };
        let mut q = sqlx::query(&sql).bind(ws);
        if let Some(p) = parent {
            q = q.bind(p);
        }
        let rows = q
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| map_db_err("list_children", &e))?;
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            let node = row_to_node(r)?;
            let path = self.build_path(&mut conn, &node).await?;
            out.push(NodeEntry::new(node, path));
        }
        Ok(out)
    }

    async fn read_current(&self, node: Uuid, ctx: DbReadCtx<'_>) -> Result<Revision, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let (rev, nodes, metadata) = (
            self.t("revisions"),
            self.t("nodes"),
            self.t("revision_metadata"),
        );
        let row = sqlx::query(&format!(
            "SELECT r.*, m.integrity_status, m.content_ownership FROM {rev} r
             JOIN {nodes} n ON n.current_revision_id = r.id
             LEFT JOIN {metadata} m ON m.revision_id = r.id
             WHERE n.id=$1 AND r.node_id=n.id AND n.deleted_at IS NULL AND r.status='committed'"
        ))
        .bind(node)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| map_db_err("read_current", &e))?;
        let Some(row) = row else {
            return Err(FsError::not_found(format!("current revision of {node}")));
        };
        row_to_revision(&row)
    }

    async fn read_revision(&self, id: Uuid, ctx: DbReadCtx<'_>) -> Result<Revision, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let revisions = self.t("revisions");
        let metadata = self.t("revision_metadata");
        let row = sqlx::query(&format!(
            "SELECT r.*, m.integrity_status, m.content_ownership FROM {revisions} r
             LEFT JOIN {metadata} m ON m.revision_id = r.id WHERE r.id=$1"
        ))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| map_db_err("read_revision", &e))?;
        let Some(row) = row else {
            return Err(FsError::not_found(format!("revision {id}")));
        };
        row_to_revision(&row)
    }

    async fn create_node(
        &self,
        ws: Uuid,
        parent: Option<Uuid>,
        name: &str,
        kind: NodeKind,
        rev: Option<NewRevision>,
        ctx: OpCtx<'_>,
    ) -> Result<Node, FsError> {
        WorkspacePath::root().join(name)?;
        match (kind, rev.as_ref()) {
            (NodeKind::Directory, None) => {}
            (NodeKind::File, Some(revision)) => {
                revision.validate_committed()?;
                if revision.operation != OpKind::Write {
                    return Err(FsError::new(
                        ErrorCode::InvalidInput,
                        "a file's initial revision operation must be write",
                    ));
                }
                if revision.base_revision_id.is_some() {
                    return Err(FsError::new(
                        ErrorCode::InvalidInput,
                        "a file's initial revision must not declare base_revision_id",
                    ));
                }
            }
            (NodeKind::Directory, Some(_)) => {
                return Err(FsError::new(
                    ErrorCode::WrongKind,
                    "directories cannot have revisions",
                ));
            }
            (NodeKind::File, None) => {
                return Err(FsError::new(
                    ErrorCode::InvalidInput,
                    "files require an initial committed revision",
                ));
            }
        }
        let revision_fp = rev
            .as_ref()
            .map_or_else(|| "none".to_string(), NewRevision::request_fingerprint);
        let fp = ctx.semantic_fingerprint().map_or_else(
            || {
                fingerprint(&[
                    ("op", "create"),
                    ("ws", &ws.to_string()),
                    ("parent", &parent.map(|p| p.to_string()).unwrap_or_default()),
                    ("name", name),
                    ("kind", kind.as_str()),
                    ("revision", &revision_fp),
                ])
            },
            str::to_string,
        );
        let nodes = self.t("nodes");
        let revisions = self.t("revisions");
        let metadata = self.t("revision_metadata");
        let max_nodes_per_workspace = ctx.max_nodes_per_workspace();
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        lock_postgres_workspace_tree(&mut tx, ws).await?;
        lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;

        if let Some(replay) = idem_check(
            &mut tx,
            ws,
            ctx.idempotency_key.as_deref(),
            &fp,
            &self.t("op_log"),
        )
        .await?
        {
            if let Some(node) = replay_node_snapshot(&replay)? {
                tx.commit().await?;
                return Ok(node);
            }
            let node_id = replay.node_id.ok_or_else(|| {
                FsError::new(ErrorCode::Internal, "create replay is missing node_id")
            })?;
            let row = sqlx::query(&format!("SELECT * FROM {nodes} WHERE id=$1"))
                .bind(node_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| map_db_err("create_node replay readback", &e))?;
            let node = row_to_node(&row)?;
            tx.commit().await?;
            return Ok(node);
        }
        validate_postgres_parent(&mut tx, &nodes, ws, parent).await?;
        enforce_postgres_node_limit(&mut tx, &nodes, ws, max_nodes_per_workspace).await?;

        let node_id = Uuid::new_v4();
        let res = sqlx::query(&format!(
            "INSERT INTO {nodes} (id,workspace_id,parent_id,name,kind) VALUES ($1,$2,$3,$4,$5)"
        ))
        .bind(node_id)
        .bind(ws)
        .bind(parent)
        .bind(name)
        .bind(kind.as_str())
        .execute(&mut *tx)
        .await;
        if let Err(e) = res {
            return Err(map_db_err("create_node insert", &e));
        }
        let mut to_rev: Option<Uuid> = None;
        if let Some(r) = &rev {
            let rid = Uuid::new_v4();
            let (storage_s, ctext, ckey) = match &r.content {
                RevisionContent::Inline { text } => ("inline", Some(text.clone()), None),
                RevisionContent::External { content_key } => {
                    ("external", None, Some(content_key.clone()))
                }
            };
            sqlx::query(&format!(
                "INSERT INTO {revisions} \
                 (id,node_id,base_revision_id,storage,content_text,content_key,content_hash,\
                 size_bytes,mime_type,status,actor)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)"
            ))
            .bind(rid)
            .bind(node_id)
            .bind(r.base_revision_id)
            .bind(storage_s)
            .bind(ctext)
            .bind(ckey)
            .bind(&r.content_hash)
            .bind(r.size_bytes)
            .bind(&r.mime_type)
            .bind(r.status.as_str())
            .bind(ctx.actor.as_str())
            .execute(&mut *tx)
            .await
            .map_err(|e| map_db_err("create_node revision", &e))?;
            sqlx::query(&format!(
                "INSERT INTO {metadata} (revision_id,integrity_status,content_ownership) VALUES \
                 ($1,$2,$3)"
            ))
            .bind(rid)
            .bind(r.integrity_status.as_str())
            .bind(r.content_ownership.as_str())
            .execute(&mut *tx)
            .await
            .map_err(|e| map_db_err("create_node revision metadata", &e))?;
            sqlx::query(&format!(
                "UPDATE {nodes} SET current_revision_id=$1 WHERE id=$2"
            ))
            .bind(rid)
            .bind(node_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_db_err("create_node set current", &e))?;
            to_rev = Some(rid);
        }
        let row = sqlx::query(&format!("SELECT * FROM {nodes} WHERE id=$1"))
            .bind(node_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| map_db_err("create_node readback", &e))?;
        let node = row_to_node(&row)?;
        log_op(
            &mut tx,
            ws,
            Some(node_id),
            if kind == NodeKind::Directory {
                "mkdir"
            } else {
                "create"
            },
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            None,
            to_rev,
            serde_json::json!({
                "name": name,
                "kind": kind.as_str(),
                "request_fingerprint": fp,
                "result_node": &node,
            }),
            &self.t("op_log"),
        )
        .await?;
        tx.commit().await?;
        Ok(node)
    }

    async fn write_revision(
        &self,
        node: Uuid,
        rev: NewRevision,
        ctx: OpCtx<'_>,
    ) -> Result<Revision, FsError> {
        rev.validate_committed()?;
        let revision_fp = rev.request_fingerprint();
        let fp = ctx.semantic_fingerprint().map_or_else(
            || {
                fingerprint(&[
                    ("op", rev.operation.as_str()),
                    ("node", &node.to_string()),
                    ("revision", &revision_fp),
                ])
            },
            str::to_string,
        );
        let nodes = self.t("nodes");
        let revisions = self.t("revisions");
        let metadata = self.t("revision_metadata");
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;

        let row = sqlx::query(&format!(
            "SELECT current_revision_id, workspace_id, kind FROM {nodes} WHERE id=$1 AND \
             deleted_at IS NULL FOR UPDATE"
        ))
        .bind(node)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| map_db_err("write_revision read node", &e))?;
        let Some(row) = row else {
            return Err(FsError::not_found(format!("node {node}")));
        };
        let cur: Option<Uuid> = row
            .try_get("current_revision_id")
            .map_err(|e| map_db_err("write_revision cur", &e))?;
        let ws: Uuid = row
            .try_get("workspace_id")
            .map_err(|e| map_db_err("write_revision ws", &e))?;
        let kind: String = row
            .try_get("kind")
            .map_err(|e| map_db_err("write_revision kind", &e))?;
        if kind != NodeKind::File.as_str() {
            return Err(FsError::new(
                ErrorCode::WrongKind,
                format!("node {node} is not a file"),
            ));
        }

        // 幂等重放先于 CAS
        lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;
        if let Some(replay) = idem_check(
            &mut tx,
            ws,
            ctx.idempotency_key.as_deref(),
            &fp,
            &self.t("op_log"),
        )
        .await?
        {
            let rid = replay.revision_id.ok_or_else(|| {
                FsError::new(ErrorCode::Internal, "write replay is missing revision_id")
            })?;
            let row = sqlx::query(&format!(
                "SELECT r.*, m.integrity_status, m.content_ownership FROM {revisions} r
                 LEFT JOIN {metadata} m ON m.revision_id = r.id WHERE r.id=$1"
            ))
            .bind(rid)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| map_db_err("write_revision replay readback", &e))?;
            let out = row_to_revision(&row)?;
            tx.commit().await?;
            return Ok(out);
        }

        // CAS 检查：base=None 表示不检查（强制覆盖）；Some(expected) 才比较。
        if let Some(expected) = rev.base_revision_id {
            if cur != Some(expected) {
                return Err(FsError::conflict(
                    format!("node {node}"),
                    format!("current={cur:?} != base=Some({expected})"),
                ));
            }
        }

        let rid = Uuid::new_v4();
        let (storage_s, ctext, ckey) = match &rev.content {
            RevisionContent::Inline { text } => ("inline", Some(text.clone()), None),
            RevisionContent::External { content_key } => {
                ("external", None, Some(content_key.clone()))
            }
        };
        sqlx::query(&format!(
            "INSERT INTO {revisions} \
             (id,node_id,base_revision_id,storage,content_text,content_key,content_hash,\
             size_bytes,mime_type,status,actor)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)"
        ))
        .bind(rid)
        .bind(node)
        .bind(rev.base_revision_id)
        .bind(storage_s)
        .bind(ctext)
        .bind(ckey)
        .bind(&rev.content_hash)
        .bind(rev.size_bytes)
        .bind(&rev.mime_type)
        .bind(rev.status.as_str())
        .bind(ctx.actor.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|e| map_db_err("write_revision insert", &e))?;
        sqlx::query(&format!(
            "INSERT INTO {metadata} (revision_id,integrity_status,content_ownership) VALUES \
             ($1,$2,$3)"
        ))
        .bind(rid)
        .bind(rev.integrity_status.as_str())
        .bind(rev.content_ownership.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|e| map_db_err("write_revision metadata", &e))?;
        let updated = if let Some(expected) = rev.base_revision_id {
            sqlx::query(&format!(
                "UPDATE {nodes} SET current_revision_id=$1 WHERE id=$2 AND current_revision_id=$3"
            ))
            .bind(rid)
            .bind(node)
            .bind(expected)
            .execute(&mut *tx)
            .await
        } else {
            sqlx::query(&format!(
                "UPDATE {nodes} SET current_revision_id=$1 WHERE id=$2"
            ))
            .bind(rid)
            .bind(node)
            .execute(&mut *tx)
            .await
        }
        .map_err(|e| map_db_err("write_revision set current", &e))?;
        if updated.rows_affected() != 1 {
            return Err(FsError::conflict(
                format!("node {node}"),
                "current revision changed during CAS write",
            ));
        }
        log_op(
            &mut tx,
            ws,
            Some(node),
            rev.operation.as_str(),
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            cur,
            Some(rid),
            serde_json::json!({ "request_fingerprint": fp }),
            &self.t("op_log"),
        )
        .await?;
        let row = sqlx::query(&format!(
            "SELECT r.*, m.integrity_status, m.content_ownership FROM {revisions} r
             LEFT JOIN {metadata} m ON m.revision_id = r.id WHERE r.id=$1"
        ))
        .bind(rid)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| map_db_err("write_revision readback", &e))?;
        let out = row_to_revision(&row)?;
        tx.commit().await?;
        Ok(out)
    }

    async fn move_node(
        &self,
        node: Uuid,
        new_parent: Option<Uuid>,
        new_name: &str,
        ctx: OpCtx<'_>,
    ) -> Result<Node, FsError> {
        WorkspacePath::root().join(new_name)?;
        let nodes_table = self.t("nodes");
        let node_s = node.to_string();
        let new_parent_s = new_parent.map(|parent| parent.to_string());
        let fp = fingerprint(&[
            ("op", "move"),
            ("node", &node_s),
            ("new_parent", new_parent_s.as_deref().unwrap_or("")),
            ("new_name", new_name),
        ]);
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let ws = pg_ws_of(&mut tx, &nodes_table, node).await?;
        lock_postgres_workspace_tree(&mut tx, ws).await?;
        lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;
        if let Some(replay) = idem_check(
            &mut tx,
            ws,
            ctx.idempotency_key.as_deref(),
            &fp,
            &self.t("op_log"),
        )
        .await?
        {
            if let Some(node) = replay_node_snapshot(&replay)? {
                tx.commit().await?;
                return Ok(node);
            }
            let replay_node = replay.node_id.ok_or_else(|| {
                FsError::new(ErrorCode::Internal, "move replay is missing node_id")
            })?;
            let row = sqlx::query(&format!("SELECT * FROM {nodes_table} WHERE id=$1"))
                .bind(replay_node)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| map_db_err("move_node replay readback", &e))?;
            let node = row_to_node(&row)?;
            tx.commit().await?;
            return Ok(node);
        }
        validate_postgres_move_target(&mut tx, &nodes_table, ws, node, new_parent).await?;
        let res = sqlx::query(&format!(
            "UPDATE {nodes_table} SET parent_id=$1, name=$2, modified_at=now() WHERE id=$3 AND \
             deleted_at IS NULL"
        ))
        .bind(new_parent)
        .bind(new_name)
        .bind(node)
        .execute(&mut *tx)
        .await;
        match res {
            Ok(result) if result.rows_affected() == 1 => {}
            Ok(_) => return Err(FsError::not_found(format!("node {node}"))),
            Err(e) => return Err(map_db_err("move_node", &e)),
        }
        let row = sqlx::query(&format!("SELECT * FROM {nodes_table} WHERE id=$1"))
            .bind(node)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| map_db_err("move_node readback", &e))?;
        let node_out = row_to_node(&row)?;
        log_op(
            &mut tx,
            ws,
            Some(node),
            "move",
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            None,
            None,
            serde_json::json!({
                "new_name": new_name,
                "new_parent": new_parent,
                "request_fingerprint": fp,
                "result_node": &node_out,
            }),
            &self.t("op_log"),
        )
        .await?;
        tx.commit().await?;
        Ok(node_out)
    }

    async fn soft_delete(
        &self,
        node: Uuid,
        recursive: bool,
        ctx: OpCtx<'_>,
    ) -> Result<u64, FsError> {
        let nodes_table = self.t("nodes");
        let node_s = node.to_string();
        let fp = fingerprint(&[
            ("op", "delete"),
            ("node", &node_s),
            ("recursive", if recursive { "true" } else { "false" }),
        ]);
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let ws = pg_ws_of(&mut tx, &nodes_table, node).await?;
        lock_postgres_workspace_tree(&mut tx, ws).await?;
        lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;
        if let Some(replay) = idem_check(
            &mut tx,
            ws,
            ctx.idempotency_key.as_deref(),
            &fp,
            &self.t("op_log"),
        )
        .await?
        {
            let affected = replay
                .detail
                .get("affected")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| {
                    FsError::new(
                        ErrorCode::Internal,
                        "delete replay is missing affected count",
                    )
                })?;
            tx.commit().await?;
            return Ok(affected);
        }
        let affected = if recursive {
            let res = sqlx::query(&format!(
                "WITH RECURSIVE sub AS (
                   SELECT id FROM {nodes_table} WHERE id=$1 AND deleted_at IS NULL
                   UNION ALL
                   SELECT n.id FROM {nodes_table} n JOIN sub s ON n.parent_id=s.id
                    WHERE n.deleted_at IS NULL
                 ) UPDATE {nodes_table} SET deleted_at=statement_timestamp()
                    WHERE id IN (SELECT id FROM sub)"
            ))
            .bind(node)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_db_err("soft_delete recursive", &e))?;
            res.rows_affected()
        } else {
            let node_row = sqlx::query(&format!(
                "SELECT kind, workspace_id FROM {nodes_table} WHERE id=$1 AND deleted_at IS NULL"
            ))
            .bind(node)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| map_db_err("soft_delete read", &e))?;
            let Some(node_row) = node_row else {
                return Err(FsError::not_found(format!("node {node}")));
            };
            let kind: String = node_row
                .try_get("kind")
                .map_err(|e| map_db_err("soft_delete kind", &e))?;
            if kind == "directory" {
                let kids: i64 = sqlx::query(&format!(
                    "SELECT count(*) AS c FROM {nodes_table} WHERE parent_id=$1 AND deleted_at IS \
                     NULL"
                ))
                .bind(node)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| map_db_err("soft_delete count", &e))?
                .try_get("c")
                .map_err(|e| map_db_err("soft_delete count read", &e))?;
                if kids > 0 {
                    return Err(FsError::new(
                        ErrorCode::NotEmpty,
                        format!("directory not empty: {node}"),
                    )
                    .with_hint("pass recursive=true to delete the subtree"));
                }
            }
            let res = sqlx::query(&format!(
                "UPDATE {nodes_table} SET deleted_at=statement_timestamp()
                   WHERE id=$1 AND deleted_at IS NULL"
            ))
            .bind(node)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_db_err("soft_delete", &e))?;
            res.rows_affected()
        };
        if affected == 0 {
            return Err(FsError::not_found(format!("live node {node}")));
        }
        log_op(
            &mut tx,
            ws,
            Some(node),
            "delete",
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            None,
            None,
            serde_json::json!({
                "recursive": recursive,
                "affected": affected,
                "request_fingerprint": fp,
            }),
            &self.t("op_log"),
        )
        .await?;
        tx.commit().await?;
        Ok(affected)
    }

    async fn restore(&self, node: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        let nodes_table = self.t("nodes");
        let node_s = node.to_string();
        let fp = fingerprint(&[("op", "restore"), ("node", &node_s)]);
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let ws = pg_ws_of(&mut tx, &nodes_table, node).await?;
        lock_postgres_workspace_tree(&mut tx, ws).await?;
        lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;
        if idem_check(
            &mut tx,
            ws,
            ctx.idempotency_key.as_deref(),
            &fp,
            &self.t("op_log"),
        )
        .await?
        .is_some()
        {
            tx.commit().await?;
            return Ok(());
        }
        let row = sqlx::query(&format!(
            "WITH RECURSIVE sub AS (
               SELECT id, deleted_at AS marker FROM {nodes_table}
                WHERE id=$1 AND deleted_at IS NOT NULL
               UNION ALL
               SELECT n.id, s.marker FROM {nodes_table} n JOIN sub s ON n.parent_id=s.id
                WHERE n.deleted_at=s.marker
             ) UPDATE {nodes_table} SET deleted_at=NULL
               WHERE id IN (SELECT id FROM sub)"
        ))
        .bind(node)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_db_err("restore", &e))?;
        if row.rows_affected() == 0 {
            return Err(FsError::not_found(format!("deleted node {node}")));
        }
        log_op(
            &mut tx,
            ws,
            Some(node),
            "restore",
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            None,
            None,
            serde_json::json!({
                "affected": row.rows_affected(),
                "request_fingerprint": fp,
            }),
            &self.t("op_log"),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn begin_staging(
        &self,
        ws: Uuid,
        ttl: std::time::Duration,
        ctx: OpCtx<'_>,
    ) -> Result<StagingSessionInfo, FsError> {
        let table = self.t("staging_sessions");
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;
        let (created_at, expires_at, request_fingerprint) =
            crate::staging::staging_window(ws, ttl)?;
        if let Some(key) = ctx.idempotency_key.as_deref() {
            if let Some(row) = sqlx::query(&format!(
                "SELECT * FROM {table} WHERE workspace_id=$1 AND idempotency_key=$2 FOR UPDATE"
            ))
            .bind(ws)
            .bind(key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("replay begin staging", &error))?
            {
                let session = row_to_staging_session(&row)?;
                if session.request_fingerprint != request_fingerprint {
                    return Err(FsError::idempotency_conflict(key));
                }
                tx.commit().await?;
                return Ok(session);
            }
        }
        let id = Uuid::now_v7();
        let row = sqlx::query(&format!(
            "INSERT INTO {table}
             \
             (id,workspace_id,status,actor,idempotency_key,request_fingerprint,expires_at,\
             created_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8) RETURNING *"
        ))
        .bind(id)
        .bind(ws)
        .bind(StagingStatus::Open.as_str())
        .bind(ctx.actor.as_str())
        .bind(ctx.idempotency_key.as_deref())
        .bind(&request_fingerprint)
        .bind(expires_at)
        .bind(created_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_err("begin staging", &error))?;
        let session = row_to_staging_session(&row)?;
        tx.commit().await?;
        Ok(session)
    }

    async fn get_staging(
        &self,
        session: Uuid,
        ctx: DbReadCtx<'_>,
    ) -> Result<StagingSessionInfo, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&format!(
            "SELECT * FROM {} WHERE id=$1",
            self.t("staging_sessions")
        ))
        .bind(session)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_err("get staging session", &error))?
        .ok_or_else(|| FsError::not_found(format!("staging session {session}")))?;
        row_to_staging_session(&row)
    }

    async fn append_staged(
        &self,
        session: Uuid,
        op_id: Uuid,
        operation: StagedOp,
        ctx: OpCtx<'_>,
    ) -> Result<StagedOpRecord, FsError> {
        operation.validate()?;
        let fingerprint = operation.request_fingerprint();
        let sessions = self.t("staging_sessions");
        let operations = self.t("staged_ops");
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let session_row = sqlx::query(&format!("SELECT * FROM {sessions} WHERE id=$1 FOR UPDATE"))
            .bind(session)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock staging session for append", &error))?
            .ok_or_else(|| FsError::not_found(format!("staging session {session}")))?;
        let session_info = row_to_staging_session(&session_row)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("staged-op:{op_id}"))
            .execute(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock staged operation id", &error))?;

        if let Some(row) = sqlx::query(&format!("SELECT * FROM {operations} WHERE op_id=$1"))
            .bind(op_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("replay staged operation", &error))?
        {
            let record = row_to_staged_op(&row)?;
            if record.session_id != session || record.request_fingerprint != fingerprint {
                return Err(FsError::idempotency_conflict(op_id.to_string()));
            }
            tx.commit().await?;
            return Ok(record);
        }
        if session_info.status != StagingStatus::Open {
            return Err(FsError::new(
                ErrorCode::Conflict,
                format!("staging session {session} is {}", session_info.status),
            )
            .with_hint("terminal staging sessions are immutable"));
        }
        if session_info.expires_at <= chrono::Utc::now() {
            return Err(FsError::new(
                ErrorCode::Conflict,
                format!("staging session {session} has expired"),
            )
            .with_hint("expire or abort the session before starting a replacement"));
        }
        let ordinal: i64 = sqlx::query_scalar(&format!(
            "SELECT COALESCE(MAX(ordinal), -1) + 1 FROM {operations} WHERE session_id=$1"
        ))
        .bind(session)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_err("allocate staged ordinal", &error))?;
        let payload = serde_json::to_value(&operation).map_err(|error| {
            FsError::new(
                ErrorCode::Internal,
                format!("serialize staged operation: {error}"),
            )
        })?;
        let row = sqlx::query(&format!(
            "INSERT INTO {operations}
             (op_id,session_id,ordinal,op,payload,content_key,request_fingerprint)
             VALUES ($1,$2,$3,$4,$5,$6,$7) RETURNING *"
        ))
        .bind(op_id)
        .bind(session)
        .bind(ordinal)
        .bind(operation.kind().as_str())
        .bind(payload)
        .bind(operation.content_key())
        .bind(&fingerprint)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_err("append staged operation", &error))?;
        let record = row_to_staged_op(&row)?;
        tx.commit().await?;
        Ok(record)
    }

    async fn commit_staged(&self, session: Uuid, ctx: OpCtx<'_>) -> Result<StagedCommit, FsError> {
        let max_nodes_per_workspace = ctx.max_nodes_per_workspace();
        let actor = ctx.actor;
        let sessions = self.t("staging_sessions");
        let operations = self.t("staged_ops");
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let session_row = sqlx::query(&format!("SELECT * FROM {sessions} WHERE id=$1 FOR UPDATE"))
            .bind(session)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock staging session for commit", &error))?
            .ok_or_else(|| FsError::not_found(format!("staging session {session}")))?;
        let session_info = row_to_staging_session(&session_row)?;
        if session_info.status == StagingStatus::Committed {
            let result = session_info.result.ok_or_else(|| {
                FsError::new(
                    ErrorCode::Internal,
                    "committed staging session has no result",
                )
            })?;
            tx.commit().await?;
            return Ok(result);
        }
        if session_info.status != StagingStatus::Open {
            return Err(FsError::new(
                ErrorCode::Conflict,
                format!("staging session {session} is {}", session_info.status),
            )
            .with_hint("terminal staging sessions are immutable"));
        }
        if session_info.expires_at <= chrono::Utc::now() {
            return Err(FsError::new(
                ErrorCode::Conflict,
                format!("staging session {session} has expired"),
            )
            .with_hint("expire the session; expired sessions cannot be committed"));
        }
        lock_postgres_workspace_tree(&mut tx, session_info.workspace_id).await?;
        let rows = sqlx::query(&format!(
            "SELECT * FROM {operations} WHERE session_id=$1 ORDER BY ordinal, op_id"
        ))
        .bind(session)
        .fetch_all(&mut *tx)
        .await
        .map_err(|error| map_db_err("read staged operations for commit", &error))?;
        let mut results = Vec::with_capacity(rows.len());
        for row in &rows {
            let record = row_to_staged_op(row)?;
            let connection: &mut sqlx::postgres::PgConnection = &mut tx;
            results.push(
                crate::staging::apply_staged_operation(
                    self,
                    session_info.workspace_id,
                    &actor,
                    &record,
                    max_nodes_per_workspace,
                    connection,
                )
                .await?,
            );
        }
        let committed_at = chrono::Utc::now();
        let result = StagedCommit::new(session, results, committed_at);
        log_op(
            &mut tx,
            session_info.workspace_id,
            None,
            OpKind::Commit.as_str(),
            actor.as_str(),
            None,
            None,
            None,
            serde_json::json!({ "session_id": session, "result": &result }),
            &self.t("op_log"),
        )
        .await?;
        sqlx::query(&format!(
            "UPDATE {sessions}
             SET status='committed', result=$1, finalized_at=$2
             WHERE id=$3 AND status='open'"
        ))
        .bind(serde_json::to_value(&result).map_err(|error| {
            FsError::new(
                ErrorCode::Internal,
                format!("serialize staged commit result: {error}"),
            )
        })?)
        .bind(committed_at)
        .bind(session)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_err("commit staging session", &error))?;
        tx.commit().await?;
        Ok(result)
    }

    async fn abort_staged(&self, session: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        let table = self.t("staging_sessions");
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&format!("SELECT * FROM {table} WHERE id=$1 FOR UPDATE"))
            .bind(session)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock staging session for abort", &error))?
            .ok_or_else(|| FsError::not_found(format!("staging session {session}")))?;
        let info = row_to_staging_session(&row)?;
        match info.status {
            StagingStatus::Aborted => {}
            StagingStatus::Committed => {
                return Err(FsError::new(
                    ErrorCode::Conflict,
                    "a committed staging session cannot be aborted",
                ));
            }
            StagingStatus::Open => {
                sqlx::query(&format!(
                    "UPDATE {table} SET status='aborted', finalized_at=now()
                     WHERE id=$1 AND status='open'"
                ))
                .bind(session)
                .execute(&mut *tx)
                .await
                .map_err(|error| map_db_err("abort staging session", &error))?;
            }
        }
        tx.commit().await
    }

    async fn expire_staging(
        &self,
        session: Uuid,
        now: chrono::DateTime<chrono::Utc>,
        ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        let table = self.t("staging_sessions");
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&format!("SELECT * FROM {table} WHERE id=$1 FOR UPDATE"))
            .bind(session)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock staging session for expiry", &error))?
            .ok_or_else(|| FsError::not_found(format!("staging session {session}")))?;
        let info = row_to_staging_session(&row)?;
        match info.status {
            StagingStatus::Aborted => {}
            StagingStatus::Committed => {
                return Err(FsError::new(
                    ErrorCode::Conflict,
                    "a committed staging session cannot expire",
                ));
            }
            StagingStatus::Open if info.expires_at > now => {
                return Err(FsError::new(
                    ErrorCode::Conflict,
                    "staging session has not reached its expiry deadline",
                ));
            }
            StagingStatus::Open => {
                sqlx::query(&format!(
                    "UPDATE {table} SET status='aborted', finalized_at=$1
                     WHERE id=$2 AND status='open'"
                ))
                .bind(now)
                .bind(session)
                .execute(&mut *tx)
                .await
                .map_err(|error| map_db_err("expire staging session", &error))?;
            }
        }
        tx.commit().await
    }

    async fn create_upload(
        &self,
        upload: NewUpload,
        ctx: OpCtx<'_>,
    ) -> Result<UploadRequest, FsError> {
        upload.validate()?;
        if upload.expires_at <= chrono::Utc::now() {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "upload expiry must be in the future",
            ));
        }
        let fingerprint = upload.request_fingerprint();
        let table = self.t("upload_requests");
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        lock_postgres_idempotency(&mut tx, upload.workspace_id, ctx.idempotency_key.as_deref())
            .await?;
        if let Some(key) = ctx.idempotency_key.as_deref() {
            if let Some(row) = sqlx::query(&format!(
                "SELECT * FROM {table} WHERE workspace_id=$1 AND idempotency_key=$2 FOR UPDATE"
            ))
            .bind(upload.workspace_id)
            .bind(key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("replay upload request", &error))?
            {
                let request = row_to_upload_request(&row)?;
                if request.request_fingerprint != fingerprint {
                    return Err(FsError::idempotency_conflict(key));
                }
                tx.commit().await?;
                return Ok(request);
            }
        }
        if let Some(row) = sqlx::query(&format!("SELECT * FROM {table} WHERE id=$1 FOR UPDATE"))
            .bind(upload.id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("replay upload id", &error))?
        {
            let request = row_to_upload_request(&row)?;
            if request.request_fingerprint != fingerprint {
                return Err(FsError::idempotency_conflict(upload.id.to_string()));
            }
            tx.commit().await?;
            return Ok(request);
        }
        let row = sqlx::query(&format!(
            "INSERT INTO {table}
             (id,workspace_id,path,staging_key,expected_hash,expected_size,mime_type,
              base_revision_id,status,actor,idempotency_key,request_fingerprint,expires_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) RETURNING *"
        ))
        .bind(upload.id)
        .bind(upload.workspace_id)
        .bind(upload.path.as_str())
        .bind(&upload.staging_key)
        .bind(&upload.expected_hash)
        .bind(i64::try_from(upload.expected_size).map_err(|error| {
            FsError::new(
                ErrorCode::InvalidInput,
                format!("invalid upload size: {error}"),
            )
        })?)
        .bind(&upload.mime_type)
        .bind(upload.base_revision_id)
        .bind(UploadStatus::Pending.as_str())
        .bind(ctx.actor.as_str())
        .bind(ctx.idempotency_key.as_deref())
        .bind(&fingerprint)
        .bind(upload.expires_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_err("create upload request", &error))?;
        let request = row_to_upload_request(&row)?;
        tx.commit().await?;
        Ok(request)
    }

    async fn get_upload(&self, upload: Uuid, ctx: DbReadCtx<'_>) -> Result<UploadRequest, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&format!(
            "SELECT * FROM {} WHERE id=$1",
            self.t("upload_requests")
        ))
        .bind(upload)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_err("get upload request", &error))?
        .ok_or_else(|| FsError::not_found(format!("upload request {upload}")))?;
        row_to_upload_request(&row)
    }

    async fn commit_upload(
        &self,
        upload: Uuid,
        revision: NewRevision,
        ctx: OpCtx<'_>,
    ) -> Result<UploadCommit, FsError> {
        let max_nodes_per_workspace = ctx.max_nodes_per_workspace();
        let actor = ctx.actor;
        let table = self.t("upload_requests");
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&format!("SELECT * FROM {table} WHERE id=$1 FOR UPDATE"))
            .bind(upload)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock upload request for commit", &error))?
            .ok_or_else(|| FsError::not_found(format!("upload request {upload}")))?;
        let request = row_to_upload_request(&row)?;
        if request.status == UploadStatus::Committed {
            let result = request.result.ok_or_else(|| {
                FsError::new(
                    ErrorCode::Internal,
                    "committed upload request has no result",
                )
            })?;
            tx.commit().await?;
            return Ok(result);
        }
        if request.status != UploadStatus::Pending {
            return Err(FsError::new(
                ErrorCode::Conflict,
                format!("upload request {upload} is {}", request.status),
            ));
        }
        if request.expires_at <= chrono::Utc::now() {
            return Err(FsError::new(
                ErrorCode::Conflict,
                format!("upload request {upload} has expired"),
            ));
        }
        crate::staging::validate_upload_revision(&request, &revision)?;
        lock_postgres_workspace_tree(&mut tx, request.workspace_id).await?;
        let connection: &mut sqlx::postgres::PgConnection = &mut tx;
        let policy = crate::staging::ApplyPolicy::new(&actor, max_nodes_per_workspace);
        let (node_id, revision_id) = crate::staging::apply_write(
            self,
            request.workspace_id,
            &policy,
            &request.path,
            revision,
            format!("upload:{upload}"),
            connection,
        )
        .await?;
        let committed_at = chrono::Utc::now();
        let result = UploadCommit::new(upload, node_id, revision_id, committed_at);
        sqlx::query(&format!(
            "UPDATE {table} SET status='committed', result=$1, finalized_at=$2
             WHERE id=$3 AND status='pending'"
        ))
        .bind(serde_json::to_value(&result).map_err(|error| {
            FsError::new(
                ErrorCode::Internal,
                format!("serialize upload commit result: {error}"),
            )
        })?)
        .bind(committed_at)
        .bind(upload)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_err("commit upload request", &error))?;
        tx.commit().await?;
        Ok(result)
    }

    async fn abort_upload(&self, upload: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        let table = self.t("upload_requests");
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&format!("SELECT * FROM {table} WHERE id=$1 FOR UPDATE"))
            .bind(upload)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock upload request for abort", &error))?
            .ok_or_else(|| FsError::not_found(format!("upload request {upload}")))?;
        let request = row_to_upload_request(&row)?;
        match request.status {
            UploadStatus::Aborted => {}
            UploadStatus::Committed => {
                return Err(FsError::new(
                    ErrorCode::Conflict,
                    "a committed upload request cannot be aborted",
                ));
            }
            UploadStatus::Pending => {
                sqlx::query(&format!(
                    "UPDATE {table} SET status='aborted', finalized_at=now()
                     WHERE id=$1 AND status='pending'"
                ))
                .bind(upload)
                .execute(&mut *tx)
                .await
                .map_err(|error| map_db_err("abort upload request", &error))?;
            }
        }
        tx.commit().await
    }

    async fn expire_upload(
        &self,
        upload: Uuid,
        now: chrono::DateTime<chrono::Utc>,
        ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        let table = self.t("upload_requests");
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&format!("SELECT * FROM {table} WHERE id=$1 FOR UPDATE"))
            .bind(upload)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock upload request for expiry", &error))?
            .ok_or_else(|| FsError::not_found(format!("upload request {upload}")))?;
        let request = row_to_upload_request(&row)?;
        match request.status {
            UploadStatus::Aborted => {}
            UploadStatus::Committed => {
                return Err(FsError::new(
                    ErrorCode::Conflict,
                    "a committed upload request cannot expire",
                ));
            }
            UploadStatus::Pending if request.expires_at > now => {
                return Err(FsError::new(
                    ErrorCode::Conflict,
                    "upload request has not reached its expiry deadline",
                ));
            }
            UploadStatus::Pending => {
                sqlx::query(&format!(
                    "UPDATE {table} SET status='aborted', finalized_at=$1
                     WHERE id=$2 AND status='pending'"
                ))
                .bind(now)
                .bind(upload)
                .execute(&mut *tx)
                .await
                .map_err(|error| map_db_err("expire upload request", &error))?;
            }
        }
        tx.commit().await
    }

    async fn acquire_object_lease(
        &self,
        lease: ObjectLease,
        ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        lease.validate()?;
        if lease.expires_at <= chrono::Utc::now() {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "object lease expiry must be in the future",
            ));
        }
        let table = self.t("object_leases");
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("object-lease:{}", lease.id))
            .execute(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock object lease id", &error))?;
        if let Some(row) = sqlx::query(&format!("SELECT * FROM {table} WHERE id=$1"))
            .bind(lease.id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("replay object lease", &error))?
        {
            let workspace_id: Uuid = row
                .try_get("workspace_id")
                .map_err(|error| map_db_err("read lease workspace", &error))?;
            let content_key: String = row
                .try_get("content_key")
                .map_err(|error| map_db_err("read lease key", &error))?;
            let expires_at: chrono::DateTime<chrono::Utc> = row
                .try_get("expires_at")
                .map_err(|error| map_db_err("read lease expiry", &error))?;
            let created_at: chrono::DateTime<chrono::Utc> = row
                .try_get("created_at")
                .map_err(|error| map_db_err("read lease creation", &error))?;
            if workspace_id != lease.workspace_id
                || content_key != lease.content_key
                || !crate::staging::same_database_timestamp(expires_at, lease.expires_at)
                || !crate::staging::same_database_timestamp(created_at, lease.created_at)
            {
                return Err(FsError::idempotency_conflict(lease.id.to_string()));
            }
            tx.commit().await?;
            return Ok(());
        }
        sqlx::query(&format!(
            "INSERT INTO {table} (id,workspace_id,content_key,expires_at,created_at)
             VALUES ($1,$2,$3,$4,$5)"
        ))
        .bind(lease.id)
        .bind(lease.workspace_id)
        .bind(&lease.content_key)
        .bind(lease.expires_at)
        .bind(lease.created_at)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_err("acquire object lease", &error))?;
        tx.commit().await
    }

    async fn release_object_lease(&self, lease: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        sqlx::query(&format!(
            "DELETE FROM {} WHERE id=$1",
            self.t("object_leases")
        ))
        .bind(lease)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_err("release object lease", &error))?;
        tx.commit().await
    }

    async fn referenced_object_keys(
        &self,
        keys: &[String],
        now: chrono::DateTime<chrono::Utc>,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<String>, FsError> {
        if keys.len() > holtfs_core::MAX_REFERENCE_KEY_BATCH {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                format!(
                    "object reference batch exceeds {} keys",
                    holtfs_core::MAX_REFERENCE_KEY_BATCH
                ),
            ));
        }
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let mut query = QueryBuilder::<Postgres>::new("WITH candidates(key) AS (");
        query.push_values(keys, |mut row, key| {
            row.push_bind(key);
        });
        query.push(format!(
            ") SELECT DISTINCT key FROM candidates c WHERE
             EXISTS (SELECT 1 FROM {} r
                     WHERE r.status='committed' AND r.content_key=c.key)
             OR EXISTS (SELECT 1 FROM {} o
                        JOIN {} s ON s.id=o.session_id
                        WHERE s.status='open' AND s.expires_at > ",
            self.t("revisions"),
            self.t("staged_ops"),
            self.t("staging_sessions"),
        ));
        query.push_bind(now);
        query.push(format!(
            " AND o.content_key=c.key)
             OR EXISTS (SELECT 1 FROM {} u
                        WHERE u.status='pending' AND u.expires_at > ",
            self.t("upload_requests"),
        ));
        query.push_bind(now);
        query.push(format!(
            " AND u.staging_key=c.key)
             OR EXISTS (SELECT 1 FROM {} l
                        WHERE l.content_key=c.key AND l.expires_at > ",
            self.t("object_leases"),
        ));
        query.push_bind(now);
        query.push(") ORDER BY key");
        let rows = query
            .build()
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| map_db_err("query referenced object keys", &error))?;
        rows.iter()
            .map(|row| {
                row.try_get("key")
                    .map_err(|error| map_db_err("read referenced object key", &error))
            })
            .collect()
    }

    async fn find(
        &self,
        ws: Uuid,
        under: Option<Uuid>,
        glob: &str,
        limit: std::num::NonZeroU64,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<NodeEntry>, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        validate_name_glob(glob)?;
        let like = glob_to_like(glob);
        let nodes = self.t("nodes");
        let sql_limit = i64::try_from(limit.get()).map_err(|_| {
            FsError::new(
                ErrorCode::InvalidInput,
                "find limit exceeds the database LIMIT range",
            )
            .with_constraint("max_find_results")
        })?;
        let rows = match under {
            None => sqlx::query(&format!(
                "SELECT * FROM {nodes} WHERE workspace_id=$1 AND deleted_at IS NULL AND name LIKE \
                 $2 ESCAPE '\\' ORDER BY name,id LIMIT $3"
            ))
            .bind(ws)
            .bind(&like)
            .bind(sql_limit)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| map_db_err("find root", &e))?,
            Some(u) => sqlx::query(&format!(
                "WITH RECURSIVE sub AS (
                   SELECT id FROM {nodes} WHERE id=$1 AND workspace_id=$2
                   UNION ALL
                   SELECT n.id FROM {nodes} n JOIN sub s ON n.parent_id=s.id
                 )
                 SELECT * FROM {nodes} WHERE workspace_id=$3 AND deleted_at IS NULL
                   AND name LIKE $4 ESCAPE '\\' AND id IN (SELECT id FROM sub)
                   ORDER BY name,id LIMIT $5"
            ))
            .bind(u)
            .bind(ws)
            .bind(ws)
            .bind(&like)
            .bind(sql_limit)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| map_db_err("find under", &e))?,
        };
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            let node = row_to_node(r)?;
            let path = self.build_path(&mut conn, &node).await?;
            out.push(NodeEntry::new(node, path));
        }
        Ok(out)
    }

    async fn grep(
        &self,
        ws: Uuid,
        under: Option<Uuid>,
        pattern: &str,
        ignore_case: bool,
        limit: std::num::NonZeroU64,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<GrepHit>, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let (rev, nodes) = (self.t("revisions"), self.t("nodes"));
        let match_condition = if ignore_case {
            "position(LOWER($2) in LOWER(r.content_text)) > 0"
        } else {
            "position($2 in r.content_text) > 0"
        };
        let mut sql = format!(
            "SELECT r.content_text, n.* FROM {rev} r
             JOIN {nodes} n ON n.current_revision_id = r.id
             WHERE n.workspace_id=$1 AND n.deleted_at IS NULL AND r.status='committed'
               AND r.storage='inline' AND r.content_text IS NOT NULL AND {match_condition}"
        );
        let mut bind_under: Option<Uuid> = None;
        if let Some(u) = under {
            let _ = write!(
                sql,
                " AND n.id IN (WITH RECURSIVE sub AS (SELECT id FROM {nodes} WHERE id=$3 UNION \
                 ALL SELECT n.id FROM {nodes} n JOIN sub s ON n.parent_id=s.id) SELECT id FROM \
                 sub)"
            );
            bind_under = Some(u);
        }
        let limit_parameter = if bind_under.is_some() { 4 } else { 3 };
        let _ = write!(sql, " ORDER BY n.id LIMIT ${limit_parameter}");
        let sql_limit = i64::try_from(limit.get()).map_err(|_| {
            FsError::new(
                ErrorCode::InvalidInput,
                "grep limit exceeds the database LIMIT range",
            )
            .with_constraint("max_grep_results")
        })?;
        let mut q = sqlx::query(&sql).bind(ws).bind(pattern);
        if let Some(u) = bind_under {
            q = q.bind(u);
        }
        q = q.bind(sql_limit);
        let rows = q
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| map_db_err("grep", &e))?;
        let mut out = Vec::new();
        for r in &rows {
            let text: Option<String> = r
                .try_get("content_text")
                .map_err(|e| map_db_err("grep text", &e))?;
            let Some(text) = text else { continue };
            let node = row_to_node(r)?;
            let path = self.build_path(&mut conn, &node).await?;
            for (i, line) in text.lines().enumerate() {
                let hit = if ignore_case {
                    line.to_lowercase().contains(&pattern.to_lowercase())
                } else {
                    line.contains(pattern)
                };
                if hit {
                    #[allow(clippy::cast_possible_truncation)]
                    // 行号从 1 起；行数上限由配额（max_output_bytes）先行截断
                    out.push(GrepHit::new(
                        node.clone(),
                        path.clone(),
                        (i + 1) as u64,
                        line.to_string(),
                    ));
                    if u64::try_from(out.len()).unwrap_or(u64::MAX) >= limit.get() {
                        return Ok(out);
                    }
                }
            }
        }
        Ok(out)
    }

    async fn query_ops(
        &self,
        ws: Uuid,
        filter: OpFilter,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<OpEntry>, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let op_log = self.t("op_log");
        let mut sql = format!("SELECT * FROM {op_log} WHERE workspace_id=$1");
        let mut n = 1;
        let mut args_node: Option<Uuid> = None;
        let mut args_op: Option<String> = None;
        let mut args_actor: Option<String> = None;
        let mut args_limit: Option<i64> = None;
        if let Some(nid) = filter.node_id {
            n += 1;
            let _ = write!(sql, " AND node_id=${n}");
            args_node = Some(nid);
        }
        if let Some(op) = filter.op {
            n += 1;
            let _ = write!(sql, " AND op=${n}");
            args_op = Some(op.as_str().to_string());
        }
        if let Some(actor) = &filter.actor {
            n += 1;
            let _ = write!(sql, " AND actor=${n}");
            args_actor = Some(actor.clone());
        }
        sql.push_str(" ORDER BY created_at DESC, log_id DESC");
        if let Some(limit) = filter.limit {
            n += 1;
            let _ = write!(sql, " LIMIT ${n}");
            args_limit = Some(i64::from(limit));
        }
        let mut q = sqlx::query(&sql).bind(ws);
        if let Some(v) = args_node {
            q = q.bind(v);
        }
        if let Some(v) = args_op {
            q = q.bind(v);
        }
        if let Some(v) = args_actor {
            q = q.bind(v);
        }
        if let Some(v) = args_limit {
            q = q.bind(v);
        }
        let rows = q
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| map_db_err("query_ops", &e))?;
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            out.push(row_to_opentry(r)?);
        }
        Ok(out)
    }
}

// ---------- 辅助 ----------

impl PostgresAdapter {
    /// 路径解析的实现（`include_deleted=true` 时不滤软删除——restore 用）。
    async fn resolve_path_impl(
        &self,
        conn: &mut sqlx::postgres::PgConnection,
        ws: Uuid,
        path: &WorkspacePath,
        include_deleted: bool,
    ) -> Result<Node, FsError> {
        if path.is_root() {
            return Err(FsError::new(
                ErrorCode::InvalidPath,
                "root has no node; use list_children(None)",
            ));
        }
        let nodes = self.t("nodes");
        let deleted_filter = if include_deleted {
            ""
        } else {
            "AND deleted_at IS NULL"
        };
        let deleted_order = if include_deleted {
            "ORDER BY deleted_at NULLS FIRST, modified_at DESC LIMIT 1"
        } else {
            ""
        };
        let mut parent: Option<Uuid> = None;
        let mut node: Option<Node> = None;
        for seg in path.segments() {
            let sql = match &parent {
                None => format!(
                    "SELECT * FROM {nodes} WHERE workspace_id=$1 AND parent_id IS NULL AND \
                     name=$2 {deleted_filter} {deleted_order}"
                ),
                Some(_) => format!(
                    "SELECT * FROM {nodes} WHERE workspace_id=$1 AND parent_id=$2 AND name=$3 \
                     {deleted_filter} {deleted_order}"
                ),
            };
            let mut q = sqlx::query(&sql).bind(ws);
            if let Some(p) = parent {
                q = q.bind(p);
            }
            let row = q
                .bind(seg)
                .fetch_optional(&mut *conn)
                .await
                .map_err(|e| map_db_err("resolve_path", &e))?;
            let Some(row) = row else {
                return Err(FsError::not_found(path.as_str()));
            };
            let n = row_to_node(&row)?;
            parent = Some(n.id);
            node = Some(n);
        }
        node.ok_or_else(|| FsError::not_found(path.as_str()))
    }

    async fn build_path(
        &self,
        conn: &mut sqlx::postgres::PgConnection,
        node: &Node,
    ) -> Result<WorkspacePath, FsError> {
        let nodes = self.t("nodes");
        let mut segs = vec![node.name.clone()];
        let mut cur = node.parent_id;
        let mut seen = HashSet::from([node.id]);
        while let Some(pid) = cur {
            if !seen.insert(pid) {
                return Err(FsError::new(
                    ErrorCode::Internal,
                    format!("cycle detected while building path for node {}", node.id),
                ));
            }
            let row = sqlx::query(&format!(
                "SELECT name, parent_id FROM {nodes} WHERE id=$1 AND workspace_id=$2"
            ))
            .bind(pid)
            .bind(node.workspace_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| map_db_err("build_path", &e))?;
            let Some(row) = row else {
                return Err(FsError::new(
                    ErrorCode::Internal,
                    format!("node {} references missing parent {pid}", node.id),
                ));
            };
            let name: String = row
                .try_get("name")
                .map_err(|e| map_db_err("build_path name", &e))?;
            cur = row
                .try_get("parent_id")
                .map_err(|e| map_db_err("build_path parent", &e))?;
            segs.push(name);
        }
        segs.reverse();
        WorkspacePath::new(&format!("/{}", segs.join("/")))
    }
}

/// glob → LIKE 翻译（与 SQLite 实现同一语义）。
fn glob_to_like(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len() * 2);
    for c in glob.chars() {
        match c {
            '*' => out.push('%'),
            '?' => out.push('_'),
            '%' | '_' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}
