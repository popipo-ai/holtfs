//! memory / local-fs 的零依赖快速契约测试。
//!
//! s3 与完整六组合由 facade 的 `contract_matrix` 通过 MinIO testcontainer 验证。

use std::num::{NonZeroU64, NonZeroUsize};

use bytes::Bytes;
use futures::{StreamExt as _, TryStreamExt as _};
use holtfs_core::{ByteStream, ErrorCode, FsError, ObjectLocator, StorageAdapter};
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

fn managed(key: &str) -> ObjectLocator {
    ObjectLocator::managed(key).expect("managed locator")
}

/// 字面量构造（绕过 core 验证型构造器）——D-impl-3：adapter 入口复检必须兜住这类
///「合法类型、非法语义」的 locator。
fn literal_managed(key: &str) -> ObjectLocator {
    ObjectLocator::Managed {
        logical_key: key.to_string(),
    }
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
        &managed("staging/hello-copy.txt"),
        Bytes::from_static(b"old"),
        "text/plain",
    )
    .await
    .expect("put copy destination");
    a.copy(
        &managed("staging/hello.txt"),
        &managed("staging/hello-copy.txt"),
    )
    .await
    .expect("copy");
    let copied = a
        .get(&managed("staging/hello-copy.txt"), None, byte_limit(64))
        .await
        .expect("read copy");
    assert_eq!(&copied, source);
    a.copy(&managed("staging/hello.txt"), &managed("staging/hello.txt"))
        .await
        .expect("same-key copy is idempotent");
    let missing_copy = a
        .copy(
            &managed("staging/missing.txt"),
            &managed("staging/unused.txt"),
        )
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
    // D-impl-3：字面量构造绕过 core 构造器，adapter 入口复检仍按字符规则拒绝。
    for invalid in ["/absolute", "../escape", "a/./b", "a//b", "nul\0key"] {
        let error = a
            .put(
                &literal_managed(invalid),
                Bytes::from_static(b"x"),
                "text/plain",
            )
            .await
            .expect_err("invalid object key must fail");
        assert_eq!(error.code, ErrorCode::InvalidPath, "{label}: {invalid:?}");
    }
    let mime_error = a
        .put(
            &managed("staging/valid-key"),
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

    a.delete(&managed("staging/hello.txt"))
        .await
        .expect("delete");
    let after = a
        .get(&managed("staging/hello.txt"), None, byte_limit(64))
        .await;
    assert!(after.is_err(), "{label}: deleted object must be gone");
    a.delete(&managed("staging/hello-copy.txt"))
        .await
        .expect("delete copy");
    let missing_head = a
        .head(&managed("staging/missing.txt"))
        .await
        .expect_err("missing head must fail");
    assert_eq!(missing_head.code, ErrorCode::NotFound);
    let missing_stream = a
        .get_stream(&managed("staging/missing.txt"))
        .await
        .err()
        .expect("missing stream must fail");
    assert_eq!(missing_stream.code, ErrorCode::NotFound);

    match (
        a.capabilities().presign_get,
        a.presign_get(&managed("staging/k"), std::time::Duration::from_mins(5))
            .await,
    ) {
        (true, Ok(url)) => assert!(url.starts_with("http"), "{label}: presign url shape"),
        (false, Err(error)) => assert_eq!(error.code, ErrorCode::Unsupported),
        (true, Err(error)) => panic!("{label}: caps say presign_get but got err {error}"),
        (false, Ok(url)) => panic!("{label}: caps say no presign but got url {url}"),
    }
}

