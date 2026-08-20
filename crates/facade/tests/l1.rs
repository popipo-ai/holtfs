//! L1 端到端测试：WorkspaceFs 全链路（mkdir→write→read→grep→mv→rm→restore→undo），
//! sqlite + memory storage 组合。

use std::{num::NonZeroUsize, str::FromStr as _, sync::Arc};

use bytes::Bytes;
use holtfs_core::{Actor, FsError, WorkspaceFs, WorkspacePath, WriteOpts};
use holtfs_db::SqliteAdapter;
use holtfs_storage::MemoryAdapter;
use sqlx::ConnectOptions as _;

async fn fresh_fixture(inline_threshold: u64) -> (WorkspaceFs, String, Arc<MemoryAdapter>) {
    let url = format!(
        "sqlite:file:holtfs_l1_{}?mode=memory&cache=shared",
        uuid::Uuid::new_v4().simple()
    );
    sqlx::any::install_default_drivers();
    let mut c = sqlx::any::AnyConnectOptions::from_str(&url)
        .expect("parse")
        .connect()
        .await
        .expect("connect");
    holtfs_schema::migrate(&mut c, holtfs_core::Dialect::Sqlite, "holtfs")
        .await
        .expect("migrate");
    let db = SqliteAdapter::connect(&url).await.expect("adapter");
    let storage = Arc::new(MemoryAdapter::new());
    (
        WorkspaceFs::new(
            Arc::new(db),
            storage.clone(),
            uuid::Uuid::new_v4(),
            Actor::agent("l1-test", "turn-1"),
            inline_threshold,
        ),
        url,
        storage,
    )
}

async fn fresh_with_url() -> (WorkspaceFs, String) {
    let (fs, url, _storage) = fresh_fixture(64 * 1024).await;
    (fs, url)
}

async fn fresh() -> WorkspaceFs {
    fresh_with_url().await.0
}

fn p(s: &str) -> WorkspacePath {
    WorkspacePath::new(s).expect("valid path")
}

#[tokio::test]
async fn l1_full_chain() {
    let fs = fresh().await;

    // mkdir
    fs.mkdir(&p("/notes"), false).await.expect("mkdir /notes");
    fs.mkdir(&p("/notes/2026"), true)
        .await
        .expect("mkdir -p /notes/2026");

    // write inline (small text)
    fs.write(
        &p("/notes/2026/plan.md"),
        Bytes::from_static(b"hello holtfs\nsecond line"),
        WriteOpts::new().with_mime_type("text/markdown"),
    )
    .await
    .expect("write inline");

    // read
    let c = fs.read(&p("/notes/2026/plan.md")).await.expect("read");
    assert_eq!(&c.data[..], b"hello holtfs\nsecond line");
    assert!(c.inline, "small text should be inline");

    // read_url on inline → structured error
    let err = fs
        .read_url(&p("/notes/2026/plan.md"), std::time::Duration::from_mins(5))
        .await
        .unwrap_err();
    assert_eq!(err.code, holtfs_core::ErrorCode::InvalidInput);

    // grep
    let hits = fs.grep(&p("/notes"), "second", false).await.expect("grep");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].line_number, 2);

    // stat
    let st = fs.stat(&p("/notes/2026/plan.md")).await.expect("stat");
    assert!(st.size_bytes > 0);
    let initial_revision = st.current_revision_id.expect("file revision");

    // mv
    fs.r#move(&p("/notes/2026/plan.md"), &p("/notes/2026/renamed.md"))
        .await
        .expect("mv");
    let c2 = fs
        .read(&p("/notes/2026/renamed.md"))
        .await
        .expect("read after mv");
    assert_eq!(&c2.data[..], b"hello holtfs\nsecond line");

    // edit (inline text replace)
    fs.edit(
        &p("/notes/2026/renamed.md"),
        "second line",
        "line two",
        WriteOpts::new(),
    )
    .await
    .expect("edit");
    let c3 = fs
        .read(&p("/notes/2026/renamed.md"))
        .await
        .expect("read after edit");
    assert_eq!(&c3.data[..], b"hello holtfs\nline two");

    // rm + restore
    fs.remove(&p("/notes/2026/renamed.md"), false)
        .await
        .expect("rm");
    let gone = fs.read(&p("/notes/2026/renamed.md")).await;
    assert!(gone.is_err_and(|e| e.code == holtfs_core::ErrorCode::NotFound));
    fs.restore(&p("/notes/2026/renamed.md"))
        .await
        .expect("restore");
    let back = fs
        .read(&p("/notes/2026/renamed.md"))
        .await
        .expect("read after restore");
    assert_eq!(&back.data[..], b"hello holtfs\nline two");

    // undo（回到 edit 之前的版本）
    fs.undo(&p("/notes/2026/renamed.md"), initial_revision)
        .await
        .expect("undo");
    let undone = fs
        .read(&p("/notes/2026/renamed.md"))
        .await
        .expect("read after undo");
    assert_eq!(&undone.data[..], b"hello holtfs\nsecond line");
    let ops = fs
        .log(Some(&p("/notes/2026/renamed.md")), 50)
        .await
        .expect("log");
    assert!(!ops.is_empty(), "op log must have entries");
    assert_eq!(ops[0].op, holtfs_core::OpKind::Undo);
}

