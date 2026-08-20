//! SQLite 后端的 `DbAdapter` 实现。
//!
//! 约束（契约 §5 / AGENTS.md 规则 3、4）：
//! - 不含迁移逻辑——假设契约已满足，永不执行 DDL；
//! - 全异步（sqlx `SqlitePool`，无 `block_on`）；
//! - 单 op 写入与 staging/upload 终态转换均保持各自的事务原子性；
//! - `OpCtx.tx` 为 `Some` 时加入宿主事务（downcast 到 `SqliteConnection`， 方言不匹配返回
//!   `dialect_mismatch`）。

use std::{
    any::Any,
    borrow::Cow,
    collections::HashSet,
    ops::{Deref, DerefMut},
    str::FromStr as _,
};

use async_trait::async_trait;
use holtfs_core::{
    Actor, ContentOwnership, DbAdapter, DbReadCtx, Dialect, ErrorCode, FsError, GrepHit,
    IntegrityStatus, NewRevision, NewUpload, Node, NodeEntry, NodeKind, ObjectLease, OpCtx,
    OpEntry, OpFilter, OpKind, Revision, RevisionContent, RevisionStatus, StagedCommit, StagedOp,
    StagedOpRecord, StagingSessionInfo, StagingStatus, Storage, UploadCommit, UploadRequest,
    UploadStatus, WorkspacePath, validate_name_glob,
};
use sqlx::{
    Connection as _, QueryBuilder, Row as _, Sqlite,
    pool::PoolConnection,
    sqlite::{SqliteConnectOptions, SqliteConnection, SqlitePool},
};
use uuid::Uuid;

use crate::error::map_db_err;

/// SQLite `DbAdapter`。
#[derive(Debug)]
pub struct SqliteAdapter {
    pool: SqlitePool,
}

impl SqliteAdapter {
    /// 建立连接池（强制 `PRAGMA foreign_keys = ON`，见 spike-sqlite-unique-nulls）。
    pub async fn connect(url: &str) -> Result<Self, FsError> {
        Self::connect_with_pool_size(url, std::num::NonZeroU32::MIN).await
    }

    /// Establish a connection pool with an explicit non-zero size.
    pub async fn connect_with_pool_size(
        url: &str,
        pool_size: std::num::NonZeroU32,
    ) -> Result<Self, FsError> {
        let opts = SqliteConnectOptions::from_str(url)
            .map_err(|e| FsError::new(ErrorCode::InvalidInput, format!("invalid sqlite url: {e}")))?
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(5))
            .create_if_missing(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(pool_size.get())
            .connect_with(opts)
            .await
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("connect sqlite: {e}")))?;
        Ok(Self { pool })
    }

    /// 引用既有连接池（宿主复用）。
    #[must_use]
    pub fn from_pool(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

/// 写操作所用的连接：自治模式持有 adapter 自己的事务；宿主模式重借调用方连接。
/// 两种形态实现同一 `Deref<Target = SqliteConnection>`，使写路径只维护一份 SQL。
enum SqliteWriteConnection<'a> {
    Autonomous(sqlx::Transaction<'a, sqlx::Sqlite>),
    Host(sqlx::Transaction<'a, sqlx::Sqlite>),
}

impl<'a> SqliteWriteConnection<'a> {
    async fn begin(
        pool: &'a SqlitePool,
        host: Option<&'a mut (dyn Any + Send)>,
    ) -> Result<Self, FsError> {
        if let Some(host) = host {
            let actual = if host.is::<sqlx::postgres::PgConnection>() {
                "postgres"
            } else {
                "unknown"
            };
            let connection = host
                .downcast_mut::<SqliteConnection>()
                .ok_or_else(|| FsError::dialect_mismatch(Dialect::Sqlite, actual))?;
            return connection
                .begin()
                .await
                .map(Self::Host)
                .map_err(|error| map_db_err("begin host savepoint", &error));
        }
        let connection = pool
            .acquire()
            .await
            .map_err(|e| map_db_err("acquire write connection", &e))?;
        sqlx::Transaction::begin(connection, Some(Cow::Borrowed("BEGIN IMMEDIATE")))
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

impl Deref for SqliteWriteConnection<'_> {
    type Target = SqliteConnection;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Autonomous(tx) => tx,
            Self::Host(conn) => conn,
        }
    }
}

impl DerefMut for SqliteWriteConnection<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Autonomous(tx) => tx,
            Self::Host(conn) => conn,
        }
    }
}

/// 读操作所用的连接。事务内读取必须复用宿主连接，才能看见未提交的前序写入。
enum SqliteReadConnection<'a> {
    Pooled(PoolConnection<sqlx::Sqlite>),
    Host(&'a mut SqliteConnection),
}

impl<'a> SqliteReadConnection<'a> {
    async fn acquire(
        pool: &SqlitePool,
        host: Option<&'a mut (dyn Any + Send)>,
    ) -> Result<Self, FsError> {
        if let Some(host) = host {
            let actual = if host.is::<sqlx::postgres::PgConnection>() {
                "postgres"
            } else {
                "unknown"
            };
            return host
                .downcast_mut::<SqliteConnection>()
                .map(Self::Host)
                .ok_or_else(|| FsError::dialect_mismatch(Dialect::Sqlite, actual));
        }
        pool.acquire()
            .await
            .map(Self::Pooled)
            .map_err(|e| map_db_err("acquire read connection", &e))
    }
}

impl Deref for SqliteReadConnection<'_> {
    type Target = SqliteConnection;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Pooled(conn) => conn,
            Self::Host(conn) => conn,
        }
    }
}

impl DerefMut for SqliteReadConnection<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Pooled(conn) => conn,
            Self::Host(conn) => conn,
        }
    }
}

// ---------- 行映射 ----------

fn parse_uuid(s: &str) -> Result<Uuid, FsError> {
    Uuid::parse_str(s)
        .map_err(|e| FsError::new(ErrorCode::Internal, format!("bad uuid in db: {e}")))
}

fn parse_ts(s: &str) -> Result<chrono::DateTime<chrono::Utc>, FsError> {
    s.parse::<chrono::DateTime<chrono::Utc>>()
        .map_err(|e| FsError::new(ErrorCode::Internal, format!("bad timestamp in db: {e}")))
}

fn opt_uuid(s: Option<String>) -> Result<Option<Uuid>, FsError> {
    s.map(|v| parse_uuid(&v)).transpose()
}

fn row_to_node(r: &sqlx::sqlite::SqliteRow) -> Result<Node, FsError> {
    let kind_str: String = r.try_get("kind").map_err(|e| map_db_err("read kind", &e))?;
    Ok(Node::new(
        parse_uuid(
            &r.try_get::<String, _>("id")
                .map_err(|e| map_db_err("read id", &e))?,
        )?,
        parse_uuid(
            &r.try_get::<String, _>("workspace_id")
                .map_err(|e| map_db_err("read ws", &e))?,
        )?,
        opt_uuid(
            r.try_get("parent_id")
                .map_err(|e| map_db_err("read parent_id", &e))?,
        )?,
        r.try_get("name").map_err(|e| map_db_err("read name", &e))?,
        NodeKind::try_from(kind_str.as_str())?,
        opt_uuid(
            r.try_get("current_revision_id")
                .map_err(|e| map_db_err("read cur_rev", &e))?,
        )?,
        r.try_get::<Option<String>, _>("deleted_at")
            .map_err(|e| map_db_err("read deleted_at", &e))?
            .map(|s| parse_ts(&s))
            .transpose()?,
        parse_ts(
            &r.try_get::<String, _>("created_at")
                .map_err(|e| map_db_err("read created_at", &e))?,
        )?,
        parse_ts(
            &r.try_get::<String, _>("modified_at")
                .map_err(|e| map_db_err("read modified_at", &e))?,
        )?,
    ))
}

