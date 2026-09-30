//! SQLite 后端的契约行为测试。
//!
//! 固化 spike-sqlite-unique-nulls 的 10 断言 + 写路径幂等/CAS 用例。
//! 用真实内存 SQLite 库（`sqlite::memory:`），经 holtfs-schema 的 migrate 建表。

use std::{num::NonZeroU64, str::FromStr as _};

use holtfs_core::{
    Actor, ContentOwnership, ContentWriteResult, CurrentContent, DbAdapter, DbReadCtx, ErrorCode,
    IntegrityStatus, NewRevision, NodeKind, OpCtx, OpFilter, OpKind, Revision, WorkspacePath,
};
use holtfs_db::SqliteAdapter;
use sqlx::ConnectOptions as _;

/// full 档位的两态解包（SQLite 恒 managed/full）：Unversioned 分支在本套件不可达。
fn versioned_content(content: CurrentContent) -> Revision {
    match content {
        CurrentContent::Versioned(revision) => revision,
        CurrentContent::Unversioned(_) => panic!("SQLite contract fixtures are always full"),
    }
}

fn versioned_write(result: ContentWriteResult) -> Revision {
    match result {
        ContentWriteResult::Versioned(revision) => revision,
        ContentWriteResult::Unversioned(_) => panic!("SQLite contract fixtures are always full"),
    }
}

async fn fresh() -> SqliteAdapter {
    fresh_with_url().await.1
}

async fn fresh_with_url() -> (String, SqliteAdapter) {
    // 共享内存库：migrate 与 adapter 用同一个 URI，跨连接可见。
    // 每个 fresh() 用唯一库名——同一测试二进制的并发测试若共享库名会在
    // 同一内存库上互相锁死（SQLITE_LOCKED / deadlock）。
    let url = format!(
        "sqlite:file:holtfs_{}?mode=memory&cache=shared",
        uuid::Uuid::new_v4().simple()
    );
    sqlx::any::install_default_drivers();
    let mut c = sqlx::any::AnyConnectOptions::from_str(&url)
        .expect("parse url")
        .connect()
        .await
        .expect("connect shared");
    holtfs_schema::migrate(&mut c, holtfs_core::Dialect::Sqlite, "holtfs")
        .await
        .expect("migrate shared");
    let adapter = SqliteAdapter::connect(&url).await.expect("adapter connect");
    (url, adapter)
}

fn ctx() -> OpCtx<'static> {
    OpCtx::autonomous(Actor::agent("test-session", "test-turn").expect("valid actor"))
}

#[tokio::test]
async fn path_resolution_and_uniqueness_contract() {
    let a = fresh().await;
    let ws = uuid::Uuid::new_v4();

    // 基线：根目录 + 子文件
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

    // 根级重复（parent NULL）拒绝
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

    // 跨父同名放行（根级再建 a.md）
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
        .resolve_path(
            ws,
            &WorkspacePath::new("/docs/a.md").unwrap(),
            DbReadCtx::autonomous(),
        )
        .await
        .expect("resolve /docs/a.md");
    assert_eq!(found.name, "a.md");
    let missing = a
        .resolve_path(
            ws,
            &WorkspacePath::new("/docs/nope.md").unwrap(),
            DbReadCtx::autonomous(),
        )
        .await;
    assert!(missing.is_err_and(|e| e.code == ErrorCode::NotFound));
}

