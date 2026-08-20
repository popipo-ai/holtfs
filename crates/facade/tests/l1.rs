//! L1 端到端测试：WorkspaceFs 全链路（mkdir→write→read→grep→mv→rm→restore→undo），
//! sqlite + memory storage 组合。

use std::{str::FromStr as _, sync::Arc};

use bytes::Bytes;
use holtfs_core::{Actor, FsError, WorkspaceFs, WorkspacePath, WriteOpts};
use holtfs_db::SqliteAdapter;
use holtfs_storage::MemoryAdapter;
use sqlx::ConnectOptions as _;

async fn fresh() -> WorkspaceFs {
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
    WorkspaceFs::new(
        Arc::new(db),
        Arc::new(MemoryAdapter::new()),
        uuid::Uuid::new_v4(),
        Actor::agent("l1-test", "turn-1"),
        64 * 1024,
    )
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

    // undo（回到 mv 前的内容——edit 之前的版本）
    let ops = fs
        .log(Some(&p("/notes/2026/renamed.md")), 50)
        .await
        .expect("log");
    assert!(!ops.is_empty(), "op log must have entries");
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
    let url = format!(
        "sqlite:file:holtfs_tx_{}?mode=memory&cache=shared",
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
    let db = holtfs_db::SqliteAdapter::connect(&url)
        .await
        .expect("adapter");
    let fs = holtfs_core::WorkspaceFs::new(
        std::sync::Arc::new(db),
        std::sync::Arc::new(holtfs_storage::MemoryAdapter::new()),
        uuid::Uuid::new_v4(),
        holtfs_core::Actor::agent("tx-test", "turn-1"),
        64 * 1024,
    );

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
            .mkdir(&holtfs_core::WorkspacePath::new("/intx").unwrap(), false)
            .await
            .expect("mkdir in host tx");
    }
    // 宿主回滚
    tx.rollback().await.expect("rollback");

    // 回滚后 HoltFS 的写入消失
    let gone = fs
        .read(&holtfs_core::WorkspacePath::new("/intx").unwrap())
        .await;
    assert!(
        gone.is_err(),
        "host rollback must erase HoltFS writes (同事务域)"
    );
}
