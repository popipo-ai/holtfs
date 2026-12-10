//! Phase 4 mixed-deployment concurrency contract (`0025` §5 / D-impl-6).
//!
//! 同一 PostgreSQL 17 实例上，每个布局臂都同时构造：
//! - **连接 A** = Rust [`PostgresAdapter`]（既有静态 SQL 路径）；
//! - **连接 B** = [`PgRpcAdapter`]（PG 函数内核路径）。
//!
//! 两者共享同一数据库、同一 schema 与同一 workspace，验证幂等键互通、锁序一致、
//! 跨实现 staging 解释一致，以及损坏树/输出预算的 fail-closed 行为。

#[path = "common/kernel_fixture.rs"]
mod kernel_fixture;

use std::{num::NonZeroU64, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, ensure};
use holtfs_core::{
    Actor, ContentWriteResult, CurrentContent, DbAdapter, DbReadCtx, ErrorCode, NewRevision,
    NodeKind, OpCtx, RevisionContent, StagedCommit, StagedOp, WorkspacePath,
};
use holtfs_db::PostgresAdapter;
use kernel_fixture::{KernelArm, KernelArmKind, provision_arm};
use serde_json::Value;
use sqlx::postgres::{PgDatabaseError, PgPoolOptions};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ImageExt as _, runners::AsyncRunner as _},
};
use uuid::Uuid;

fn path(value: &str) -> Result<WorkspacePath> {
    WorkspacePath::new(value).with_context(|| format!("invalid test path {value}"))
}

fn actor(turn: &str) -> Actor {
    Actor::agent("mixed-session", turn).expect("valid test actor")
}

fn keyed(turn: &str, key: &str) -> OpCtx<'static> {
    OpCtx::autonomous(actor(turn)).with_idempotency_key(key)
}

fn autonomous(turn: &str) -> OpCtx<'static> {
    OpCtx::autonomous(actor(turn))
}

async fn count_nodes(arm: &KernelArm, ws: Uuid, name: &str) -> Result<i64> {
    let mut conn = arm.admin_connection().await?;
    let sql = format!(
        "SELECT count(*) FROM {} n WHERE n.{} = $1 AND n.{} = $2",
        arm.nodes_qualified, arm.nodes_workspace_id, arm.nodes_name
    );
    sqlx::query_scalar(&sql)
        .bind(ws)
        .bind(name)
        .fetch_one(&mut conn)
        .await
        .context("count nodes")
}

async fn count_revisions(arm: &KernelArm, node: Uuid) -> Result<i64> {
    let table = arm
        .revisions_qualified
        .as_deref()
        .context("full arm must expose a revisions table")?;
    let node_column = arm
        .revisions_node_id
        .as_deref()
        .context("full arm must expose revisions.node_id")?;
    let mut conn = arm.admin_connection().await?;
    let sql = format!("SELECT count(*) FROM {table} r WHERE r.{node_column} = $1");
    sqlx::query_scalar(&sql)
        .bind(node)
        .fetch_one(&mut conn)
        .await
        .context("count revisions")
}

async fn create_plain(
    db: &dyn DbAdapter,
    ws: Uuid,
    name: &str,
    kind: NodeKind,
    turn: &str,
) -> Result<holtfs_core::Node> {
    let revision = (kind == NodeKind::File)
        .then(|| NewRevision::inline_text(format!("body of {name}"), "text/plain"));
    db.create_node(ws, None, name, kind, revision, autonomous(turn))
        .await
        .with_context(|| format!("create {name}"))
}

