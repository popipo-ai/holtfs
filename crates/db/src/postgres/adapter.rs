//! PostgreSQL adapter surface and DbAdapter implementation.

use std::{collections::HashSet, fmt::Write as _};

use async_trait::async_trait;
use holtfs_core::{
    ContentWriteResult, CurrentContent, CurrentOnlyWriteReceipt, DbAdapter, DbLayout, DbReadCtx,
    Dialect, ErrorCode, FsError, GrepHit, NewRevision, NewUpload, Node, NodeEntry, NodeKind,
    ObjectLease, OpCtx, OpEntry, OpFilter, OpKind, Revision, RevisionChain, RevisionContent,
    StagedCommit, StagedOp, StagedOpRecord, StagingSessionInfo, StagingStatus, StoredUploadResult,
    UploadCommit, UploadRequest, UploadStatus, WorkspacePath, validate_name_glob,
    validate_schema_name,
};
use sqlx::{
    Postgres, QueryBuilder, Row as _,
    postgres::{PgConnectOptions, PgPool, PgPoolOptions},
};
use uuid::Uuid;

use super::{
    conn::{PostgresReadConnection, PostgresWriteConnection},
    locks::{
        enforce_postgres_node_limit, lock_postgres_idempotency, lock_postgres_workspace_tree,
        pg_ws_of, validate_postgres_move_target, validate_postgres_parent,
    },
    plan::{ContentPlan, PgSqlPlan},
    row::{
        row_to_content_snapshot, row_to_node, row_to_opentry, row_to_revision, row_to_staged_op,
        row_to_staging_session, row_to_upload_request,
    },
};
use crate::{
    error::map_db_err,
    shared::{
        TerminalAction, ensure_upload_expiry_in_future, fingerprint, glob_to_like,
        replay_current_only_receipt, replay_node_snapshot, staging_abort_action,
        staging_expire_action, upload_abort_action, upload_expire_action, validate_create_node,
    },
};

/// PostgreSQL `DbAdapter`。
///
/// SQL 文本在 open 期由 `PgSqlPlan::compile` 一次性物化（managed 与 bound 共用一条
/// 投影代码路径）；热路径只取预编译字符串 + bind。layout 只经构造器进入，
/// 不进 `DbAdapter` trait 方法（红线 8 object safety 不变量）。
#[derive(Debug)]
pub struct PostgresAdapter {
    pool: PgPool,
    sql: PgSqlPlan,
    /// 布局档位（upload 结果 envelope 的按档解码依据；schema/0005 §3.3）。
    revision_chain: RevisionChain,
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
        Self::connect_with_layout(url, schema, pool_size, &DbLayout::default()).await
    }

    /// Establish a connection pool with an explicit `DbLayout`（0014：managed/bound）。
    pub async fn connect_with_layout(
        url: &str,
        schema: &str,
        pool_size: std::num::NonZeroU32,
        layout: &DbLayout,
    ) -> Result<Self, FsError> {
        validate_schema_name(schema)?;
        let validated = layout.validate(Dialect::Postgres)?;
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
            sql: PgSqlPlan::compile(&validated, schema)?,
            revision_chain: validated.revision_chain(),
        })
    }

    /// 引用既有连接池（宿主复用）。
    pub fn from_pool(pool: PgPool, schema: &str) -> Result<Self, FsError> {
        Self::from_pool_with_layout(pool, schema, &DbLayout::default())
    }

    /// 引用既有连接池并指定 `DbLayout`。
    pub fn from_pool_with_layout(
        pool: PgPool,
        schema: &str,
        layout: &DbLayout,
    ) -> Result<Self, FsError> {
        validate_schema_name(schema)?;
        let validated = layout.validate(Dialect::Postgres)?;
        Ok(Self {
            pool,
            sql: PgSqlPlan::compile(&validated, schema)?,
            revision_chain: validated.revision_chain(),
        })
    }
}

#[derive(Debug)]
struct IdemReplay {
    node_id: Option<Uuid>,
    revision_id: Option<Uuid>,
    detail: serde_json::Value,
}

/// 幂等检查（PG 侧在事务内用 `&mut PgConnection`）。SQL 由 [`PgSqlPlan`] 预编译。
async fn idem_check(
    conn: &mut sqlx::postgres::PgConnection,
    ws: Uuid,
    key: Option<&str>,
    fp: &str,
    idem_check_sql: &str,
) -> Result<Option<IdemReplay>, FsError> {
    let Some(key) = key else { return Ok(None) };
    let row = sqlx::query(idem_check_sql)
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
    op_insert_sql: &str,
) -> Result<Uuid, FsError> {
    let log_id = Uuid::now_v7();
    sqlx::query(op_insert_sql)
        .bind(log_id)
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
    Ok(log_id)
}

