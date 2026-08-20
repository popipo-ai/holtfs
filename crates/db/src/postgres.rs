//! PostgreSQL 后端的 `DbAdapter` 实现。
//!
//! 约束（契约 §5 / AGENTS.md 规则 3、4）：
//! - 不含迁移逻辑——假设契约已满足（PG ≥ 15，`NULLS NOT DISTINCT`），永不执行 DDL；
//! - 全异步（sqlx `PgPool`，无 `block_on`）；
//! - 写方法单事务原子性：幂等指纹检查 → 数据变更 → op log 写入，同一事务；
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
    ContentOwnership, DbAdapter, DbReadCtx, Dialect, ErrorCode, FsError, GrepHit, IntegrityStatus,
    NewRevision, Node, NodeEntry, NodeKind, OpCtx, OpEntry, OpFilter, OpKind, Revision,
    RevisionContent, RevisionStatus, Storage, WorkspacePath, validate_name_glob,
    validate_schema_name,
};
use sqlx::{
    Connection as _, Row as _,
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
        validate_schema_name(schema)?;
        let opts: PgConnectOptions = url
            .parse()
            .map_err(|e| FsError::new(ErrorCode::InvalidInput, format!("invalid pg url: {e}")))?;
        let pool = PgPoolOptions::new()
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
    schema: &str,
) -> Result<Option<IdemReplay>, FsError> {
    let Some(key) = key else { return Ok(None) };
    let row = sqlx::query(&format!(
        "SELECT node_id, to_revision_id, detail FROM {schema}.op_log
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
    schema: &str,
) -> Result<(), FsError> {
    sqlx::query(&format!(
        "INSERT INTO {schema}.op_log \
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

// 与 SQLite 实现同构；差异仅在方言层（占位符/原生类型/position()/RETURNING）。
// 行数超过 100 是 15 个 trait 方法各自带完整事务/幂等/op log 所致。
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
        let fp = fingerprint(&[
            ("op", "create"),
            ("ws", &ws.to_string()),
            ("parent", &parent.map(|p| p.to_string()).unwrap_or_default()),
            ("name", name),
            ("kind", kind.as_str()),
            ("revision", &revision_fp),
        ]);
        let nodes = self.t("nodes");
        let revisions = self.t("revisions");
        let metadata = self.t("revision_metadata");
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        lock_postgres_workspace_tree(&mut tx, ws).await?;
        lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;

        if let Some(replay) = idem_check(
            &mut tx,
            ws,
            ctx.idempotency_key.as_deref(),
            &fp,
            &self.schema,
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
            &self.schema,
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
        let fp = fingerprint(&[
            ("op", rev.operation.as_str()),
            ("node", &node.to_string()),
            ("revision", &revision_fp),
        ]);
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
            &self.schema,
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
            &self.schema,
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
            &self.schema,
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
            &self.schema,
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
            &self.schema,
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
            &self.schema,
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
            &self.schema,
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
            &self.schema,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn find(
        &self,
        ws: Uuid,
        under: Option<Uuid>,
        glob: &str,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<NodeEntry>, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        validate_name_glob(glob)?;
        let like = glob_to_like(glob);
        let nodes = self.t("nodes");
        let rows = match under {
            None => sqlx::query(&format!(
                "SELECT * FROM {nodes} WHERE workspace_id=$1 AND deleted_at IS NULL AND name LIKE \
                 $2 ESCAPE '\\'"
            ))
            .bind(ws)
            .bind(&like)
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
                   AND name LIKE $4 ESCAPE '\\' AND id IN (SELECT id FROM sub)"
            ))
            .bind(u)
            .bind(ws)
            .bind(ws)
            .bind(&like)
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
        let mut q = sqlx::query(&sql).bind(ws).bind(pattern);
        if let Some(u) = bind_under {
            q = q.bind(u);
        }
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
            for (i, line) in text.lines().enumerate() {
                let hit = if ignore_case {
                    line.to_lowercase().contains(&pattern.to_lowercase())
                } else {
                    line.contains(pattern)
                };
                if hit {
                    #[allow(clippy::cast_possible_truncation)]
                    // 行号从 1 起；行数上限由配额（max_output_bytes）先行截断
                    out.push(GrepHit::new(node.clone(), (i + 1) as u64, line.to_string()));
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
