//! Storage adapter contracts across memory, local, and S3.
//!
//! Local symlink escape remains covered by `holtfs-storage` tests/contract.rs.

use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use bytes::Bytes;
use futures::TryStreamExt as _;
use holtfs_core::{ErrorCode, ObjectLocator, StorageAdapter};
use uuid::Uuid;

use crate::support::*;

pub(crate) async fn storage_read_contract(
    storage: &dyn StorageAdapter,
    label: &str,
    key: &str,
) -> Result<Bytes> {
    let locator = managed(key);
    storage
        .put(
            &locator,
            Bytes::from_static(b"0123456789"),
            "application/octet-stream",
        )
        .await
        .with_context(|| format!("{label}: put object"))?;
    let full = storage
        .get(&locator, None, byte_limit(64))
        .await
        .with_context(|| format!("{label}: get object"))?;
    ensure!(&full[..] == b"0123456789", "{label}: full read mismatch");
    let range = storage
        .get(&locator, Some(2..6), byte_limit(4))
        .await
        .with_context(|| format!("{label}: range read"))?;
    ensure!(&range[..] == b"2345", "{label}: range read mismatch");
    let bounded = storage.get(&locator, None, byte_limit(9)).await;
    ensure!(
        bounded.is_err_and(|error| error.code == ErrorCode::QuotaExceeded),
        "{label}: bounded get did not return quota_exceeded"
    );
    let head = storage
        .head(&locator)
        .await
        .with_context(|| format!("{label}: head object"))?;
    ensure!(head.key == key, "{label}: head returned wrong logical key");
    ensure!(head.size_bytes == 10, "{label}: head returned wrong size");
    ensure!(
        head.last_modified.timestamp() > 0,
        "{label}: head returned invalid last-modified"
    );
    let streamed = collect_storage_bytes(
        storage
            .get_stream(&locator)
            .await
            .with_context(|| format!("{label}: open byte stream"))?,
    )
    .await?;
    ensure!(streamed == full, "{label}: streamed bytes mismatch");
    Ok(full)
}

pub(crate) async fn storage_copy_and_list_contract(
    storage: &dyn StorageAdapter,
    label: &str,
    key: &str,
    copy_key: &str,
    source: &Bytes,
) -> Result<()> {
    storage
        .put(
            &managed(copy_key),
            Bytes::from_static(b"old"),
            "application/octet-stream",
        )
        .await
        .with_context(|| format!("{label}: seed copy destination"))?;
    storage
        .copy(&managed(key), &managed(copy_key))
        .await
        .with_context(|| format!("{label}: copy object"))?;
    let copied = storage
        .get(&managed(copy_key), None, byte_limit(64))
        .await
        .with_context(|| format!("{label}: read copied object"))?;
    ensure!(copied == source, "{label}: copied bytes mismatch");
    storage
        .copy(&managed(key), &managed(key))
        .await
        .with_context(|| format!("{label}: same-key copy"))?;
    let missing_copy = storage
        .copy(&managed(&format!("{key}.missing")), &managed(copy_key))
        .await;
    ensure!(
        missing_copy.is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: missing copy source did not return not_found"
    );
    let prefix = key.rsplit_once('/').map_or(key, |(value, _name)| value);
    let infos: Vec<_> = storage
        .list_stream(prefix)
        .try_collect()
        .await
        .with_context(|| format!("{label}: stream object metadata"))?;
    ensure!(
        infos
            .iter()
            .any(|info| info.key == key && info.size_bytes == 10),
        "{label}: list stream did not return source metadata: {infos:?}"
    );
    ensure!(
        infos
            .iter()
            .any(|info| info.key == copy_key && info.size_bytes == 10),
        "{label}: list stream did not return copy metadata: {infos:?}"
    );
    let listed = storage
        .list(prefix, item_limit(10))
        .await
        .with_context(|| format!("{label}: list objects"))?;
    ensure!(
        listed.iter().any(|listed_key| listed_key == key),
        "{label}: list did not return {key}: {listed:?}"
    );
    let partial_prefix = format!("{prefix}/pay");
    let partial = storage
        .list(&partial_prefix, item_limit(10))
        .await
        .with_context(|| format!("{label}: partial-prefix list"))?;
    ensure!(
        partial.iter().any(|listed_key| listed_key == key),
        "{label}: partial-prefix list did not return {key}: {partial:?}"
    );
    let bounded_list = storage.list(prefix, item_limit(1)).await;
    ensure!(
        bounded_list.is_err_and(|error| error.code == ErrorCode::QuotaExceeded),
        "{label}: bounded list did not return quota_exceeded"
    );
    Ok(())
}