#[tokio::test]
async fn write_content_cas_and_oplog() {
    let a = fresh().await;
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
    let cur = versioned_content(
        a.read_current(f.id, DbReadCtx::autonomous())
            .await
            .expect("read_current"),
    );

    // CAS 正确 base：写 v2
    let r2 = versioned_write(
        a.write_content(
            f.id,
            NewRevision::inline_text("v2", "text/markdown").with_base_revision(cur.id),
            ctx(),
        )
        .await
        .expect("write v2"),
    );
    assert_eq!(r2.base_revision_id, Some(cur.id));

    // CAS 错误 base（仍用 r1）：冲突
    let err = a
        .write_content(
            f.id,
            NewRevision::inline_text("v3", "text/markdown").with_base_revision(cur.id),
            ctx(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "stale base must conflict");

    // op log：create + write 各一条
    let ops = a
        .query_ops(ws, OpFilter::new().with_node(f.id), DbReadCtx::autonomous())
        .await
        .expect("query ops");
    assert_eq!(ops.len(), 2, "expected create + write entries, got {ops:?}");
    assert_eq!(ops[0].op, OpKind::Write); // created_at DESC，最新在前
    assert_eq!(ops[1].op, OpKind::Create);
}

#[tokio::test]
async fn revision_metadata_missing_row_uses_v1_compatibility_defaults() {
    let (url, adapter) = fresh_with_url().await;
    let workspace = uuid::Uuid::new_v4();
    let file = adapter
        .create_node(
            workspace,
            None,
            "legacy.md",
            NodeKind::File,
            Some(NewRevision::inline_text("legacy", "text/markdown")),
            ctx(),
        )
        .await
        .expect("create revision with metadata");
    let revision = versioned_content(
        adapter
            .read_current(file.id, DbReadCtx::autonomous())
            .await
            .expect("read current revision"),
    );

    let mut connection = sqlx::any::AnyConnectOptions::from_str(&url)
        .expect("parse shared URL")
        .connect()
        .await
        .expect("connect shared database");
    sqlx::query("DELETE FROM holtfs_revision_metadata WHERE revision_id=?")
        .bind(revision.id.to_string())
        .execute(&mut connection)
        .await
        .expect("remove metadata to simulate a v1 compatibility row");

    let compatible = versioned_content(
        adapter
            .read_current(file.id, DbReadCtx::autonomous())
            .await
            .expect("missing metadata must use compatibility defaults"),
    );
    assert_eq!(compatible.integrity_status, IntegrityStatus::Verified);
    assert_eq!(compatible.content_ownership, ContentOwnership::Managed);
}

#[tokio::test]
async fn idempotency_replay_and_conflict() {
    let a = fresh().await;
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
    let cur = versioned_content(
        a.read_current(f.id, DbReadCtx::autonomous())
            .await
            .expect("read_current"),
    );

    // 同键同指纹重放：返回首次 revision，不产生新 revision
    let idem_ctx = || ctx().with_idempotency_key("req-123");
    let w1 = versioned_write(
        a.write_content(
            f.id,
            NewRevision::inline_text("v2", "text/markdown").with_base_revision(cur.id),
            idem_ctx(),
        )
        .await
        .expect("write with idem key"),
    );
    // 重放（同键、同 base、同 hash → 同指纹）
    let w2 = versioned_write(
        a.write_content(
            f.id,
            NewRevision::inline_text("v2", "text/markdown").with_base_revision(cur.id),
            idem_ctx(),
        )
        .await
        .expect("replay same key same fingerprint"),
    );
    assert_eq!(w1.id, w2.id, "replay must return first revision");

    // 同键异指纹：conflict
    let err = a
        .write_content(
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
async fn move_and_find_and_grep() {
    let a = fresh().await;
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

    // mv
    let moved = a
        .move_node(f.id, Some(dst.id), "moved.md", ctx())
        .await
        .expect("mv");
    assert_eq!(moved.name, "moved.md");
    assert_eq!(moved.parent_id, Some(dst.id));
    let found = a
        .resolve_path(
            ws,
            &WorkspacePath::new("/dst/moved.md").unwrap(),
            DbReadCtx::autonomous(),
        )
        .await
        .expect("resolve after move");
    assert_eq!(found.id, f.id);

    // find（glob）
    let hits = a
        .find(
            ws,
            None,
            "*.md",
            NonZeroU64::new(100).unwrap_or(NonZeroU64::MIN),
            DbReadCtx::autonomous(),
        )
        .await
        .expect("find *.md");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path.as_str(), "/dst/moved.md");
    let wrong_case = a
        .find(
            ws,
            None,
            "*.MD",
            NonZeroU64::new(100).unwrap_or(NonZeroU64::MIN),
            DbReadCtx::autonomous(),
        )
        .await
        .expect("case-sensitive find");
    assert!(wrong_case.is_empty(), "basename glob is case-sensitive");
    let invalid_glob = a
        .find(
            ws,
            None,
            "dst/*.md",
            NonZeroU64::new(100).unwrap_or(NonZeroU64::MIN),
            DbReadCtx::autonomous(),
        )
        .await
        .expect_err("find -name glob must reject path separators");
    assert_eq!(invalid_glob.code, ErrorCode::InvalidInput);

    // grep（内容子串 + 行号）
    let g = a
        .grep(
            ws,
            None,
            "second",
            false,
            NonZeroU64::new(100).unwrap_or(NonZeroU64::MIN),
            DbReadCtx::autonomous(),
        )
        .await
        .expect("grep");
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].path.as_str(), "/dst/moved.md");
    assert_eq!(g[0].line_number, 2);
    assert_eq!(g[0].line, "second line");

    // grep -i
    let gi = a
        .grep(
            ws,
            None,
            "HELLO",
            true,
            NonZeroU64::new(100).unwrap_or(NonZeroU64::MIN),
            DbReadCtx::autonomous(),
        )
        .await
        .expect("grep -i");
    assert_eq!(gi.len(), 1);
    assert_eq!(gi[0].path.as_str(), "/dst/moved.md");
}