/// 1) 同幂等键同载荷：A/B 并发只执行一次，两侧返回一致结果。
async fn same_key_same_payload(
    arm: &KernelArm,
    a: Arc<dyn DbAdapter>,
    b: Arc<dyn DbAdapter>,
) -> Result<()> {
    let ws = Uuid::new_v4();
    let revision = NewRevision::inline_text("identical payload", "text/plain");
    let create_key = format!("same-create-{}", Uuid::new_v4());
    let (created_a, created_b) = tokio::join!(
        a.create_node(
            ws,
            None,
            "same.txt",
            NodeKind::File,
            Some(revision.clone()),
            keyed("same-create-a", &create_key),
        ),
        b.create_node(
            ws,
            None,
            "same.txt",
            NodeKind::File,
            Some(revision),
            keyed("same-create-b", &create_key),
        ),
    );
    let node_a = created_a.context("create via Rust adapter")?;
    let node_b = created_b.context("create via kernel adapter")?;
    ensure!(
        node_a == node_b,
        "{}: same-key create returned different nodes",
        arm.kind.label()
    );
    ensure!(
        count_nodes(arm, ws, "same.txt").await? == 1,
        "{}: same-key create executed twice",
        arm.kind.label()
    );

    let write_revision = NewRevision::inline_text("identical overwrite", "text/plain");
    let write_key = format!("same-write-{}", Uuid::new_v4());
    let (written_a, written_b) = tokio::join!(
        a.write_content(
            node_a.id,
            write_revision.clone(),
            keyed("same-write-a", &write_key),
        ),
        b.write_content(node_a.id, write_revision, keyed("same-write-b", &write_key),),
    );
    let result_a = written_a.context("write via Rust adapter")?;
    let result_b = written_b.context("write via kernel adapter")?;
    ensure!(
        result_a == result_b,
        "{}: same-key write returned different results",
        arm.kind.label()
    );
    match &result_a {
        ContentWriteResult::Versioned(revision) => {
            ensure!(
                count_revisions(arm, node_a.id).await? == 2,
                "{}: same-key write appended a second revision",
                arm.kind.label()
            );
            ensure!(
                revision.base_revision_id.is_none(),
                "{}: first write must not carry a CAS base",
                arm.kind.label()
            );
        }
        ContentWriteResult::Unversioned(node) => {
            ensure!(
                node.current_revision_id.is_none(),
                "{}: current_only write snapshot carries a revision id",
                arm.kind.label()
            );
        }
    }
    Ok(())
}

/// 2) 同幂等键异载荷：严格一成一 `idempotency_conflict`，且反向重放成立。
#[allow(clippy::too_many_lines)] // create + write 两组镜像断言必须同处可视以避免漂移
async fn same_key_different_payload(
    arm: &KernelArm,
    a: Arc<dyn DbAdapter>,
    b: Arc<dyn DbAdapter>,
) -> Result<()> {
    let ws = Uuid::new_v4();
    let revision = NewRevision::inline_text("payload", "text/plain");
    let key = format!("diff-create-{}", Uuid::new_v4());
    let (left, right) = tokio::join!(
        a.create_node(
            ws,
            None,
            "one.txt",
            NodeKind::File,
            Some(revision.clone()),
            keyed("diff-create-a", &key),
        ),
        b.create_node(
            ws,
            None,
            "two.txt",
            NodeKind::File,
            Some(revision.clone()),
            keyed("diff-create-b", &key),
        ),
    );
    let winner = match (left, right) {
        (Ok(node), Err(error)) => {
            ensure!(
                error.code == ErrorCode::IdempotencyConflict,
                "{}: losing create must return idempotency_conflict, got {}",
                arm.kind.label(),
                error.code
            );
            (a.clone(), b.clone(), node, "one.txt")
        }
        (Err(error), Ok(node)) => {
            ensure!(
                error.code == ErrorCode::IdempotencyConflict,
                "{}: losing create must return idempotency_conflict, got {}",
                arm.kind.label(),
                error.code
            );
            (b.clone(), a.clone(), node, "two.txt")
        }
        (Ok(_), Ok(_)) => anyhow::bail!("{}: both create calls succeeded", arm.kind.label()),
        (Err(_), Err(_)) => anyhow::bail!("{}: both create calls failed", arm.kind.label()),
    };
    let (winning_adapter, losing_adapter, node, losing_name) = winner;
    let replay = losing_adapter
        .create_node(
            ws,
            None,
            losing_name,
            NodeKind::File,
            Some(revision.clone()),
            keyed("diff-create-replay", &key),
        )
        .await
        .context("replay winning create on the other adapter")?;
    ensure!(
        replay.id == node.id,
        "{}: cross-adapter create replay drifted",
        arm.kind.label()
    );
    let losing_payload_name = if losing_name == "one.txt" {
        "two.txt"
    } else {
        "one.txt"
    };
    let conflict = winning_adapter
        .create_node(
            ws,
            None,
            losing_payload_name,
            NodeKind::File,
            Some(revision),
            keyed("diff-create-conflict", &key),
        )
        .await
        .expect_err("different payload under the same key must conflict");
    ensure!(
        conflict.code == ErrorCode::IdempotencyConflict,
        "{}: reverse replay returned {}",
        arm.kind.label(),
        conflict.code
    );

    let file = create_plain(&*a, ws, "diff.txt", NodeKind::File, "diff-file").await?;
    let first = NewRevision::inline_text("alpha", "text/plain");
    let second = NewRevision::inline_text("beta", "text/plain");
    let write_key = format!("diff-write-{}", Uuid::new_v4());
    let (left, right) = tokio::join!(
        a.write_content(file.id, first.clone(), keyed("diff-write-a", &write_key)),
        b.write_content(file.id, second.clone(), keyed("diff-write-b", &write_key)),
    );
    let (winning, losing, winning_revision, losing_revision) = match (left, right) {
        (Ok(_), Err(error)) => {
            ensure!(
                error.code == ErrorCode::IdempotencyConflict,
                "{}: losing write must return idempotency_conflict, got {}",
                arm.kind.label(),
                error.code
            );
            (a.clone(), b.clone(), first.clone(), second.clone())
        }
        (Err(error), Ok(_)) => {
            ensure!(
                error.code == ErrorCode::IdempotencyConflict,
                "{}: losing write must return idempotency_conflict, got {}",
                arm.kind.label(),
                error.code
            );
            (b.clone(), a.clone(), second.clone(), first.clone())
        }
        (Ok(_), Ok(_)) => anyhow::bail!("{}: both write calls succeeded", arm.kind.label()),
        (Err(_), Err(_)) => anyhow::bail!("{}: both write calls failed", arm.kind.label()),
    };
    // 用获胜载荷在落败 adapter 上重放：返回首次结果；把失败载荷留给稍后的冲突断言。
    let _ = losing
        .write_content(
            file.id,
            winning_revision,
            keyed("diff-write-replay", &write_key),
        )
        .await
        .context("replay winning write on the other adapter")?;
    let conflict = winning
        .write_content(
            file.id,
            losing_revision,
            keyed("diff-write-conflict", &write_key),
        )
        .await
        .expect_err("different write payload under the same key must conflict");
    ensure!(
        conflict.code == ErrorCode::IdempotencyConflict,
        "{}: reverse write replay returned {}",
        arm.kind.label(),
        conflict.code
    );
    Ok(())
}