pub(crate) async fn storage_boundary_contract(
    storage: &dyn StorageAdapter,
    label: &str,
    key: &str,
    copy_key: &str,
) -> Result<()> {
    // 非法 key 在 locator 构造边界即被拒绝（类型即校验，adapter 永远见不到它们）。
    for invalid in ["/absolute", "../escape", "a/./b", "a//b", "nul\0key"] {
        ensure!(
            ObjectLocator::managed(invalid).is_err() && ObjectLocator::borrowed(invalid).is_err(),
            "{label}: invalid key {invalid:?} unexpectedly constructed a locator"
        );
    }

    // 0015 §2.4 防线：borrowed 拒绝变更类操作；只读路径是正当的。
    let borrowed_locator = borrowed("prod/legacy/existing.bin");
    for (operation, outcome) in [
        ("delete", storage.delete(&borrowed_locator).await),
        (
            "put",
            storage
                .put(
                    &borrowed_locator,
                    Bytes::from_static(b"x"),
                    "application/octet-stream",
                )
                .await,
        ),
    ] {
        let Err(error) = outcome else {
            bail!("{label}: {operation} on borrowed unexpectedly succeeded");
        };
        ensure!(
            error.code == ErrorCode::InvalidInput
                && error.constraint.as_deref() == Some("borrowed_object_immutable"),
            "{label}: {operation} on borrowed returned {} ({:?})",
            error.code,
            error.constraint
        );
    }
    let copy_from_borrowed = storage.copy(&borrowed_locator, &managed(key)).await;
    ensure!(
        copy_from_borrowed.is_err_and(|error| error.code == ErrorCode::InvalidInput),
        "{label}: copy from borrowed did not return invalid_input"
    );
    let presign_put_borrowed = storage
        .presign_put(&borrowed_locator, Duration::from_mins(1))
        .await;
    ensure!(
        presign_put_borrowed.is_err_and(|error| error.code == ErrorCode::InvalidInput),
        "{label}: presign_put on borrowed did not return invalid_input"
    );
    // presign_put 只允许 staging 逻辑 key（即使 managed）。
    let presign_put_content = storage
        .presign_put(
            &managed("content/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            Duration::from_mins(1),
        )
        .await;
    ensure!(
        presign_put_content.is_err_and(|error| error.code == ErrorCode::InvalidInput),
        "{label}: presign_put on content key did not return invalid_input"
    );

    let presign = storage
        .presign_get(&managed(key), Duration::from_mins(1))
        .await;
    if storage.capabilities().presign_get {
        let url = presign.with_context(|| format!("{label}: presign GET"))?;
        ensure!(url.starts_with("http"), "{label}: malformed presign URL");
        // borrowed 读的 presign 同样是正当路径（adopt 场景）。
        let borrowed_url = storage
            .presign_get(&borrowed_locator, Duration::from_mins(1))
            .await
            .with_context(|| format!("{label}: presign GET for borrowed"))?;
        ensure!(
            borrowed_url.starts_with("http"),
            "{label}: malformed borrowed presign URL"
        );
    } else {
        let Err(error) = presign else {
            bail!("{label}: presign unexpectedly succeeded");
        };
        ensure!(
            error.code == ErrorCode::Unsupported,
            "{label}: unsupported presign returned {}",
            error.code
        );
    }

    storage
        .delete(&managed(key))
        .await
        .with_context(|| format!("{label}: delete object"))?;
    ensure!(
        storage
            .get(&managed(key), None, byte_limit(64))
            .await
            .is_err(),
        "{label}: deleted object remained readable"
    );
    storage
        .delete(&managed(copy_key))
        .await
        .with_context(|| format!("{label}: delete copied object"))?;
    Ok(())
}

pub(crate) async fn storage_contract(storage: &dyn StorageAdapter, label: &str) -> Result<()> {
    let key = format!("staging/contract/{}/payload.bin", Uuid::new_v4());
    let copy_key = key.replace("payload.bin", "payload-copy.bin");
    let source = storage_read_contract(storage, label, &key).await?;
    storage_copy_and_list_contract(storage, label, &key, &copy_key, &source).await?;
    storage_boundary_contract(storage, label, &key, &copy_key).await
}
