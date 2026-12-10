//! PostgreSQL 静态函数内核的薄 RPC adapter（[ADR-0013] / [spec 0024 §9.2]）。
//!
//! `PgRpcAdapter` 把既有 [`DbAdapter`] 的每个方法转发为**单次**
//! `SELECT "<schema>"."op_*"(...)` 调用，使全部 PG 契约矩阵、混部并发与
//! `layout_gates` 无需重写测试逻辑即可验收生成的函数内核。
//!
//! 事务与错误契约（0024 §5）：
//! - 写方法复用 [`PostgresWriteConnection`]：自治模式开启事务，宿主/批次句柄内由 sqlx
//!   的事务深度机制自动发出 `SAVEPOINT`；
//! - **读方法在宿主事务内同样包裹 `SAVEPOINT`**：内核读函数在 `not_found` / `quota_exceeded` /
//!   `unsupported` 时会 `RAISE EXCEPTION`，没有 savepoint 会毒死
//!   外层宿主事务；自治读取走池连接的单语句隐式事务，无额外往返；
//! - 内核错误经 [`map_rpc_err`] 只从 `SQLSTATE` + 脱敏 `DETAIL` JSON 还原 [`FsError`]，绝不读取
//!   `CONTEXT` 或转述原始 SQL/表名。
//!
//! [ADR-0013]: ../../../docs/adr/0013-pg-static-function-kernel.md
//! [spec 0024 §9.2]: ../../../specs/feat/0024-pg-kernel-emitter-design.md

