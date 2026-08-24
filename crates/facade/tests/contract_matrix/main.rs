//! 完整 adapter 契约矩阵。
//!
//! 同一套 DB、storage 与 L1 行为断言跑遍
//! db{sqlite,postgres} × storage{memory,local,s3} 六种组合。测试用
//! testcontainers 启动固定 PostgreSQL 17 与 MinIO 镜像，因此默认忽略；CI 与本地
//! `make test-contract` 显式运行，Docker 不可用时直接失败。

mod db_p1;
mod db_v2;
mod host_tx;
mod l1_limits;
mod l1_p1;
mod l1_p2;
mod shell;
mod storage;
mod support;
mod undo;

use anyhow::{Context as _, Result};
use holtfs_core::OssConfig;
use testcontainers_modules::{
    minio::MinIO,
    postgres::Postgres,
    testcontainers::{ImageExt as _, runners::AsyncRunner as _},
};
use uuid::Uuid;

use crate::{
    db_p1::{db_check_constraints_contract, db_contract},
    host_tx::host_transaction_contract,
    l1_p1::l1_contract,
    shell::shell_contract,
    storage::storage_contract,
    support::{
        DbKind, MINIO_PORT, POSTGRES_PORT, S3_ACCESS_KEY, S3_SECRET_KEY, StorageKind,
        create_minio_bucket, open_db, open_storage, oss_test_config, verify_postgres_v1_upgrade,
    },
    undo::undo_contract,
};

async fn run_case(
    db_kind: DbKind,
    storage_kind: StorageKind,
    postgres_url: &str,
    minio_endpoint: &str,
    oss_config: Option<&OssConfig>,
) -> Result<()> {
    let label = format!("{db_kind}+{storage_kind}");
    let db = open_db(db_kind, postgres_url)
        .await
        .with_context(|| format!("{label}: provision database"))?;
    let storage = open_storage(storage_kind, minio_endpoint, oss_config, Uuid::new_v4())
        .with_context(|| format!("{label}: provision storage"))?;
    db_contract(&*db.adapter)
        .await
        .with_context(|| format!("{label}: DB contract"))?;
    db_check_constraints_contract(db_kind, &db)
        .await
        .with_context(|| format!("{label}: DB CHECK constraint contract"))?;
    storage_contract(&*storage.adapter, &label)
        .await
        .with_context(|| format!("{label}: storage contract"))?;
    host_transaction_contract(db_kind, &db, &label)
        .await
        .with_context(|| format!("{label}: host transaction contract"))?;
    l1_contract(
        db.adapter.clone(),
        storage.adapter.clone(),
        &storage.host_seed,
        &label,
    )
    .await
    .with_context(|| format!("{label}: L1 contract"))?;
    undo_contract(db.adapter.clone(), storage.adapter.clone(), &label)
        .await
        .with_context(|| format!("{label}: undo contract"))?;
    shell_contract(db.adapter, storage.adapter.clone(), &label)
        .await
        .with_context(|| format!("{label}: shell contract"))?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker; run `make test-contract`"]
async fn all_nine_adapter_combinations() -> Result<()> {
    let postgres = Postgres::default()
        .with_tag("17.6-alpine")
        .start()
        .await
        .context("start PostgreSQL 17 testcontainer")?;
    let postgres_host = postgres
        .get_host()
        .await
        .context("resolve PostgreSQL testcontainer host")?;
    let postgres_port = postgres
        .get_host_port_ipv4(POSTGRES_PORT)
        .await
        .context("resolve PostgreSQL testcontainer port")?;
    let postgres_url =
        format!("postgres://postgres:postgres@{postgres_host}:{postgres_port}/postgres");
    verify_postgres_v1_upgrade(&postgres_url).await?;

    let minio = MinIO::default()
        .with_env_var("MINIO_ROOT_USER", S3_ACCESS_KEY)
        .with_env_var("MINIO_ROOT_PASSWORD", S3_SECRET_KEY)
        .start()
        .await
        .context("start MinIO testcontainer")?;
    let minio_host = minio
        .get_host()
        .await
        .context("resolve MinIO testcontainer host")?;
    let minio_port = minio
        .get_host_port_ipv4(MINIO_PORT)
        .await
        .context("resolve MinIO testcontainer port")?;
    let minio_endpoint = format!("http://{minio_host}:{minio_port}");
    create_minio_bucket(&minio_endpoint).await?;

    for db_kind in [DbKind::Sqlite, DbKind::Postgres, DbKind::PostgresBound] {
        for storage_kind in [StorageKind::Memory, StorageKind::Local, StorageKind::S3] {
            run_case(db_kind, storage_kind, &postgres_url, &minio_endpoint, None).await?;
        }
    }
    // 0015 D6：真实 OSS 凭证列——无凭证环境显式跳过（oss_test_config 已 log 原因）。
    if let Some(oss) = oss_test_config() {
        for db_kind in [DbKind::Sqlite, DbKind::Postgres, DbKind::PostgresBound] {
            run_case(
                db_kind,
                StorageKind::Oss,
                &postgres_url,
                &minio_endpoint,
                Some(&oss),
            )
            .await?;
        }
    }
    Ok(())
}