#[tokio::test]
async fn l1_rejects_file_directory_kind_confusion() {
    let fs = fresh().await;
    fs.mkdir(&p("/dir"), false).await.expect("mkdir");
    fs.write(
        &p("/file.txt"),
        Bytes::from_static(b"file"),
        WriteOpts::new().with_mime_type("text/plain"),
    )
    .await
    .expect("write file");

    let write_dir = fs
        .write(
            &p("/dir"),
            Bytes::from_static(b"not a file"),
            WriteOpts::new(),
        )
        .await
        .expect_err("writing a directory must fail");
    assert_eq!(write_dir.code, holtfs_core::ErrorCode::IsDirectory);

    let child_of_file = fs
        .write(
            &p("/file.txt/child"),
            Bytes::from_static(b"invalid tree"),
            WriteOpts::new(),
        )
        .await
        .expect_err("a file cannot be a parent");
    assert_eq!(child_of_file.code, holtfs_core::ErrorCode::WrongKind);

    let list_file = fs
        .list(&p("/file.txt"))
        .await
        .expect_err("listing a file must fail");
    assert_eq!(list_file.code, holtfs_core::ErrorCode::WrongKind);
}

#[tokio::test]
async fn l1_external_content_roundtrip() {
    let fs = fresh().await;
    // 大二进制走 external（超过 inline 阈值）
    let big = Bytes::from(vec![0xABu8; 128 * 1024]);
    fs.write(
        &p("/big.bin"),
        big.clone(),
        WriteOpts::new().with_mime_type("application/octet-stream"),
    )
    .await
    .expect("write big");
    let c = fs.read(&p("/big.bin")).await.expect("read big");
    assert!(!c.inline, "big binary must be external");
    assert_eq!(c.data.len(), 128 * 1024);
}

#[tokio::test]
async fn l1_external_db_failure_never_publishes_a_dangling_revision() {
    use holtfs_core::StorageAdapter as _;

    let (fs, _url, storage) = fresh_fixture(1).await;
    let opts = || {
        WriteOpts::new()
            .with_mime_type("application/octet-stream")
            .with_idempotency_key("external-write")
    };
    fs.write(&p("/asset.bin"), Bytes::from_static(b"first"), opts())
        .await
        .expect("first external write");
    let first_revision = fs
        .stat(&p("/asset.bin"))
        .await
        .expect("first stat")
        .current_revision_id
        .expect("first revision id");

    let conflict = fs
        .write(&p("/asset.bin"), Bytes::from_static(b"second"), opts())
        .await
        .expect_err("changed request with the same idempotency key must fail");
    assert_eq!(conflict.code, holtfs_core::ErrorCode::IdempotencyConflict);
    let after = fs.stat(&p("/asset.bin")).await.expect("stat after failure");
    assert_eq!(after.current_revision_id, Some(first_revision));
    assert_eq!(
        fs.read(&p("/asset.bin"))
            .await
            .expect("read after failure")
            .data,
        Bytes::from_static(b"first")
    );
    let operations = fs
        .log(Some(&p("/asset.bin")), 10)
        .await
        .expect("audit after failure");
    assert_eq!(
        operations.len(),
        1,
        "failed DB commit must not append a log"
    );

    let objects = storage
        .list(
            "content/",
            NonZeroUsize::new(10).unwrap_or(NonZeroUsize::MIN),
        )
        .await
        .expect("list content objects");
    assert_eq!(
        objects.len(),
        2,
        "failed metadata commit leaves only an unreachable content-addressed orphan"
    );
}

#[tokio::test]
async fn l1_error_shape_is_structured() {
    let fs = fresh().await;
    let err: FsError = fs.read(&p("/nonexistent/x.md")).await.unwrap_err();
    assert_eq!(err.code, holtfs_core::ErrorCode::NotFound);
    // 错误可序列化为单行 JSON（L2 stderr 通道）
    let line = err.to_json_line();
    assert!(!line.contains('\n'));
    assert!(line.contains("\"not_found\""));
}