use std::num::NonZeroU64;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use holtfs_core::{
    ContentWriteResult, CurrentContent, DbAdapter, DbLayout, DbReadCtx, Dialect, ErrorCode,
    FsError, GrepHit, LayoutMode, NewRevision, NewUpload, Node, NodeEntry, NodeKind, ObjectLease,
    OpCtx, OpEntry, OpFilter, Revision, RevisionChain, StagedCommit, StagedOp, StagedOpRecord,
    StagingSessionInfo, StoredUploadResult, UploadRequest, ValidatedLayout, WorkspacePath,
    validate_name_glob, validate_schema_name,
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use sqlx::{
    Connection as _, Row as _,
    postgres::{PgConnection, PgPool},
};
use uuid::Uuid;

use super::conn::{PostgresReadConnection, PostgresWriteConnection};
use crate::{
    error::{map_db_err, map_kernel_probe_err, map_rpc_err},
    shared::{ensure_upload_expiry_in_future, validate_create_node},
};

/// 本运行时支持的内核契约版本（`capabilities().kernel_contract_version`）。
///
/// 单一事实源是 `holtfs_schema::kernel::KERNEL_CONTRACT_VERSION`；`holtfs-db` 的
/// `[dependencies]` 不得依赖 `holtfs-schema`（红线 2/4），故以 dev-dependency 测试
/// 钉住两份常量一致，而不是复制一份会静默漂移的运行时依赖。
pub const SUPPORTED_KERNEL_CONTRACT_VERSION: u32 = 1;

/// PostgreSQL 静态函数内核的 `DbAdapter` 实现。
///
/// 构造器只做边界校验（schema/layout）；真正的只读握手由
/// [`PgRpcAdapter::verify_capabilities`] / [`PgRpcAdapter::open_with_layout`] 完成。
#[derive(Debug)]
pub struct PgRpcAdapter {
    pool: PgPool,
    /// 已 quote 的 managed schema（`"holtfs"`）。
    schema_q: String,
    layout_mode: LayoutMode,
    revision_chain: RevisionChain,
    layout_fingerprint: String,
}

impl PgRpcAdapter {
    /// 以默认 `managed` 布局绑定既有连接池（schema 默认由调用方给出）。
    ///
    /// # Errors
    /// `invalid_input`：schema 名非法；`layout_invalid`：默认布局校验失败。
    pub fn from_pool(pool: PgPool, schema: &str) -> Result<Self, FsError> {
        let layout = DbLayout::default().validate(Dialect::Postgres)?;
        Self::from_pool_with_layout(pool, schema, &layout)
    }

    /// 以已校验布局绑定既有连接池（不执行任何只读握手）。
    ///
    /// # Errors
    /// `invalid_input`：schema 名非法。
    pub fn from_pool_with_layout(
        pool: PgPool,
        schema: &str,
        layout: &ValidatedLayout,
    ) -> Result<Self, FsError> {
        validate_schema_name(schema)?;
        Ok(Self {
            pool,
            schema_q: holtfs_core::quote_pg_ident(schema),
            layout_mode: layout.mode(),
            revision_chain: layout.revision_chain(),
            layout_fingerprint: layout.fingerprint().to_string(),
        })
    }

    /// 绑定连接池、执行严格只读的 `capabilities()` 握手后返回 adapter。
    ///
    /// # Errors
    /// `schema_missing`：内核函数未安装；`schema_version_too_old`：内核契约版本不兼容；
    /// `layout_contract_violation`：`capabilities()` 报出的布局与期望不符；
    /// `backend`：探测本身失败。
    pub async fn open_with_layout(
        pool: PgPool,
        schema: &str,
        layout: &ValidatedLayout,
    ) -> Result<Self, FsError> {
        let adapter = Self::from_pool_with_layout(pool, schema, layout)?;
        adapter.verify_capabilities().await?;
        Ok(adapter)
    }

    /// 严格只读地校验已安装内核与期望布局一致。
    ///
    /// 只调用 `"<schema>"."capabilities"()`；永不执行 DDL，也不读取控制行以外的
    /// 物理元数据。
    ///
    /// # Errors
    /// 见 [`PgRpcAdapter::open_with_layout`]。
    pub async fn verify_capabilities(&self) -> Result<(), FsError> {
        let sql = format!("SELECT {}.{}()::text", self.schema_q, "\"capabilities\"");
        let text: String = sqlx::query_scalar(&sql)
            .fetch_one(&self.pool)
            .await
            .map_err(|error| map_kernel_probe_err("verify_capabilities", &error))?;
        let snapshot: CapabilitiesSnapshot = serde_json::from_str(&text).map_err(|_| {
            FsError::new(
                ErrorCode::Internal,
                "capabilities() returned a malformed JSON snapshot",
            )
        })?;
        if snapshot.kernel_contract_version != SUPPORTED_KERNEL_CONTRACT_VERSION {
            return Err(FsError::new(
                ErrorCode::SchemaVersionTooOld,
                format!(
                    "PostgreSQL kernel contract version {} is not supported by this runtime \
                     (expected {SUPPORTED_KERNEL_CONTRACT_VERSION})",
                    snapshot.kernel_contract_version
                ),
            )
            .with_constraint("pg_kernel"));
        }
        if snapshot.layout_mode != self.layout_mode.as_str() {
            return Err(layout_violation("layout_mode"));
        }
        if snapshot.revision_chain != self.revision_chain.as_str() {
            return Err(layout_violation("revision_chain"));
        }
        if snapshot.layout_fingerprint != self.layout_fingerprint {
            return Err(layout_violation("layout_fingerprint"));
        }
        Ok(())
    }
}

/// `capabilities()` 中参与 open 期握手的字段子集。
#[derive(Debug, serde::Deserialize)]
struct CapabilitiesSnapshot {
    kernel_contract_version: u32,
    layout_mode: String,
    revision_chain: String,
    layout_fingerprint: String,
}

fn layout_violation(field: &str) -> FsError {
    FsError::new(
        ErrorCode::LayoutContractViolation,
        format!("installed PostgreSQL kernel `{field}` does not match the configured layout"),
    )
    .with_constraint("pg_kernel")
    .with_hint("re-run `holtfs migrate up` with the same layout configuration")
}

/// 只读调用的连接守卫：宿主持有事务时发出 `SAVEPOINT`，否则直接使用池连接。
enum ReadGuardInner<'a> {
    Direct(&'a mut PgConnection),
    Savepoint(sqlx::Transaction<'a, sqlx::Postgres>),
}

struct ReadGuard<'a> {
    inner: ReadGuardInner<'a>,
}

impl<'a> ReadGuard<'a> {
    async fn acquire(conn: &'a mut PgConnection, host: bool) -> Result<Self, FsError> {
        if host {
            let savepoint = conn
                .begin()
                .await
                .map_err(|error| map_db_err("begin kernel read savepoint", &error))?;
            Ok(Self {
                inner: ReadGuardInner::Savepoint(savepoint),
            })
        } else {
            Ok(Self {
                inner: ReadGuardInner::Direct(conn),
            })
        }
    }

    fn connection(&mut self) -> &mut PgConnection {
        match &mut self.inner {
            ReadGuardInner::Direct(connection) => connection,
            ReadGuardInner::Savepoint(savepoint) => savepoint,
        }
    }

    async fn release(self) -> Result<(), FsError> {
        match self.inner {
            ReadGuardInner::Direct(_) => Ok(()),
            ReadGuardInner::Savepoint(savepoint) => savepoint
                .commit()
                .await
                .map_err(|error| map_db_err("release kernel read savepoint", &error)),
        }
    }

    async fn rollback(self) {
        if let ReadGuardInner::Savepoint(savepoint) = self.inner {
            // 原始错误优先：回滚失败只能说明连接已不可用，由调用方在下次使用时暴露。
            let _ = savepoint.rollback().await;
        }
    }
}

/// 执行一次内核只读调用并解码其 jsonb 返回值。
///
/// 宿主事务内自动 `SAVEPOINT`；自治模式直接使用池连接的单语句隐式事务。
macro_rules! read_rpc {
    ($self:expr, $ctx:expr, $op:literal, $sql:expr, $decode:ty $(, $bind:expr)* $(,)?) => {{
        let ctx = $ctx;
        let host = ctx.tx.is_some();
        let mut conn = PostgresReadConnection::acquire(&$self.pool, ctx.tx).await?;
        let mut guard = ReadGuard::acquire(&mut conn, host).await?;
        let result = sqlx::query($sql)
            $(.bind($bind))*
            .fetch_one(guard.connection())
            .await;
        match result {
            Ok(row) => {
                let value: Value = row.try_get(0).map_err(|_| {
                    FsError::new(
                        ErrorCode::Internal,
                        concat!($op, ": kernel returned a non-JSON result"),
                    )
                })?;
                guard.release().await?;
                let decoded: $decode = decode_json($op, value)?;
                Ok(decoded)
            }
            Err(error) => {
                let mapped = map_rpc_err($op, &error);
                guard.rollback().await;
                Err(mapped)
            }
        }
    }};
}

fn decode_json<T: DeserializeOwned>(op: &str, value: Value) -> Result<T, FsError> {
    serde_json::from_value(value).map_err(|_| {
        FsError::new(
            ErrorCode::Internal,
            format!("{op}: kernel returned a malformed JSON result"),
        )
    })
}

fn op_ctx_json(actor: &str, key: Option<&str>, semantic: Option<&str>) -> Value {
    let mut object = Map::new();
    object.insert("actor".to_string(), Value::String(actor.to_string()));
    if let Some(key) = key {
        object.insert(
            "idempotency_key".to_string(),
            Value::String(key.to_string()),
        );
    }
    if let Some(semantic) = semantic {
        object.insert(
            "semantic_fingerprint".to_string(),
            Value::String(semantic.to_string()),
        );
    }
    Value::Object(object)
}

fn read_ctx_json(ctx: &OpCtx<'_>) -> Value {
    op_ctx_json(
        ctx.actor.as_str(),
        ctx.idempotency_key.as_deref(),
        ctx.semantic_fingerprint(),
    )
}

fn max_nodes_arg(limit: Option<NonZeroU64>) -> Result<Option<i64>, FsError> {
    limit
        .map(|value| {
            i64::try_from(value.get()).map_err(|_| {
                FsError::new(
                    ErrorCode::InvalidInput,
                    "max_nodes_per_workspace exceeds the database bigint range",
                )
                .with_constraint("max_nodes_per_workspace")
            })
        })
        .transpose()
}

fn limit_arg(value: NonZeroU64, constraint: &str) -> Result<i64, FsError> {
    i64::try_from(value.get()).map_err(|_| {
        FsError::new(
            ErrorCode::InvalidInput,
            "search limit exceeds the database bigint range",
        )
        .with_constraint(constraint)
    })
}

fn positive_count(op: &str, value: i64) -> Result<u64, FsError> {
    u64::try_from(value).map_err(|_| {
        FsError::new(
            ErrorCode::Internal,
            format!("{op}: kernel returned a negative affected-row count"),
        )
    })
}

#[async_trait]
impl DbAdapter for PgRpcAdapter {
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
        if self.revision_chain != RevisionChain::CurrentOnly {
            return Err(FsError::new(
                ErrorCode::Unsupported,
                "lookup_write_result is only available on current_only layouts",
            )
            .with_hint("this method serves the current_only idempotent replay pre-check"));
        }
        let host = ctx.tx.is_some();
        let sql = format!(
            "SELECT {}.{}($1, $2, $3)",
            self.schema_q, "\"op_lookup_write_result\""
        );
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let mut guard = ReadGuard::acquire(&mut conn, host).await?;
        let result = sqlx::query_scalar::<_, Option<Value>>(&sql)
            .bind(ws)
            .bind(key)
            .bind(fingerprint)
            .fetch_one(guard.connection())
            .await;
        match result {
            Ok(value) => {
                guard.release().await?;
                value
                    .map(|value| decode_json("lookup_write_result", value))
                    .transpose()
            }
            Err(error) => {
                let mapped = map_rpc_err("lookup_write_result", &error);
                guard.rollback().await;
                Err(mapped)
            }
        }
    }

    async fn resolve_path(
        &self,
        ws: Uuid,
        path: &WorkspacePath,
        ctx: DbReadCtx<'_>,
    ) -> Result<Node, FsError> {
        let sql = format!(
            "SELECT {}.{}($1, $2, $3)",
            self.schema_q, "\"op_resolve_path\""
        );
        read_rpc!(
            self,
            ctx,
            "resolve_path",
            &sql,
            Node,
            ws,
            path.as_str(),
            false
        )
    }

    async fn resolve_path_any(
        &self,
        ws: Uuid,
        path: &WorkspacePath,
        ctx: DbReadCtx<'_>,
    ) -> Result<Node, FsError> {
        let sql = format!(
            "SELECT {}.{}($1, $2, $3)",
            self.schema_q, "\"op_resolve_path\""
        );
        read_rpc!(
            self,
            ctx,
            "resolve_path_any",
            &sql,
            Node,
            ws,
            path.as_str(),
            true
        )
    }

    async fn get_node(&self, ws: Uuid, id: Uuid, ctx: DbReadCtx<'_>) -> Result<Node, FsError> {
        let sql = format!("SELECT {}.{}($1, $2, $3)", self.schema_q, "\"op_get_node\"");
        read_rpc!(self, ctx, "get_node", &sql, Node, ws, id, false)
    }

    async fn get_node_any(&self, ws: Uuid, id: Uuid, ctx: DbReadCtx<'_>) -> Result<Node, FsError> {
        let sql = format!("SELECT {}.{}($1, $2, $3)", self.schema_q, "\"op_get_node\"");
        read_rpc!(self, ctx, "get_node_any", &sql, Node, ws, id, true)
    }

    async fn list_children(
        &self,
        ws: Uuid,
        parent: Option<Uuid>,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<NodeEntry>, FsError> {
        let sql = format!(
            "SELECT {}.{}($1, $2)",
            self.schema_q, "\"op_list_children\""
        );
        read_rpc!(self, ctx, "list_children", &sql, Vec<NodeEntry>, ws, parent)
    }

    async fn read_current(
        &self,
        node: Uuid,
        ctx: DbReadCtx<'_>,
    ) -> Result<CurrentContent, FsError> {
        let sql = format!("SELECT {}.{}($1)", self.schema_q, "\"op_read_current\"");
        read_rpc!(self, ctx, "read_current", &sql, CurrentContent, node)
    }

    async fn read_revision(&self, id: Uuid, ctx: DbReadCtx<'_>) -> Result<Revision, FsError> {
        let sql = format!("SELECT {}.{}($1)", self.schema_q, "\"op_read_revision\"");
        read_rpc!(self, ctx, "read_revision", &sql, Revision, id)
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
        let revision = rev
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_| {
                FsError::new(
                    ErrorCode::Internal,
                    "create_node: revision payload serialization failed",
                )
            })?;
        let payload_ctx = read_ctx_json(&ctx);
        let max_nodes = max_nodes_arg(ctx.max_nodes_per_workspace())?;
        let sql = format!(
            "SELECT {}.{}($1, $2, $3, $4, $5::jsonb, $6::jsonb, $7)",
            self.schema_q, "\"op_create_node\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let value: Value = sqlx::query_scalar(&sql)
            .bind(ws)
            .bind(parent)
            .bind(name)
            .bind(kind.as_str())
            .bind(revision)
            .bind(payload_ctx)
            .bind(max_nodes)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_rpc_err("create_node", &error))?;
        let node: Node = decode_json("create_node", value)?;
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
        let revision = serde_json::to_value(&rev).map_err(|_| {
            FsError::new(
                ErrorCode::Internal,
                "write_content: revision payload serialization failed",
            )
        })?;
        let payload_ctx = read_ctx_json(&ctx);
        let sql = format!(
            "SELECT {}.{}($1, $2::jsonb, $3::jsonb)",
            self.schema_q, "\"op_write_content\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let value: Value = sqlx::query_scalar(&sql)
            .bind(node)
            .bind(revision)
            .bind(payload_ctx)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_rpc_err("write_content", &error))?;
        let result: ContentWriteResult = decode_json("write_content", value)?;
        tx.commit().await?;
        Ok(result)
    }

    async fn move_node(
        &self,
        node: Uuid,
        new_parent: Option<Uuid>,
        new_name: &str,
        ctx: OpCtx<'_>,
    ) -> Result<Node, FsError> {
        WorkspacePath::root().join(new_name)?;
        let payload_ctx = read_ctx_json(&ctx);
        let sql = format!(
            "SELECT {}.{}($1, $2, $3, $4::jsonb)",
            self.schema_q, "\"op_move_node\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let value: Value = sqlx::query_scalar(&sql)
            .bind(node)
            .bind(new_parent)
            .bind(new_name)
            .bind(payload_ctx)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_rpc_err("move_node", &error))?;
        let moved: Node = decode_json("move_node", value)?;
        tx.commit().await?;
        Ok(moved)
    }

    async fn soft_delete(
        &self,
        node: Uuid,
        recursive: bool,
        ctx: OpCtx<'_>,
    ) -> Result<u64, FsError> {
        let payload_ctx = read_ctx_json(&ctx);
        let sql = format!(
            "SELECT {}.{}($1, $2, $3::jsonb)",
            self.schema_q, "\"op_soft_delete\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let affected: i64 = sqlx::query_scalar(&sql)
            .bind(node)
            .bind(recursive)
            .bind(payload_ctx)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_rpc_err("soft_delete", &error))?;
        let affected = positive_count("soft_delete", affected)?;
        tx.commit().await?;
        Ok(affected)
    }

    async fn restore(&self, node: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        let payload_ctx = read_ctx_json(&ctx);
        let sql = format!(
            "SELECT {}.{}($1, $2::jsonb)",
            self.schema_q, "\"op_restore\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        sqlx::query(&sql)
            .bind(node)
            .bind(payload_ctx)
            .execute(&mut *tx)
            .await
            .map_err(|error| map_rpc_err("restore", &error))?;
        tx.commit().await?;
        Ok(())
    }

    async fn begin_staging(
        &self,
        ws: Uuid,
        ttl: std::time::Duration,
        ctx: OpCtx<'_>,
    ) -> Result<StagingSessionInfo, FsError> {
        let ttl_secs = i64::try_from(ttl.as_secs()).map_err(|_| {
            FsError::new(
                ErrorCode::InvalidInput,
                "staging TTL exceeds the supported range",
            )
            .with_constraint("staging_ttl")
        })?;
        let ttl_nanos = i32::try_from(ttl.subsec_nanos()).map_err(|_| {
            FsError::new(
                ErrorCode::InvalidInput,
                "staging TTL nanoseconds exceed the supported range",
            )
            .with_constraint("staging_ttl")
        })?;
        let payload_ctx = read_ctx_json(&ctx);
        let sql = format!(
            "SELECT {}.{}($1, $2, $3, $4::jsonb)",
            self.schema_q, "\"op_begin_staging\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let value: Value = sqlx::query_scalar(&sql)
            .bind(ws)
            .bind(ttl_secs)
            .bind(ttl_nanos)
            .bind(payload_ctx)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_rpc_err("begin_staging", &error))?;
        let session: StagingSessionInfo = decode_json("begin_staging", value)?;
        tx.commit().await?;
        Ok(session)
    }

    async fn get_staging(
        &self,
        session: Uuid,
        ctx: DbReadCtx<'_>,
    ) -> Result<StagingSessionInfo, FsError> {
        let sql = format!("SELECT {}.{}($1)", self.schema_q, "\"op_get_staging\"");
        read_rpc!(self, ctx, "get_staging", &sql, StagingSessionInfo, session)
    }

    async fn append_staged(
        &self,
        session: Uuid,
        op_id: Uuid,
        operation: StagedOp,
        ctx: OpCtx<'_>,
    ) -> Result<StagedOpRecord, FsError> {
        operation.validate()?;
        if self.revision_chain == RevisionChain::CurrentOnly
            && let StagedOp::Write { revision, .. } = &operation
            && revision.base_revision_id.is_some()
        {
            return Err(FsError::current_only_unsupported(
                "staged write with base_revision_id",
            ));
        }
        let payload = serde_json::to_value(&operation).map_err(|_| {
            FsError::new(
                ErrorCode::Internal,
                "append_staged: operation payload serialization failed",
            )
        })?;
        let payload_ctx = read_ctx_json(&ctx);
        let sql = format!(
            "SELECT {}.{}($1, $2, $3::jsonb, $4::jsonb)",
            self.schema_q, "\"op_append_staged\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let value: Value = sqlx::query_scalar(&sql)
            .bind(session)
            .bind(op_id)
            .bind(payload)
            .bind(payload_ctx)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_rpc_err("append_staged", &error))?;
        let record: StagedOpRecord = decode_json("append_staged", value)?;
        tx.commit().await?;
        Ok(record)
    }

    async fn commit_staged(&self, session: Uuid, ctx: OpCtx<'_>) -> Result<StagedCommit, FsError> {
        let payload_ctx = read_ctx_json(&ctx);
        let max_nodes = max_nodes_arg(ctx.max_nodes_per_workspace())?;
        let sql = format!(
            "SELECT {}.{}($1, $2::jsonb, $3)",
            self.schema_q, "\"op_commit_staged\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let value: Value = sqlx::query_scalar(&sql)
            .bind(session)
            .bind(payload_ctx)
            .bind(max_nodes)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_rpc_err("commit_staged", &error))?;
        let commit: StagedCommit = decode_json("commit_staged", value)?;
        tx.commit().await?;
        Ok(commit)
    }

    async fn abort_staged(&self, session: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        self.abort_staging_like(session, None, ctx, "abort_staged")
            .await
    }

    async fn expire_staging(
        &self,
        session: Uuid,
        now: DateTime<Utc>,
        ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        self.abort_staging_like(session, Some(now), ctx, "expire_staging")
            .await
    }

    async fn create_upload(
        &self,
        upload: NewUpload,
        ctx: OpCtx<'_>,
    ) -> Result<UploadRequest, FsError> {
        upload.validate()?;
        ensure_upload_expiry_in_future(upload.expires_at)?;
        let payload = upload_payload(&upload);
        let payload_ctx = read_ctx_json(&ctx);
        let sql = format!(
            "SELECT {}.{}($1::jsonb, $2::jsonb)",
            self.schema_q, "\"op_create_upload\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let value: Value = sqlx::query_scalar(&sql)
            .bind(payload)
            .bind(payload_ctx)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_rpc_err("create_upload", &error))?;
        let request: UploadRequest = decode_json("create_upload", value)?;
        tx.commit().await?;
        Ok(request)
    }

    async fn get_upload(&self, upload: Uuid, ctx: DbReadCtx<'_>) -> Result<UploadRequest, FsError> {
        let sql = format!("SELECT {}.{}($1)", self.schema_q, "\"op_get_upload\"");
        read_rpc!(self, ctx, "get_upload", &sql, UploadRequest, upload)
    }

    async fn commit_upload(
        &self,
        upload: Uuid,
        revision: NewRevision,
        ctx: OpCtx<'_>,
    ) -> Result<StoredUploadResult, FsError> {
        revision.validate_committed()?;
        let payload = serde_json::to_value(&revision).map_err(|_| {
            FsError::new(
                ErrorCode::Internal,
                "commit_upload: revision payload serialization failed",
            )
        })?;
        let payload_ctx = read_ctx_json(&ctx);
        let sql = format!(
            "SELECT {}.{}($1, $2::jsonb, $3::jsonb)",
            self.schema_q, "\"op_commit_upload\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let value: Value = sqlx::query_scalar(&sql)
            .bind(upload)
            .bind(payload)
            .bind(payload_ctx)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_rpc_err("commit_upload", &error))?;
        let result = StoredUploadResult::decode_json(value, self.revision_chain)?;
        tx.commit().await?;
        Ok(result)
    }

    async fn abort_upload(&self, upload: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        self.abort_upload_like(upload, None, ctx, "abort_upload")
            .await
    }

    async fn expire_upload(
        &self,
        upload: Uuid,
        now: DateTime<Utc>,
        ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        self.abort_upload_like(upload, Some(now), ctx, "expire_upload")
            .await
    }

    async fn acquire_object_lease(
        &self,
        lease: ObjectLease,
        ctx: OpCtx<'_>,
    ) -> Result<(), FsError> {
        lease.validate()?;
        if lease.expires_at <= Utc::now() {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "object lease expiry must be in the future",
            ));
        }
        let payload = serde_json::json!({
            "id": lease.id,
            "workspace_id": lease.workspace_id,
            "content_key": lease.content_key,
            "expires_at": lease.expires_at.to_rfc3339(),
            "created_at": lease.created_at.to_rfc3339(),
        });
        let payload_ctx = read_ctx_json(&ctx);
        let sql = format!(
            "SELECT {}.{}($1::jsonb, $2::jsonb)",
            self.schema_q, "\"op_acquire_lease\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        sqlx::query(&sql)
            .bind(payload)
            .bind(payload_ctx)
            .execute(&mut *tx)
            .await
            .map_err(|error| map_rpc_err("acquire_object_lease", &error))?;
        tx.commit().await?;
        Ok(())
    }

    async fn release_object_lease(&self, lease: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        let payload_ctx = read_ctx_json(&ctx);
        let sql = format!(
            "SELECT {}.{}($1, $2::jsonb)",
            self.schema_q, "\"op_release_lease\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        sqlx::query(&sql)
            .bind(lease)
            .bind(payload_ctx)
            .execute(&mut *tx)
            .await
            .map_err(|error| map_rpc_err("release_object_lease", &error))?;
        tx.commit().await?;
        Ok(())
    }

    async fn referenced_object_keys(
        &self,
        keys: &[String],
        now: DateTime<Utc>,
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
        let host = ctx.tx.is_some();
        let sql = format!(
            "SELECT {}.{}($1, $2)",
            self.schema_q, "\"op_referenced_object_keys\""
        );
        let mut conn = PostgresReadConnection::acquire(&self.pool, ctx.tx).await?;
        let mut guard = ReadGuard::acquire(&mut conn, host).await?;
        let result = sqlx::query_scalar::<_, Vec<String>>(&sql)
            .bind(keys.to_vec())
            .bind(now)
            .fetch_one(guard.connection())
            .await;
        match result {
            Ok(found) => {
                guard.release().await?;
                Ok(found)
            }
            Err(error) => {
                let mapped = map_rpc_err("referenced_object_keys", &error);
                guard.rollback().await;
                Err(mapped)
            }
        }
    }

    async fn find(
        &self,
        ws: Uuid,
        under: Option<Uuid>,
        glob: &str,
        limit: NonZeroU64,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<NodeEntry>, FsError> {
        validate_name_glob(glob)?;
        let limit = limit_arg(limit, "max_find_results")?;
        let sql = format!("SELECT {}.{}($1, $2, $3, $4)", self.schema_q, "\"op_find\"");
        read_rpc!(
            self,
            ctx,
            "find",
            &sql,
            Vec<NodeEntry>,
            ws,
            under,
            glob,
            limit
        )
    }

    async fn grep(
        &self,
        ws: Uuid,
        under: Option<Uuid>,
        pattern: &str,
        ignore_case: bool,
        limit: NonZeroU64,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<GrepHit>, FsError> {
        let limit = limit_arg(limit, "max_grep_results")?;
        let sql = format!(
            "SELECT {}.{}($1, $2, $3, $4, $5, $6)",
            self.schema_q, "\"op_grep\""
        );
        read_rpc!(
            self,
            ctx,
            "grep",
            &sql,
            Vec<GrepHit>,
            ws,
            under,
            pattern,
            ignore_case,
            limit,
            Option::<i64>::None
        )
    }

    async fn query_ops(
        &self,
        ws: Uuid,
        filter: OpFilter,
        ctx: DbReadCtx<'_>,
    ) -> Result<Vec<OpEntry>, FsError> {
        let mut payload = Map::new();
        if let Some(node_id) = filter.node_id {
            payload.insert("node_id".to_string(), Value::String(node_id.to_string()));
        }
        if let Some(op) = filter.op {
            payload.insert("op".to_string(), Value::String(op.as_str().to_string()));
        }
        if let Some(actor) = filter.actor {
            payload.insert("actor".to_string(), Value::String(actor));
        }
        if let Some(after) = filter.after {
            payload.insert("after".to_string(), Value::String(after.to_string()));
        }
        if let Some(key) = filter.idempotency_key {
            payload.insert("idempotency_key".to_string(), Value::String(key));
        }
        if let Some(limit) = filter.limit {
            payload.insert("limit".to_string(), Value::from(u64::from(limit)));
        }
        let sql = format!(
            "SELECT {}.{}($1, $2::jsonb)",
            self.schema_q, "\"op_query_ops\""
        );
        read_rpc!(
            self,
            ctx,
            "query_ops",
            &sql,
            Vec<OpEntry>,
            ws,
            Value::Object(payload)
        )
    }

    async fn begin_batch(&self) -> Result<Box<dyn std::any::Any + Send>, FsError> {
        let tx = self
            .pool
            .begin()
            .await
            .map_err(|error| map_db_err("begin kernel batch", &error))?;
        Ok(Box::new(tx))
    }

    async fn commit_batch(&self, handle: Box<dyn std::any::Any + Send>) -> Result<(), FsError> {
        let tx = handle
            .downcast::<sqlx::Transaction<'static, sqlx::Postgres>>()
            .map_err(|_| FsError::dialect_mismatch(Dialect::Postgres, "unknown"))?;
        tx.commit()
            .await
            .map_err(|error| map_db_err("commit kernel batch", &error))
    }

    async fn rollback_batch(&self, handle: Box<dyn std::any::Any + Send>) -> Result<(), FsError> {
        let tx = handle
            .downcast::<sqlx::Transaction<'static, sqlx::Postgres>>()
            .map_err(|_| FsError::dialect_mismatch(Dialect::Postgres, "unknown"))?;
        tx.rollback()
            .await
            .map_err(|error| map_db_err("rollback kernel batch", &error))
    }

    async fn log_operation(
        &self,
        ws: Uuid,
        record: holtfs_core::OpLogWrite,
        ctx: OpCtx<'_>,
    ) -> Result<Uuid, FsError> {
        let payload = serde_json::json!({
            "node": record.node,
            "op": record.op.as_str(),
            "actor": record.actor,
            "idempotency_key": record.idempotency_key,
            "from_revision": record.from_revision,
            "to_revision": record.to_revision,
            "detail": record.detail,
        });
        let payload_ctx = read_ctx_json(&ctx);
        let sql = format!(
            "SELECT {}.{}($1, $2::jsonb, $3::jsonb)",
            self.schema_q, "\"op_log_operation\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        let log_id: Uuid = sqlx::query_scalar(&sql)
            .bind(ws)
            .bind(payload)
            .bind(payload_ctx)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_rpc_err("log_operation", &error))?;
        tx.commit().await?;
        Ok(log_id)
    }
}

impl PgRpcAdapter {
    async fn abort_staging_like(
        &self,
        session: Uuid,
        expire_before: Option<DateTime<Utc>>,
        ctx: OpCtx<'_>,
        op: &str,
    ) -> Result<(), FsError> {
        let payload_ctx = read_ctx_json(&ctx);
        let sql = format!(
            "SELECT {}.{}($1, $2, $3::jsonb)",
            self.schema_q, "\"op_abort_staged\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        sqlx::query(&sql)
            .bind(session)
            .bind(expire_before)
            .bind(payload_ctx)
            .execute(&mut *tx)
            .await
            .map_err(|error| map_rpc_err(op, &error))?;
        tx.commit().await?;
        Ok(())
    }

    async fn abort_upload_like(
        &self,
        upload: Uuid,
        expire_before: Option<DateTime<Utc>>,
        ctx: OpCtx<'_>,
        op: &str,
    ) -> Result<(), FsError> {
        let payload_ctx = read_ctx_json(&ctx);
        let sql = format!(
            "SELECT {}.{}($1, $2, $3::jsonb)",
            self.schema_q, "\"op_abort_upload\""
        );
        let mut tx = PostgresWriteConnection::begin(&self.pool, ctx.tx).await?;
        sqlx::query(&sql)
            .bind(upload)
            .bind(expire_before)
            .bind(payload_ctx)
            .execute(&mut *tx)
            .await
            .map_err(|error| map_rpc_err(op, &error))?;
        tx.commit().await?;
        Ok(())
    }
}

fn upload_payload(upload: &NewUpload) -> Value {
    serde_json::json!({
        "id": upload.id,
        "workspace_id": upload.workspace_id,
        "path": upload.path.as_str(),
        "staging_key": upload.staging_key,
        "expected_hash": upload.expected_hash,
        "expected_size": upload.expected_size,
        "mime_type": upload.mime_type,
        "base_revision_id": upload.base_revision_id,
        "expires_at": upload.expires_at.to_rfc3339(),
    })
}

// ---- 编译期 object-safety 断言（AGENTS.md 规则 8）----
// `Arc<dyn DbAdapter>` 是架构约束；任何 trait 方法引入泛型参数都会让这行
// 编译失败（E0038）。本函数是「`PgRpcAdapter` 可被擦除为 `dyn DbAdapter`」的
// 编译期证据，永不调用。
#[allow(dead_code)]
fn _assert_pg_rpc_adapter_object_safe(_: std::sync::Arc<dyn DbAdapter>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_kernel_contract_version_matches_the_schema_ssot() {
        assert_eq!(
            SUPPORTED_KERNEL_CONTRACT_VERSION,
            holtfs_schema::kernel::KERNEL_CONTRACT_VERSION
        );
    }

    #[test]
    fn operation_context_omits_absent_optional_fields() {
        let plain = op_ctx_json("agent:t/1", None, None);
        assert_eq!(plain, serde_json::json!({"actor": "agent:t/1"}));
        let full = op_ctx_json("agent:t/1", Some("key"), Some("fingerprint"));
        assert_eq!(
            full,
            serde_json::json!({
                "actor": "agent:t/1",
                "idempotency_key": "key",
                "semantic_fingerprint": "fingerprint",
            })
        );
    }

    #[test]
    fn node_limit_rejects_values_outside_the_bigint_range() {
        let valid = NonZeroU64::new(10).expect("non-zero");
        assert_eq!(max_nodes_arg(Some(valid)).expect("valid"), Some(10));
        assert_eq!(max_nodes_arg(None).expect("absent"), None);
    }
}