fn row_to_revision(r: &sqlx::sqlite::SqliteRow) -> Result<Revision, FsError> {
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
    let integrity_status = optional_sqlite_text(r, "integrity_status")?
        .map_or(Ok(IntegrityStatus::Verified), |value| {
            IntegrityStatus::try_from(value.as_str())
        })?;
    let content_ownership = optional_sqlite_text(r, "content_ownership")?
        .map_or(Ok(ContentOwnership::Managed), |value| {
            ContentOwnership::try_from(value.as_str())
        })?;
    Ok(Revision::new(
        parse_uuid(
            &r.try_get::<String, _>("id")
                .map_err(|e| map_db_err("read id", &e))?,
        )?,
        parse_uuid(
            &r.try_get::<String, _>("node_id")
                .map_err(|e| map_db_err("read node_id", &e))?,
        )?,
        opt_uuid(
            r.try_get("base_revision_id")
                .map_err(|e| map_db_err("read base_rev", &e))?,
        )?,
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
        parse_ts(
            &r.try_get::<String, _>("created_at")
                .map_err(|e| map_db_err("read created_at", &e))?,
        )?,
    )
    .with_provenance(integrity_status, content_ownership))
}

fn optional_sqlite_text(
    row: &sqlx::sqlite::SqliteRow,
    column: &str,
) -> Result<Option<String>, FsError> {
    row.try_get(column)
        .map_err(|error| map_db_err("read revision metadata", &error))
}

fn row_to_opentry(r: &sqlx::sqlite::SqliteRow) -> Result<OpEntry, FsError> {
    let op_str: String = r.try_get("op").map_err(|e| map_db_err("read op", &e))?;
    let detail_str: String = r
        .try_get("detail")
        .map_err(|e| map_db_err("read detail", &e))?;
    Ok(OpEntry::new(
        parse_uuid(
            &r.try_get::<String, _>("log_id")
                .map_err(|e| map_db_err("read log_id", &e))?,
        )?,
        parse_uuid(
            &r.try_get::<String, _>("workspace_id")
                .map_err(|e| map_db_err("read ws", &e))?,
        )?,
        opt_uuid(
            r.try_get("node_id")
                .map_err(|e| map_db_err("read node_id", &e))?,
        )?,
        OpKind::try_from(op_str.as_str())?,
        r.try_get("actor")
            .map_err(|e| map_db_err("read actor", &e))?,
        r.try_get("idempotency_key")
            .map_err(|e| map_db_err("read idem", &e))?,
        opt_uuid(
            r.try_get("from_revision_id")
                .map_err(|e| map_db_err("read from_rev", &e))?,
        )?,
        opt_uuid(
            r.try_get("to_revision_id")
                .map_err(|e| map_db_err("read to_rev", &e))?,
        )?,
        serde_json::from_str(&detail_str).map_err(|e| {
            FsError::new(ErrorCode::Internal, format!("bad op_log detail json: {e}"))
        })?,
        parse_ts(
            &r.try_get::<String, _>("created_at")
                .map_err(|e| map_db_err("read created_at", &e))?,
        )?,
    ))
}

fn decode_sqlite_json<T: serde::de::DeserializeOwned>(
    value: &str,
    field: &str,
) -> Result<T, FsError> {
    serde_json::from_str(value).map_err(|error| {
        FsError::new(
            ErrorCode::Internal,
            format!("invalid {field} JSON in database: {error}"),
        )
    })
}

fn row_to_staging_session(row: &sqlx::sqlite::SqliteRow) -> Result<StagingSessionInfo, FsError> {
    let result = row
        .try_get::<Option<String>, _>("result")
        .map_err(|error| map_db_err("read staging result", &error))?
        .map(|value| decode_sqlite_json::<StagedCommit>(&value, "staging result"))
        .transpose()?;
    let mut session = StagingSessionInfo::builder()
        .id(parse_uuid(
            &row.try_get::<String, _>("id")
                .map_err(|error| map_db_err("read staging id", &error))?,
        )?)
        .workspace_id(parse_uuid(
            &row.try_get::<String, _>("workspace_id")
                .map_err(|error| map_db_err("read staging workspace", &error))?,
        )?)
        .status(StagingStatus::try_from(
            row.try_get::<String, _>("status")
                .map_err(|error| map_db_err("read staging status", &error))?
                .as_str(),
        )?)
        .request_fingerprint(
            row.try_get("request_fingerprint")
                .map_err(|error| map_db_err("read staging fingerprint", &error))?,
        )
        .expires_at(parse_ts(
            &row.try_get::<String, _>("expires_at")
                .map_err(|error| map_db_err("read staging expiry", &error))?,
        )?)
        .created_at(parse_ts(
            &row.try_get::<String, _>("created_at")
                .map_err(|error| map_db_err("read staging creation", &error))?,
        )?)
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
        .try_get::<Option<String>, _>("finalized_at")
        .map_err(|error| map_db_err("read staging finalized time", &error))?
        .map(|value| parse_ts(&value))
        .transpose()?;
    session.validate()?;
    Ok(session)
}

fn row_to_staged_op(row: &sqlx::sqlite::SqliteRow) -> Result<StagedOpRecord, FsError> {
    let payload = row
        .try_get::<String, _>("payload")
        .map_err(|error| map_db_err("read staged payload", &error))?;
    let mut record = StagedOpRecord::builder()
        .op_id(parse_uuid(
            &row.try_get::<String, _>("op_id")
                .map_err(|error| map_db_err("read staged op id", &error))?,
        )?)
        .session_id(parse_uuid(
            &row.try_get::<String, _>("session_id")
                .map_err(|error| map_db_err("read staged session id", &error))?,
        )?)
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
        .operation(decode_sqlite_json(&payload, "staged payload")?)
        .request_fingerprint(
            row.try_get("request_fingerprint")
                .map_err(|error| map_db_err("read staged fingerprint", &error))?,
        )
        .created_at(parse_ts(
            &row.try_get::<String, _>("created_at")
                .map_err(|error| map_db_err("read staged creation", &error))?,
        )?)
        .build();
    record.content_key = row
        .try_get("content_key")
        .map_err(|error| map_db_err("read staged content key", &error))?;
    record.validate()?;
    Ok(record)
}