/// §2.4 locator 防线（0015；三 adapter 入口各自复检，0023 D-impl-3）：
/// `delete`/`copy` 任一侧/`put`/`presign_put` 对 `Borrowed` → `invalid_input` +
/// constraint=`borrowed_object_immutable`；`presign_put` 仅 `staging/` Managed。
async fn assert_locator_defense(a: &dyn StorageAdapter, label: &str) {
    let borrowed = ObjectLocator::borrowed("imports/existing.bin").expect("borrowed locator");
    for (operation, outcome) in [
        (
            "delete",
            a.delete(&borrowed).await.err().map(|error| error.code),
        ),
        (
            "put",
            a.put(&borrowed, Bytes::from_static(b"x"), "text/plain")
                .await
                .err()
                .map(|error| error.code),
        ),
        (
            "copy-from",
            a.copy(&borrowed, &managed("staging/dst.txt"))
                .await
                .err()
                .map(|error| error.code),
        ),
        (
            "copy-to",
            a.copy(&managed("staging/src.txt"), &borrowed)
                .await
                .err()
                .map(|error| error.code),
        ),
        (
            "presign_put",
            a.presign_put(&borrowed, std::time::Duration::from_mins(5))
                .await
                .err()
                .map(|error| error.code),
        ),
    ] {
        let error = outcome.unwrap_or_else(|| panic!("{label}: {operation} on Borrowed succeeded"));
        assert_eq!(error, ErrorCode::InvalidInput, "{label}: {operation}");
    }
    let delete_error = a
        .delete(&borrowed)
        .await
        .expect_err("delete(Borrowed) must fail");
    assert_eq!(
        delete_error.constraint.as_deref(),
        Some("borrowed_object_immutable"),
        "{label}: borrowed write rejection must carry the pinned constraint"
    );
    // presign_put 仅 staging/ Managed：content/ Managed 拒绝（不同于能力 unsupported）。
    let scope_error = a
        .presign_put(
            &ObjectLocator::managed("content/abc").expect("managed locator"),
            std::time::Duration::from_mins(5),
        )
        .await
        .expect_err("presign_put outside staging/ must fail");
    assert_eq!(scope_error.code, ErrorCode::InvalidInput);
    assert_eq!(
        scope_error.constraint.as_deref(),
        Some("presign_put_scope"),
        "{label}: presign_put scope rejection must carry its constraint"
    );
    // presign_get 两态允许（borrowed 读是 adopt 的正当路径）——无能力后端只是
    // unsupported，而不是 invalid_input。
    let get_error = a
        .presign_get(&borrowed, std::time::Duration::from_mins(5))
        .await
        .expect_err("memory/local presign_get is unsupported");
    assert_eq!(get_error.code, ErrorCode::Unsupported, "{label}");
    // 字面量构造绕过 core 构造器：Managed 不在保留前缀 → adapter 复检拒绝。
    let literal = a
        .head(&literal_managed("prod/not-managed.png"))
        .await
        .expect_err("literal-constructed off-prefix Managed must fail");
    assert_eq!(literal.code, ErrorCode::InvalidInput);
    assert_eq!(
        literal.constraint.as_deref(),
        Some("managed_key_prefix"),
        "{label}"
    );
    let literal_borrowed = a
        .head(&ObjectLocator::Borrowed {
            object_key: "content/abc".to_string(),
        })
        .await
        .expect_err("literal-constructed reserved Borrowed must fail");
    assert_eq!(literal_borrowed.code, ErrorCode::InvalidInput);
    assert_eq!(
        literal_borrowed.constraint.as_deref(),
        Some("borrowed_key_reserved_prefix"),
        "{label}"
    );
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
        &managed("staging/hello.txt"),
        Bytes::from_static(b"hello holtfs"),
        "text/plain",
    )
    .await
    .expect("put");
    let got = a
        .get(&managed("staging/hello.txt"), None, byte_limit(64))
        .await
        .expect("get");
    assert_eq!(&got[..], b"hello holtfs", "{label}: put/get roundtrip");

    // range read
    let r = a
        .get(&managed("staging/hello.txt"), Some(0..5), byte_limit(5))
        .await
        .expect("range");
    assert_eq!(&r[..], b"hello", "{label}: range read");

    let too_large = a
        .get(&managed("staging/hello.txt"), None, byte_limit(4))
        .await
        .expect_err("bounded get must reject oversized aggregation");
    assert_eq!(too_large.code, ErrorCode::QuotaExceeded);

    // head + owned byte stream
    let info = a.head(&managed("staging/hello.txt")).await.expect("head");
    assert_eq!(info.key, "staging/hello.txt");
    assert_eq!(info.size_bytes, 12);
    assert!(info.last_modified.timestamp() > 0);
    let streamed = collect_bytes(
        a.get_stream(&managed("staging/hello.txt"))
            .await
            .expect("get stream"),
    )
    .await
    .expect("consume stream");
    assert_eq!(&streamed[..], b"hello holtfs");

    assert_copy_and_list(a, label, &got).await;
    assert_invalid_missing_and_presign(a, label).await;
    assert_locator_defense(a, label).await;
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

/// 带外播种的 borrowed 对象可读回且对 GC 不可见（D-impl-4 的 memory 通道）。
#[tokio::test]
async fn memory_seed_object_seeds_borrowed_out_of_band() {
    let a = mem();
    a.seed_object(
        "imports/existing.bin",
        Bytes::from_static(b"borrowed"),
        "application/octet-stream",
    )
    .await
    .expect("seed borrowed object");
    let borrowed = ObjectLocator::borrowed("imports/existing.bin").expect("borrowed locator");
    let head = a.head(&borrowed).await.expect("head seeded borrowed");
    assert_eq!(head.key, "imports/existing.bin");
    assert_eq!(head.size_bytes, 8);
    let read = a
        .get(&borrowed, None, byte_limit(64))
        .await
        .expect("read seeded borrowed");
    assert_eq!(&read[..], b"borrowed");
    // borrowed 对象永不被列举（managed 命名空间内不可见）。
    let listed = a
        .list("content/", item_limit(10))
        .await
        .expect("list content");
    assert!(listed.is_empty(), "{listed:?}");
}

#[tokio::test]
async fn local_fs_path_traversal_rejected() {
    let (a, _dir) = local();
    // D-impl-3：非法 key 经字面量构造进入，adapter 复检仍拒绝。
    let err = a
        .put(
            &literal_managed("../escape.txt"),
            Bytes::from_static(b"x"),
            "text/plain",
        )
        .await;
    assert!(err.is_err(), "traversal must be rejected");
    let err = a
        .get(&literal_managed("/../etc/passwd"), None, byte_limit(1024))
        .await;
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
    tokio::fs::create_dir(root.path().join("staging"))
        .await
        .expect("create staging directory");
    tokio::fs::symlink(outside.path(), root.path().join("staging/link"))
        .await
        .expect("create symlink");

    let head = adapter
        .head(&managed("staging/link/secret.txt"))
        .await
        .expect_err("head must reject symlink escape");
    assert_eq!(head.code, ErrorCode::InvalidPath);
    let stream = adapter
        .get_stream(&managed("staging/link/secret.txt"))
        .await
        .err()
        .expect("stream must reject symlink escape");
    assert_eq!(stream.code, ErrorCode::InvalidPath);
    let copy = adapter
        .copy(
            &managed("staging/link/secret.txt"),
            &managed("staging/safe.txt"),
        )
        .await
        .expect_err("copy must reject symlink escape");
    assert_eq!(copy.code, ErrorCode::InvalidPath);
    let listed = adapter
        .list_stream("staging/link/")
        .next()
        .await
        .expect("list stream must report an error")
        .expect_err("list stream must reject symlink escape");
    assert_eq!(listed.code, ErrorCode::InvalidPath);
}
