//! P1 database namespace, revision, search, move, and concurrency contracts.

use std::{num::NonZeroU64, str::FromStr as _};

use anyhow::{Context as _, Result, bail, ensure};
use holtfs_core::{
    ContentOwnership, ContentWriteResult, CurrentContent, DbAdapter, DbReadCtx, ErrorCode,
    IntegrityStatus, NewRevision, NodeKind, OpFilter, RevisionChain, RevisionContent,
    RevisionStatus,
};
use sqlx::ConnectOptions as _;
use uuid::Uuid;

use crate::{db_v2::db_v2_state_machine_contract, support::*};

#[derive(Debug)]
pub(crate) struct DbFixture {
    pub(crate) workspace: Uuid,
    pub(crate) docs_id: Uuid,
    pub(crate) file_id: Uuid,
    /// full 档的首次 revision id；current_only 档恒为 `None`（无 revision 身份）。
    pub(crate) first_revision_id: Option<Uuid>,
}

pub(crate) async fn provision_db_fixture(db: &dyn DbAdapter) -> Result<DbFixture> {
    let workspace = Uuid::new_v4();
    let docs = db
        .create_node(workspace, None, "docs", NodeKind::Directory, None, op_ctx())
        .await
        .context("create contract directory")?;
    let file = db
        .create_node(
            workspace,
            Some(docs.id),
            "contract.md",
            NodeKind::File,
            Some(NewRevision::inline_text(
                "first line\nSearch Target",
                "text/markdown",
            )),
            op_ctx(),
        )
        .await
        .context("create contract file")?;
    let first = db
        .read_current(file.id, DbReadCtx::autonomous())
        .await
        .context("read first revision")?;
    let first_revision_id = match first {
        CurrentContent::Versioned(revision) => Some(revision.id),
        // current_only：目录/文件创建成功、读当前内容返回无版本快照（R2/R3 前置证据）。
        CurrentContent::Unversioned(snapshot) => {
            ensure!(
                snapshot.content_hash == migration_checksum("first line\nSearch Target"),
                "current_only snapshot lost the first write's content hash"
            );
            None
        }
    };
    Ok(DbFixture {
        workspace,
        docs_id: docs.id,
        file_id: file.id,
        first_revision_id,
    })
}

