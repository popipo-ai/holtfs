//! PostgreSQL 后端的契约行为测试——与 `sqlite.rs` 测试同一套件形状，
//! 同一组行为断言跑在真实 PG 上（testcontainers 不可用则用本地实例）。
//!
//! 需要环境变量 `HOLTFS_TEST_PG_URL`（如
//! `postgres://postgres:postgres@127.0.0.1:54399/postgres`）。未设置时测试
//! 跳过（CI 用 service container 提供，见 1.6）。

use holtfs_core::{
    Actor, DbAdapter, ErrorCode, NewRevision, NodeKind, OpCtx, OpFilter, OpKind, WorkspacePath,
};
use holtfs_db::PostgresAdapter;

/// 连接到测试 PG 并迁移到干净 schema。未配置 `HOLTFS_TEST_PG_URL` 时返回 None（跳过）。
async fn fresh() -> Option<PostgresAdapter> {
    let url = std::env::var("HOLTFS_TEST_PG_URL").ok()?;
    let schema = format!("holtfs_test_{}", uuid::Uuid::new_v4().simple());
    // 先建 schema 再迁移
    {
        sqlx::any::install_default_drivers();
        let mut c = sqlx::any::AnyConnectOptions::from_str(&url)
            .expect("parse url")
            .connect()
            .await
            .expect("connect pg");
        sqlx::Executor::execute(&mut c, format!("CREATE SCHEMA {schema}").as_str())
            .await
            .expect("create schema");
        holtfs_schema::migrate(&mut c, holtfs_core::Dialect::Postgres, &schema)
            .await
            .expect("migrate pg");
    }
    Some(
        PostgresAdapter::connect(&url, &schema)
            .await
            .expect("adapter connect"),
    )
}

use std::str::FromStr as _;

use sqlx::ConnectOptions as _;

fn ctx() -> OpCtx<'static> {
    OpCtx::autonomous(Actor::agent("test-session", "test-turn"))
}