/// 3) 并发树变更：`move_node` + 递归 `soft_delete` 被 `tree:{ws}` 串行化， 无 `40P01`
///    死锁、无孤儿存活后代。
async fn concurrent_tree_mutation(
    arm: &KernelArm,
    a: Arc<dyn DbAdapter>,
    b: Arc<dyn DbAdapter>,
) -> Result<()> {
    let ws = Uuid::new_v4();
    let dir = create_plain(&*a, ws, "dir", NodeKind::Directory, "tree-dir").await?;
    let _child = a
        .create_node(
            ws,
            Some(dir.id),
            "child.txt",
            NodeKind::File,
            Some(NewRevision::inline_text("child", "text/plain")),
            autonomous("tree-child"),
        )
        .await
        .context("create child")?;
    let dest = create_plain(&*a, ws, "dest", NodeKind::Directory, "tree-dest").await?;

    let (moved, deleted) = tokio::join!(
        a.move_node(dir.id, Some(dest.id), "moved", autonomous("tree-move")),
        b.soft_delete(dir.id, true, autonomous("tree-delete")),
    );
    for (operation, outcome) in [
        ("move", moved.as_ref().err()),
        ("delete", deleted.as_ref().err()),
    ] {
        if let Some(error) = outcome {
            ensure!(
                !error.message.to_lowercase().contains("deadlock"),
                "{}: concurrent {operation} hit a PostgreSQL deadlock: {}",
                arm.kind.label(),
                error.message
            );
            ensure!(
                matches!(
                    error.code,
                    ErrorCode::NotFound | ErrorCode::Conflict | ErrorCode::AlreadyExists
                ),
                "{}: concurrent {operation} returned unexpected {}",
                arm.kind.label(),
                error.code
            );
        }
    }

    let mut conn = arm.admin_connection().await?;
    let orphans_sql = format!(
        "SELECT count(*) FROM {nodes} c JOIN {nodes} p ON c.{parent} = p.{id} WHERE c.{ws} = $1 \
         AND c.{deleted} IS NULL AND p.{deleted} IS NOT NULL",
        nodes = arm.nodes_qualified,
        parent = arm.nodes_parent_id,
        id = arm.nodes_id,
        ws = arm.nodes_workspace_id,
        deleted = arm.nodes_deleted_at,
    );
    let orphans: i64 = sqlx::query_scalar(&orphans_sql)
        .bind(ws)
        .fetch_one(&mut conn)
        .await
        .context("count orphan live descendants")?;
    ensure!(
        orphans == 0,
        "{}: {orphans} live descendants survived under a deleted parent",
        arm.kind.label()
    );
    // 子节点要么随父一起被删，要么随移动保持存活——但不得出现「父删除、子存活」。
    Ok(())
}