#[tokio::test]
async fn soft_delete_recursive_and_restore() {
    let a = fresh().await;
    let ws = uuid::Uuid::new_v4();
    let d = a
        .create_node(ws, None, "d", NodeKind::Directory, None, ctx())
        .await
        .expect("mkdir");
    a.create_node(
        ws,
        Some(d.id),
        "x.md",
        NodeKind::File,
        Some(NewRevision::inline_text("x", "text/plain")),
        ctx(),
    )
    .await
    .expect("create x");
    let independently_deleted = a
        .create_node(
            ws,
            Some(d.id),
            "old.md",
            NodeKind::File,
            Some(NewRevision::inline_text("old", "text/plain")),
            ctx(),
        )
        .await
        .expect("create independently deleted child");
    a.soft_delete(independently_deleted.id, false, ctx())
        .await
        .expect("delete child before parent batch");

    // 非递归删除非空目录 → not_empty
    let err = a.soft_delete(d.id, false, ctx()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::NotEmpty);

    // 递归删除
    let n = a
        .soft_delete(d.id, true, ctx())
        .await
        .expect("recursive rm");
    assert!(n >= 2, "should delete dir + child, got {n}");
    let gone = a
        .resolve_path(
            ws,
            &WorkspacePath::new("/d/x.md").unwrap(),
            DbReadCtx::autonomous(),
        )
        .await;
    assert!(gone.is_err_and(|e| e.code == ErrorCode::NotFound));

    // 恢复
    a.restore(d.id, ctx()).await.expect("restore");
    let back = a
        .resolve_path(
            ws,
            &WorkspacePath::new("/d").unwrap(),
            DbReadCtx::autonomous(),
        )
        .await;
    assert!(back.is_ok(), "restore should bring /d back");
    let child = a
        .resolve_path(
            ws,
            &WorkspacePath::new("/d/x.md").unwrap(),
            DbReadCtx::autonomous(),
        )
        .await;
    assert!(
        child.is_ok(),
        "restoring a recursively deleted directory restores its subtree"
    );
    let old_child = a
        .resolve_path(
            ws,
            &WorkspacePath::new("/d/old.md").unwrap(),
            DbReadCtx::autonomous(),
        )
        .await;
    assert!(
        old_child.is_err_and(|error| error.code == ErrorCode::NotFound),
        "restore must not revive a child deleted before the parent batch"
    );
}

#[tokio::test]
async fn tree_kind_workspace_and_cycle_invariants() {
    let a = fresh().await;
    let ws = uuid::Uuid::new_v4();
    let other_ws = uuid::Uuid::new_v4();
    let file = a
        .create_node(
            ws,
            None,
            "file.txt",
            NodeKind::File,
            Some(NewRevision::inline_text("content", "text/plain")),
            ctx(),
        )
        .await
        .expect("create file");
    let other_dir = a
        .create_node(other_ws, None, "other", NodeKind::Directory, None, ctx())
        .await
        .expect("create other workspace dir");

    let child_of_file = a
        .create_node(ws, Some(file.id), "child", NodeKind::Directory, None, ctx())
        .await
        .expect_err("file cannot be a parent");
    assert_eq!(child_of_file.code, ErrorCode::WrongKind);

    let cross_workspace = a
        .create_node(
            ws,
            Some(other_dir.id),
            "child",
            NodeKind::Directory,
            None,
            ctx(),
        )
        .await
        .expect_err("parent must belong to workspace");
    assert_eq!(cross_workspace.code, ErrorCode::InvalidInput);

    let parent = a
        .create_node(ws, None, "parent", NodeKind::Directory, None, ctx())
        .await
        .expect("create parent");
    let child = a
        .create_node(
            ws,
            Some(parent.id),
            "child",
            NodeKind::Directory,
            None,
            ctx(),
        )
        .await
        .expect("create child");
    let cycle = a
        .move_node(parent.id, Some(child.id), "parent", ctx())
        .await
        .expect_err("tree cycle must fail");
    assert_eq!(cycle.code, ErrorCode::InvalidInput);
}

