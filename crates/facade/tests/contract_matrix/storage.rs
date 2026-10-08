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

fn managed(key: &str) -> ObjectLocator {
    ObjectLocator::managed(key).expect("managed locator")
}

fn managed_string(key: String) -> ObjectLocator {
    ObjectLocator::managed(key).expect("managed locator")
}

pub(crate) async fn storage_read_contract(
    storage: &dyn StorageAdapter,
    label: &str,
    key: &ObjectLocator,
) -> Result<Bytes> {
    storage
        .put(
            key,
            Bytes::from_static(b"0123456789"),
            "application/octet-stream",
        )
        .await
        .with_context(|| format!("{label}: put object"))?;
    let full = storage
        .get(key, None, byte_limit(64))
        .await
        .with_context(|| format!("{label}: get object"))?;
    ensure!(&full[..] == b"0123456789", "{label}: full read mismatch");
    let range = storage
        .get(key, Some(2..6), byte_limit(4))
        .await
        .with_context(|| format!("{label}: range read"))?;
    ensure!(&range[..] == b"2345", "{label}: range read mismatch");
    let bounded = storage.get(key, None, byte_limit(9)).await;
    ensure!(
        bounded.is_err_and(|error| error.code == ErrorCode::QuotaExceeded),
        "{label}: bounded get did not return quota_exceeded"
    );
    let head = storage
        .head(key)
        .await
        .with_context(|| format!("{label}: head object"))?;
    ensure!(
        head.key == key.key(),
        "{label}: head returned wrong logical key"
    );
    ensure!(head.size_bytes == 10, "{label}: head returned wrong size");
    ensure!(
        head.last_modified.timestamp() > 0,
        "{label}: head returned invalid last-modified"
    );
    let streamed = collect_storage_bytes(
        storage
            .get_stream(key)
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
    key: &ObjectLocator,
    copy_key: &ObjectLocator,
    source: &Bytes,
) -> Result<()> {
    storage
        .put(
            copy_key,
            Bytes::from_static(b"old"),
            "application/octet-stream",
        )
        .await
        .with_context(|| format!("{label}: seed copy destination"))?;
    storage
        .copy(key, copy_key)
        .await
        .with_context(|| format!("{label}: copy object"))?;
    let copied = storage
        .get(copy_key, None, byte_limit(64))
        .await
        .with_context(|| format!("{label}: read copied object"))?;
    ensure!(copied == source, "{label}: copied bytes mismatch");
    storage
        .copy(key, key)
        .await
        .with_context(|| format!("{label}: same-key copy"))?;
    let missing_copy = storage
        .copy(&managed_string(format!("{}.missing", key.key())), copy_key)
        .await;
    ensure!(
        missing_copy.is_err_and(|error| error.code == ErrorCode::NotFound),
        "{label}: missing copy source did not return not_found"
    );
    let prefix = key
        .key()
        .rsplit_once('/')
        .map_or(key.key(), |(value, _name)| value);
    let infos: Vec<_> = storage
        .list_stream(prefix)
        .try_collect()
        .await
        .with_context(|| format!("{label}: stream object metadata"))?;
    ensure!(
        infos
            .iter()
            .any(|info| info.key == key.key() && info.size_bytes == 10),
        "{label}: list stream did not return source metadata: {infos:?}"
    );
    ensure!(
        infos
            .iter()
            .any(|info| info.key == copy_key.key() && info.size_bytes == 10),
        "{label}: list stream did not return copy metadata: {infos:?}"
    );
    let listed = storage
        .list(prefix, item_limit(10))
        .await
        .with_context(|| format!("{label}: list objects"))?;
    ensure!(
        listed.iter().any(|listed_key| listed_key == key.key()),
        "{label}: list did not return {}: {listed:?}",
        key.key()
    );
    let partial_prefix = format!("{prefix}/pay");
    let partial = storage
        .list(&partial_prefix, item_limit(10))
        .await
        .with_context(|| format!("{label}: partial-prefix list"))?;
    ensure!(
        partial.iter().any(|listed_key| listed_key == key.key()),
        "{label}: partial-prefix list did not return {}: {partial:?}",
        key.key()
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
    key: &ObjectLocator,
    copy_key: &ObjectLocator,
) -> Result<()> {
    // D-impl-3：字面量构造绕过 core 构造器，adapter 入口复检仍按字符规则拒绝。
    for invalid in ["/absolute", "../escape", "a/./b", "a//b", "nul\0key"] {
        let Err(error) = storage
            .put(
                &ObjectLocator::Managed {
                    logical_key: invalid.to_string(),
                },
                Bytes::from_static(b"x"),
                "application/octet-stream",
            )
            .await
        else {
            bail!("{label}: invalid key {invalid:?} unexpectedly succeeded");
        };
        ensure!(
            error.code == ErrorCode::InvalidPath,
            "{label}: invalid key returned {}",
            error.code
        );
    }

    let presign = storage.presign_get(key, Duration::from_mins(1)).await;
    if storage.capabilities().presign_get {
        let url = presign.with_context(|| format!("{label}: presign GET"))?;
        ensure!(url.starts_with("http"), "{label}: malformed presign URL");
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
        .delete(key)
        .await
        .with_context(|| format!("{label}: delete object"))?;
    ensure!(
        storage.get(key, None, byte_limit(64)).await.is_err(),
        "{label}: deleted object remained readable"
    );
    storage
        .delete(copy_key)
        .await
        .with_context(|| format!("{label}: delete copied object"))?;
    Ok(())
}

/// §2.4 locator 防线（0015；三 adapter 入口各自复检，0023 D-impl-3）：`delete`/`copy`
/// 任一侧/`put`/`presign_put` 对 `Borrowed` → `invalid_input`（pinned constraint
/// `borrowed_object_immutable`）；`presign_put` 仅 `staging/` Managed；`presign_get`
/// 两态允许（按 capability 断言）。
pub(crate) async fn storage_locator_defense_contract(
    storage: &dyn StorageAdapter,
    label: &str,
) -> Result<()> {
    let borrowed = ObjectLocator::borrowed("imports/defense.bin").context("borrowed locator")?;
    let delete_error = storage
        .delete(&borrowed)
        .await
        .expect_err("delete(Borrowed) must fail");
    ensure!(
        delete_error.code == ErrorCode::InvalidInput
            && delete_error.constraint.as_deref() == Some("borrowed_object_immutable"),
        "{label}: delete(Borrowed) must be invalid_input/borrowed_object_immutable: \
         {delete_error:?}"
    );
    let put_error = storage
        .put(
            &borrowed,
            Bytes::from_static(b"x"),
            "application/octet-stream",
        )
        .await
        .expect_err("put(Borrowed) must fail");
    ensure!(
        put_error.code == ErrorCode::InvalidInput
            && put_error.constraint.as_deref() == Some("borrowed_object_immutable"),
        "{label}: put(Borrowed): {put_error:?}"
    );
    for (side, from, to) in [
        ("from", borrowed.clone(), managed("staging/defense-dst.bin")),
        ("to", managed("staging/defense-src.bin"), borrowed.clone()),
    ] {
        let error = storage
            .copy(&from, &to)
            .await
            .expect_err("copy with a Borrowed side must fail");
        ensure!(
            error.code == ErrorCode::InvalidInput
                && error.constraint.as_deref() == Some("borrowed_object_immutable"),
            "{label}: copy({side} Borrowed): {error:?}"
        );
    }
    let presign_put_borrowed = storage
        .presign_put(&borrowed, Duration::from_mins(5))
        .await
        .expect_err("presign_put(Borrowed) must fail");
    ensure!(
        presign_put_borrowed.code == ErrorCode::InvalidInput
            && presign_put_borrowed.constraint.as_deref() == Some("borrowed_object_immutable"),
        "{label}: presign_put(Borrowed): {presign_put_borrowed:?}"
    );
    let scope_error = storage
        .presign_put(&managed("content/abc"), Duration::from_mins(5))
        .await
        .expect_err("presign_put outside staging/ must fail");
    ensure!(
        scope_error.code == ErrorCode::InvalidInput
            && scope_error.constraint.as_deref() == Some("presign_put_scope"),
        "{label}: presign_put(content/) must be invalid_input/presign_put_scope: {scope_error:?}"
    );
    // presign_get 两态允许（borrowed 读是 adopt 的正当路径）——按 capability 断言。
    let presign_get = storage.presign_get(&borrowed, Duration::from_mins(5)).await;
    if storage.capabilities().presign_get {
        let url = presign_get.with_context(|| format!("{label}: presign GET on Borrowed"))?;
        ensure!(
            url.starts_with("http") && url.contains("imports/defense.bin"),
            "{label}: presign GET on Borrowed must sign the raw key: {url}"
        );
    } else {
        let error = presign_get.expect_err("capability-less backend must say unsupported");
        ensure!(
            error.code == ErrorCode::Unsupported,
            "{label}: presign_get(Borrowed) on capability-less backend returned {}",
            error.code
        );
    }
    Ok(())
}

/// 0015 §2.5 修复钉死（D-impl-2）：borrowed 对象带外播种在 managed prefix 之外
///（D-impl-4），经 `Borrowed` locator 读回——S3 非空 prefix 下此前必然错位
///（`full_key` 对一切 key 叠 prefix）。同时钉死「borrowed 永不被列举」。
pub(crate) async fn storage_borrowed_read_contract(
    fixture: &StorageFixture,
    label: &str,
) -> Result<()> {
    let borrowed_key = fixture.borrowed_key(&format!("imports/{}/regression.bin", Uuid::new_v4()));
    fixture
        .seed_borrowed(
            &borrowed_key,
            Bytes::from_static(b"borrowed regression bytes"),
            "application/octet-stream",
        )
        .await
        .with_context(|| format!("{label}: seed borrowed out of band"))?;
    let borrowed = ObjectLocator::borrowed(borrowed_key.clone()).context("borrowed locator")?;
    let storage = &*fixture.adapter;
    let head = storage
        .head(&borrowed)
        .await
        .with_context(|| format!("{label}: head borrowed outside the managed prefix"))?;
    ensure!(
        head.key == borrowed_key && head.size_bytes == 25,
        "{label}: borrowed head must return the raw logical key: {head:?}"
    );
    let read = storage
        .get(&borrowed, None, byte_limit(64))
        .await
        .with_context(|| format!("{label}: read borrowed outside the managed prefix"))?;
    ensure!(
        &read[..] == b"borrowed regression bytes",
        "{label}: borrowed bytes mismatch"
    );
    if storage.capabilities().presign_get {
        let url = storage
            .presign_get(&borrowed, Duration::from_mins(1))
            .await
            .with_context(|| format!("{label}: presign GET on Borrowed"))?;
        ensure!(
            !url.contains("matrix/"),
            "{label}: presign GET on Borrowed must not carry the managed prefix: {url}"
        );
    }
    let listed = storage
        .list("content/", item_limit(64))
        .await
        .with_context(|| format!("{label}: list managed namespace"))?;
    ensure!(
        !listed.iter().any(|key| key.contains("regression.bin")),
        "{label}: borrowed object must never be listed: {listed:?}"
    );
    Ok(())
}

pub(crate) async fn storage_contract(storage: &dyn StorageAdapter, label: &str) -> Result<()> {
    // 写路径 key 落在 staging/ 命名空间（presign_put/Managed 前缀防线下的合法形态）。
    let key = managed_string(format!("staging/contract/{}/payload.bin", Uuid::new_v4()));
    let copy_key = managed_string(key.key().replace("payload.bin", "payload-copy.bin"));
    let source = storage_read_contract(storage, label, &key).await?;
    storage_copy_and_list_contract(storage, label, &key, &copy_key, &source).await?;
    storage_locator_defense_contract(storage, label).await?;
    storage_boundary_contract(storage, label, &key, &copy_key).await
}