/// 4) 跨实现 staging：A append → B commit，以及反向 B append → A commit。
async fn cross_implementation_staging(
    arm: &KernelArm,
    a: Arc<dyn DbAdapter>,
    b: Arc<dyn DbAdapter>,
) -> Result<()> {
    let first = run_staging_flow(&*a, &*b, arm.kind.label()).await?;
    let second = run_staging_flow(&*b, &*a, arm.kind.label()).await?;
    ensure!(
        first.operations.len() == second.operations.len(),
        "{}: staging commit operation count drifted",
        arm.kind.label()
    );
    for (left, right) in first.operations.iter().zip(second.operations.iter()) {
        ensure!(
            left.ordinal == right.ordinal && left.affected_nodes == right.affected_nodes,
            "{}: staged op semantics drifted",
            arm.kind.label()
        );
        ensure!(
            left.revision_id.is_some() == right.revision_id.is_some(),
            "{}: staged revision presence drifted",
            arm.kind.label()
        );
    }
    Ok(())
}

async fn run_staging_flow(
    append: &dyn DbAdapter,
    commit: &dyn DbAdapter,
    label: &str,
) -> Result<StagedCommit> {
    let ws = Uuid::new_v4();
    let session = append
        .begin_staging(ws, Duration::from_mins(5), autonomous("stage-begin"))
        .await
        .context("begin staging")?;
    let operations = [
        StagedOp::Mkdir {
            path: path("/flow")?,
            parents: false,
        },
        StagedOp::Write {
            path: path("/flow/a.txt")?,
            revision: NewRevision::inline_text("staged body", "text/plain"),
        },
        StagedOp::Move {
            source: path("/flow/a.txt")?,
            destination: path("/flow/b.txt")?,
        },
    ];
    for operation in operations {
        append
            .append_staged(
                session.id,
                Uuid::new_v4(),
                operation,
                autonomous("stage-append"),
            )
            .await
            .context("append staged operation")?;
    }
    let snapshot = commit
        .get_staging(session.id, DbReadCtx::autonomous())
        .await
        .context("cross-implementation staging snapshot")?;
    ensure!(
        snapshot.status == holtfs_core::StagingStatus::Open,
        "{label}: staging session must remain open before commit"
    );
    let committed = commit
        .commit_staged(session.id, autonomous("stage-commit"))
        .await
        .context("commit staged operations")?;
    ensure!(
        committed.operations.len() == 3,
        "{label}: expected three committed staged operations"
    );

    let node = commit
        .resolve_path(ws, &path("/flow/b.txt")?, DbReadCtx::autonomous())
        .await
        .context("resolve staged move destination")?;
    let content = commit
        .read_current(node.id, DbReadCtx::autonomous())
        .await
        .context("read staged file")?;
    let text = match content {
        CurrentContent::Versioned(revision) => match revision.content {
            RevisionContent::Inline { text } => text,
            RevisionContent::External { .. } => anyhow::bail!("{label}: expected inline content"),
        },
        CurrentContent::Unversioned(snapshot) => match snapshot.content {
            RevisionContent::Inline { text } => text,
            RevisionContent::External { .. } => anyhow::bail!("{label}: expected inline content"),
        },
    };
    ensure!(text == "staged body", "{label}: staged content mismatch");
    ensure!(
        commit
            .resolve_path(ws, &path("/flow/a.txt")?, DbReadCtx::autonomous())
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: staged source must be gone after the move"
    );
    Ok(committed)
}