/// spike-external-transaction-handle 的「宿主回滚贯穿」场景经 with_tx 门面的验证。
/// 宿主在自己的事务里调 HoltFS 写，宿主回滚则 HoltFS 写入一并消失。
#[tokio::test]
async fn l1_with_tx_rollback_passes_through() {
    use sqlx::Connection as _;
    let (fs, url) = fresh_with_url().await;

    // 宿主连接（与 adapter 同一共享库）
    let mut host = sqlx::sqlite::SqliteConnectOptions::from_str(&url)
        .expect("parse")
        .connect()
        .await
        .expect("host connect");
    let mut tx = host.begin().await.expect("begin host tx");

    // 经 with_tx 在宿主事务里写
    {
        let mut scoped = fs.with_tx(&mut *tx);
        scoped
            .mkdir(
                &holtfs_core::WorkspacePath::new("/intx/deep/tree").unwrap(),
                true,
            )
            .await
            .expect("mkdir in host tx");
        scoped
            .write(
                &p("/intx/deep/tree/file.txt"),
                Bytes::from_static(b"uncommitted content"),
                WriteOpts::new().with_mime_type("text/plain"),
            )
            .await
            .expect("write after uncommitted mkdir");
        let content = scoped
            .read(&p("/intx/deep/tree/file.txt"))
            .await
            .expect("read uncommitted file");
        assert_eq!(content.data, Bytes::from_static(b"uncommitted content"));
        let entries = scoped
            .list(&p("/intx/deep/tree"))
            .await
            .expect("list uncommitted directory");
        assert_eq!(entries.len(), 1, "transactional list sees prior write");
    }
    let visible_in_host_tx: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM holtfs_nodes WHERE name IN ('intx','deep','tree','file.txt')",
    )
    .fetch_one(&mut *tx)
    .await
    .expect("query uncommitted host writes");
    assert_eq!(visible_in_host_tx, 4, "all scoped operations use host tx");

    // 宿主回滚
    tx.rollback().await.expect("rollback");

    // 回滚后 HoltFS 的写入消失
    let gone = fs
        .stat(&holtfs_core::WorkspacePath::new("/intx").unwrap())
        .await;
    assert!(
        gone.is_err_and(|error| error.code == holtfs_core::ErrorCode::NotFound),
        "host rollback must erase HoltFS writes (同事务域)"
    );
}

#[tokio::test]
async fn l1_with_tx_commit_persists() {
    use sqlx::Connection as _;

    let (fs, url) = fresh_with_url().await;
    let mut host = sqlx::sqlite::SqliteConnectOptions::from_str(&url)
        .expect("parse")
        .connect()
        .await
        .expect("host connect");
    let mut tx = host.begin().await.expect("begin host tx");
    {
        let mut scoped = fs.with_tx(&mut *tx);
        scoped
            .mkdir(&p("/committed"), false)
            .await
            .expect("mkdir in host tx");
    }
    tx.commit().await.expect("commit host tx");

    let stat = fs.stat(&p("/committed")).await.expect("committed node");
    assert_eq!(stat.path.as_str(), "/committed");
}

#[tokio::test]
async fn l1_with_tx_rejects_wrong_connection_type() {
    let fs = fresh().await;
    let mut wrong_handle = String::from("not a database connection");
    let mut scoped = fs.with_tx(&mut wrong_handle);
    let error = scoped
        .mkdir(&p("/wrong-dialect"), false)
        .await
        .expect_err("wrong connection type must fail");
    assert_eq!(error.code, holtfs_core::ErrorCode::DialectMismatch);
}

#[tokio::test]
async fn l1_with_tx_failed_operation_rolls_back_only_its_savepoint() {
    use sqlx::Connection as _;

    let (fs, url) = fresh_with_url().await;
    for name in ["/a.txt", "/b.txt"] {
        fs.write(
            &p(name),
            Bytes::from_static(b"baseline"),
            WriteOpts::new().with_mime_type("text/plain"),
        )
        .await
        .expect("create collision fixture");
    }
    let mut host = sqlx::sqlite::SqliteConnectOptions::from_str(&url)
        .expect("parse")
        .connect()
        .await
        .expect("host connect");
    let mut tx = host.begin().await.expect("begin host tx");
    {
        let mut scoped = fs.with_tx(&mut *tx);
        let conflict = scoped
            .r#move(&p("/a.txt"), &p("/b.txt"))
            .await
            .expect_err("duplicate move must fail");
        assert_eq!(conflict.code, holtfs_core::ErrorCode::AlreadyExists);
        scoped
            .write(
                &p("/after-error.txt"),
                Bytes::from_static(b"outer transaction survived"),
                WriteOpts::new().with_mime_type("text/plain"),
            )
            .await
            .expect("write after failed savepoint");
        let content = scoped
            .read(&p("/after-error.txt"))
            .await
            .expect("read after failed savepoint");
        assert_eq!(
            content.data,
            Bytes::from_static(b"outer transaction survived")
        );
    }
    tx.rollback().await.expect("rollback host transaction");
    let missing = fs.stat(&p("/after-error.txt")).await;
    assert!(missing.is_err_and(|error| error.code == holtfs_core::ErrorCode::NotFound));
}