// 与 SQLite 实现同构；差异仅在方言层（占位符/原生类型/锁/RETURNING）。
// impl 覆盖 P1 文件树语义与 P2 状态机；每个方法都显式展示自己的事务、锁、
// 幂等和 op-log 边界，拆成多个同 trait impl 不被 Rust 允许，故允许 too_many_lines。
#[allow(clippy::too_many_lines)]
#[async_trait]
impl DbAdapter for PostgresAdapter {
    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn revision_chain(&self) -> RevisionChain {
        self.revision_chain
    }

    async fn lookup_write_result(
        &self,
        ws: Uuid,
        key: &str,
        fingerprint: &str,
        ctx: DbReadCtx<'_>,
    ) -> Result<Option<Node>, FsError> {
        // profile 专用方法（0022 Phase 3 / D-impl-10）：full 档位直接拒绝。
        if self.revision_chain != RevisionChain::CurrentOnly {
            return Err(FsError::new(
                ErrorCode::Unsupported,
                "lookup_write_result is only available on current_only layouts",
            )
            .with_hint("this method serves the current_only idempotent replay pre-check"));
        }
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&self.sql.idem_check)
            .bind(ws)
            .bind(key)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| map_db_err("lookup_write_result", &e))?;
        let Some(row) = row else { return Ok(None) };
        let detail: serde_json::Value = row
            .try_get("detail")
            .map_err(|e| map_db_err("lookup_write_result detail", &e))?;
        let stored_fp = detail
            .get("request_fingerprint")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if stored_fp != fingerprint {
            return Err(FsError::idempotency_conflict(key));
        }
        // 同键同指纹：回执缺失/损坏是 internal（不降级为重新执行）。
        replay_current_only_receipt(&detail)?
            .ok_or_else(|| {
                FsError::new(
                    ErrorCode::Internal,
                    "committed current_only write is missing its result receipt",
                )
            })
            .map(Some)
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
        let row = sqlx::query(&self.sql.nodes_get)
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
        let sql = match parent {
            None => &self.sql.nodes_list_root,
            Some(_) => &self.sql.nodes_list_parent,
        };
        let mut q = sqlx::query(sql).bind(ws);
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

    async fn read_current(
        &self,
        node: Uuid,
        ctx: DbReadCtx<'_>,
    ) -> Result<CurrentContent, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        match self.sql.content() {
            ContentPlan::Full(full) => {
                let row = sqlx::query(&full.rev_read_current)
                    .bind(node)
                    .fetch_optional(&mut *conn)
                    .await
                    .map_err(|e| map_db_err("read_current", &e))?;
                let Some(row) = row else {
                    return Err(FsError::not_found(format!("current revision of {node}")));
                };
                row_to_revision(&row).map(CurrentContent::Versioned)
            }
            ContentPlan::CurrentOnly(current) => {
                let row = sqlx::query(&current.nodes_read_current)
                    .bind(node)
                    .fetch_optional(&mut *conn)
                    .await
                    .map_err(|e| map_db_err("read_current", &e))?;
                let Some(row) = row else {
                    return Err(FsError::not_found(format!("current content of {node}")));
                };
                row_to_content_snapshot(&row).map(CurrentContent::Unversioned)
            }
        }
    }

    async fn read_revision(&self, id: Uuid, ctx: DbReadCtx<'_>) -> Result<Revision, FsError> {
        // D-impl-1 兜底：current_only 无 revision 表，直接调用也返回 unsupported。
        let ContentPlan::Full(full) = self.sql.content() else {
            return Err(FsError::current_only_unsupported("read_revision"));
        };
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&full.rev_read)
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
        validate_create_node(kind, rev.as_ref())?;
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
        let max_nodes_per_workspace = ctx.max_nodes_per_workspace();
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        lock_postgres_workspace_tree(&mut tx, ws).await?;
        lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;

        if let Some(replay) = idem_check(
            &mut tx,
            ws,
            ctx.idempotency_key.as_deref(),
            &fp,
            self.sql.idem_check.as_str(),
        )
        .await?
        {
            // current_only 文件 create 的重放读首次回执快照（不读当前行、不重写）；
            // 回执缺失/损坏即 internal（schema/0005 §3.2）。目录与 full 维持
            // result_node 快照/读回路径。
            if self.revision_chain == RevisionChain::CurrentOnly {
                if let Some(node) = replay_current_only_receipt(&replay.detail)? {
                    tx.commit().await?;
                    return Ok(node);
                }
                let is_file = replay
                    .detail
                    .get("kind")
                    .and_then(serde_json::Value::as_str)
                    == Some(NodeKind::File.as_str());
                if is_file {
                    return Err(FsError::new(
                        ErrorCode::Internal,
                        "current_only file create replay is missing its result receipt",
                    ));
                }
            }
            if let Some(node) = replay_node_snapshot(&replay.detail)? {
                tx.commit().await?;
                return Ok(node);
            }
            let node_id = replay.node_id.ok_or_else(|| {
                FsError::new(ErrorCode::Internal, "create replay is missing node_id")
            })?;
            let row = sqlx::query(&self.sql.nodes_readback)
                .bind(node_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| map_db_err("create_node replay readback", &e))?;
            let node = row_to_node(&row)?;
            tx.commit().await?;
            return Ok(node);
        }
        validate_postgres_parent(&mut tx, &self.sql, ws, parent).await?;
        enforce_postgres_node_limit(&mut tx, &self.sql, ws, max_nodes_per_workspace).await?;

        let node_id = Uuid::new_v4();
        let mut to_rev: Option<Uuid> = None;
        match self.sql.content() {
            ContentPlan::Full(full) => {
                let res = sqlx::query(&full.nodes_insert)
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
                if let Some(r) = &rev {
                    let rid = Uuid::new_v4();
                    let (storage_s, ctext, ckey) = match &r.content {
                        RevisionContent::Inline { text } => ("inline", Some(text.clone()), None),
                        RevisionContent::External { content_key } => {
                            ("external", None, Some(content_key.clone()))
                        }
                    };
                    sqlx::query(&full.rev_insert)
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
                    sqlx::query(&full.meta_insert)
                        .bind(rid)
                        .bind(r.integrity_status.as_str())
                        .bind(r.content_ownership.as_str())
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| map_db_err("create_node revision metadata", &e))?;
                    sqlx::query(&full.nodes_set_current)
                        .bind(rid)
                        .bind(node_id)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| map_db_err("create_node set current", &e))?;
                    to_rev = Some(rid);
                }
            }
            ContentPlan::CurrentOnly(current) => {
                // D-impl-1 兜底：current_only 的写无 CAS base、无 undo（L1 门禁之外的防御）。
                if let Some(r) = &rev {
                    if r.base_revision_id.is_some() {
                        return Err(FsError::current_only_unsupported(
                            "create with base_revision_id",
                        ));
                    }
                    if r.operation != OpKind::Write {
                        return Err(FsError::current_only_unsupported("undo writes"));
                    }
                }
                let (ctext, ckey) = match rev.as_ref().map(|r| &r.content) {
                    Some(RevisionContent::Inline { text }) => (Some(text.clone()), None),
                    Some(RevisionContent::External { content_key }) => {
                        (None, Some(content_key.clone()))
                    }
                    None => (None, None),
                };
                // 单条 INSERT 写齐树字段与全部内容事实（schema/0005 §2）。
                let res = sqlx::query(&current.nodes_insert)
                    .bind(node_id)
                    .bind(ws)
                    .bind(parent)
                    .bind(name)
                    .bind(kind.as_str())
                    .bind(ctext)
                    .bind(ckey)
                    .bind(rev.as_ref().map(|r| r.content_hash.clone()))
                    .bind(rev.as_ref().map(|r| r.size_bytes))
                    .bind(rev.as_ref().map(|r| r.mime_type.clone()))
                    .bind(rev.as_ref().map(|_| ctx.actor.as_str()))
                    .bind(rev.as_ref().map(|r| r.integrity_status.as_str()))
                    .bind(rev.as_ref().map(|r| r.content_ownership.as_str()))
                    .execute(&mut *tx)
                    .await;
                if let Err(e) = res {
                    return Err(map_db_err("create_node insert", &e));
                }
            }
        }
        let row = sqlx::query(&self.sql.nodes_readback)
            .bind(node_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| map_db_err("create_node readback", &e))?;
        let node = row_to_node(&row)?;
        // current_only 文件创建：同事务写入首次回执（current_only_result，快照不含
        // 正文与对象 key）；from/to_revision_id 恒 NULL。目录与 full 维持 result_node。
        let detail = if self.revision_chain == RevisionChain::CurrentOnly && kind == NodeKind::File
        {
            serde_json::json!({
                "name": name,
                "kind": kind.as_str(),
                "request_fingerprint": fp,
                "current_only_result": {
                    "version": CurrentOnlyWriteReceipt::VERSION,
                    "node": &node,
                },
            })
        } else {
            serde_json::json!({
                "name": name,
                "kind": kind.as_str(),
                "request_fingerprint": fp,
                "result_node": &node,
            })
        };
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
            detail,
            self.sql.op_insert.as_str(),
        )
        .await?;
        tx.commit().await?;
        Ok(node)
    }

    async fn write_content(
        &self,
        node: Uuid,
        rev: NewRevision,
        ctx: OpCtx<'_>,
    ) -> Result<ContentWriteResult, FsError> {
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
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;

        let row = sqlx::query(&self.sql.nodes_cas_read)
            .bind(node)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| map_db_err("write_content read node", &e))?;
        let Some(row) = row else {
            return Err(FsError::not_found(format!("node {node}")));
        };
        let cur: Option<Uuid> = row
            .try_get("current_revision_id")
            .map_err(|e| map_db_err("write_content cur", &e))?;
        let ws: Uuid = row
            .try_get("workspace_id")
            .map_err(|e| map_db_err("write_content ws", &e))?;
        let kind: String = row
            .try_get("kind")
            .map_err(|e| map_db_err("write_content kind", &e))?;
        if kind != NodeKind::File.as_str() {
            return Err(FsError::new(
                ErrorCode::WrongKind,
                format!("node {node} is not a file"),
            ));
        }

        match self.sql.content() {
            ContentPlan::Full(full) => {
                // 幂等重放先于 CAS
                lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;
                if let Some(replay) = idem_check(
                    &mut tx,
                    ws,
                    ctx.idempotency_key.as_deref(),
                    &fp,
                    self.sql.idem_check.as_str(),
                )
                .await?
                {
                    let rid = replay.revision_id.ok_or_else(|| {
                        FsError::new(ErrorCode::Internal, "write replay is missing revision_id")
                    })?;
                    let row = sqlx::query(&full.rev_read)
                        .bind(rid)
                        .fetch_one(&mut *tx)
                        .await
                        .map_err(|e| map_db_err("write_content replay readback", &e))?;
                    let out = row_to_revision(&row)?;
                    tx.commit().await?;
                    return Ok(ContentWriteResult::Versioned(out));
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
                sqlx::query(&full.rev_insert)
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
                    .map_err(|e| map_db_err("write_content insert", &e))?;
                sqlx::query(&full.meta_insert)
                    .bind(rid)
                    .bind(rev.integrity_status.as_str())
                    .bind(rev.content_ownership.as_str())
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| map_db_err("write_content metadata", &e))?;
                let updated = if let Some(expected) = rev.base_revision_id {
                    sqlx::query(&full.nodes_set_current_cas)
                        .bind(rid)
                        .bind(node)
                        .bind(expected)
                        .execute(&mut *tx)
                        .await
                } else {
                    sqlx::query(&full.nodes_set_current)
                        .bind(rid)
                        .bind(node)
                        .execute(&mut *tx)
                        .await
                }
                .map_err(|e| map_db_err("write_content set current", &e))?;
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
                    self.sql.op_insert.as_str(),
                )
                .await?;
                let row = sqlx::query(&full.rev_read)
                    .bind(rid)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(|e| map_db_err("write_content readback", &e))?;
                let out = row_to_revision(&row)?;
                tx.commit().await?;
                Ok(ContentWriteResult::Versioned(out))
            }
            ContentPlan::CurrentOnly(current) => {
                // D-impl-1 兜底：current_only 无 CAS base、无 undo 写。
                if rev.base_revision_id.is_some() {
                    return Err(FsError::current_only_unsupported(
                        "write with base_revision_id",
                    ));
                }
                if rev.operation != OpKind::Write {
                    return Err(FsError::current_only_unsupported("undo writes"));
                }
                lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;
                if let Some(replay) = idem_check(
                    &mut tx,
                    ws,
                    ctx.idempotency_key.as_deref(),
                    &fp,
                    self.sql.idem_check.as_str(),
                )
                .await?
                {
                    // 同键同指纹：返回首次回执快照，不读当前行、不重写、不多记 op_log。
                    let node = replay_current_only_receipt(&replay.detail)?.ok_or_else(|| {
                        FsError::new(
                            ErrorCode::Internal,
                            "current_only write replay is missing its result receipt",
                        )
                    })?;
                    tx.commit().await?;
                    return Ok(ContentWriteResult::Unversioned(node));
                }

                let (ctext, ckey) = match &rev.content {
                    RevisionContent::Inline { text } => (Some(text.clone()), None),
                    RevisionContent::External { content_key } => (None, Some(content_key.clone())),
                };
                // 单条 UPDATE 替换完整内容事实并清除互斥列（schema/0005 §2）。
                let updated = sqlx::query(&current.nodes_overwrite)
                    .bind(ctext)
                    .bind(ckey)
                    .bind(&rev.content_hash)
                    .bind(rev.size_bytes)
                    .bind(&rev.mime_type)
                    .bind(ctx.actor.as_str())
                    .bind(rev.integrity_status.as_str())
                    .bind(rev.content_ownership.as_str())
                    .bind(node)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| map_db_err("write_content overwrite", &e))?;
                if updated.rows_affected() != 1 {
                    return Err(FsError::not_found(format!("node {node}")));
                }
                let row = sqlx::query(&self.sql.nodes_readback)
                    .bind(node)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(|e| map_db_err("write_content readback", &e))?;
                let out = row_to_node(&row)?;
                log_op(
                    &mut tx,
                    ws,
                    Some(node),
                    rev.operation.as_str(),
                    ctx.actor.as_str(),
                    ctx.idempotency_key.as_deref(),
                    None,
                    None,
                    serde_json::json!({
                        "request_fingerprint": fp,
                        "current_only_result": {
                            "version": CurrentOnlyWriteReceipt::VERSION,
                            "node": &out,
                        },
                    }),
                    self.sql.op_insert.as_str(),
                )
                .await?;
                tx.commit().await?;
                Ok(ContentWriteResult::Unversioned(out))
            }
        }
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
        let new_parent_s = new_parent.map(|parent| parent.to_string());
        let fp = fingerprint(&[
            ("op", "move"),
            ("node", &node_s),
            ("new_parent", new_parent_s.as_deref().unwrap_or("")),
            ("new_name", new_name),
        ]);
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let ws = pg_ws_of(&mut tx, &self.sql, node).await?;
        lock_postgres_workspace_tree(&mut tx, ws).await?;
        lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;
        if let Some(replay) = idem_check(
            &mut tx,
            ws,
            ctx.idempotency_key.as_deref(),
            &fp,
            self.sql.idem_check.as_str(),
        )
        .await?
        {
            if let Some(node) = replay_node_snapshot(&replay.detail)? {
                tx.commit().await?;
                return Ok(node);
            }
            let replay_node = replay.node_id.ok_or_else(|| {
                FsError::new(ErrorCode::Internal, "move replay is missing node_id")
            })?;
            let row = sqlx::query(&self.sql.nodes_readback)
                .bind(replay_node)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| map_db_err("move_node replay readback", &e))?;
            let node = row_to_node(&row)?;
            tx.commit().await?;
            return Ok(node);
        }
        validate_postgres_move_target(&mut tx, &self.sql, ws, node, new_parent).await?;
        // 0013 §3.1：move 的 detail 必须补记 from_parent/from_name（undo_to 的逆映射数据源）。
        // 树锁已串行化本 workspace 的结构变更，plain read 即可。
        let prior = sqlx::query(&self.sql.nodes_path_step)
            .bind(node)
            .bind(ws)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| map_db_err("move_node prior position", &e))?;
        let from_parent: Option<Uuid> = prior
            .try_get("parent_id")
            .map_err(|e| map_db_err("move_node prior parent", &e))?;
        let from_name: String = prior
            .try_get("name")
            .map_err(|e| map_db_err("move_node prior name", &e))?;
        let res = sqlx::query(&self.sql.nodes_move)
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
        let row = sqlx::query(&self.sql.nodes_readback)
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
                "from_parent": from_parent,
                "from_name": from_name,
                "new_name": new_name,
                "new_parent": new_parent,
                "request_fingerprint": fp,
                "result_node": &node_out,
            }),
            self.sql.op_insert.as_str(),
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
        let node_s = node.to_string();
        let fp = fingerprint(&[
            ("op", "delete"),
            ("node", &node_s),
            ("recursive", if recursive { "true" } else { "false" }),
        ]);
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let ws = pg_ws_of(&mut tx, &self.sql, node).await?;
        lock_postgres_workspace_tree(&mut tx, ws).await?;
        lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;
        if let Some(replay) = idem_check(
            &mut tx,
            ws,
            ctx.idempotency_key.as_deref(),
            &fp,
            self.sql.idem_check.as_str(),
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
            let res = sqlx::query(&self.sql.nodes_soft_delete_recursive)
                .bind(node)
                .execute(&mut *tx)
                .await
                .map_err(|e| map_db_err("soft_delete recursive", &e))?;
            res.rows_affected()
        } else {
            let node_row = sqlx::query(&self.sql.nodes_kind_ws)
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
                let kids: i64 = sqlx::query(&self.sql.nodes_count_children)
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
            let res = sqlx::query(&self.sql.nodes_soft_delete_one)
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
            self.sql.op_insert.as_str(),
        )
        .await?;
        tx.commit().await?;
        Ok(affected)
    }

    async fn restore(&self, node: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        let node_s = node.to_string();
        let fp = fingerprint(&[("op", "restore"), ("node", &node_s)]);
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let ws = pg_ws_of(&mut tx, &self.sql, node).await?;
        lock_postgres_workspace_tree(&mut tx, ws).await?;
        lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;
        if idem_check(
            &mut tx,
            ws,
            ctx.idempotency_key.as_deref(),
            &fp,
            self.sql.idem_check.as_str(),
        )
        .await?
        .is_some()
        {
            tx.commit().await?;
            return Ok(());
        }
        let row = sqlx::query(&self.sql.nodes_restore_subtree)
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
            self.sql.op_insert.as_str(),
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
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        lock_postgres_idempotency(&mut tx, ws, ctx.idempotency_key.as_deref()).await?;
        let (created_at, expires_at, request_fingerprint) =
            crate::staging::staging_window(ws, ttl)?;
        if let Some(key) = ctx.idempotency_key.as_deref() {
            if let Some(row) = sqlx::query(&self.sql.staging_idem_for_update)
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
        let row = sqlx::query(&self.sql.staging_insert)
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
        let row = sqlx::query(&self.sql.staging_get)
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
        // 双层校验的 adapter 层（schema/0005 §3.3）：current_only 的 staged write
        // 不携带显式 base。
        if self.revision_chain == RevisionChain::CurrentOnly
            && let StagedOp::Write { revision, .. } = &operation
            && revision.base_revision_id.is_some()
        {
            return Err(FsError::current_only_unsupported(
                "staged write with base_revision_id",
            ));
        }
        let fingerprint = operation.request_fingerprint();
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let session_row = sqlx::query(&self.sql.staging_get_for_update)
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

        if let Some(row) = sqlx::query(&self.sql.staged_op_get)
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
        let ordinal: i64 = sqlx::query_scalar(&self.sql.staged_op_next_ordinal)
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
        let row = sqlx::query(&self.sql.staged_op_insert)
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
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let session_row = sqlx::query(&self.sql.staging_get_for_update)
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
        let rows = sqlx::query(&self.sql.staged_ops_of_session)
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
            self.sql.op_insert.as_str(),
        )
        .await?;
        sqlx::query(&self.sql.staging_mark_committed)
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
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&self.sql.staging_get_for_update)
            .bind(session)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock staging session for abort", &error))?
            .ok_or_else(|| FsError::not_found(format!("staging session {session}")))?;
        let info = row_to_staging_session(&row)?;
        if staging_abort_action(info.status)? == TerminalAction::Apply {
            sqlx::query(&self.sql.staging_abort)
                .bind(session)
                .execute(&mut *tx)
                .await
                .map_err(|error| map_db_err("abort staging session", &error))?;
        }
        tx.commit().await
    }

    async fn expire_staging(
        &self,
        session: Uuid,
        now: chrono::DateTime<chrono::Utc>,
        ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&self.sql.staging_get_for_update)
            .bind(session)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock staging session for expiry", &error))?
            .ok_or_else(|| FsError::not_found(format!("staging session {session}")))?;
        let info = row_to_staging_session(&row)?;
        if staging_expire_action(info.status, info.expires_at, now)? == TerminalAction::Apply {
            sqlx::query(&self.sql.staging_expire)
                .bind(now)
                .bind(session)
                .execute(&mut *tx)
                .await
                .map_err(|error| map_db_err("expire staging session", &error))?;
        }
        tx.commit().await
    }

    async fn create_upload(
        &self,
        upload: NewUpload,
        ctx: OpCtx<'_>,
    ) -> Result<UploadRequest, FsError> {
        upload.validate()?;
        // 双层校验的 adapter 层（schema/0005 §3.3）：current_only 不接受显式 base。
        if self.revision_chain == RevisionChain::CurrentOnly && upload.base_revision_id.is_some() {
            return Err(FsError::current_only_unsupported(
                "upload with base_revision_id",
            ));
        }
        ensure_upload_expiry_in_future(upload.expires_at)?;
        let fingerprint = upload.request_fingerprint();
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        lock_postgres_idempotency(&mut tx, upload.workspace_id, ctx.idempotency_key.as_deref())
            .await?;
        if let Some(key) = ctx.idempotency_key.as_deref() {
            if let Some(row) = sqlx::query(&self.sql.upload_idem_for_update)
                .bind(upload.workspace_id)
                .bind(key)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|error| map_db_err("replay upload request", &error))?
            {
                let request = row_to_upload_request(&row, self.revision_chain)?;
                if request.request_fingerprint != fingerprint {
                    return Err(FsError::idempotency_conflict(key));
                }
                tx.commit().await?;
                return Ok(request);
            }
        }
        if let Some(row) = sqlx::query(&self.sql.upload_get_for_update)
            .bind(upload.id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("replay upload id", &error))?
        {
            let request = row_to_upload_request(&row, self.revision_chain)?;
            if request.request_fingerprint != fingerprint {
                return Err(FsError::idempotency_conflict(upload.id.to_string()));
            }
            tx.commit().await?;
            return Ok(request);
        }
        let row = sqlx::query(&self.sql.upload_insert)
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
        let request = row_to_upload_request(&row, self.revision_chain)?;
        tx.commit().await?;
        Ok(request)
    }

    async fn get_upload(&self, upload: Uuid, ctx: DbReadCtx<'_>) -> Result<UploadRequest, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&self.sql.upload_get)
            .bind(upload)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|error| map_db_err("get upload request", &error))?
            .ok_or_else(|| FsError::not_found(format!("upload request {upload}")))?;
        row_to_upload_request(&row, self.revision_chain)
    }

    async fn commit_upload(
        &self,
        upload: Uuid,
        revision: NewRevision,
        ctx: OpCtx<'_>,
    ) -> Result<StoredUploadResult, FsError> {
        let max_nodes_per_workspace = ctx.max_nodes_per_workspace();
        let actor = ctx.actor;
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&self.sql.upload_get_for_update)
            .bind(upload)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock upload request for commit", &error))?
            .ok_or_else(|| FsError::not_found(format!("upload request {upload}")))?;
        let request = row_to_upload_request(&row, self.revision_chain)?;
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
        // 双层校验的 adapter 层（schema/0005 §3.3）：current_only 的持久 payload
        // 不得携带显式 base（申请入口与 commit/finalize 两处都查）。
        if self.revision_chain == RevisionChain::CurrentOnly
            && (request.base_revision_id.is_some() || revision.base_revision_id.is_some())
        {
            return Err(FsError::current_only_unsupported(
                "upload finalize with base_revision_id",
            ));
        }
        lock_postgres_workspace_tree(&mut tx, request.workspace_id).await?;
        let connection: &mut sqlx::postgres::PgConnection = &mut tx;
        let policy = crate::staging::ApplyPolicy::new(&actor, max_nodes_per_workspace);
        let applied = crate::staging::apply_write(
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
        let result = match self.sql.content() {
            // full 档：真实 revision、无回执；持久 JSON 与既有 UploadCommit 形状逐字节
            // 一致（schema/0005 §3.3「full 编码不新增嵌套 commit 层」）。
            ContentPlan::Full(_) => {
                let revision_id = applied.revision_id.ok_or_else(|| {
                    FsError::new(
                        ErrorCode::Internal,
                        "committed upload on a full revision chain is missing its revision id",
                    )
                })?;
                StoredUploadResult::versioned(UploadCommit::new(
                    upload,
                    applied.node.id,
                    Some(revision_id),
                    committed_at,
                ))?
            }
            // current_only 档：revision 为 None，持久 envelope 同事务携带首次 Node
            // 快照回执（schema/0005 §3.3）；重放/竞争恢复不得回读当前行。
            ContentPlan::CurrentOnly(_) => StoredUploadResult::unversioned(
                UploadCommit::new(upload, applied.node.id, None, committed_at),
                CurrentOnlyWriteReceipt::new(applied.node),
            )?,
        };
        sqlx::query(&self.sql.upload_mark_committed)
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
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&self.sql.upload_get_for_update)
            .bind(upload)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock upload request for abort", &error))?
            .ok_or_else(|| FsError::not_found(format!("upload request {upload}")))?;
        let request = row_to_upload_request(&row, self.revision_chain)?;
        if upload_abort_action(request.status)? == TerminalAction::Apply {
            sqlx::query(&self.sql.upload_abort)
                .bind(upload)
                .execute(&mut *tx)
                .await
                .map_err(|error| map_db_err("abort upload request", &error))?;
        }
        tx.commit().await
    }

    async fn expire_upload(
        &self,
        upload: Uuid,
        now: chrono::DateTime<chrono::Utc>,
        ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&self.sql.upload_get_for_update)
            .bind(upload)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock upload request for expiry", &error))?
            .ok_or_else(|| FsError::not_found(format!("upload request {upload}")))?;
        let request = row_to_upload_request(&row, self.revision_chain)?;
        if upload_expire_action(request.status, request.expires_at, now)? == TerminalAction::Apply {
            sqlx::query(&self.sql.upload_expire)
                .bind(now)
                .bind(upload)
                .execute(&mut *tx)
                .await
                .map_err(|error| map_db_err("expire upload request", &error))?;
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
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("object-lease:{}", lease.id))
            .execute(&mut *tx)
            .await
            .map_err(|error| map_db_err("lock object lease id", &error))?;
        if let Some(row) = sqlx::query(&self.sql.lease_get)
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
        sqlx::query(&self.sql.lease_insert)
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
        sqlx::query(&self.sql.lease_delete)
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
        // seg1 按档位：full 查 committed revisions；current_only 查全部持久 file 节点
        //（含 tombstone，schema/0005 §4）。
        match self.sql.content() {
            ContentPlan::Full(full) => query.push(&full.referenced_seg1),
            ContentPlan::CurrentOnly(current) => query.push(&current.referenced_seg1),
        };
        query.push_bind(now);
        query.push(&self.sql.referenced_seg2);
        query.push_bind(now);
        query.push(&self.sql.referenced_seg3);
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
        let sql_limit = i64::try_from(limit.get()).map_err(|_| {
            FsError::new(
                ErrorCode::InvalidInput,
                "find limit exceeds the database LIMIT range",
            )
            .with_constraint("max_find_results")
        })?;
        let rows = match under {
            None => sqlx::query(&self.sql.nodes_find_root)
                .bind(ws)
                .bind(&like)
                .bind(sql_limit)
                .fetch_all(&mut *conn)
                .await
                .map_err(|e| map_db_err("find root", &e))?,
            Some(u) => sqlx::query(&self.sql.nodes_find_under)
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
        // grep 语句按档位选择：full 走 revisions JOIN；current_only 直读 nodes 内容列
        //（schema/0005 §2）。两侧行解码共享 canonical label（content_text + 树列）。
        let sql = match (self.sql.content(), under, ignore_case) {
            (ContentPlan::Full(full), None, false) => &full.grep_root_literal,
            (ContentPlan::Full(full), None, true) => &full.grep_root_lower,
            (ContentPlan::Full(full), Some(_), false) => &full.grep_under_literal,
            (ContentPlan::Full(full), Some(_), true) => &full.grep_under_lower,
            (ContentPlan::CurrentOnly(current), None, false) => &current.grep_root_literal,
            (ContentPlan::CurrentOnly(current), None, true) => &current.grep_root_lower,
            (ContentPlan::CurrentOnly(current), Some(_), false) => &current.grep_under_literal,
            (ContentPlan::CurrentOnly(current), Some(_), true) => &current.grep_under_lower,
        };
        let bind_under: Option<Uuid> = under;
        let sql_limit = i64::try_from(limit.get()).map_err(|_| {
            FsError::new(
                ErrorCode::InvalidInput,
                "grep limit exceeds the database LIMIT range",
            )
            .with_constraint("max_grep_results")
        })?;
        let mut q = sqlx::query(sql).bind(ws).bind(pattern);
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

    async fn get_node_any(&self, ws: Uuid, id: Uuid, ctx: DbReadCtx<'_>) -> Result<Node, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let row = sqlx::query(&self.sql.nodes_get_any)
            .bind(ws)
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| map_db_err("get_node_any", &e))?;
        let Some(row) = row else {
            return Err(FsError::not_found(format!("node {id}")));
        };
        row_to_node(&row)
    }

    async fn begin_batch(&self) -> Result<Box<dyn std::any::Any + Send>, FsError> {
        let tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_db_err("begin batch", &e))?;
        Ok(Box::new(tx))
    }

    async fn commit_batch(&self, handle: Box<dyn std::any::Any + Send>) -> Result<(), FsError> {
        let tx = handle
            .downcast::<sqlx::Transaction<'static, sqlx::Postgres>>()
            .map_err(|_| FsError::dialect_mismatch(Dialect::Postgres, "unknown"))?;
        tx.commit()
            .await
            .map_err(|e| map_db_err("commit batch", &e))
    }

    async fn rollback_batch(&self, handle: Box<dyn std::any::Any + Send>) -> Result<(), FsError> {
        let tx = handle
            .downcast::<sqlx::Transaction<'static, sqlx::Postgres>>()
            .map_err(|_| FsError::dialect_mismatch(Dialect::Postgres, "unknown"))?;
        tx.rollback()
            .await
            .map_err(|e| map_db_err("rollback batch", &e))
    }

    async fn log_operation(
        &self,
        ws: Uuid,
        record: holtfs_core::OpLogWrite,
        ctx: OpCtx<'_>,
    ) -> Result<Uuid, FsError> {
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let log_id = log_op(
            &mut tx,
            ws,
            record.node,
            record.op.as_str(),
            &record.actor,
            record.idempotency_key.as_deref(),
            record.from_revision,
            record.to_revision,
            record.detail,
            self.sql.op_insert.as_str(),
        )
        .await?;
        tx.commit().await?;
        Ok(log_id)
    }

    async fn query_ops(
        &self,
        ws: Uuid,
        filter: OpFilter,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<OpEntry>, FsError> {
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let mut sql = self.sql.ops_query_prefix.clone();
        let mut n = 1;
        let mut args_node: Option<Uuid> = None;
        let mut args_op: Option<String> = None;
        let mut args_actor: Option<String> = None;
        let mut args_after: Option<Uuid> = None;
        let mut args_idem: Option<String> = None;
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
        if let Some(after) = filter.after {
            n += 1;
            let _ = write!(sql, " AND log_id>${n}");
            args_after = Some(after);
        }
        if let Some(key) = &filter.idempotency_key {
            n += 1;
            let _ = write!(sql, " AND idempotency_key=${n}");
            args_idem = Some(key.clone());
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
        if let Some(v) = args_after {
            q = q.bind(v);
        }
        if let Some(v) = args_idem {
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
        let mut parent: Option<Uuid> = None;
        let mut node: Option<Node> = None;
        for seg in path.segments() {
            let sql = match (&parent, include_deleted) {
                (None, false) => &self.sql.nodes_resolve_root_live,
                (Some(_), false) => &self.sql.nodes_resolve_child_live,
                (None, true) => &self.sql.nodes_resolve_root_any,
                (Some(_), true) => &self.sql.nodes_resolve_child_any,
            };
            let mut q = sqlx::query(sql).bind(ws);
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
            let row = sqlx::query(&self.sql.nodes_path_step)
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
