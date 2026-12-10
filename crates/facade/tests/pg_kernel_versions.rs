//! Phase 4 large-sample plan-cache and PG 15/16/17 regression (`0025` §5).
//!
//! 1. 10,000-node skewed workspace on PG 17: `EXPLAIN ANALYZE` under `auto` and
//!    `force_generic_plan`, plus 100 serial `write_content` P50/P95 for the Rust adapter versus the
//!    kernel adapter.
//! 2. The same core end-to-end chain on PostgreSQL 15, 16, and 17.

#[path = "common/kernel_fixture.rs"]
mod kernel_fixture;

use std::{
    num::NonZeroU64,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use chrono::Utc;
use holtfs_core::{
    Actor, ConflictPolicy, ContentWriteResult, CurrentContent, DbAdapter, DbReadCtx, ErrorCode,
    NewRevision, NewUpload, NodeKind, ObjectLease, OpCtx, RevisionContent, RevisionStatus,
    StagedOp, UndoOpts, WorkspacePath, savepoint, undo_to,
};
use holtfs_db::PostgresAdapter;
use kernel_fixture::{KernelArm, KernelArmKind, provision_arm};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::{
    Connection as _,
    postgres::{PgConnection, PgPoolOptions},
};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ImageExt as _, runners::AsyncRunner as _},
};
use uuid::Uuid;

fn path(value: &str) -> Result<WorkspacePath> {
    WorkspacePath::new(value).with_context(|| format!("invalid test path {value}"))
}

fn actor(turn: &str) -> Actor {
    Actor::agent("versions-session", turn).expect("valid test actor")
}

fn autonomous(turn: &str) -> OpCtx<'static> {
    OpCtx::autonomous(actor(turn))
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut output, byte| {
            use std::fmt::Write as _;
            let _ = write!(output, "{byte:02x}");
            output
        })
}

fn percentile(values: &mut [u128], percent: usize) -> u128 {
    values.sort_unstable();
    if values.is_empty() {
        return 0;
    }
    let index = (values.len() - 1) * percent / 100;
    values.get(index).copied().unwrap_or_default()
}

fn explain_object(value: &Value) -> Option<&Value> {
    value.as_array().and_then(|rows| rows.first())
}

fn execution_time_ms(value: &Value) -> f64 {
    explain_object(value)
        .and_then(|row| row.get("Execution Time"))
        .and_then(Value::as_f64)
        .unwrap_or_default()
}

fn plan_node_types(value: &Value) -> Vec<String> {
    fn collect(node: &Value, out: &mut Vec<String>) {
        if let Some(kind) = node.get("Node Type").and_then(Value::as_str) {
            out.push(kind.to_string());
        }
        if let Some(children) = node.get("Plans").and_then(Value::as_array) {
            for child in children {
                collect(child, out);
            }
        }
    }
    let mut out = Vec::new();
    if let Some(plan) = explain_object(value).and_then(|row| row.get("Plan")) {
        collect(plan, &mut out);
    }
    out
}

async fn assert_index_only_lookup(
    conn: &mut PgConnection,
    label: &str,
    sql: &str,
    first: Uuid,
    second: Option<Uuid>,
) -> Result<()> {
    let wrapped = format!("EXPLAIN (FORMAT JSON) {sql}");
    let plan: Value = match second {
        Some(second) => {
            sqlx::query_scalar(&wrapped)
                .bind(first)
                .bind(second)
                .fetch_one(&mut *conn)
                .await
        }
        None => {
            sqlx::query_scalar(&wrapped)
                .bind(first)
                .fetch_one(&mut *conn)
                .await
        }
    }
    .with_context(|| format!("EXPLAIN {label}"))?;
    let types = plan_node_types(&plan);
    ensure!(
        types.iter().any(|kind| kind.contains("Index Scan")),
        "{label}: expected an index scan, got {types:?}"
    );
    ensure!(
        !types.iter().any(|kind| kind == "Seq Scan"),
        "{label}: point lookup degraded to a sequential scan: {types:?}"
    );
    Ok(())
}