/// 5) 损坏父子环 → `internal`；单行超大输出 → `max_output_bytes` 配额。
async fn cycle_and_output_budget(arm: &KernelArm) -> Result<()> {
    let adapter = arm.adapter.clone();
    let ws = Uuid::new_v4();
    let left = create_plain(&*adapter, ws, "cycle-a", NodeKind::Directory, "cycle-a").await?;
    let right = create_plain(&*adapter, ws, "cycle-b", NodeKind::Directory, "cycle-b").await?;

    let mut admin = arm.admin_connection().await?;
    for (node, parent) in [(left.id, right.id), (right.id, left.id)] {
        let sql = format!(
            "UPDATE {} SET {} = $1 WHERE {} = $2",
            arm.nodes_qualified, arm.nodes_parent_id, arm.nodes_id
        );
        sqlx::query(&sql)
            .bind(parent)
            .bind(node)
            .execute(&mut admin)
            .await
            .context("inject corrupt parent cycle")?;
    }
    let limit = NonZeroU64::new(10).expect("non-zero limit");
    let cycle = adapter
        .grep(
            ws,
            Some(left.id),
            "needle",
            false,
            limit,
            DbReadCtx::autonomous(),
        )
        .await
        .expect_err("grep over a corrupt cycle must fail closed");
    ensure!(
        cycle.code == ErrorCode::Internal,
        "{}: cycle grep returned {}",
        arm.kind.label(),
        cycle.code
    );

    let huge = "x".repeat(2_048);
    let large = create_plain(&*adapter, ws, "big.txt", NodeKind::File, "budget-base").await?;
    adapter
        .write_content(
            large.id,
            NewRevision::inline_text(huge.clone(), "text/plain"),
            autonomous("budget-write"),
        )
        .await
        .context("write oversized single line")?;

    let mut runtime = arm.runtime_connection().await?;
    let sql = format!(
        "SELECT {}.{}($1, NULL, $2, false, $3, $4)::text",
        holtfs_core::quote_pg_ident(&arm.schema),
        "\"op_grep\""
    );
    let error = sqlx::query_scalar::<_, String>(&sql)
        .bind(ws)
        .bind("x")
        .bind(1_000_i64)
        .bind(16_i64)
        .fetch_one(&mut runtime)
        .await
        .expect_err("grep byte budget must reject the oversized line");
    let database = error
        .as_database_error()
        .expect("kernel quota must surface as a database error");
    ensure!(
        database.code().as_deref() == Some("P0111"),
        "{}: unexpected budget SQLSTATE",
        arm.kind.label()
    );
    let detail = database
        .try_downcast_ref::<PgDatabaseError>()
        .and_then(PgDatabaseError::detail)
        .expect("kernel budget error must carry DETAIL");
    let parsed: Value = serde_json::from_str(detail).context("parse budget DETAIL JSON")?;
    ensure!(
        parsed.get("constraint").and_then(Value::as_str) == Some("max_output_bytes"),
        "{}: budget error constraint drifted: {detail}",
        arm.kind.label()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker for PostgreSQL 17 testcontainer"]
async fn pg_kernel_mixed_dual_connection_contract() -> Result<()> {
    let container = Postgres::default()
        .with_tag("17.6-alpine")
        .start()
        .await
        .context("start postgres:17.6-alpine")?;
    let port = container.get_host_port_ipv4(5432).await?;
    let postgres_url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");

    for kind in [
        KernelArmKind::Managed,
        KernelArmKind::BoundFull,
        KernelArmKind::BoundCurrentOnly,
    ] {
        let arm = provision_arm(&postgres_url, kind, kind.label()).await?;
        let rust_pool = PgPoolOptions::new()
            .max_connections(10)
            .connect(&arm.runtime_url)
            .await
            .context("connect Rust adapter pool")?;
        let a: Arc<dyn DbAdapter> = Arc::new(
            PostgresAdapter::from_pool_with_layout(rust_pool, &arm.schema, &arm.layout)
                .context("build Rust PostgreSQL adapter")?,
        );
        let b = arm.adapter.clone();

        same_key_same_payload(&arm, a.clone(), b.clone())
            .await
            .with_context(|| format!("{}: same-key same-payload", kind.label()))?;
        same_key_different_payload(&arm, a.clone(), b.clone())
            .await
            .with_context(|| format!("{}: same-key different-payload", kind.label()))?;
        concurrent_tree_mutation(&arm, a.clone(), b.clone())
            .await
            .with_context(|| format!("{}: concurrent tree mutation", kind.label()))?;
        cross_implementation_staging(&arm, a.clone(), b.clone())
            .await
            .with_context(|| format!("{}: cross-implementation staging", kind.label()))?;
        cycle_and_output_budget(&arm)
            .await
            .with_context(|| format!("{}: cycle and output budget", kind.label()))?;
    }
    Ok(())
}
