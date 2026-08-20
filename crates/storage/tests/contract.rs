//! storage adapter 契约测试：memory / local-fs 全测，s3 经 MinIO（需
//! `HOLTFS_TEST_S3_ENDPOINT` 指向一个可写的 S3 兼容端点）。

use bytes::Bytes;
use holtfs_core::{ErrorCode, S3Config, StorageAdapter};
use holtfs_storage::{LocalFsAdapter, MemoryAdapter, S3Adapter};

fn mem() -> MemoryAdapter {
    MemoryAdapter::new()
}

fn local() -> (LocalFsAdapter, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    (LocalFsAdapter::new(dir.path()), dir)
}

fn s3() -> Option<S3Adapter> {
    let endpoint = std::env::var("HOLTFS_TEST_S3_ENDPOINT").ok()?;
    let cfg = S3Config::builder()
        .endpoint(endpoint)
        .region(std::env::var("HOLTFS_TEST_S3_REGION").unwrap_or_else(|_| "us-east-1".into()))
        .bucket(std::env::var("HOLTFS_TEST_S3_BUCKET").unwrap_or_else(|_| "holtfs-test".into()))
        .access_key_id(std::env::var("HOLTFS_TEST_S3_AK").unwrap_or_else(|_| "minioadmin".into()))
        .secret_access_key(
            std::env::var("HOLTFS_TEST_S3_SK").unwrap_or_else(|_| "minioadmin".into()),
        )
        .build();
    Some(S3Adapter::new(&cfg).expect("build s3"))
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
    assert!(
        listed.iter().any(|k| k.contains("hello.txt")),
        "{label}: list finds object"
    );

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

#[tokio::test]
async fn s3_contract() {
    let Some(a) = s3() else {
        eprintln!("HOLTFS_TEST_S3_ENDPOINT not set, skipping");
        return;
    };
    contract_suite(&a, "s3").await;
}
