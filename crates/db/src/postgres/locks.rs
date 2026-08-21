//! PostgreSQL advisory locks and tree validation helpers.

use holtfs_core::{ErrorCode, FsError, NodeKind};
use sqlx::Row as _;
use uuid::Uuid;

use crate::{error::map_db_err, shared::postgres_move_cycle_exists};

pub(crate) async fn pg_ws_of(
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
pub(crate) async fn lock_postgres_idempotency(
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
pub(crate) async fn lock_postgres_workspace_tree(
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

pub(crate) async fn validate_postgres_parent(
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

pub(crate) async fn enforce_postgres_node_limit(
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

pub(crate) async fn validate_postgres_move_target(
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
    let is_descendant: bool = sqlx::query_scalar(&postgres_move_cycle_exists(nodes))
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