// 10k 节点种子按 hot 目录 → 深层链 → revision 回填 → 目标解析顺序线性展开；
// 拆分会隐藏各步共享的 workspace/physical-column 绑定。
#[allow(clippy::too_many_lines)]
async fn seed_ten_thousand_nodes(arm: &KernelArm, ws: Uuid) -> Result<(Uuid, Uuid, Uuid)> {
    let mut admin = arm.admin_connection().await?;
    let nodes = arm.nodes_qualified.as_str();
    let schema_q = holtfs_core::quote_pg_ident(&arm.schema);
    sqlx::query(&format!(
        "INSERT INTO {schema_q}.\"workspaces\" (id, name) VALUES ($1, 'plan-cache')"
    ))
    .bind(ws)
    .execute(&mut admin)
    .await
    .context("seed workspace")?;

    let hot = Uuid::new_v4();
    sqlx::query(&format!(
        "INSERT INTO {nodes} ({id}, {ws}, {parent}, {name}, {kind}) VALUES ($1, $2, NULL, 'hot', \
         'directory')",
        id = arm.nodes_id,
        ws = arm.nodes_workspace_id,
        parent = arm.nodes_parent_id,
        name = arm.nodes_name,
        kind = arm.nodes_kind,
    ))
    .bind(hot)
    .bind(ws)
    .execute(&mut admin)
    .await
    .context("seed hot directory")?;
    sqlx::query(&format!(
        "INSERT INTO {nodes} ({id}, {ws}, {parent}, {name}, {kind}) SELECT gen_random_uuid(), $1, \
         $2, 'hot-' || i || '.txt', 'file' FROM generate_series(1, 8000) AS i",
        id = arm.nodes_id,
        ws = arm.nodes_workspace_id,
        parent = arm.nodes_parent_id,
        name = arm.nodes_name,
        kind = arm.nodes_kind,
    ))
    .bind(ws)
    .bind(hot)
    .execute(&mut admin)
    .await
    .context("seed hot files")?;

    // 深层链：1999 个嵌套目录，验证深路径 / 父目录查找的计划形态。
    sqlx::query(&format!(
        "INSERT INTO {nodes} ({id}, {ws}, {parent}, {name}, {kind}) SELECT md5(i::text)::uuid, \
         $1, CASE WHEN i = 1 THEN NULL ELSE md5((i - 1)::text)::uuid END, 'd' || i, 'directory' \
         FROM generate_series(1, 1999) AS i",
        id = arm.nodes_id,
        ws = arm.nodes_workspace_id,
        parent = arm.nodes_parent_id,
        name = arm.nodes_name,
        kind = arm.nodes_kind,
    ))
    .bind(ws)
    .execute(&mut admin)
    .await
    .context("seed deep directory chain")?;

    let revisions = arm
        .revisions_qualified
        .as_deref()
        .context("managed arm must expose revisions")?;
    let revision_node = arm
        .revisions_node_id
        .as_deref()
        .context("managed arm must expose revisions.node_id")?;
    sqlx::query(&format!(
        "WITH inserted AS ( INSERT INTO {revisions} (id, {revision_node}, storage, content_text, \
         content_hash, size_bytes, mime_type, status, actor) SELECT gen_random_uuid(), n.{node}, \
         'inline', 'needle line ' || n.{name}, encode(sha256(convert_to('needle line ' || \
         n.{name}, 'UTF8')), 'hex'), octet_length('needle line ' || n.{name}), 'text/plain', \
         'committed', 'seed' FROM {nodes} n WHERE n.{ws} = $1 AND n.{parent} = $2 RETURNING id, \
         {revision_node} ) UPDATE {nodes} n SET {current} = inserted.id FROM inserted WHERE \
         n.{node} = inserted.{revision_node}",
        revisions = revisions,
        nodes = nodes,
        revision_node = revision_node,
        node = arm.nodes_id,
        name = arm.nodes_name,
        ws = arm.nodes_workspace_id,
        parent = arm.nodes_parent_id,
        current = arm.nodes_current_revision_id,
    ))
    .bind(ws)
    .bind(hot)
    .execute(&mut admin)
    .await
    .context("seed hot revisions")?;

    let target: Uuid = sqlx::query_scalar(&format!(
        "SELECT {} FROM {nodes} WHERE {} = $1 AND {} = 'hot-4242.txt'",
        arm.nodes_id, arm.nodes_workspace_id, arm.nodes_name
    ))
    .bind(ws)
    .fetch_one(&mut admin)
    .await
    .context("resolve seed write target")?;
    let total: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM {nodes} WHERE {} = $1",
        arm.nodes_workspace_id
    ))
    .bind(ws)
    .fetch_one(&mut admin)
    .await
    .context("count seeded nodes")?;
    ensure!(total == 10_000, "expected 10,000 seeded nodes, got {total}");
    let deep: Uuid = sqlx::query_scalar("SELECT md5('1000')::uuid")
        .fetch_one(&mut admin)
        .await
        .context("resolve deep chain leaf")?;
    Ok((hot, target, deep))
}