// 单函数保持“树命名空间不变量”作为同一后端无关契约叙事，避免拆分后遗漏任一方言。
#[allow(clippy::too_many_lines)]
pub(crate) async fn db_namespace_contract(db: &dyn DbAdapter, fixture: &DbFixture) -> Result<()> {
    let Err(duplicate) = db
        .create_node(
            fixture.workspace,
            None,
            "docs",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
    else {
        bail!("duplicate directory unexpectedly succeeded");
    };
    ensure!(
        duplicate.code == ErrorCode::AlreadyExists,
        "duplicate name returned {}",
        duplicate.code
    );

    let Err(duplicate_child) = db
        .create_node(
            fixture.workspace,
            Some(fixture.docs_id),
            "contract.md",
            NodeKind::File,
            Some(NewRevision::inline_text("duplicate", "text/markdown")),
            op_ctx(),
        )
        .await
    else {
        bail!("duplicate child unexpectedly succeeded");
    };
    ensure!(
        duplicate_child.code == ErrorCode::AlreadyExists,
        "duplicate child returned {}",
        duplicate_child.code
    );
    db.create_node(
        fixture.workspace,
        None,
        "contract.md",
        NodeKind::File,
        Some(NewRevision::inline_text("root", "text/markdown")),
        op_ctx(),
    )
    .await
    .context("allow same name under another parent")?;
    let other_workspace = Uuid::new_v4();
    let other_docs = db
        .create_node(
            other_workspace,
            None,
            "docs",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
        .context("allow same root name in another workspace")?;

    let Err(file_without_revision) = db
        .create_node(
            fixture.workspace,
            Some(fixture.docs_id),
            "empty-file",
            NodeKind::File,
            None,
            op_ctx(),
        )
        .await
    else {
        bail!("file without initial revision unexpectedly succeeded");
    };
    ensure!(
        file_without_revision.code == ErrorCode::InvalidInput,
        "file without revision returned {}",
        file_without_revision.code
    );
    let Err(child_of_file) = db
        .create_node(
            fixture.workspace,
            Some(fixture.file_id),
            "child",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
    else {
        bail!("child under file unexpectedly succeeded");
    };
    ensure!(
        child_of_file.code == ErrorCode::WrongKind,
        "child under file returned {}",
        child_of_file.code
    );
    let Err(cross_workspace_parent) = db
        .create_node(
            fixture.workspace,
            Some(other_docs.id),
            "cross-workspace",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
    else {
        bail!("cross-workspace parent unexpectedly succeeded");
    };
    ensure!(
        cross_workspace_parent.code == ErrorCode::InvalidInput,
        "cross-workspace parent returned {}",
        cross_workspace_parent.code
    );

    let resolved = db
        .resolve_path(
            fixture.workspace,
            &path("/docs/contract.md")?,
            DbReadCtx::autonomous(),
        )
        .await
        .context("resolve contract path")?;
    ensure!(
        resolved.id == fixture.file_id,
        "resolved the wrong contract file"
    );
    let Err(missing) = db
        .resolve_path(
            fixture.workspace,
            &path("/docs/missing.md")?,
            DbReadCtx::autonomous(),
        )
        .await
    else {
        bail!("missing path unexpectedly resolved");
    };
    ensure!(
        missing.code == ErrorCode::NotFound,
        "missing path returned {}",
        missing.code
    );

    let idempotent_dir = db
        .create_node(
            fixture.workspace,
            None,
            "idempotent-dir",
            NodeKind::Directory,
            None,
            idempotent_ctx("create-directory"),
        )
        .await
        .context("create idempotent directory")?;
    let replayed_dir = db
        .create_node(
            fixture.workspace,
            None,
            "idempotent-dir",
            NodeKind::Directory,
            None,
            idempotent_ctx("create-directory"),
        )
        .await
        .context("replay idempotent directory create")?;
    ensure!(
        idempotent_dir.id == replayed_dir.id,
        "create replay changed node identity"
    );
    db.move_node(idempotent_dir.id, None, "idempotent-dir-renamed", op_ctx())
        .await
        .context("mutate idempotent create result")?;
    let historical_dir = db
        .create_node(
            fixture.workspace,
            None,
            "idempotent-dir",
            NodeKind::Directory,
            None,
            idempotent_ctx("create-directory"),
        )
        .await
        .context("replay create after later mutation")?;
    ensure!(
        historical_dir == idempotent_dir,
        "create replay did not return the original node snapshot"
    );
    Ok(())
}

// 单函数保持「revision 链契约」作为同一后端无关叙事（CAS/幂等/provenance 同处可视）。
#[allow(clippy::too_many_lines)]
pub(crate) async fn db_revision_contract(db: &dyn DbAdapter, fixture: &DbFixture) -> Result<()> {
    let first_revision_id = fixture
        .first_revision_id
        .context("full profile fixture carries a revision id")?;
    let first = db
        .read_revision(first_revision_id, DbReadCtx::autonomous())
        .await
        .context("read initial revision provenance")?;
    ensure!(
        first.integrity_status == IntegrityStatus::Verified
            && first.content_ownership == ContentOwnership::Managed,
        "ordinary revision did not default to verified+managed"
    );

    let idempotent_ctx = || op_ctx().with_idempotency_key("contract-write");
    let second = db
        .write_content(
            fixture.file_id,
            NewRevision::inline_text("second line\nSearch Target", "text/markdown")
                .with_base_revision(first_revision_id),
            idempotent_ctx(),
        )
        .await
        .context("write second revision")?;
    let second = expect_versioned_write(second)?;
    let replay = db
        .write_content(
            fixture.file_id,
            NewRevision::inline_text("second line\nSearch Target", "text/markdown")
                .with_base_revision(first_revision_id),
            idempotent_ctx(),
        )
        .await
        .context("replay idempotent revision")?;
    let replay = expect_versioned_write(replay)?;
    ensure!(second.id == replay.id, "idempotent replay changed result");

    let Err(conflict) = db
        .write_content(
            fixture.file_id,
            NewRevision::inline_text("different", "text/markdown")
                .with_base_revision(first_revision_id),
            idempotent_ctx(),
        )
        .await
    else {
        bail!("idempotency conflict unexpectedly succeeded");
    };
    ensure!(
        conflict.code == ErrorCode::IdempotencyConflict,
        "changed idempotent request returned {}",
        conflict.code
    );
    let Err(stale) = db
        .write_content(
            fixture.file_id,
            NewRevision::inline_text("stale", "text/markdown")
                .with_base_revision(first_revision_id),
            op_ctx(),
        )
        .await
    else {
        bail!("stale CAS write unexpectedly succeeded");
    };
    ensure!(
        stale.code == ErrorCode::Conflict,
        "stale CAS write returned {}",
        stale.code
    );

    let borrowed = NewRevision::new(
        None,
        RevisionContent::External {
            content_key: "imports/existing.bin".to_string(),
        },
        "b".repeat(64),
        11,
        "application/octet-stream".to_string(),
        RevisionStatus::Committed,
    )
    .with_provenance(IntegrityStatus::Declared, ContentOwnership::Borrowed);
    let borrowed_node = db
        .create_node(
            fixture.workspace,
            Some(fixture.docs_id),
            "borrowed.bin",
            NodeKind::File,
            Some(borrowed),
            op_ctx(),
        )
        .await
        .context("create borrowed revision")?;
    let borrowed_read = db
        .read_current(borrowed_node.id, DbReadCtx::autonomous())
        .await
        .context("read borrowed revision provenance")?;
    let borrowed_read = expect_versioned_content(borrowed_read)?;
    ensure!(
        borrowed_read.integrity_status == IntegrityStatus::Declared
            && borrowed_read.content_ownership == ContentOwnership::Borrowed,
        "borrowed revision provenance was not persisted"
    );
    Ok(())
}

/// current_only 档位的 adapter 级写入契约（0022 Phase 5 / schema/0005 §3.2）：
/// 无 base 覆写成功并返回无版本 Node；同键同指纹重放返回首次回执且不多记 op_log；
/// 同键异指纹冲突；显式 base 与 read_revision 为结构化 `unsupported`（D-impl-1 兜底）。
pub(crate) async fn db_current_only_write_contract(
    db: &dyn DbAdapter,
    fixture: &DbFixture,
) -> Result<()> {
    let idempotent_ctx = || op_ctx().with_idempotency_key("contract-write");
    let second = db
        .write_content(
            fixture.file_id,
            NewRevision::inline_text("second line\nSearch Target", "text/markdown"),
            idempotent_ctx(),
        )
        .await
        .context("write current_only overwrite")?;
    let second = match second {
        ContentWriteResult::Unversioned(node) => node,
        ContentWriteResult::Versioned(_) => bail!("current_only write returned a revision"),
    };
    ensure!(
        second.current_revision_id.is_none(),
        "current_only node must not carry a revision id"
    );
    let replay = db
        .write_content(
            fixture.file_id,
            NewRevision::inline_text("second line\nSearch Target", "text/markdown"),
            idempotent_ctx(),
        )
        .await
        .context("replay current_only overwrite")?;
    let replay = match replay {
        ContentWriteResult::Unversioned(node) => node,
        ContentWriteResult::Versioned(_) => bail!("current_only replay returned a revision"),
    };
    ensure!(
        replay == second,
        "current_only replay did not return the first write receipt"
    );

    let Err(conflict) = db
        .write_content(
            fixture.file_id,
            NewRevision::inline_text("different", "text/markdown"),
            idempotent_ctx(),
        )
        .await
    else {
        bail!("current_only idempotency conflict unexpectedly succeeded");
    };
    ensure!(
        conflict.code == ErrorCode::IdempotencyConflict,
        "changed current_only request returned {}",
        conflict.code
    );

    let Err(base) = db
        .write_content(
            fixture.file_id,
            NewRevision::inline_text("stale", "text/markdown").with_base_revision(Uuid::new_v4()),
            op_ctx(),
        )
        .await
    else {
        bail!("current_only write with a CAS base unexpectedly succeeded");
    };
    ensure!(
        base.code == ErrorCode::Unsupported,
        "current_only CAS write returned {}",
        base.code
    );
    let Err(read_revision) = db
        .read_revision(Uuid::new_v4(), DbReadCtx::autonomous())
        .await
    else {
        bail!("current_only read_revision unexpectedly succeeded");
    };
    ensure!(
        read_revision.code == ErrorCode::Unsupported,
        "current_only read_revision returned {}",
        read_revision.code
    );

    let current = db
        .read_current(fixture.file_id, DbReadCtx::autonomous())
        .await
        .context("read current_only current content")?;
    let CurrentContent::Unversioned(snapshot) = current else {
        bail!("current_only read_current returned a versioned revision");
    };
    ensure!(
        snapshot.content_hash == migration_checksum("second line\nSearch Target"),
        "current_only current content lost the overwrite"
    );
    Ok(())
}

pub(crate) async fn db_search_and_log_contract(
    db: &dyn DbAdapter,
    fixture: &DbFixture,
) -> Result<()> {
    let found = db
        .find(
            fixture.workspace,
            Some(fixture.docs_id),
            "*.md",
            NonZeroU64::new(100).unwrap_or(NonZeroU64::MIN),
            DbReadCtx::autonomous(),
        )
        .await
        .context("find contract file")?;
    ensure!(found.len() == 1, "find returned {} entries", found.len());
    ensure!(
        found
            .first()
            .is_some_and(|entry| entry.path.as_str() == "/docs/contract.md"),
        "find returned the wrong path"
    );
    let wrong_case = db
        .find(
            fixture.workspace,
            Some(fixture.docs_id),
            "*.MD",
            NonZeroU64::new(100).unwrap_or(NonZeroU64::MIN),
            DbReadCtx::autonomous(),
        )
        .await
        .context("case-sensitive find")?;
    ensure!(wrong_case.is_empty(), "find glob was not case-sensitive");
    let directory = db
        .find(
            fixture.workspace,
            None,
            "docs",
            NonZeroU64::new(100).unwrap_or(NonZeroU64::MIN),
            DbReadCtx::autonomous(),
        )
        .await
        .context("find directory by basename")?;
    ensure!(
        directory
            .first()
            .is_some_and(|entry| entry.node.kind == NodeKind::Directory),
        "find omitted matching directories"
    );
    let grep = db
        .grep(
            fixture.workspace,
            Some(fixture.docs_id),
            "SECOND",
            true,
            NonZeroU64::new(100).unwrap_or(NonZeroU64::MIN),
            DbReadCtx::autonomous(),
        )
        .await
        .context("grep contract file")?;
    ensure!(grep.len() == 1, "grep returned {} entries", grep.len());
    ensure!(
        grep.first().is_some_and(|hit| {
            hit.path.as_str() == "/docs/contract.md"
                && hit.line_number == 1
                && hit.line == "second line"
        }),
        "grep returned the wrong line"
    );

    let ops = db
        .query_ops(
            fixture.workspace,
            OpFilter::new().with_node(fixture.file_id),
            DbReadCtx::autonomous(),
        )
        .await
        .context("query contract op log")?;
    ensure!(
        ops.len() == 2,
        "expected create + write op, got {}",
        ops.len()
    );
    Ok(())
}

// move/delete/restore 的状态转换共用一个 fixture，顺序本身就是被测契约。
#[allow(clippy::too_many_lines)]
pub(crate) async fn db_move_and_delete_contract(
    db: &dyn DbAdapter,
    fixture: &DbFixture,
) -> Result<()> {
    let archive = db
        .create_node(
            fixture.workspace,
            None,
            "archive",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
        .context("create archive directory")?;
    let archive_child = db
        .create_node(
            fixture.workspace,
            Some(archive.id),
            "child",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
        .context("create archive child directory")?;
    let Err(cycle) = db
        .move_node(archive.id, Some(archive_child.id), "archive", op_ctx())
        .await
    else {
        bail!("moving a directory into its child unexpectedly succeeded");
    };
    ensure!(
        cycle.code == ErrorCode::InvalidInput,
        "move cycle returned {}",
        cycle.code
    );
    let moved = db
        .move_node(
            fixture.file_id,
            Some(archive.id),
            "moved.md",
            idempotent_ctx("move-contract"),
        )
        .await
        .context("move contract file")?;
    ensure!(
        moved.parent_id == Some(archive.id) && moved.name == "moved.md",
        "move returned wrong metadata"
    );
    let replayed_move = db
        .move_node(
            fixture.file_id,
            Some(archive.id),
            "moved.md",
            idempotent_ctx("move-contract"),
        )
        .await
        .context("replay contract move")?;
    ensure!(
        replayed_move.id == moved.id,
        "move replay changed node identity"
    );
    db.move_node(fixture.file_id, Some(archive.id), "later-name.md", op_ctx())
        .await
        .context("mutate node after idempotent move")?;
    let historical_move = db
        .move_node(
            fixture.file_id,
            Some(archive.id),
            "moved.md",
            idempotent_ctx("move-contract"),
        )
        .await
        .context("replay move after later mutation")?;
    ensure!(
        historical_move == moved,
        "move replay did not return the original node snapshot"
    );
    db.move_node(fixture.file_id, Some(archive.id), "moved.md", op_ctx())
        .await
        .context("restore current node name after replay check")?;
    let moved_resolved = db
        .resolve_path(
            fixture.workspace,
            &path("/archive/moved.md")?,
            DbReadCtx::autonomous(),
        )
        .await
        .context("resolve moved contract file")?;
    ensure!(
        moved_resolved.id == fixture.file_id,
        "move changed node identity"
    );

    db.soft_delete(archive_child.id, false, op_ctx())
        .await
        .context("delete child before recursive parent batch")?;

    let Err(not_empty) = db.soft_delete(archive.id, false, op_ctx()).await else {
        bail!("non-recursive delete of non-empty directory unexpectedly succeeded");
    };
    ensure!(
        not_empty.code == ErrorCode::NotEmpty,
        "non-recursive delete returned {}",
        not_empty.code
    );
    let deleted = db
        .soft_delete(archive.id, true, idempotent_ctx("delete-archive"))
        .await
        .context("recursively soft-delete archive")?;
    ensure!(
        deleted >= 2,
        "recursive delete affected only {deleted} node(s)"
    );
    let replayed_delete = db
        .soft_delete(archive.id, true, idempotent_ctx("delete-archive"))
        .await
        .context("replay recursive archive delete")?;
    ensure!(
        replayed_delete == deleted,
        "delete replay changed affected count"
    );
    let Err(deleted_path) = db
        .resolve_path(
            fixture.workspace,
            &path("/archive/moved.md")?,
            DbReadCtx::autonomous(),
        )
        .await
    else {
        bail!("soft-deleted path unexpectedly resolved");
    };
    ensure!(
        deleted_path.code == ErrorCode::NotFound,
        "soft-deleted path returned {}",
        deleted_path.code
    );
    db.restore(archive.id, idempotent_ctx("restore-archive"))
        .await
        .context("restore archive directory")?;
    db.restore(archive.id, idempotent_ctx("restore-archive"))
        .await
        .context("replay archive restore")?;
    db.resolve_path(
        fixture.workspace,
        &path("/archive")?,
        DbReadCtx::autonomous(),
    )
    .await
    .context("resolve restored archive directory")?;
    db.resolve_path(
        fixture.workspace,
        &path("/archive/moved.md")?,
        DbReadCtx::autonomous(),
    )
    .await
    .context("restore recursively deleted descendants")?;
    let independently_deleted = db
        .resolve_path(
            fixture.workspace,
            &path("/archive/child")?,
            DbReadCtx::autonomous(),
        )
        .await;
    ensure!(
        independently_deleted.is_err_and(|error| error.code == ErrorCode::NotFound),
        "restore revived a child deleted before the parent batch"
    );
    Ok(())
}

pub(crate) async fn db_name_reuse_contract(db: &dyn DbAdapter, fixture: &DbFixture) -> Result<()> {
    let disposable = db
        .create_node(
            fixture.workspace,
            Some(fixture.docs_id),
            "reusable.md",
            NodeKind::File,
            Some(NewRevision::inline_text("first", "text/markdown")),
            op_ctx(),
        )
        .await
        .context("create disposable file")?;
    db.soft_delete(disposable.id, false, op_ctx())
        .await
        .context("soft-delete disposable file")?;
    db.create_node(
        fixture.workspace,
        Some(fixture.docs_id),
        "reusable.md",
        NodeKind::File,
        Some(NewRevision::inline_text("second", "text/markdown")),
        op_ctx(),
    )
    .await
    .context("reuse name after soft-delete")?;
    Ok(())
}

pub(crate) async fn db_concurrency_contract(db: &dyn DbAdapter) -> Result<()> {
    let workspace = Uuid::new_v4();
    let first = db.create_node(
        workspace,
        None,
        "race.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("same", "text/plain")),
        op_ctx(),
    );
    let second = db.create_node(
        workspace,
        None,
        "race.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("same", "text/plain")),
        op_ctx(),
    );
    let (first, second) = tokio::join!(first, second);
    let results = [first, second];
    ensure!(
        results.iter().filter(|result| result.is_ok()).count() == 1,
        "concurrent same-name create did not have exactly one winner: {results:?}"
    );
    ensure!(
        results.iter().any(|result| result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::AlreadyExists)),
        "concurrent same-name loser did not return already_exists: {results:?}"
    );

    let first = db.create_node(
        workspace,
        None,
        "idempotent-race.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("same", "text/plain")),
        idempotent_ctx("concurrent-idempotency"),
    );
    let second = db.create_node(
        workspace,
        None,
        "idempotent-race.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("same", "text/plain")),
        idempotent_ctx("concurrent-idempotency"),
    );
    let (first, second) = tokio::join!(first, second);
    let first = first.context("first concurrent idempotent create")?;
    let second = second.context("concurrent idempotent replay")?;
    ensure!(
        first.id == second.id,
        "concurrent idempotent requests returned different nodes"
    );

    let root = db
        .create_node(
            workspace,
            None,
            "delete-create-race",
            NodeKind::Directory,
            None,
            op_ctx(),
        )
        .await
        .context("create delete/create race root")?;
    let deleting = db.soft_delete(root.id, true, op_ctx());
    let creating = db.create_node(
        workspace,
        Some(root.id),
        "late-child.txt",
        NodeKind::File,
        Some(NewRevision::inline_text("late", "text/plain")),
        op_ctx(),
    );
    let (deleted, created) = tokio::join!(deleting, creating);
    deleted.context("recursive delete in create race")?;
    if let Err(error) = created {
        ensure!(
            error.code == ErrorCode::NotFound,
            "create/delete race returned unexpected create error: {error}"
        );
    }
    let live_child = db
        .resolve_path(
            workspace,
            &path("/delete-create-race/late-child.txt")?,
            DbReadCtx::autonomous(),
        )
        .await;
    ensure!(
        live_child.is_err_and(|error| error.code == ErrorCode::NotFound),
        "concurrent recursive delete left a live child under a deleted parent"
    );
    Ok(())
}

/// 契约 §3.2–§3.4 的 CHECK 约束是应用层验证之下的最后防线（P1 exit gate 1.1 的
/// 行为断言）。这里绕过全部应用层验证，直接用原始 SQL 断言双方言都拒绝非法行；
/// 合法行作为正对照必须被接受。
#[allow(clippy::too_many_lines)] // 每个 CHECK 用例显式展示完整 SQL，便于对照契约逐条审计
pub(crate) async fn db_check_constraints_contract(kind: DbKind, db: &DbHandle) -> Result<()> {
    const OK_HASH: &str = "c49fea7425fa7f8699897a97c159c6690267d9003bb78c53cd781c530af100e1";
    // SQLite 的时间列是无默认值 TEXT NOT NULL；PG 侧字符串字面量可隐式转为 TIMESTAMPTZ。
    const TS: &str = "'2026-01-01T00:00:00Z'";
    if kind == DbKind::PostgresBoundCurrentOnly {
        return db_check_constraints_current_only(db).await;
    }
    sqlx::any::install_default_drivers();
    let mut connection = sqlx::any::AnyConnectOptions::from_str(&db.url)
        .context("parse contract database URL")?
        .connect()
        .await
        .context("connect for CHECK constraint assertions")?;
    let names = constraint_names(kind, db);
    let (nodes, revisions, op_log) = (names.nodes, names.revisions, names.op_log);
    let render_id = |id: Uuid| match kind {
        DbKind::Sqlite => format!("'{id}'"),
        DbKind::Postgres | DbKind::PostgresBound => format!("'{id}'::uuid"),
        DbKind::PostgresBoundCurrentOnly => {
            unreachable!("current_only is handled by db_check_constraints_current_only")
        }
    };
    // bound 的最小授权角色不含时间列 INSERT 权限（manifest 语义）——语句省略
    // created_at/updated_at，由 fixture DDL 的 DEFAULT now() 填充。
    let ts_columns = if names.insert_timestamps {
        format!(",{},{}", names.node_created, names.node_modified)
    } else {
        String::new()
    };
    let ts_values = if names.insert_timestamps {
        format!(",{TS},{TS}")
    } else {
        String::new()
    };
    let workspace = Uuid::new_v4();
    let node = Uuid::new_v4();
    sqlx::query(&format!(
        "INSERT INTO {nodes} (id,workspace_id,{},{}{}) VALUES ({},{},'ok.txt','file'{})",
        names.node_name,
        names.node_kind,
        ts_columns,
        render_id(node),
        render_id(workspace),
        ts_values,
    ))
    .execute(&mut connection)
    .await
    .context("insert valid node for CHECK assertions")?;
    // 正对照：合法 revision 与 op_log 行必须被接受
    sqlx::query(&format!(
        "INSERT INTO {revisions} (id,{},storage,{},content_hash,{},{}{}) VALUES \
         ({},{},'inline','ok','{OK_HASH}',2,'text/plain'{})",
        names.rev_node_id,
        names.rev_content_text,
        names.rev_size,
        names.rev_mime,
        if names.insert_timestamps {
            ",created_at".to_string()
        } else {
            String::new()
        },
        render_id(Uuid::new_v4()),
        render_id(node),
        if names.insert_timestamps {
            format!(",{TS}")
        } else {
            String::new()
        },
    ))
    .execute(&mut connection)
    .await
    .context("insert valid revision for CHECK assertions")?;
    sqlx::query(&format!(
        "INSERT INTO {op_log} (log_id,workspace_id,op,created_at) VALUES ({},{},'mkdir',{TS})",
        render_id(Uuid::new_v4()),
        render_id(workspace),
    ))
    .execute(&mut connection)
    .await
    .context("insert valid op log row for CHECK assertions")?;

    let overlong = "x".repeat(256);
    let insert_node = |name_sql: String| {
        format!(
            "INSERT INTO {nodes} (id,workspace_id,{},{}{}) VALUES ({},{},{name_sql},'file'{})",
            names.node_name,
            names.node_kind,
            ts_columns,
            render_id(Uuid::new_v4()),
            render_id(workspace),
            ts_values,
        )
    };
    let insert_revision = |storage: &str, content_text: &str, content_key: &str, size: &str| {
        format!(
            "INSERT INTO {revisions} (id,{},storage,{},{},content_hash,{},{}{}) VALUES \
             ({},{},'{storage}',{content_text},{content_key},'{OK_HASH}',{size},'text/plain'{})",
            names.rev_node_id,
            names.rev_content_text,
            names.rev_content_key,
            names.rev_size,
            names.rev_mime,
            if names.insert_timestamps {
                ",created_at".to_string()
            } else {
                String::new()
            },
            render_id(Uuid::new_v4()),
            render_id(node),
            if names.insert_timestamps {
                format!(",{TS}")
            } else {
                String::new()
            },
        )
    };
    let cases: Vec<(String, String)> = vec![
        (
            "name containing slash".to_string(),
            insert_node("'a/b'".to_string()),
        ),
        ("empty name".to_string(), insert_node("''".to_string())),
        ("dot name".to_string(), insert_node("'.'".to_string())),
        ("dot-dot name".to_string(), insert_node("'..'".to_string())),
        (
            "name over 255 bytes".to_string(),
            insert_node(format!("'{overlong}'")),
        ),
        ("invalid kind".to_string(), {
            format!(
                "INSERT INTO {nodes} (id,workspace_id,{},{}{}) VALUES ({},{},'kind.txt','blob'{})",
                names.node_name,
                names.node_kind,
                ts_columns,
                render_id(Uuid::new_v4()),
                render_id(workspace),
                ts_values,
            )
        }),
        (
            "inline revision without content_text".to_string(),
            insert_revision("inline", "NULL", "NULL", "1"),
        ),
        (
            "inline revision carrying content_key".to_string(),
            insert_revision("inline", "'x'", "'content/ab'", "1"),
        ),
        (
            "external revision without content_key".to_string(),
            insert_revision("external", "NULL", "NULL", "1"),
        ),
        (
            "negative size_bytes".to_string(),
            insert_revision("inline", "'x'", "NULL", "-1"),
        ),
        ("invalid revision status".to_string(), {
            format!(
                "INSERT INTO {revisions} (id,{},storage,{},content_hash,{},{},{}{}) VALUES \
                 ({},{},'inline','x','{OK_HASH}',1,'text/plain','bogus'{})",
                names.rev_node_id,
                names.rev_content_text,
                names.rev_size,
                names.rev_mime,
                names.rev_status,
                if names.insert_timestamps {
                    ",created_at".to_string()
                } else {
                    String::new()
                },
                render_id(Uuid::new_v4()),
                render_id(node),
                if names.insert_timestamps {
                    format!(",{TS}")
                } else {
                    String::new()
                },
            )
        }),
        ("invalid op_log op".to_string(), {
            format!(
                "INSERT INTO {op_log} (log_id,workspace_id,op,created_at) VALUES \
                 ({},{},'frobnicate',{TS})",
                render_id(Uuid::new_v4()),
                render_id(workspace),
            )
        }),
    ];
    for (label, statement) in cases {
        let result = sqlx::query(&statement).execute(&mut connection).await;
        let Err(error) = result else {
            bail!("{kind} accepted a row violating CHECK: {label}");
        };
        ensure!(
            error.to_string().to_lowercase().contains("check"),
            "{kind} rejected {label} for an unexpected reason: {error}"
        );
    }

    // name 内 NUL：SQLite 由 CHECK（instr(name, char(0))=0）拒绝；PG 的 TEXT 类型
    // 在协议层就不接受 0x00——两侧都必须失败，但失败层次不同，故只断言 is_err。
    let nul_statement = match kind {
        DbKind::Sqlite => format!(
            "INSERT INTO {nodes} (id,workspace_id,{},{}{}) VALUES (?,?,?,'file'{})",
            names.node_name, names.node_kind, ts_columns, ts_values,
        ),
        DbKind::Postgres | DbKind::PostgresBound => format!(
            "INSERT INTO {nodes} (id,workspace_id,{},{}{}) VALUES ($1::uuid,$2::uuid,$3,'file'{})",
            names.node_name, names.node_kind, ts_columns, ts_values,
        ),
        DbKind::PostgresBoundCurrentOnly => {
            unreachable!("current_only is handled by db_check_constraints_current_only")
        }
    };
    let result = sqlx::query(&nul_statement)
        .bind(Uuid::new_v4().to_string())
        .bind(workspace.to_string())
        .bind("bad\0name")
        .execute(&mut connection)
        .await;
    ensure!(
        result.is_err(),
        "{kind} accepted a node name containing NUL"
    );
    Ok(())
}

/// current_only 臂的 CHECK 行为契约（0022 Phase 5 / R2）：schema/0005 §2 的条件约束
/// 复刻在真实 PG 上逐条生效——目录携内容、文件双空/双内容、缺必填事实、负 size、
/// 非法枚举、非空 current 指针均拒绝；合法 inline/external/目录行作为正对照被接受。
///
/// 连接用管理角色（`admin_url`）：这里断言的是 CHECK 本身的强制力；列级最小授权
/// 由 open 门禁与「恰为 manifest 的角色跑全套件」另外证明。
// 每个 CHECK 用例显式展示完整 SQL，便于对照 schema/0005 §2 逐条审计。
#[allow(clippy::too_many_lines)]
async fn db_check_constraints_current_only(db: &DbHandle) -> Result<()> {
    const OK_HASH: &str = "c49fea7425fa7f8699897a97c159c6690267d9003bb78c53cd781c530af100e1";
    sqlx::any::install_default_drivers();
    let mut connection = sqlx::any::AnyConnectOptions::from_str(&db.admin_url)
        .context("parse contract admin URL")?
        .connect()
        .await
        .context("connect for current_only CHECK assertions")?;
    let names = current_only_constraint_names(db);
    let nodes = names.nodes;
    let ws = Uuid::new_v4();
    let ws_id = names.workspace_id;
    let (name, kind, current) = (names.node_name, names.node_kind, names.current_revision_id);
    let (ct, ck, hash, size, mime, integrity, ownership) = (
        names.content_text,
        names.content_key,
        names.content_hash,
        names.size,
        names.mime,
        names.integrity,
        names.ownership,
    );
    // 文件行的完整内容列清单（目录行整段省略，内容列落 NULL 默认值）。
    let file = |basename: &str,
                ct_val: &str,
                ck_val: &str,
                hash_val: &str,
                size_val: &str,
                mime_val: &str,
                integrity_val: &str,
                ownership_val: &str| {
        format!(
            "INSERT INTO {nodes} \
             ({ws_id},{name},{kind},{ct},{ck},{hash},{size},{mime},{integrity},{ownership}) \
             VALUES ('{ws}'::uuid,'{basename}','file',{ct_val},{ck_val},{hash_val},{size_val},\
             {mime_val},{integrity_val},{ownership_val})"
        )
    };
    let directory = |basename: &str| {
        format!(
            "INSERT INTO {nodes} ({ws_id},{name},{kind}) VALUES \
             ('{ws}'::uuid,'{basename}','directory')"
        )
    };

    // ---- 正对照：合法 inline / external(borrowed) / 目录行必须被接受（R2） ----
    for (label, statement) in [
        (
            "valid inline file",
            file(
                "ok-inline.txt",
                "'ok'",
                "NULL",
                &format!("'{OK_HASH}'"),
                "2",
                "'text/plain'",
                "'verified'",
                "'managed'",
            ),
        ),
        (
            "valid external borrowed file",
            file(
                "ok-external.bin",
                "NULL",
                "'imports/existing.bin'",
                &format!("'{OK_HASH}'"),
                "11",
                "'application/octet-stream'",
                "'declared'",
                "'borrowed'",
            ),
        ),
        ("valid directory", directory("ok-dir")),
    ] {
        sqlx::query(&statement)
            .execute(&mut connection)
            .await
            .with_context(|| format!("current_only fixture rejected a valid row: {label}"))?;
    }

    // ---- 负例：每行都必须被 CHECK 拒绝 ----
    let cases: Vec<(String, String)> = vec![
        (
            "directory carrying content".to_string(),
            format!(
                "INSERT INTO {nodes} \
                 ({ws_id},{name},{kind},{hash},{size},{mime},{integrity},{ownership}) VALUES \
                 ('{ws}'::uuid,'dir-with-content','directory','{OK_HASH}',2,'text/plain','\
                 verified','managed')"
            ),
        ),
        (
            "file with both inline and external content".to_string(),
            file(
                "double-content.txt",
                "'x'",
                "'imports/x'",
                &format!("'{OK_HASH}'"),
                "1",
                "'text/plain'",
                "'verified'",
                "'managed'",
            ),
        ),
        (
            "file with neither content fact".to_string(),
            file(
                "double-empty.txt",
                "NULL",
                "NULL",
                &format!("'{OK_HASH}'"),
                "1",
                "'text/plain'",
                "'verified'",
                "'managed'",
            ),
        ),
        (
            "file missing content_hash".to_string(),
            file(
                "missing-hash.txt",
                "'x'",
                "NULL",
                "NULL",
                "1",
                "'text/plain'",
                "'verified'",
                "'managed'",
            ),
        ),
        (
            "file missing mime_type".to_string(),
            file(
                "missing-mime.txt",
                "'x'",
                "NULL",
                &format!("'{OK_HASH}'"),
                "1",
                "NULL",
                "'verified'",
                "'managed'",
            ),
        ),
        (
            "file with negative size".to_string(),
            file(
                "negative-size.txt",
                "'x'",
                "NULL",
                &format!("'{OK_HASH}'"),
                "-1",
                "'text/plain'",
                "'verified'",
                "'managed'",
            ),
        ),
        (
            "file with unknown integrity status".to_string(),
            file(
                "bad-integrity.txt",
                "'x'",
                "NULL",
                &format!("'{OK_HASH}'"),
                "1",
                "'text/plain'",
                "'bogus'",
                "'managed'",
            ),
        ),
        (
            "file with unknown ownership".to_string(),
            file(
                "bad-ownership.txt",
                "'x'",
                "NULL",
                &format!("'{OK_HASH}'"),
                "1",
                "'text/plain'",
                "'verified'",
                "'bogus'",
            ),
        ),
        (
            "non-null current pointer".to_string(),
            format!(
                "INSERT INTO {nodes} ({ws_id},{name},{kind},{current}) VALUES \
                 ('{ws}'::uuid,'pointed','directory',gen_random_uuid())"
            ),
        ),
        ("invalid kind".to_string(), {
            format!(
                "INSERT INTO {nodes} ({ws_id},{name},{kind}) VALUES \
                 ('{ws}'::uuid,'kind.txt','blob')"
            )
        }),
        ("name containing slash".to_string(), {
            format!(
                "INSERT INTO {nodes} ({ws_id},{name},{kind}) VALUES \
                 ('{ws}'::uuid,'a/b','directory')"
            )
        }),
        ("invalid op_log op".to_string(), {
            format!(
                "INSERT INTO {} (log_id,workspace_id,op,created_at) VALUES \
                 (gen_random_uuid(),'{ws}'::uuid,'frobnicate',now())",
                names.op_log
            )
        }),
    ];
    for (label, statement) in cases {
        let result = sqlx::query(&statement).execute(&mut connection).await;
        let Err(error) = result else {
            bail!("current_only fixture accepted a row violating CHECK: {label}");
        };
        ensure!(
            error.to_string().to_lowercase().contains("check"),
            "current_only rejected {label} for an unexpected reason: {error}"
        );
    }
    Ok(())
}

pub(crate) async fn db_contract(db: &dyn DbAdapter) -> Result<()> {
    let fixture = provision_db_fixture(db).await?;
    db_namespace_contract(db, &fixture).await?;
    // 0022 Phase 5：按档位分流（0019 §7）——CAS/revision 系断言只在 full 执行；
    // current_only 执行等长的覆写/回执/降级断言，不整链跳过。
    match db.revision_chain() {
        RevisionChain::Full => db_revision_contract(db, &fixture).await?,
        RevisionChain::CurrentOnly => db_current_only_write_contract(db, &fixture).await?,
    }
    db_search_and_log_contract(db, &fixture).await?;
    db_move_and_delete_contract(db, &fixture).await?;
    db_name_reuse_contract(db, &fixture).await?;
    db_concurrency_contract(db).await?;
    db_v2_state_machine_contract(db).await
}
