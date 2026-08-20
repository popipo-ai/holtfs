//! memory / local-fs 的零依赖快速契约测试。
//!
//! s3 与完整六组合由 facade 的 `contract_matrix` 通过 MinIO testcontainer 验证。

use bytes::Bytes;
use holtfs_core::{ErrorCode, StorageAdapter};
use holtfs_storage::{LocalFsAdapter, MemoryAdapter};

fn mem() -> MemoryAdapter {
    MemoryAdapter::new()
}

fn local() -> (LocalFsAdapter, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    (LocalFsAdapter::new(dir.path()), dir)
}

/// 后端无关的核心行为套件：put/get/range/delete/list + presign 能力语义。
async fn contract_suite(a: &dyn StorageAdapter, label: &str) {
    let caps = a.capabilities();
    println!(
        "== contract suite: {label} (caps: presign_get={}, range={}, list={})",
        caps.presign_get, caps.range_read, caps.list
    );

    // put/get roundtrip
    a.put(
        "staging/hello.txt",
        Bytes::from_static(b"hello holtfs"),
        "text/plain",
    )
    .await
    .expect("put");
    let got = a.get("staging/hello.txt", None).await.expect("get");
    assert_eq!(&got[..], b"hello holtfs", "{label}: put/get roundtrip");

    // range read
    let r = a.get("staging/hello.txt", Some(0..5)).await.expect("range");
    assert_eq!(&r[..], b"hello", "{label}: range read");

    // list with prefix
    let listed = a.list("staging/").await.expect("list");
    assert_eq!(listed, vec!["staging/hello.txt"], "{label}: logical keys");
    let partial = a.list("staging/hel").await.expect("partial-prefix list");
    assert_eq!(
        partial,
        vec!["staging/hello.txt"],
        "{label}: list uses object-prefix rather than directory semantics"
    );

    for invalid in ["/absolute", "../escape", "a/./b", "a//b", "nul\0key"] {
        let error = a
            .put(invalid, Bytes::from_static(b"x"), "text/plain")
            .await
            .expect_err("invalid object key must fail");
        assert_eq!(error.code, ErrorCode::InvalidPath, "{label}: {invalid:?}");
    }
    let mime_error = a
        .put(
            "valid-key",
            Bytes::from_static(b"x"),
            "text/plain\r\nx-bad: 1",
        )
        .await
        .expect_err("control characters in MIME must fail");
    assert_eq!(mime_error.code, ErrorCode::InvalidInput);

    // delete
    a.delete("staging/hello.txt").await.expect("delete");
    let after = a.get("staging/hello.txt", None).await;
    assert!(after.is_err(), "{label}: deleted object must be gone");

    // presign 语义：有能力→返回可用 URL；无能力→结构化 unsupported
    match (
        caps.presign_get,
        a.presign_get("k", std::time::Duration::from_mins(5)).await,
    ) {
        (true, Ok(url)) => assert!(url.starts_with("http"), "{label}: presign url shape"),
        (false, Err(e)) => assert_eq!(
            e.code,
            ErrorCode::Unsupported,
            "{label}: structured unsupported"
        ),
        (true, Err(e)) => panic!("{label}: caps say presign_get but got err {e}"),
        (false, Ok(url)) => panic!("{label}: caps say no presign but got url {url}"),
    }
}

#[tokio::test]
async fn memory_contract() {
    let a = mem();
    contract_suite(&a, "memory").await;
}

#[tokio::test]
async fn local_fs_contract() {
    let (a, _dir) = local();
    contract_suite(&a, "local-fs").await;
}

#[tokio::test]
async fn local_fs_path_traversal_rejected() {
    let (a, _dir) = local();
    let err = a
        .put("../escape.txt", Bytes::from_static(b"x"), "text/plain")
        .await;
    assert!(err.is_err(), "traversal must be rejected");
    let err = a.get("/../etc/passwd", None).await;
    assert!(err.is_err(), "absolute escape must be rejected");
}
