//! memory / local-fs 的零依赖快速契约测试。
//!
//! s3 与完整六组合由 facade 的 `contract_matrix` 通过 MinIO testcontainer 验证。

use std::num::{NonZeroU64, NonZeroUsize};

use bytes::Bytes;
use futures::{StreamExt as _, TryStreamExt as _};
use holtfs_core::{ByteStream, ErrorCode, FsError, StorageAdapter};
use holtfs_storage::{LocalFsAdapter, MemoryAdapter};

fn mem() -> MemoryAdapter {
    MemoryAdapter::new()
}

fn local() -> (LocalFsAdapter, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    (LocalFsAdapter::new(dir.path()), dir)
}

fn byte_limit(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap_or(NonZeroU64::MIN)
}

fn item_limit(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).unwrap_or(NonZeroUsize::MIN)
}

async fn collect_bytes(stream: ByteStream) -> Result<Bytes, FsError> {
    stream
        .try_fold(Vec::new(), |mut output, chunk| async move {
            output.extend_from_slice(&chunk);
            Ok(output)
        })
        .await
        .map(Bytes::from)
}

async fn assert_copy_and_list(a: &dyn StorageAdapter, label: &str, source: &Bytes) {
    a.put(
        "staging/hello-copy.txt",
        Bytes::from_static(b"old"),
        "text/plain",
    )
    .await
    .expect("put copy destination");
    a.copy("staging/hello.txt", "staging/hello-copy.txt")
        .await
        .expect("copy");
    let copied = a
        .get("staging/hello-copy.txt", None, byte_limit(64))
        .await
        .expect("read copy");
    assert_eq!(&copied, source);
    a.copy("staging/hello.txt", "staging/hello.txt")
        .await
        .expect("same-key copy is idempotent");
    let missing_copy = a
        .copy("staging/missing.txt", "staging/unused.txt")
        .await
        .expect_err("missing copy source must fail");
    assert_eq!(missing_copy.code, ErrorCode::NotFound);

    let mut infos: Vec<_> = a
        .list_stream("staging/")
        .try_collect()
        .await
        .expect("list stream");
    infos.sort_by(|left, right| left.key.cmp(&right.key));
    assert_eq!(infos.len(), 2);
    assert_eq!(infos[0].key, "staging/hello-copy.txt");
    assert_eq!(infos[0].size_bytes, 12);
    assert_eq!(infos[1].key, "staging/hello.txt");
    let listed = a.list("staging/", item_limit(10)).await.expect("list");
    assert_eq!(
        listed,
        vec!["staging/hello-copy.txt", "staging/hello.txt"],
        "{label}: logical keys"
    );
    let partial = a
        .list("staging/hello.t", item_limit(10))
        .await
        .expect("partial-prefix list");
    assert_eq!(
        partial,
        vec!["staging/hello.txt"],
        "{label}: list uses object-prefix rather than directory semantics"
    );
    let list_limit = a
        .list("staging/", item_limit(1))
        .await
        .expect_err("bounded list must reject oversized aggregation");
    assert_eq!(list_limit.code, ErrorCode::QuotaExceeded);
}

async fn assert_invalid_missing_and_presign(a: &dyn StorageAdapter, label: &str) {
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
    let invalid_list = a
        .list_stream("../")
        .next()
        .await
        .expect("invalid list prefix must produce one error")
        .expect_err("invalid list prefix must fail");
    assert_eq!(invalid_list.code, ErrorCode::InvalidPath);

    a.delete("staging/hello.txt").await.expect("delete");
    let after = a.get("staging/hello.txt", None, byte_limit(64)).await;
    assert!(after.is_err(), "{label}: deleted object must be gone");
    a.delete("staging/hello-copy.txt")
        .await
        .expect("delete copy");
    let missing_head = a
        .head("staging/missing.txt")
        .await
        .expect_err("missing head must fail");
    assert_eq!(missing_head.code, ErrorCode::NotFound);
    let missing_stream = a
        .get_stream("staging/missing.txt")
        .await
        .err()
        .expect("missing stream must fail");
    assert_eq!(missing_stream.code, ErrorCode::NotFound);

    match (
        a.capabilities().presign_get,
        a.presign_get("k", std::time::Duration::from_mins(5)).await,
    ) {
        (true, Ok(url)) => assert!(url.starts_with("http"), "{label}: presign url shape"),
        (false, Err(error)) => assert_eq!(error.code, ErrorCode::Unsupported),
        (true, Err(error)) => panic!("{label}: caps say presign_get but got err {error}"),
        (false, Ok(url)) => panic!("{label}: caps say no presign but got url {url}"),
    }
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
    let got = a
        .get("staging/hello.txt", None, byte_limit(64))
        .await
        .expect("get");
    assert_eq!(&got[..], b"hello holtfs", "{label}: put/get roundtrip");

    // range read
    let r = a
        .get("staging/hello.txt", Some(0..5), byte_limit(5))
        .await
        .expect("range");
    assert_eq!(&r[..], b"hello", "{label}: range read");

    let too_large = a
        .get("staging/hello.txt", None, byte_limit(4))
        .await
        .expect_err("bounded get must reject oversized aggregation");
    assert_eq!(too_large.code, ErrorCode::QuotaExceeded);

    // head + owned byte stream
    let info = a.head("staging/hello.txt").await.expect("head");
    assert_eq!(info.key, "staging/hello.txt");
    assert_eq!(info.size_bytes, 12);
    assert!(info.last_modified.timestamp() > 0);
    let streamed = collect_bytes(a.get_stream("staging/hello.txt").await.expect("get stream"))
        .await
        .expect("consume stream");
    assert_eq!(&streamed[..], b"hello holtfs");

    assert_copy_and_list(a, label, &got).await;
    assert_invalid_missing_and_presign(a, label).await;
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
    let err = a.get("/../etc/passwd", None, byte_limit(1024)).await;
    assert!(err.is_err(), "absolute escape must be rejected");
}

#[cfg(unix)]
#[tokio::test]
async fn local_fs_streaming_surfaces_reject_symlink_escape() {
    let (adapter, root) = local();
    let outside = tempfile::tempdir().expect("outside tempdir");
    tokio::fs::write(outside.path().join("secret.txt"), b"secret")
        .await
        .expect("write outside file");
    tokio::fs::symlink(outside.path(), root.path().join("link"))
        .await
        .expect("create symlink");

    let head = adapter
        .head("link/secret.txt")
        .await
        .expect_err("head must reject symlink escape");
    assert_eq!(head.code, ErrorCode::InvalidPath);
    let stream = adapter
        .get_stream("link/secret.txt")
        .await
        .err()
        .expect("stream must reject symlink escape");
    assert_eq!(stream.code, ErrorCode::InvalidPath);
    let copy = adapter
        .copy("link/secret.txt", "safe.txt")
        .await
        .expect_err("copy must reject symlink escape");
    assert_eq!(copy.code, ErrorCode::InvalidPath);
    let listed = adapter
        .list_stream("link/")
        .next()
        .await
        .expect("list stream must report an error")
        .expect_err("list stream must reject symlink escape");
    assert_eq!(listed.code, ErrorCode::InvalidPath);
}