async fn plan_cache_samples(
    conn: &mut PgConnection,
    arm: &KernelArm,
    ws: Uuid,
    hot: Uuid,
    target: Uuid,
) -> Result<()> {
    let schema_q = holtfs_core::quote_pg_ident(&arm.schema);
    let find = format!("SELECT {schema_q}.\"op_find\"($1, $2, $3, $4)");
    let grep = format!("SELECT {schema_q}.\"op_grep\"($1, $2, $3, $4, $5, $6)");
    let write = format!("SELECT {schema_q}.\"op_write_content\"($1, $2::jsonb, $3::jsonb)");
    let revision = serde_json::to_value(NewRevision::inline_text(
        "plan cache body\nneedle",
        "text/plain",
    ))
    .context("serialize plan-cache revision")?;
    let ctx = json!({"actor": "agent:plan-cache/1"});

    for mode in ["auto", "force_generic_plan"] {
        sqlx::query(&format!("SET plan_cache_mode = '{mode}'"))
            .execute(&mut *conn)
            .await
            .context("set plan_cache_mode")?;
        let find_plan: Value =
            sqlx::query_scalar(&format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {find}"))
                .bind(ws)
                .bind(hot)
                .bind("hot-42*.txt")
                .bind(1_000_i64)
                .fetch_one(&mut *conn)
                .await
                .context("EXPLAIN op_find")?;
        let grep_plan: Value =
            sqlx::query_scalar(&format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {grep}"))
                .bind(ws)
                .bind(hot)
                .bind("needle line hot-4242.txt")
                .bind(false)
                .bind(1_000_i64)
                .bind(Option::<i64>::None)
                .fetch_one(&mut *conn)
                .await
                .context("EXPLAIN op_grep")?;

        // 写入计划样本放在可回滚事务里，避免污染 100 次基准的节点状态。
        sqlx::query("BEGIN").execute(&mut *conn).await?;
        let write_plan: Value =
            sqlx::query_scalar(&format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {write}"))
                .bind(target)
                .bind(revision.clone())
                .bind(ctx.clone())
                .fetch_one(&mut *conn)
                .await
                .context("EXPLAIN op_write_content")?;
        sqlx::query("ROLLBACK").execute(&mut *conn).await?;

        println!(
            "[plan-cache] mode={mode} find={:.3}ms types={:?}",
            execution_time_ms(&find_plan),
            plan_node_types(&find_plan)
        );
        println!(
            "[plan-cache] mode={mode} grep={:.3}ms types={:?}",
            execution_time_ms(&grep_plan),
            plan_node_types(&grep_plan)
        );
        println!(
            "[plan-cache] mode={mode} write={:.3}ms types={:?}",
            execution_time_ms(&write_plan),
            plan_node_types(&write_plan)
        );
    }
    sqlx::query("SET plan_cache_mode = 'auto'")
        .execute(&mut *conn)
        .await
        .context("restore plan_cache_mode")?;
    Ok(())
}

async fn bench_writes(adapter: &dyn DbAdapter, target: Uuid, label: &str) -> Result<Vec<u128>> {
    for warmup in 0..5 {
        adapter
            .write_content(
                target,
                NewRevision::inline_text(format!("warmup {warmup}"), "text/plain"),
                autonomous("bench-warmup"),
            )
            .await
            .with_context(|| format!("{label}: warmup write"))?;
    }
    let mut samples = Vec::with_capacity(100);
    for iteration in 0..100 {
        let revision = NewRevision::inline_text(format!("bench body {iteration}"), "text/plain");
        let start = Instant::now();
        adapter
            .write_content(target, revision, autonomous("bench"))
            .await
            .with_context(|| format!("{label}: benchmark write {iteration}"))?;
        samples.push(start.elapsed().as_nanos());
    }
    Ok(samples)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker for PostgreSQL 17 testcontainer"]
async fn pg17_plan_cache_ten_thousand_nodes() -> Result<()> {
    let container = Postgres::default()
        .with_tag("17.6-alpine")
        .start()
        .await
        .context("start postgres:17.6-alpine")?;
    let port = container.get_host_port_ipv4(5432).await?;
    let postgres_url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let arm = provision_arm(&postgres_url, KernelArmKind::Managed, "plan-cache").await?;
    let ws = Uuid::new_v4();
    let (hot, target, deep) = seed_ten_thousand_nodes(&arm, ws).await?;

    let mut plan_conn = arm.runtime_connection().await?;
    let nodes = arm.nodes_qualified.as_str();
    let point_sql = format!(
        "SELECT {id}, {ws}, {parent}, {name}, {kind}, current_revision_id, {deleted}, created_at, \
         modified_at FROM {nodes} WHERE {id} = $1",
        id = arm.nodes_id,
        ws = arm.nodes_workspace_id,
        parent = arm.nodes_parent_id,
        name = arm.nodes_name,
        deleted = arm.nodes_deleted_at,
        kind = arm.nodes_kind,
    );
    assert_index_only_lookup(&mut plan_conn, "node primary key", &point_sql, target, None).await?;
    assert_index_only_lookup(
        &mut plan_conn,
        "deep directory primary key",
        &point_sql,
        deep,
        None,
    )
    .await?;
    let parent_sql = format!(
        "SELECT {id} FROM {nodes} WHERE {ws} = $1 AND {parent} = $2 AND {deleted} IS NULL LIMIT 10",
        id = arm.nodes_id,
        ws = arm.nodes_workspace_id,
        parent = arm.nodes_parent_id,
        deleted = arm.nodes_deleted_at,
    );
    assert_index_only_lookup(
        &mut plan_conn,
        "parent directory children",
        &parent_sql,
        ws,
        Some(hot),
    )
    .await?;

    plan_cache_samples(&mut plan_conn, &arm, ws, hot, target).await?;

    let rust_pool = PgPoolOptions::new()
        .max_connections(10)
        .connect(&arm.runtime_url)
        .await
        .context("connect Rust benchmark pool")?;
    let rust = PostgresAdapter::from_pool_with_layout(rust_pool, &arm.schema, &arm.layout)
        .context("build Rust benchmark adapter")?;
    let kernel = arm.adapter.clone();

    let mut rust_samples = bench_writes(&rust, target, "rust").await?;
    let mut kernel_samples = bench_writes(&*kernel, target, "kernel").await?;
    let rust_p50 = percentile(&mut rust_samples, 50);
    let rust_p95 = percentile(&mut rust_samples, 95);
    let kernel_p50 = percentile(&mut kernel_samples, 50);
    let kernel_p95 = percentile(&mut kernel_samples, 95);
    println!(
        "[write-latency] Rust adapter P50={}us P95={}us; kernel adapter P50={}us P95={}us",
        rust_p50 / 1_000,
        rust_p95 / 1_000,
        kernel_p50 / 1_000,
        kernel_p95 / 1_000,
    );
    ensure!(
        kernel_p50 <= rust_p50,
        "kernel write P50 ({kernel_p50}ns) is slower than the Rust baseline ({rust_p50}ns)"
    );
    Ok(())
}

async fn read_text(adapter: &dyn DbAdapter, node: Uuid) -> Result<String> {
    let content = adapter
        .read_current(node, DbReadCtx::autonomous())
        .await
        .context("read current content")?;
    match content {
        CurrentContent::Versioned(revision) => match revision.content {
            RevisionContent::Inline { text } => Ok(text),
            RevisionContent::External { .. } => anyhow::bail!("expected inline content"),
        },
        CurrentContent::Unversioned(snapshot) => match snapshot.content {
            RevisionContent::Inline { text } => Ok(text),
            RevisionContent::External { .. } => anyhow::bail!("expected inline content"),
        },
    }
}

// 单 arm 的全链路脚本（tree/read/write/move/find/grep/delete/restore/undo/staging/
// upload/lease/host-tx）按依赖顺序线性展开；拆分会隐藏跨步骤共享的 workspace 状态。
#[allow(clippy::too_many_lines)]
async fn exercise_version_arm(arm: &KernelArm) -> Result<()> {
    let adapter = arm.adapter.as_ref();
    let schema_q = holtfs_core::quote_pg_ident(&arm.schema);
    let mut raw = arm.runtime_connection().await?;

    let generated: Uuid = sqlx::query_scalar(&format!("SELECT {schema_q}.\"_uuid_v7\"()"))
        .fetch_one(&mut raw)
        .await
        .context("_uuid_v7")?;
    ensure!(
        generated.get_version_num() == 7,
        "{}: _uuid_v7 returned version {}",
        arm.kind.label(),
        generated.get_version_num()
    );

    let ws = Uuid::new_v4();
    let docs = adapter
        .create_node(
            ws,
            None,
            "docs",
            NodeKind::Directory,
            None,
            autonomous("v-docs"),
        )
        .await
        .context("create docs directory")?;
    let file = adapter
        .create_node(
            ws,
            Some(docs.id),
            "a.txt",
            NodeKind::File,
            Some(NewRevision::inline_text("hello version v1", "text/plain")),
            autonomous("v-create"),
        )
        .await
        .context("create versioned file")?;
    let current = adapter
        .read_current(file.id, DbReadCtx::autonomous())
        .await
        .context("read initial revision")?;
    let CurrentContent::Versioned(initial) = current else {
        anyhow::bail!("{}: managed arm must be versioned", arm.kind.label());
    };
    let written = adapter
        .write_content(
            file.id,
            NewRevision::inline_text("hello version v2", "text/plain")
                .with_base_revision(initial.id),
            autonomous("v-write"),
        )
        .await
        .context("CAS write")?;
    let ContentWriteResult::Versioned(second) = written else {
        anyhow::bail!("{}: managed write must be versioned", arm.kind.label());
    };
    ensure!(
        second.base_revision_id == Some(initial.id),
        "{}: CAS base was not recorded",
        arm.kind.label()
    );

    let moved = adapter
        .move_node(file.id, Some(docs.id), "b.txt", autonomous("v-move"))
        .await
        .context("move file")?;
    ensure!(moved.name == "b.txt", "{}: move failed", arm.kind.label());
    let found = adapter
        .find(
            ws,
            Some(docs.id),
            "*.txt",
            NonZeroU64::new(10).expect("non-zero"),
            DbReadCtx::autonomous(),
        )
        .await
        .context("find file")?;
    ensure!(
        found.len() == 1
            && found
                .first()
                .is_some_and(|entry| entry.path.as_str() == "/docs/b.txt"),
        "{}: find returned {found:?}",
        arm.kind.label()
    );
    let hits = adapter
        .grep(
            ws,
            Some(docs.id),
            "hello",
            false,
            NonZeroU64::new(10).expect("non-zero"),
            DbReadCtx::autonomous(),
        )
        .await
        .context("grep file")?;
    ensure!(
        hits.len() == 1,
        "{}: grep returned {} hits",
        arm.kind.label(),
        hits.len()
    );

    let deleted = adapter
        .soft_delete(file.id, false, autonomous("v-delete"))
        .await
        .context("soft delete")?;
    ensure!(
        deleted == 1,
        "{}: soft delete affected {deleted}",
        arm.kind.label()
    );
    ensure!(
        adapter
            .get_node(ws, file.id, DbReadCtx::autonomous())
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "{}: deleted node stayed visible",
        arm.kind.label()
    );
    adapter
        .restore(file.id, autonomous("v-restore"))
        .await
        .context("restore")?;
    ensure!(
        adapter
            .get_node(ws, file.id, DbReadCtx::autonomous())
            .await
            .is_ok(),
        "{}: restore failed",
        arm.kind.label()
    );

    // undo_to（Abort 策略走 begin_batch/commit_batch）。
    let undo_ws = Uuid::new_v4();
    let undo_file = adapter
        .create_node(
            undo_ws,
            None,
            "undo.txt",
            NodeKind::File,
            Some(NewRevision::inline_text("undo v1", "text/plain")),
            autonomous("undo-create"),
        )
        .await
        .context("create undo file")?;
    let savepoint = savepoint(adapter, undo_ws).await.context("savepoint")?;
    adapter
        .write_content(
            undo_file.id,
            NewRevision::inline_text("undo v2", "text/plain"),
            autonomous("undo-write"),
        )
        .await
        .context("write after savepoint")?;
    let report = undo_to(
        adapter,
        undo_ws,
        &actor("undo"),
        &savepoint,
        UndoOpts::new().with_conflict_policy(ConflictPolicy::Abort),
    )
    .await
    .context("undo_to")?;
    ensure!(
        report.completed && report.conflicts.is_empty(),
        "{}: undo_to report drifted: {report:?}",
        arm.kind.label()
    );
    ensure!(
        read_text(adapter, undo_file.id).await? == "undo v1",
        "{}: undo_to did not restore the pre-watermark content",
        arm.kind.label()
    );

    // Staging（内核内层幂等键路径）。
    let stage_ws = Uuid::new_v4();
    let session = adapter
        .begin_staging(stage_ws, Duration::from_mins(5), autonomous("stage"))
        .await
        .context("begin staging")?;
    adapter
        .append_staged(
            session.id,
            Uuid::new_v4(),
            StagedOp::Mkdir {
                path: path("/staged")?,
                parents: false,
            },
            autonomous("stage-append"),
        )
        .await
        .context("append mkdir")?;
    adapter
        .append_staged(
            session.id,
            Uuid::new_v4(),
            StagedOp::Write {
                path: path("/staged/one.txt")?,
                revision: NewRevision::inline_text("staged body", "text/plain"),
            },
            autonomous("stage-append"),
        )
        .await
        .context("append write")?;
    let committed = adapter
        .commit_staged(session.id, autonomous("stage-commit"))
        .await
        .context("commit staging")?;
    ensure!(
        committed.operations.len() == 2,
        "{}: staging commit returned {} operations",
        arm.kind.label(),
        committed.operations.len()
    );

    // Upload（外部内容 envelope，不触达真实对象存储）。
    let upload_id = Uuid::new_v4();
    let payload = b"uploaded";
    let hash = sha256_hex(payload);
    let upload = NewUpload::builder()
        .id(upload_id)
        .workspace_id(ws)
        .path(path("/uploaded.bin")?)
        .staging_key(NewUpload::canonical_staging_key(ws, upload_id))
        .expected_hash(hash.clone())
        .expected_size(8)
        .mime_type("application/octet-stream".to_string())
        .expires_at(Utc::now() + chrono::Duration::minutes(5))
        .build();
    adapter
        .create_upload(upload, autonomous("upload-create"))
        .await
        .context("create upload")?;
    let revision = NewRevision::new(
        None,
        RevisionContent::External {
            content_key: format!("content/{hash}"),
        },
        hash,
        i64::try_from(payload.len()).context("payload length")?,
        "application/octet-stream".to_string(),
        RevisionStatus::Committed,
    );
    let result = adapter
        .commit_upload(upload_id, revision, autonomous("upload-commit"))
        .await
        .context("commit upload")?;
    ensure!(
        result.commit.revision_id.is_some(),
        "{}: managed upload result must carry a revision",
        arm.kind.label()
    );

    // Object lease + GC reference scan.
    let lease_key = format!("content/{}", "b".repeat(64));
    let created = Utc::now();
    let lease = ObjectLease::new(
        Uuid::new_v4(),
        ws,
        lease_key.clone(),
        created + chrono::Duration::minutes(5),
        created,
    );
    adapter
        .acquire_object_lease(lease.clone(), autonomous("lease"))
        .await
        .context("acquire lease")?;
    let referenced = adapter
        .referenced_object_keys(
            std::slice::from_ref(&lease_key),
            Utc::now(),
            DbReadCtx::autonomous(),
        )
        .await
        .context("referenced keys with lease")?;
    ensure!(
        referenced == vec![lease_key.clone()],
        "{}: live lease was not reported as referenced",
        arm.kind.label()
    );
    adapter
        .release_object_lease(lease.id, autonomous("lease-release"))
        .await
        .context("release lease")?;
    let unreferenced = adapter
        .referenced_object_keys(
            std::slice::from_ref(&lease_key),
            Utc::now(),
            DbReadCtx::autonomous(),
        )
        .await
        .context("referenced keys after release")?;
    ensure!(
        unreferenced.is_empty(),
        "{}: released lease stayed referenced",
        arm.kind.label()
    );

    // Host transaction rollback / commit.
    let host_ws = Uuid::new_v4();
    let mut host = PgConnection::connect(&arm.runtime_url)
        .await
        .context("connect host transaction")?;
    let mut tx = host.begin().await.context("begin host transaction")?;
    let rolled_back = adapter
        .create_node(
            host_ws,
            None,
            "rolled-back.txt",
            NodeKind::File,
            Some(NewRevision::inline_text("rollback", "text/plain")),
            OpCtx::in_host_tx(actor("host-rollback"), &mut *tx),
        )
        .await
        .context("create inside host transaction")?;
    tx.rollback().await.context("rollback host transaction")?;
    ensure!(
        adapter
            .get_node(host_ws, rolled_back.id, DbReadCtx::autonomous())
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "{}: host rollback did not erase the kernel write",
        arm.kind.label()
    );

    let mut tx = host.begin().await.context("begin host commit")?;
    let committed_node = adapter
        .create_node(
            host_ws,
            None,
            "committed.txt",
            NodeKind::File,
            Some(NewRevision::inline_text("commit", "text/plain")),
            OpCtx::in_host_tx(actor("host-commit"), &mut *tx),
        )
        .await
        .context("create before host commit")?;
    tx.commit().await.context("commit host transaction")?;
    ensure!(
        adapter
            .get_node(host_ws, committed_node.id, DbReadCtx::autonomous())
            .await
            .is_ok(),
        "{}: host commit did not persist the kernel write",
        arm.kind.label()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker for PostgreSQL 15/16/17 testcontainers"]
async fn pg15_pg16_pg17_kernel_regression() -> Result<()> {
    let mut containers = Vec::new();
    for tag in ["15-alpine", "16-alpine", "17.6-alpine"] {
        let container = Postgres::default()
            .with_tag(tag)
            .start()
            .await
            .with_context(|| format!("start postgres:{tag}"))?;
        let port = container.get_host_port_ipv4(5432).await?;
        let postgres_url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
        let arm = provision_arm(&postgres_url, KernelArmKind::Managed, tag).await?;
        exercise_version_arm(&arm)
            .await
            .with_context(|| format!("postgres:{tag} kernel regression"))?;
        println!("[versions] postgres:{tag} kernel regression passed");
        containers.push(container);
    }
    Ok(())
}