fn row_to_upload_request(row: &sqlx::sqlite::SqliteRow) -> Result<UploadRequest, FsError> {
    let result = row
        .try_get::<Option<String>, _>("result")
        .map_err(|error| map_db_err("read upload result", &error))?
        .map(|value| decode_sqlite_json::<UploadCommit>(&value, "upload result"))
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
    let mut request = UploadRequest::builder()
        .id(parse_uuid(
            &row.try_get::<String, _>("id")
                .map_err(|error| map_db_err("read upload id", &error))?,
        )?)
        .workspace_id(parse_uuid(
            &row.try_get::<String, _>("workspace_id")
                .map_err(|error| map_db_err("read upload workspace", &error))?,
        )?)
        .path(WorkspacePath::new(
            &row.try_get::<String, _>("path")
                .map_err(|error| map_db_err("read upload path", &error))?,
        )?)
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
        .expires_at(parse_ts(
            &row.try_get::<String, _>("expires_at")
                .map_err(|error| map_db_err("read upload expiry", &error))?,
        )?)
        .created_at(parse_ts(
            &row.try_get::<String, _>("created_at")
                .map_err(|error| map_db_err("read upload creation", &error))?,
        )?)
        .build();
    request.base_revision_id = opt_uuid(
        row.try_get("base_revision_id")
            .map_err(|error| map_db_err("read upload base revision", &error))?,
    )?;
    request.actor = row
        .try_get::<Option<String>, _>("actor")
        .map_err(|error| map_db_err("read upload actor", &error))?
        .map(Actor::raw);
    request.idempotency_key = row
        .try_get("idempotency_key")
        .map_err(|error| map_db_err("read upload idempotency key", &error))?;
    request.result = result;
    request.finalized_at = row
        .try_get::<Option<String>, _>("finalized_at")
        .map_err(|error| map_db_err("read upload finalized time", &error))?
        .map(|value| parse_ts(&value))
        .transpose()?;
    request.validate()?;
    Ok(request)
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

// ---------- 写路径辅助（单事务内调用，参数为 &mut SqliteConnection） ----------

/// 请求指纹（幂等冲突检测）：JSON 负责转义 hostile 字段，避免分隔符碰撞。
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
    node_id: Option<String>,
    revision_id: Option<String>,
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

/// 幂等检查。同键同指纹 → 返回首次操作的结果引用；同键异指纹 →
/// `idempotency_conflict`；无此键 → `Ok(None)` 继续写入。
async fn idem_check(
    conn: &mut SqliteConnection,
    ws: &str,
    key: Option<&str>,
    fp: &str,
) -> Result<Option<IdemReplay>, FsError> {
    let Some(key) = key else { return Ok(None) };
    let row = sqlx::query(
        "SELECT node_id, to_revision_id, detail FROM holtfs_op_log
         WHERE workspace_id=? AND idempotency_key=? ORDER BY created_at DESC, log_id DESC LIMIT 1",
    )
    .bind(ws)
    .bind(key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| map_db_err("idem_check", &e))?;
    let Some(row) = row else { return Ok(None) };
    let detail: String = row
        .try_get("detail")
        .map_err(|e| map_db_err("idem detail", &e))?;
    let detail: serde_json::Value = serde_json::from_str(&detail)
        .map_err(|e| FsError::new(ErrorCode::Internal, format!("bad idem detail: {e}")))?;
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

/// 在事务内插一条 op log。
#[allow(clippy::too_many_arguments)]
async fn log_op(
    conn: &mut SqliteConnection,
    ws: &str,
    node_id: Option<&str>,
    op: &str,
    actor: &str,
    idem: Option<&str>,
    from_rev: Option<&str>,
    to_rev: Option<&str>,
    detail: serde_json::Value,
) -> Result<(), FsError> {
    sqlx::query(
        "INSERT INTO holtfs_op_log \
         (log_id,workspace_id,node_id,op,actor,idempotency_key,from_revision_id,to_revision_id,\
         detail,created_at)
         VALUES (?,?,?,?,?,?,?,?,?,?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(ws)
    .bind(node_id)
    .bind(op)
    .bind(actor)
    .bind(idem)
    .bind(from_rev)
    .bind(to_rev)
    .bind(detail.to_string())
    .bind(now_rfc3339())
    .execute(&mut *conn)
    .await
    .map_err(|e| map_db_err("log_op", &e))?;
    Ok(())
}

// ---------- DbAdapter 实现 ----------

// impl 块覆盖 P1 文件树语义与 P2 状态机；每个方法都必须显式展示自己的
// 事务/幂等/op-log 边界，拆成多个同 trait impl 不被 Rust 允许，故允许 too_many_lines。
#[allow(clippy::too_many_lines)]
#[async_trait]
impl DbAdapter for SqliteAdapter {
    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    async fn resolve_path(
        &self,
        ws: Uuid,
        path: &WorkspacePath,
        ctx: DbReadCtx<'_>,
    ) -> Result<Node, FsError> {
        let mut conn = SqliteReadConnection::acquire(&self.pool, ctx.tx).await?;
        self.resolve_path_impl(&mut conn, ws, path, false).await
    }

    async fn resolve_path_any(
        &self,
        ws: Uuid,
        path: &WorkspacePath,
        ctx: DbReadCtx<'_>,
    ) -> Result<Node, FsError> {
        let mut conn = SqliteReadConnection::acquire(&self.pool, ctx.tx).await?;
        self.resolve_path_impl(&mut conn, ws, path, true).await
    }

    async fn get_node(&self, ws: Uuid, id: Uuid, ctx: DbReadCtx<'_>) -> Result<Node, FsError> {
        let mut conn = SqliteReadConnection::acquire(&self.pool, ctx.tx).await?;
        let row = sqlx::query(
            "SELECT * FROM holtfs_nodes WHERE workspace_id=? AND id=? AND deleted_at IS NULL",
        )
        .bind(ws.to_string())
        .bind(id.to_string())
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
        let mut conn = SqliteReadConnection::acquire(&self.pool, ctx.tx).await?;
        let rows = match parent {
            None => sqlx::query(
                "SELECT * FROM holtfs_nodes WHERE workspace_id=? AND parent_id IS NULL AND \
                 deleted_at IS NULL ORDER BY name",
            )
            .bind(ws.to_string())
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| map_db_err("list_children root", &e))?,
            Some(p) => sqlx::query(
                "SELECT * FROM holtfs_nodes WHERE workspace_id=? AND parent_id=? AND deleted_at \
                 IS NULL ORDER BY name",
            )
            .bind(ws.to_string())
            .bind(p.to_string())
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| map_db_err("list_children", &e))?,
        };
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            let node = row_to_node(r)?;
            let path = self.build_path(&mut conn, &node).await?;
            out.push(NodeEntry::new(node, path));
        }
        Ok(out)
    }

    async fn read_current(&self, node: Uuid, ctx: DbReadCtx<'_>) -> Result<Revision, FsError> {
        let mut conn = SqliteReadConnection::acquire(&self.pool, ctx.tx).await?;
        let row = sqlx::query(
            "SELECT r.*, m.integrity_status, m.content_ownership FROM holtfs_revisions r
             JOIN holtfs_nodes n ON n.current_revision_id = r.id
             LEFT JOIN holtfs_revision_metadata m ON m.revision_id = r.id
             WHERE n.id=? AND r.node_id=n.id AND n.deleted_at IS NULL AND r.status='committed'",
        )
        .bind(node.to_string())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| map_db_err("read_current", &e))?;
        let Some(row) = row else {
            return Err(FsError::not_found(format!("current revision of {node}")));
        };
        row_to_revision(&row)
    }

    async fn read_revision(&self, id: Uuid, ctx: DbReadCtx<'_>) -> Result<Revision, FsError> {
        let mut conn = SqliteReadConnection::acquire(&self.pool, ctx.tx).await?;
        let row = sqlx::query(
            "SELECT r.*, m.integrity_status, m.content_ownership FROM holtfs_revisions r
             LEFT JOIN holtfs_revision_metadata m ON m.revision_id = r.id WHERE r.id=?",
        )
        .bind(id.to_string())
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
        let ws_s = ws.to_string();
        let parent_s = parent.map(|p| p.to_string());
        let revision_fp = rev
            .as_ref()
            .map_or_else(|| "none".to_string(), NewRevision::request_fingerprint);
        let fp = ctx.semantic_fingerprint().map_or_else(
            || {
                fingerprint(&[
                    ("op", "create"),
                    ("ws", &ws_s),
                    ("parent", parent_s.as_deref().unwrap_or("")),
                    ("name", name),
                    ("kind", kind.as_str()),
                    ("revision", &revision_fp),
                ])
            },
            str::to_string,
        );
        let max_nodes_per_workspace = ctx.max_nodes_per_workspace();
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;

        // 幂等：同键同指纹 → 读回首次创建的节点（目录也没有 revision）。
        if let Some(replay) =
            idem_check(&mut tx, &ws_s, ctx.idempotency_key.as_deref(), &fp).await?
        {
            if let Some(node) = replay_node_snapshot(&replay)? {
                tx.commit().await?;
                return Ok(node);
            }
            let node_id = replay.node_id.ok_or_else(|| {
                FsError::new(ErrorCode::Internal, "create replay is missing node_id")
            })?;
            let row = sqlx::query("SELECT * FROM holtfs_nodes WHERE id=?")
                .bind(node_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| map_db_err("create_node replay readback", &e))?;
            let node = row_to_node(&row)?;
            tx.commit().await?;
            return Ok(node);
        }
        validate_sqlite_parent(&mut tx, &ws_s, parent_s.as_deref()).await?;
        enforce_sqlite_node_limit(&mut tx, &ws_s, max_nodes_per_workspace).await?;

        let node_id = Uuid::new_v4().to_string();
        let now = now_rfc3339();
        let res = sqlx::query(
            "INSERT INTO holtfs_nodes (id,workspace_id,parent_id,name,kind,created_at,modified_at)
             VALUES (?,?,?,?,?,?,?)",
        )
        .bind(&node_id)
        .bind(&ws_s)
        .bind(parent_s.as_deref())
        .bind(name)
        .bind(kind.as_str())
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await;
        if let Err(e) = res {
            return Err(map_db_err("create_node insert", &e));
        }
        // 初始 revision（文件才有）
        let mut to_rev: Option<String> = None;
        if let Some(r) = &rev {
            let rid = Uuid::new_v4().to_string();
            let (storage_s, ctext, ckey) = match &r.content {
                RevisionContent::Inline { text } => ("inline", Some(text.clone()), None),
                RevisionContent::External { content_key } => {
                    ("external", None, Some(content_key.clone()))
                }
            };
            sqlx::query(
                "INSERT INTO holtfs_revisions \
                 (id,node_id,base_revision_id,storage,content_text,content_key,content_hash,\
                 size_bytes,mime_type,status,actor,created_at)
                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
            )
            .bind(&rid)
            .bind(&node_id)
            .bind(r.base_revision_id.map(|u| u.to_string()))
            .bind(storage_s)
            .bind(ctext)
            .bind(ckey)
            .bind(&r.content_hash)
            .bind(r.size_bytes)
            .bind(&r.mime_type)
            .bind(r.status.as_str())
            .bind(ctx.actor.as_str())
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_db_err("create_node revision", &e))?;
            sqlx::query(
                "INSERT INTO holtfs_revision_metadata \
                 (revision_id,integrity_status,content_ownership,created_at) VALUES (?,?,?,?)",
            )
            .bind(&rid)
            .bind(r.integrity_status.as_str())
            .bind(r.content_ownership.as_str())
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_db_err("create_node revision metadata", &e))?;
            sqlx::query("UPDATE holtfs_nodes SET current_revision_id=? WHERE id=?")
                .bind(&rid)
                .bind(&node_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| map_db_err("create_node set current", &e))?;
            to_rev = Some(rid);
        }
        let row = sqlx::query("SELECT * FROM holtfs_nodes WHERE id=?")
            .bind(&node_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| map_db_err("create_node readback", &e))?;
        let node = row_to_node(&row)?;
        log_op(
            &mut tx,
            &ws_s,
            Some(&node_id),
            if kind == NodeKind::Directory {
                "mkdir"
            } else {
                "create"
            },
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            None,
            to_rev.as_deref(),
            serde_json::json!({
                "name": name, "kind": kind.as_str(),
                "request_fingerprint": fp,
                "result_node": &node,
            }),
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
        let node_s = node.to_string();
        let revision_fp = rev.request_fingerprint();
        let fp = ctx.semantic_fingerprint().map_or_else(
            || {
                fingerprint(&[
                    ("op", rev.operation.as_str()),
                    ("node", &node_s),
                    ("revision", &revision_fp),
                ])
            },
            str::to_string,
        );
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;

        // 读当前节点（CAS 与幂等都需要 workspace_id 与当前指针）
        let row = sqlx::query(
            "SELECT current_revision_id, kind FROM holtfs_nodes WHERE id=? AND deleted_at IS NULL",
        )
        .bind(&node_s)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| map_db_err("write_revision read node", &e))?;
        let Some(row) = row else {
            return Err(FsError::not_found(format!("node {node_s}")));
        };
        let cur: Option<String> = row
            .try_get("current_revision_id")
            .map_err(|e| map_db_err("write_revision cur", &e))?;
        let kind: String = row
            .try_get("kind")
            .map_err(|e| map_db_err("write_revision kind", &e))?;
        if kind != NodeKind::File.as_str() {
            return Err(FsError::new(
                ErrorCode::WrongKind,
                format!("node {node_s} is not a file"),
            ));
        }

        // 幂等重放先于 CAS：重放应短路返回首次结果，不被「版本已前进」拦下。
        let ws_for_idem = ws_of(&mut tx, &node_s).await?;
        if let Some(replay) =
            idem_check(&mut tx, &ws_for_idem, ctx.idempotency_key.as_deref(), &fp).await?
        {
            let rid = replay.revision_id.ok_or_else(|| {
                FsError::new(ErrorCode::Internal, "write replay is missing revision_id")
            })?;
            let row = sqlx::query(
                "SELECT r.*, m.integrity_status, m.content_ownership FROM holtfs_revisions r
                 LEFT JOIN holtfs_revision_metadata m ON m.revision_id = r.id WHERE r.id=?",
            )
            .bind(&rid)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| map_db_err("write_revision replay readback", &e))?;
            let out = row_to_revision(&row)?;
            tx.commit().await?;
            return Ok(out);
        }

        // CAS 检查：base=None 表示不检查（强制覆盖）；Some(expected) 才比较。
        let expected = rev.base_revision_id.map(|u| u.to_string());
        if let Some(expected) = &expected {
            if cur.as_deref() != Some(expected.as_str()) {
                return Err(FsError::conflict(
                    format!("node {node_s}"),
                    format!("current={cur:?} != base=Some({expected})"),
                ));
            }
        }

        let rid = Uuid::new_v4().to_string();
        let now = now_rfc3339();
        let (storage_s, ctext, ckey) = match &rev.content {
            RevisionContent::Inline { text } => ("inline", Some(text.clone()), None),
            RevisionContent::External { content_key } => {
                ("external", None, Some(content_key.clone()))
            }
        };
        sqlx::query(
            "INSERT INTO holtfs_revisions \
             (id,node_id,base_revision_id,storage,content_text,content_key,content_hash,\
             size_bytes,mime_type,status,actor,created_at)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(&rid)
        .bind(&node_s)
        .bind(rev.base_revision_id.map(|u| u.to_string()))
        .bind(storage_s)
        .bind(ctext)
        .bind(ckey)
        .bind(&rev.content_hash)
        .bind(rev.size_bytes)
        .bind(&rev.mime_type)
        .bind(rev.status.as_str())
        .bind(ctx.actor.as_str())
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_db_err("write_revision insert", &e))?;
        sqlx::query(
            "INSERT INTO holtfs_revision_metadata \
             (revision_id,integrity_status,content_ownership,created_at) VALUES (?,?,?,?)",
        )
        .bind(&rid)
        .bind(rev.integrity_status.as_str())
        .bind(rev.content_ownership.as_str())
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_db_err("write_revision metadata", &e))?;
        let updated = if let Some(expected) = &expected {
            sqlx::query(
                "UPDATE holtfs_nodes SET current_revision_id=? WHERE id=? AND \
                 current_revision_id=?",
            )
            .bind(&rid)
            .bind(&node_s)
            .bind(expected)
            .execute(&mut *tx)
            .await
        } else {
            sqlx::query("UPDATE holtfs_nodes SET current_revision_id=? WHERE id=?")
                .bind(&rid)
                .bind(&node_s)
                .execute(&mut *tx)
                .await
        }
        .map_err(|e| map_db_err("write_revision set current", &e))?;
        if updated.rows_affected() != 1 {
            return Err(FsError::conflict(
                format!("node {node_s}"),
                "current revision changed during CAS write",
            ));
        }
        let ws_s = ws_of(&mut tx, &node_s).await?;
        log_op(
            &mut tx,
            &ws_s,
            Some(&node_s),
            rev.operation.as_str(),
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            cur.as_deref(),
            Some(&rid),
            serde_json::json!({ "request_fingerprint": fp }),
        )
        .await?;
        let row = sqlx::query(
            "SELECT r.*, m.integrity_status, m.content_ownership FROM holtfs_revisions r
             LEFT JOIN holtfs_revision_metadata m ON m.revision_id = r.id WHERE r.id=?",
        )
        .bind(&rid)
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
        let node_s = node.to_string();
        let new_parent_s = new_parent.map(|p| p.to_string());
        let fp = fingerprint(&[
            ("op", "move"),
            ("node", &node_s),
            ("new_parent", new_parent_s.as_deref().unwrap_or("")),
            ("new_name", new_name),
        ]);
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        let ws_s = ws_of(&mut tx, &node_s).await?;
        if let Some(replay) =
            idem_check(&mut tx, &ws_s, ctx.idempotency_key.as_deref(), &fp).await?
        {
            if let Some(node) = replay_node_snapshot(&replay)? {
                tx.commit().await?;
                return Ok(node);
            }
            let replay_node = replay.node_id.ok_or_else(|| {
                FsError::new(ErrorCode::Internal, "move replay is missing node_id")
            })?;
            let row = sqlx::query("SELECT * FROM holtfs_nodes WHERE id=?")
                .bind(replay_node)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| map_db_err("move_node replay readback", &e))?;
            let node = row_to_node(&row)?;
            tx.commit().await?;
            return Ok(node);
        }
        validate_sqlite_move_target(&mut tx, &ws_s, &node_s, new_parent_s.as_deref()).await?;
        let res = sqlx::query(
            "UPDATE holtfs_nodes SET parent_id=?, name=?, modified_at=? WHERE id=? AND deleted_at \
             IS NULL",
        )
        .bind(new_parent_s.as_deref())
        .bind(new_name)
        .bind(now_rfc3339())
        .bind(&node_s)
        .execute(&mut *tx)
        .await;
        match res {
            Ok(r) if r.rows_affected() == 1 => {}
            Ok(_) => return Err(FsError::not_found(format!("node {node_s}"))),
            Err(e) => return Err(map_db_err("move_node", &e)),
        }
        let row = sqlx::query("SELECT * FROM holtfs_nodes WHERE id=?")
            .bind(&node_s)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| map_db_err("move_node readback", &e))?;
        let node = row_to_node(&row)?;
        log_op(
            &mut tx,
            &ws_s,
            Some(&node_s),
            "move",
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            None,
            None,
            serde_json::json!({
                "new_name": new_name,
                "new_parent": new_parent_s,
                "request_fingerprint": fp,
                "result_node": &node,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(node)
    }

    async fn soft_delete(
        &self,
        node: Uuid,
        recursive: bool,
        ctx: OpCtx<'_>,
    ) -> Result<u64, FsError> {
        let node_s = node.to_string();
        let fp = fingerprint(&[
            ("op", "delete"),
            ("node", &node_s),
            ("recursive", if recursive { "true" } else { "false" }),
        ]);
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        let ws_s = ws_of(&mut tx, &node_s).await?;
        if let Some(replay) =
            idem_check(&mut tx, &ws_s, ctx.idempotency_key.as_deref(), &fp).await?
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
        let now = now_rfc3339();
        let affected = if recursive {
            let res = sqlx::query(
                "WITH RECURSIVE sub(id) AS (
                   SELECT id FROM holtfs_nodes WHERE id=? AND deleted_at IS NULL
                   UNION ALL
                   SELECT n.id FROM holtfs_nodes n JOIN sub s ON n.parent_id=s.id
                    WHERE n.deleted_at IS NULL
                 ) UPDATE holtfs_nodes SET deleted_at=? WHERE id IN (SELECT id FROM sub)",
            )
            .bind(&node_s)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_db_err("soft_delete recursive", &e))?;
            res.rows_affected()
        } else {
            let node_row =
                sqlx::query("SELECT kind FROM holtfs_nodes WHERE id=? AND deleted_at IS NULL")
                    .bind(&node_s)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|e| map_db_err("soft_delete read", &e))?;
            let Some(node_row) = node_row else {
                return Err(FsError::not_found(format!("node {node_s}")));
            };
            let kind: String = node_row
                .try_get("kind")
                .map_err(|e| map_db_err("soft_delete kind", &e))?;
            if kind == "directory" {
                let kids: i64 = sqlx::query(
                    "SELECT count(*) AS c FROM holtfs_nodes WHERE parent_id=? AND deleted_at IS \
                     NULL",
                )
                .bind(&node_s)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| map_db_err("soft_delete count", &e))?
                .try_get("c")
                .map_err(|e| map_db_err("soft_delete count read", &e))?;
                if kids > 0 {
                    return Err(FsError::new(
                        ErrorCode::NotEmpty,
                        format!("directory not empty: {node_s}"),
                    )
                    .with_hint("pass recursive=true to delete the subtree"));
                }
            }
            let res = sqlx::query(
                "UPDATE holtfs_nodes SET deleted_at=? WHERE id=? AND deleted_at IS NULL",
            )
            .bind(&now)
            .bind(&node_s)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_db_err("soft_delete", &e))?;
            res.rows_affected()
        };
        if affected == 0 {
            return Err(FsError::not_found(format!("live node {node_s}")));
        }
        log_op(
            &mut tx,
            &ws_s,
            Some(&node_s),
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
        )
        .await?;
        tx.commit().await?;
        Ok(affected)
    }

    async fn restore(&self, node: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        let node_s = node.to_string();
        let fp = fingerprint(&[("op", "restore"), ("node", &node_s)]);
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        let ws_s = ws_of(&mut tx, &node_s).await?;
        if idem_check(&mut tx, &ws_s, ctx.idempotency_key.as_deref(), &fp)
            .await?
            .is_some()
        {
            tx.commit().await?;
            return Ok(());
        }
        let res = sqlx::query(
            "WITH RECURSIVE sub(id, marker) AS (
               SELECT id, deleted_at FROM holtfs_nodes WHERE id=? AND deleted_at IS NOT NULL
               UNION ALL
               SELECT n.id, s.marker FROM holtfs_nodes n JOIN sub s ON n.parent_id=s.id
                WHERE n.deleted_at=s.marker
             ) UPDATE holtfs_nodes SET deleted_at=NULL
               WHERE id IN (SELECT id FROM sub)",
        )
        .bind(&node_s)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_db_err("restore", &e))?;
        if res.rows_affected() == 0 {
            return Err(FsError::not_found(format!("deleted node {node_s}")));
        }
        log_op(
            &mut tx,
            &ws_s,
            Some(&node_s),
            "restore",
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            None,
            None,
            serde_json::json!({
                "affected": res.rows_affected(),
                "request_fingerprint": fp,
            }),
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
        let workspace_id = ws;
        let ws = ws.to_string();
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        let (created_at, expires_at, request_fingerprint) =
            crate::staging::staging_window(workspace_id, ttl)?;
        if let Some(key) = ctx.idempotency_key.as_deref() {
            if let Some(row) = sqlx::query(
                "SELECT * FROM holtfs_staging_sessions
                 WHERE workspace_id=? AND idempotency_key=?",
            )
            .bind(&ws)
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
        let id = Uuid::now_v7().to_string();
        let created_at = created_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        sqlx::query(
            "INSERT INTO holtfs_staging_sessions
             (id,workspace_id,status,actor,idempotency_key,request_fingerprint,expires_at,
              created_at) VALUES (?,?,?,?,?,?,?,?)",
        )
        .bind(&id)
        .bind(&ws)
        .bind(StagingStatus::Open.as_str())
        .bind(ctx.actor.as_str())
        .bind(ctx.idempotency_key.as_deref())
        .bind(&request_fingerprint)
        .bind(expires_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
        .bind(&created_at)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_err("begin staging", &error))?;
        let row = sqlx::query("SELECT * FROM holtfs_staging_sessions WHERE id=?")
            .bind(&id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_db_err("read new staging session", &error))?;
        let session = row_to_staging_session(&row)?;
        tx.commit().await?;
        Ok(session)
    }

    async fn get_staging(
        &self,
        session: Uuid,
        ctx: DbReadCtx<'_>,
    ) -> Result<StagingSessionInfo, FsError> {
        let mut conn = SqliteReadConnection::acquire(&self.pool, ctx.tx).await?;
        let row = sqlx::query("SELECT * FROM holtfs_staging_sessions WHERE id=?")
            .bind(session.to_string())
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
        let session_id = session.to_string();
        let op_id_text = op_id.to_string();
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        let session_row = sqlx::query("SELECT * FROM holtfs_staging_sessions WHERE id=?")
            .bind(&session_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock staging session for append", &error))?
            .ok_or_else(|| FsError::not_found(format!("staging session {session}")))?;
        let session_info = row_to_staging_session(&session_row)?;

        if let Some(row) = sqlx::query("SELECT * FROM holtfs_staged_ops WHERE op_id=?")
            .bind(&op_id_text)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("replay staged operation", &error))?
        {
            let record = row_to_staged_op(&row)?;
            if record.session_id != session || record.request_fingerprint != fingerprint {
                return Err(FsError::idempotency_conflict(op_id_text));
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
        let ordinal: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(ordinal), -1) + 1 FROM holtfs_staged_ops WHERE session_id=?",
        )
        .bind(&session_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_err("allocate staged ordinal", &error))?;
        let created_at = now_rfc3339();
        let payload = serde_json::to_string(&operation).map_err(|error| {
            FsError::new(
                ErrorCode::Internal,
                format!("serialize staged operation: {error}"),
            )
        })?;
        sqlx::query(
            "INSERT INTO holtfs_staged_ops
             (op_id,session_id,ordinal,op,payload,content_key,request_fingerprint,created_at)
             VALUES (?,?,?,?,?,?,?,?)",
        )
        .bind(&op_id_text)
        .bind(&session_id)
        .bind(ordinal)
        .bind(operation.kind().as_str())
        .bind(payload)
        .bind(operation.content_key())
        .bind(&fingerprint)
        .bind(created_at)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_err("append staged operation", &error))?;
        let row = sqlx::query("SELECT * FROM holtfs_staged_ops WHERE op_id=?")
            .bind(&op_id_text)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_db_err("read appended staged operation", &error))?;
        let record = row_to_staged_op(&row)?;
        tx.commit().await?;
        Ok(record)
    }

    async fn commit_staged(&self, session: Uuid, ctx: OpCtx<'_>) -> Result<StagedCommit, FsError> {
        let max_nodes_per_workspace = ctx.max_nodes_per_workspace();
        let actor = ctx.actor;
        let session_id = session.to_string();
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        let session_row = sqlx::query("SELECT * FROM holtfs_staging_sessions WHERE id=?")
            .bind(&session_id)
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
        let rows = sqlx::query(
            "SELECT * FROM holtfs_staged_ops WHERE session_id=? ORDER BY ordinal, op_id",
        )
        .bind(&session_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|error| map_db_err("read staged operations for commit", &error))?;
        let mut results = Vec::with_capacity(rows.len());
        for row in &rows {
            let record = row_to_staged_op(row)?;
            let connection: &mut SqliteConnection = &mut tx;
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
            &session_info.workspace_id.to_string(),
            None,
            OpKind::Commit.as_str(),
            actor.as_str(),
            None,
            None,
            None,
            serde_json::json!({ "session_id": session, "result": &result }),
        )
        .await?;
        let result_json = serde_json::to_string(&result).map_err(|error| {
            FsError::new(
                ErrorCode::Internal,
                format!("serialize staged commit result: {error}"),
            )
        })?;
        sqlx::query(
            "UPDATE holtfs_staging_sessions
             SET status='committed', result=?, finalized_at=? WHERE id=? AND status='open'",
        )
        .bind(result_json)
        .bind(committed_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
        .bind(&session_id)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_err("commit staging session", &error))?;
        tx.commit().await?;
        Ok(result)
    }

    async fn abort_staged(&self, session: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        let session_id = session.to_string();
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query("SELECT * FROM holtfs_staging_sessions WHERE id=?")
            .bind(&session_id)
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
                sqlx::query(
                    "UPDATE holtfs_staging_sessions
                     SET status='aborted', finalized_at=? WHERE id=? AND status='open'",
                )
                .bind(now_rfc3339())
                .bind(&session_id)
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
        let session_id = session.to_string();
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query("SELECT * FROM holtfs_staging_sessions WHERE id=?")
            .bind(&session_id)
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
                sqlx::query(
                    "UPDATE holtfs_staging_sessions
                     SET status='aborted', finalized_at=? WHERE id=? AND status='open'",
                )
                .bind(now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
                .bind(&session_id)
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
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        if let Some(key) = ctx.idempotency_key.as_deref() {
            if let Some(row) = sqlx::query(
                "SELECT * FROM holtfs_upload_requests
                 WHERE workspace_id=? AND idempotency_key=?",
            )
            .bind(upload.workspace_id.to_string())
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
        if let Some(row) = sqlx::query("SELECT * FROM holtfs_upload_requests WHERE id=?")
            .bind(upload.id.to_string())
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
        let created_at = now_rfc3339();
        sqlx::query(
            "INSERT INTO holtfs_upload_requests
             (id,workspace_id,path,staging_key,expected_hash,expected_size,mime_type,
              base_revision_id,status,actor,idempotency_key,request_fingerprint,expires_at,
              created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(upload.id.to_string())
        .bind(upload.workspace_id.to_string())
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
        .bind(upload.base_revision_id.map(|id| id.to_string()))
        .bind(UploadStatus::Pending.as_str())
        .bind(ctx.actor.as_str())
        .bind(ctx.idempotency_key.as_deref())
        .bind(&fingerprint)
        .bind(
            upload
                .expires_at
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
        )
        .bind(created_at)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_err("create upload request", &error))?;
        let row = sqlx::query("SELECT * FROM holtfs_upload_requests WHERE id=?")
            .bind(upload.id.to_string())
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_db_err("read new upload request", &error))?;
        let request = row_to_upload_request(&row)?;
        tx.commit().await?;
        Ok(request)
    }

    async fn get_upload(&self, upload: Uuid, ctx: DbReadCtx<'_>) -> Result<UploadRequest, FsError> {
        let mut conn = SqliteReadConnection::acquire(&self.pool, ctx.tx).await?;
        let row = sqlx::query("SELECT * FROM holtfs_upload_requests WHERE id=?")
            .bind(upload.to_string())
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
        let upload_id = upload.to_string();
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query("SELECT * FROM holtfs_upload_requests WHERE id=?")
            .bind(&upload_id)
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
        let connection: &mut SqliteConnection = &mut tx;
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
        let result_json = serde_json::to_string(&result).map_err(|error| {
            FsError::new(
                ErrorCode::Internal,
                format!("serialize upload commit result: {error}"),
            )
        })?;
        sqlx::query(
            "UPDATE holtfs_upload_requests
             SET status='committed', result=?, finalized_at=? WHERE id=? AND status='pending'",
        )
        .bind(result_json)
        .bind(committed_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
        .bind(&upload_id)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_err("commit upload request", &error))?;
        tx.commit().await?;
        Ok(result)
    }

    async fn abort_upload(&self, upload: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        let upload_id = upload.to_string();
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query("SELECT * FROM holtfs_upload_requests WHERE id=?")
            .bind(&upload_id)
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
                sqlx::query(
                    "UPDATE holtfs_upload_requests
                     SET status='aborted', finalized_at=? WHERE id=? AND status='pending'",
                )
                .bind(now_rfc3339())
                .bind(&upload_id)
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
        let upload_id = upload.to_string();
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query("SELECT * FROM holtfs_upload_requests WHERE id=?")
            .bind(&upload_id)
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
                sqlx::query(
                    "UPDATE holtfs_upload_requests
                     SET status='aborted', finalized_at=? WHERE id=? AND status='pending'",
                )
                .bind(now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
                .bind(&upload_id)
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
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        if let Some(row) = sqlx::query("SELECT * FROM holtfs_object_leases WHERE id=?")
            .bind(lease.id.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("replay object lease", &error))?
        {
            let workspace_id = parse_uuid(
                &row.try_get::<String, _>("workspace_id")
                    .map_err(|error| map_db_err("read lease workspace", &error))?,
            )?;
            let content_key: String = row
                .try_get("content_key")
                .map_err(|error| map_db_err("read lease key", &error))?;
            let expires_at = parse_ts(
                &row.try_get::<String, _>("expires_at")
                    .map_err(|error| map_db_err("read lease expiry", &error))?,
            )?;
            let created_at = parse_ts(
                &row.try_get::<String, _>("created_at")
                    .map_err(|error| map_db_err("read lease creation", &error))?,
            )?;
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
        sqlx::query(
            "INSERT INTO holtfs_object_leases
             (id,workspace_id,content_key,expires_at,created_at) VALUES (?,?,?,?,?)",
        )
        .bind(lease.id.to_string())
        .bind(lease.workspace_id.to_string())
        .bind(&lease.content_key)
        .bind(
            lease
                .expires_at
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
        )
        .bind(
            lease
                .created_at
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
        )
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_err("acquire object lease", &error))?;
        tx.commit().await
    }

    async fn release_object_lease(&self, lease: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        let mut tx = SqliteWriteConnection::begin(&self.pool, ctx.tx).await?;
        sqlx::query("DELETE FROM holtfs_object_leases WHERE id=?")
            .bind(lease.to_string())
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
        let mut conn = SqliteReadConnection::acquire(&self.pool, ctx.tx).await?;
        let mut query = QueryBuilder::<Sqlite>::new("WITH candidates(key) AS (");
        query.push_values(keys, |mut row, key| {
            row.push_bind(key);
        });
        query.push(
            ") SELECT DISTINCT key FROM candidates c WHERE
             EXISTS (SELECT 1 FROM holtfs_revisions r
                     WHERE r.status='committed' AND r.content_key=c.key)
             OR EXISTS (SELECT 1 FROM holtfs_staged_ops o
                        JOIN holtfs_staging_sessions s ON s.id=o.session_id
                        WHERE s.status='open' AND s.expires_at > ",
        );
        query.push_bind(now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true));
        query.push(
            " AND o.content_key=c.key)
             OR EXISTS (SELECT 1 FROM holtfs_upload_requests u
                        WHERE u.status='pending' AND u.expires_at > ",
        );
        query.push_bind(now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true));
        query.push(
            " AND u.staging_key=c.key)
             OR EXISTS (SELECT 1 FROM holtfs_object_leases l
                        WHERE l.content_key=c.key AND l.expires_at > ",
        );
        query.push_bind(now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true));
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
        let mut conn = SqliteReadConnection::acquire(&self.pool, ctx.tx).await?;
        validate_name_glob(glob)?;
        let sqlite_glob = glob_to_sqlite_glob(glob);
        let sql_limit = i64::try_from(limit.get()).map_err(|_| {
            FsError::new(
                ErrorCode::InvalidInput,
                "find limit exceeds the database LIMIT range",
            )
            .with_constraint("max_find_results")
        })?;
        let rows = match under {
            None => sqlx::query(
                "SELECT * FROM holtfs_nodes WHERE workspace_id=? AND deleted_at IS NULL AND name \
                 GLOB ? ORDER BY name,id LIMIT ?",
            )
            .bind(ws.to_string())
            .bind(&sqlite_glob)
            .bind(sql_limit)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| map_db_err("find root", &e))?,
            Some(u) => sqlx::query(
                "WITH RECURSIVE sub(id) AS (
                   SELECT id FROM holtfs_nodes WHERE id=? AND workspace_id=?
                   UNION ALL
                   SELECT n.id FROM holtfs_nodes n JOIN sub s ON n.parent_id=s.id
                 )
                 SELECT * FROM holtfs_nodes WHERE workspace_id=? AND deleted_at IS NULL
                   AND name GLOB ? AND id IN (SELECT id FROM sub) ORDER BY name,id LIMIT ?",
            )
            .bind(u.to_string())
            .bind(ws.to_string())
            .bind(ws.to_string())
            .bind(&sqlite_glob)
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
        let mut conn = SqliteReadConnection::acquire(&self.pool, ctx.tx).await?;
        let match_condition = if ignore_case {
            "instr(LOWER(r.content_text), LOWER(?)) > 0"
        } else {
            "instr(r.content_text, ?) > 0"
        };
        let mut sql = format!(
            "SELECT r.content_text, n.* FROM holtfs_revisions r
             JOIN holtfs_nodes n ON n.current_revision_id = r.id
             WHERE n.workspace_id=? AND n.deleted_at IS NULL AND r.status='committed'
               AND r.storage='inline' AND r.content_text IS NOT NULL AND {match_condition}"
        );
        let mut bind_under: Option<String> = None;
        if let Some(u) = under {
            sql.push_str(
                " AND n.id IN (WITH RECURSIVE sub(id) AS (SELECT id FROM holtfs_nodes WHERE id=? \
                 UNION ALL SELECT n.id FROM holtfs_nodes n JOIN sub s ON n.parent_id=s.id) SELECT \
                 id FROM sub)",
            );
            bind_under = Some(u.to_string());
        }
        sql.push_str(" ORDER BY n.id LIMIT ?");
        let sql_limit = i64::try_from(limit.get()).map_err(|_| {
            FsError::new(
                ErrorCode::InvalidInput,
                "grep limit exceeds the database LIMIT range",
            )
            .with_constraint("max_grep_results")
        })?;
        let mut q = sqlx::query(&sql).bind(ws.to_string()).bind(pattern);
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
                    // 行号从 1 起；单文件行数远超 u32 的场景不在配额内（max_output_bytes
                    // 先行截断）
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
        let mut conn = SqliteReadConnection::acquire(&self.pool, ctx.tx).await?;
        let mut sql = String::from("SELECT * FROM holtfs_op_log WHERE workspace_id=?");
        let mut args: Vec<String> = vec![ws.to_string()];
        if let Some(nid) = filter.node_id {
            sql.push_str(" AND node_id=?");
            args.push(nid.to_string());
        }
        if let Some(op) = filter.op {
            sql.push_str(" AND op=?");
            args.push(op.as_str().to_string());
        }
        if let Some(actor) = &filter.actor {
            sql.push_str(" AND actor=?");
            args.push(actor.clone());
        }
        sql.push_str(" ORDER BY created_at DESC, log_id DESC");
        if let Some(limit) = filter.limit {
            sql.push_str(" LIMIT ?");
            args.push(limit.to_string());
        }
        let mut q = sqlx::query(&sql);
        for a in args {
            q = q.bind(a);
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

impl SqliteAdapter {
    /// 路径解析的实现（`include_deleted=true` 时不滤软删除——restore 用）。
    async fn resolve_path_impl(
        &self,
        conn: &mut SqliteConnection,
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
        let deleted_filter = if include_deleted {
            ""
        } else {
            "AND deleted_at IS NULL"
        };
        let deleted_order = if include_deleted {
            "ORDER BY deleted_at IS NOT NULL, modified_at DESC LIMIT 1"
        } else {
            ""
        };
        let mut parent: Option<String> = None;
        let mut node: Option<Node> = None;
        for seg in path.segments() {
            let row = match &parent {
                None => sqlx::query(&format!(
                    "SELECT * FROM holtfs_nodes WHERE workspace_id=? AND parent_id IS NULL AND \
                     name=? {deleted_filter} {deleted_order}"
                ))
                .bind(ws.to_string())
                .bind(seg)
                .fetch_optional(&mut *conn)
                .await
                .map_err(|e| map_db_err("resolve_path", &e))?,
                Some(p) => sqlx::query(&format!(
                    "SELECT * FROM holtfs_nodes WHERE workspace_id=? AND parent_id=? AND name=? \
                     {deleted_filter} {deleted_order}"
                ))
                .bind(ws.to_string())
                .bind(p)
                .bind(seg)
                .fetch_optional(&mut *conn)
                .await
                .map_err(|e| map_db_err("resolve_path", &e))?,
            };
            let Some(row) = row else {
                return Err(FsError::not_found(path.as_str()));
            };
            let n = row_to_node(&row)?;
            parent = Some(n.id.to_string());
            node = Some(n);
        }
        node.ok_or_else(|| FsError::not_found(path.as_str()))
    }

    /// 由节点沿父链向上构造其 workspace 绝对路径。
    async fn build_path(
        &self,
        conn: &mut SqliteConnection,
        node: &Node,
    ) -> Result<WorkspacePath, FsError> {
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
            let row = sqlx::query(
                "SELECT name, parent_id FROM holtfs_nodes WHERE id=? AND workspace_id=?",
            )
            .bind(pid.to_string())
            .bind(node.workspace_id.to_string())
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
                .try_get::<Option<String>, _>("parent_id")
                .map_err(|e| map_db_err("build_path parent", &e))?
                .map(|value| parse_uuid(&value))
                .transpose()?;
            segs.push(name);
        }
        segs.reverse();
        WorkspacePath::new(&format!("/{}", segs.join("/")))
    }
}

/// 从节点读其 workspace_id（写路径的 op log 需要 ws 维度）。
async fn ws_of(tx: &mut SqliteConnection, node_id: &str) -> Result<String, FsError> {
    let row = sqlx::query("SELECT workspace_id FROM holtfs_nodes WHERE id=?")
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| map_db_err("ws_of", &e))?;
    let Some(row) = row else {
        return Err(FsError::not_found(format!("node {node_id}")));
    };
    row.try_get("workspace_id")
        .map_err(|e| map_db_err("ws_of read", &e))
}

async fn validate_sqlite_parent(
    tx: &mut SqliteConnection,
    workspace_id: &str,
    parent_id: Option<&str>,
) -> Result<(), FsError> {
    let Some(parent_id) = parent_id else {
        return Ok(());
    };
    let row = sqlx::query(
        "SELECT workspace_id, kind FROM holtfs_nodes WHERE id=? AND deleted_at IS NULL",
    )
    .bind(parent_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| map_db_err("validate parent", &e))?;
    let Some(row) = row else {
        return Err(FsError::not_found(format!("parent node {parent_id}")));
    };
    let parent_workspace: String = row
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

async fn enforce_sqlite_node_limit(
    tx: &mut SqliteConnection,
    workspace_id: &str,
    limit: Option<std::num::NonZeroU64>,
) -> Result<(), FsError> {
    let Some(limit) = limit else {
        return Ok(());
    };
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM holtfs_nodes WHERE workspace_id=?")
        .bind(workspace_id)
        .fetch_one(&mut *tx)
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

async fn validate_sqlite_move_target(
    tx: &mut SqliteConnection,
    workspace_id: &str,
    node_id: &str,
    parent_id: Option<&str>,
) -> Result<(), FsError> {
    validate_sqlite_parent(tx, workspace_id, parent_id).await?;
    let Some(parent_id) = parent_id else {
        return Ok(());
    };
    let is_descendant: i64 = sqlx::query_scalar(
        "WITH RECURSIVE sub(id) AS (
             SELECT id FROM holtfs_nodes WHERE id=?
             UNION ALL
             SELECT child.id FROM holtfs_nodes child JOIN sub ON child.parent_id=sub.id
         ) SELECT EXISTS(SELECT 1 FROM sub WHERE id=?)",
    )
    .bind(node_id)
    .bind(parent_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| map_db_err("validate move cycle", &e))?;
    if is_descendant != 0 {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "cannot move a directory into itself or its descendant",
        ));
    }
    Ok(())
}

/// basename glob → SQLite GLOB；转义 `[`，避免意外开启字符类语义。
fn glob_to_sqlite_glob(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len() * 2);
    for c in glob.chars() {
        match c {
            '[' => out.push_str("[[]"),
            _ => out.push(c),
        }
    }
    out
}