#[tokio::test]
async fn pg_path_resolution_and_uniqueness_contract() {
    let Some(a) = fresh().await else {
        eprintln!("HOLTFS_TEST_PG_URL not set, skipping");
        return;
    };
    let ws = uuid::Uuid::new_v4();

    let docs = a
        .create_node(ws, None, "docs", NodeKind::Directory, None, ctx())
        .await
        .expect("mkdir docs");
    let f1 = a
        .create_node(
            ws,
            Some(docs.id),
            "a.md",
            NodeKind::File,
            Some(NewRevision::inline_text("hello", "text/markdown")),
            ctx(),
        )
        .await
        .expect("create a.md");

    // 根级重复（parent NULL，NULLS NOT DISTINCT）拒绝
    let err = a
        .create_node(ws, None, "docs", NodeKind::Directory, None, ctx())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AlreadyExists, "root dup must reject");

    // 同级重复拒绝
    let err = a
        .create_node(
            ws,
            Some(docs.id),
            "a.md",
            NodeKind::File,
            Some(NewRevision::inline_text("x", "text/markdown")),
            ctx(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AlreadyExists, "child dup must reject");

    // 跨父同名放行
    a.create_node(
        ws,
        None,
        "a.md",
        NodeKind::File,
        Some(NewRevision::inline_text("root", "text/markdown")),
        ctx(),
    )
    .await
    .expect("same name at root ok");

    // 跨 workspace 同名放行
    let ws2 = uuid::Uuid::new_v4();
    a.create_node(ws2, None, "docs", NodeKind::Directory, None, ctx())
        .await
        .expect("same name other ws ok");

    // 软删后重建
    a.soft_delete(f1.id, false, ctx())
        .await
        .expect("soft delete");
    a.create_node(
        ws,
        Some(docs.id),
        "a.md",
        NodeKind::File,
        Some(NewRevision::inline_text("v2", "text/markdown")),
        ctx(),
    )
    .await
    .expect("recreate after soft-delete ok");

    // 活行仍拦截
    let err = a
        .create_node(
            ws,
            Some(docs.id),
            "a.md",
            NodeKind::File,
            Some(NewRevision::inline_text("v3", "text/markdown")),
            ctx(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err.code,
        ErrorCode::AlreadyExists,
        "live row must still block"
    );

    // 路径解析
    let found = a
        .resolve_path(ws, &WorkspacePath::new("/docs/a.md").unwrap())
        .await
        .expect("resolve /docs/a.md");
    assert_eq!(found.name, "a.md");
}

#[tokio::test]
async fn pg_write_revision_cas_and_oplog() {
    let Some(a) = fresh().await else {
        eprintln!("HOLTFS_TEST_PG_URL not set, skipping");
        return;
    };
    let ws = uuid::Uuid::new_v4();
    let f = a
        .create_node(
            ws,
            None,
            "f.md",
            NodeKind::File,
            Some(NewRevision::inline_text("v1", "text/markdown")),
            ctx(),
        )
        .await
        .expect("create");
    let cur = a.read_current(f.id).await.expect("read_current");

    let r2 = a
        .write_revision(
            f.id,
            NewRevision::inline_text("v2", "text/markdown").with_base_revision(cur.id),
            ctx(),
        )
        .await
        .expect("write v2");
    assert_eq!(r2.base_revision_id, Some(cur.id));

    let err = a
        .write_revision(
            f.id,
            NewRevision::inline_text("v3", "text/markdown").with_base_revision(cur.id),
            ctx(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "stale base must conflict");

    let ops = a
        .query_ops(ws, OpFilter::new().with_node(f.id))
        .await
        .expect("query ops");
    assert_eq!(ops.len(), 2, "expected create + write entries, got {ops:?}");
    assert_eq!(ops[0].op, OpKind::Write);
    assert_eq!(ops[1].op, OpKind::Create);
}

#[tokio::test]
async fn pg_idempotency_replay_and_conflict() {
    let Some(a) = fresh().await else {
        eprintln!("HOLTFS_TEST_PG_URL not set, skipping");
        return;
    };
    let ws = uuid::Uuid::new_v4();
    let f = a
        .create_node(
            ws,
            None,
            "f.md",
            NodeKind::File,
            Some(NewRevision::inline_text("v1", "text/markdown")),
            ctx(),
        )
        .await
        .expect("create");
    let cur = a.read_current(f.id).await.expect("read_current");

    let idem_ctx = || ctx().with_idempotency_key("req-123");
    let w1 = a
        .write_revision(
            f.id,
            NewRevision::inline_text("v2", "text/markdown").with_base_revision(cur.id),
            idem_ctx(),
        )
        .await
        .expect("write with idem key");
    let w2 = a
        .write_revision(
            f.id,
            NewRevision::inline_text("v2", "text/markdown").with_base_revision(cur.id),
            idem_ctx(),
        )
        .await
        .expect("replay same key same fingerprint");
    assert_eq!(w1.id, w2.id, "replay must return first revision");

    let err = a
        .write_revision(
            f.id,
            NewRevision::inline_text("DIFFERENT content", "text/markdown")
                .with_base_revision(cur.id),
            idem_ctx(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::IdempotencyConflict);
}

#[tokio::test]
async fn pg_move_find_grep_softdelete_restore() {
    let Some(a) = fresh().await else {
        eprintln!("HOLTFS_TEST_PG_URL not set, skipping");
        return;
    };
    let ws = uuid::Uuid::new_v4();
    let src = a
        .create_node(ws, None, "src", NodeKind::Directory, None, ctx())
        .await
        .expect("mkdir src");
    let dst = a
        .create_node(ws, None, "dst", NodeKind::Directory, None, ctx())
        .await
        .expect("mkdir dst");
    let f = a
        .create_node(
            ws,
            Some(src.id),
            "m.md",
            NodeKind::File,
            Some(NewRevision::inline_text(
                "hello world\nsecond line",
                "text/markdown",
            )),
            ctx(),
        )
        .await
        .expect("create");

    let moved = a
        .move_node(f.id, Some(dst.id), "moved.md", ctx())
        .await
        .expect("mv");
    assert_eq!(moved.name, "moved.md");
    let found = a
        .resolve_path(ws, &WorkspacePath::new("/dst/moved.md").unwrap())
        .await
        .expect("resolve after move");
    assert_eq!(found.id, f.id);

    let hits = a.find(ws, None, "*.md").await.expect("find *.md");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path.as_str(), "/dst/moved.md");

    let g = a.grep(ws, None, "second", false).await.expect("grep");
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].line_number, 2);

    let gi = a.grep(ws, None, "HELLO", true).await.expect("grep -i");
    assert_eq!(gi.len(), 1);

    // 软删 + 恢复
    let err = a.soft_delete(dst.id, false, ctx()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::NotEmpty);
    let n = a
        .soft_delete(dst.id, true, ctx())
        .await
        .expect("recursive rm");
    assert!(n >= 2);
    a.restore(dst.id, ctx()).await.expect("restore");
    let back = a
        .resolve_path(ws, &WorkspacePath::new("/dst").unwrap())
        .await;
    assert!(back.is_ok());
}