#[tokio::test]
async fn concurrent_create_and_idempotency_are_serialized() {
    let adapter = fresh().await;
    let workspace = uuid::Uuid::new_v4();

    let first = adapter.create_node(
        workspace,
        None,
        "race.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("same", "text/plain")),
        ctx(),
    );
    let second = adapter.create_node(
        workspace,
        None,
        "race.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("same", "text/plain")),
        ctx(),
    );
    let (first, second) = tokio::join!(first, second);
    let results = [first, second];
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| result
                .as_ref()
                .is_err_and(|error| error.code == ErrorCode::AlreadyExists))
            .count(),
        1
    );

    let idem_first = adapter.create_node(
        workspace,
        None,
        "idempotent.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("same", "text/plain")),
        ctx().with_idempotency_key("concurrent-idempotency"),
    );
    let idem_second = adapter.create_node(
        workspace,
        None,
        "idempotent.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("same", "text/plain")),
        ctx().with_idempotency_key("concurrent-idempotency"),
    );
    let (first, second) = tokio::join!(idem_first, idem_second);
    let first = first.expect("first idempotent create");
    let second = second.expect("concurrent replay");
    assert_eq!(first.id, second.id, "same request must replay first result");

    let root = adapter
        .create_node(
            workspace,
            None,
            "delete-create-race",
            NodeKind::Directory,
            None,
            ctx(),
        )
        .await
        .expect("create race root");
    let deleting = adapter.soft_delete(root.id, true, ctx());
    let creating = adapter.create_node(
        workspace,
        Some(root.id),
        "late-child.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("late", "text/plain")),
        ctx(),
    );
    let (deleted, created) = tokio::join!(deleting, creating);
    deleted.expect("recursive delete in create race");
    if let Err(error) = created {
        assert_eq!(error.code, ErrorCode::NotFound);
    }
    let live_child = adapter
        .resolve_path(
            workspace,
            &WorkspacePath::new("/delete-create-race/late-child.txt").unwrap(),
            DbReadCtx::autonomous(),
        )
        .await;
    assert!(
        live_child.is_err_and(|error| error.code == ErrorCode::NotFound),
        "recursive delete must not leave a live child under its deleted parent"
    );
}

#[tokio::test]
async fn node_idempotency_replays_the_original_snapshot() {
    let adapter = fresh().await;
    let workspace = uuid::Uuid::new_v4();
    let original = adapter
        .create_node(
            workspace,
            None,
            "original",
            NodeKind::Directory,
            None,
            ctx().with_idempotency_key("create-snapshot"),
        )
        .await
        .expect("create idempotent node");
    adapter
        .move_node(original.id, None, "renamed", ctx())
        .await
        .expect("mutate node after original result");
    let replay = adapter
        .create_node(
            workspace,
            None,
            "original",
            NodeKind::Directory,
            None,
            ctx().with_idempotency_key("create-snapshot"),
        )
        .await
        .expect("replay original create result");
    assert_eq!(replay, original, "replay must preserve the first snapshot");
}

#[tokio::test]
async fn lookup_write_result_is_full_profile_only() {
    // SQLite 恒 managed/full（0014 D2）：profile 专用的回执预查直接拒绝（0022 Phase 3）。
    let adapter = fresh().await;
    let error = adapter
        .lookup_write_result(
            uuid::Uuid::new_v4(),
            "some-key",
            "fingerprint",
            DbReadCtx::autonomous(),
        )
        .await
        .expect_err("full adapter must reject the current_only pre-check port");
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert_eq!(adapter.revision_chain(), holtfs_core::RevisionChain::Full);
}
