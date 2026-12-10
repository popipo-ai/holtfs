//! 完整 adapter 契约矩阵。
//!
//! 同一套 DB、storage 与 L1 行为断言跑遍
//! db{sqlite,postgres,postgres-bound,postgres-bound-current-only} ×
//! storage{memory,local,s3,oss} 十六种组合。测试用 testcontainers 启动固定
//! PostgreSQL 17 与 MinIO 镜像，因此默认忽略；CI 与本地 `make test-contract`
//! 显式运行，Docker 不可用时直接失败。OSS 列由 `HOLTFS_TEST_OSS_*` 真实凭证驱动
//!（0023 D-impl-8）：无凭证环境显式跳过（eprintln 标记，exit 绿）；
//! `HOLTFS_REQUIRE_OSS=1` 时凭证不齐即 fail-closed 红。

#[path = "../common/kernel_fixture.rs"]
mod kernel_fixture;

mod current_only;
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

use anyhow::{Context as _, Result, ensure};
use holtfs_core::{Actor, ErrorCode, NodeKind, OpCtx};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{
        Image, ImageExt as _,
        core::{ContainerPort, WaitFor},
        runners::AsyncRunner as _,
    },
};
use uuid::Uuid;

use crate::{
    current_only::current_only_contract,
    db_p1::{db_check_constraints_contract, db_contract},
    host_tx::host_transaction_contract,
    l1_p1::l1_contract,
    shell::shell_contract,
    storage::{storage_borrowed_read_contract, storage_contract},
    support::{
        DbHandle, DbKind, MINIO_PORT, OssCredentials, POSTGRES_PORT, S3_ACCESS_KEY, S3_SECRET_KEY,
        StorageKind, create_minio_bucket, open_db, open_storage, verify_postgres_v1_upgrade,
    },
    undo::undo_contract,
};

/// MinIO server 的 testcontainers 镜像（Chainguard 构建）。
///
/// 上游事实（2026-09）：MinIO 归档社区版仓库并从 Docker Hub/Quay 移除全部官方镜像
/// （`minio/minio` 不再可拉取）；这里改用 Chainguard 维护的 minio 构建——同一
/// MinIO server，S3 语义不变。Chainguard 免费层只发布浮动的 `latest`，故以
/// manifest list digest 钉住（升级 = 显式 bump digest）。该镜像缺少 EXPOSE 元数据，
/// `publish_all_ports` 只映射 EXPOSE 过的端口，故经 `expose_ports` 显式声明
/// S3 API 端口。
#[derive(Debug, Clone)]
struct ContractMinio {
    env_vars: std::collections::BTreeMap<String, String>,
}

impl Default for ContractMinio {
    fn default() -> Self {
        Self {
            env_vars: std::collections::BTreeMap::from([(
                "MINIO_CONSOLE_ADDRESS".to_string(),
                ":9001".to_string(),
            )]),
        }
    }
}

impl Image for ContractMinio {
    fn name(&self) -> &'static str {
        "cgr.dev/chainguard/minio"
    }

    fn tag(&self) -> &'static str {
        "latest@sha256:71674988a1c7ddd5724928633199152b11e4ddefd6c6ce2d60772ff4a8f22ca9"
    }

    fn ready_conditions(&self) -> Vec<WaitFor> {
        vec![WaitFor::message_on_stderr("API:")]
    }

    fn env_vars(
        &self,
    ) -> impl IntoIterator<
        Item = (
            impl Into<std::borrow::Cow<'_, str>>,
            impl Into<std::borrow::Cow<'_, str>>,
        ),
    > {
        &self.env_vars
    }

    fn cmd(&self) -> impl IntoIterator<Item = impl Into<std::borrow::Cow<'_, str>>> {
        ["server", "/data"]
    }

    fn expose_ports(&self) -> &[ContainerPort] {
        &[ContainerPort::Tcp(MINIO_PORT)]
    }
}

async fn run_case(
    db_kind: DbKind,
    storage_kind: StorageKind,
    postgres_url: &str,
    minio_endpoint: &str,
    oss: Option<&OssCredentials>,
) -> Result<()> {
    let label = format!("{db_kind}+{storage_kind}");
    let db = open_db(db_kind, postgres_url)
        .await
        .with_context(|| format!("{label}: provision database"))?;
    let storage = open_storage(storage_kind, minio_endpoint, Uuid::new_v4(), oss)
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
    // D-impl-2：S3 非空 prefix + borrowed 读回（0015 §2.5 修复钉死）。
    storage_borrowed_read_contract(&storage, &label)
        .await
        .with_context(|| format!("{label}: storage borrowed-read regression"))?;
    host_transaction_contract(db_kind, &db, &label)
        .await
        .with_context(|| format!("{label}: host transaction contract"))?;
    l1_contract(db.adapter.clone(), &storage, &label)
        .await
        .with_context(|| format!("{label}: L1 contract"))?;
    undo_contract(db.adapter.clone(), storage.adapter.clone(), &label)
        .await
        .with_context(|| format!("{label}: undo contract"))?;
    // 0022 Phase 5：current_only 臂的定向证据（R1/R2/R3/R6）——回执重放、互斥列
    // 无残留、载荷完整性与生命周期重放，全在真实后端上执行（R9：不整组跳过）。
    if db_kind == DbKind::PostgresBoundCurrentOnly {
        current_only_contract(&db, &storage, &label)
            .await
            .with_context(|| format!("{label}: current_only contract"))?;
    }
    shell_contract(db.adapter.clone(), storage.adapter.clone(), &label)
        .await
        .with_context(|| format!("{label}: shell contract"))?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker; run `make test-contract`"]
async fn all_sixteen_adapter_combinations() -> Result<()> {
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

    let minio = ContractMinio::default()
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

    // OSS 列一次性解析（D-impl-8）：无凭证 → 每 db 臂显式跳过并打日志；
    // HOLTFS_REQUIRE_OSS=1 → 无凭证在这里直接红。
    let oss = OssCredentials::require_or_skip()?;
    for db_kind in [
        DbKind::Sqlite,
        DbKind::Postgres,
        DbKind::PostgresBound,
        DbKind::PostgresBoundCurrentOnly,
    ] {
        for storage_kind in [StorageKind::Memory, StorageKind::Local, StorageKind::S3] {
            run_case(db_kind, storage_kind, &postgres_url, &minio_endpoint, None).await?;
        }
        match &oss {
            Some(credentials) => {
                run_case(
                    db_kind,
                    StorageKind::Oss,
                    &postgres_url,
                    &minio_endpoint,
                    Some(credentials),
                )
                .await?;
            }
            None => eprintln!(
                "contract matrix: {db_kind}+oss skipped — HOLTFS_TEST_OSS_* credentials not set \
                 (set HOLTFS_REQUIRE_OSS=1 to fail instead)"
            ),
        }
    }
    Ok(())
}

/// Run one kernel arm against one storage backend, reusing **every** existing behavior
/// assertion from the Rust-adapter matrix without loosening any of them.
async fn run_kernel_case(
    arm_kind: kernel_fixture::KernelArmKind,
    db_kind: DbKind,
    storage_kind: StorageKind,
    postgres_url: &str,
    minio_endpoint: &str,
    oss: Option<&OssCredentials>,
) -> Result<()> {
    let label = format!("kernel-{}+{storage_kind}", arm_kind.label());
    let arm = kernel_fixture::provision_arm(postgres_url, arm_kind, &label).await?;
    let db = DbHandle {
        adapter: arm.adapter.clone(),
        url: arm.runtime_url.clone(),
        admin_url: arm.admin_url.clone(),
        schema: arm.schema.clone(),
        layout: arm.layout.clone(),
    };
    let storage = open_storage(storage_kind, minio_endpoint, Uuid::new_v4(), oss)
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
    storage_borrowed_read_contract(&storage, &label)
        .await
        .with_context(|| format!("{label}: storage borrowed-read regression"))?;
    host_transaction_contract(db_kind, &db, &label)
        .await
        .with_context(|| format!("{label}: host transaction contract"))?;
    l1_contract(db.adapter.clone(), &storage, &label)
        .await
        .with_context(|| format!("{label}: L1 contract"))?;
    undo_contract(db.adapter.clone(), storage.adapter.clone(), &label)
        .await
        .with_context(|| format!("{label}: undo contract"))?;
    if db_kind == DbKind::PostgresBoundCurrentOnly {
        current_only_contract(&db, &storage, &label)
            .await
            .with_context(|| format!("{label}: current_only contract"))?;
    }
    shell_contract(db.adapter.clone(), storage.adapter.clone(), &label)
        .await
        .with_context(|| format!("{label}: shell contract"))?;

    if matches!(
        arm_kind,
        kernel_fixture::KernelArmKind::BoundFull | kernel_fixture::KernelArmKind::BoundCurrentOnly
    ) {
        assert_column_grant_is_enforced(&arm, &db, &label).await?;
    }
    Ok(())
}

/// Revoke one required mapped column, prove the kernel write is rejected by PostgreSQL
/// (`42501`), then restore the column-level GRANT for subsequent cases.
async fn assert_column_grant_is_enforced(
    arm: &kernel_fixture::KernelArm,
    db: &DbHandle,
    label: &str,
) -> Result<()> {
    use sqlx::Executor as _;

    let mut admin = arm.admin_connection().await?;
    let role_q = holtfs_core::quote_pg_ident(&arm.role);
    let revoke = format!(
        "REVOKE INSERT ({}) ON {} FROM {role_q}",
        arm.nodes_name, arm.nodes_qualified
    );
    admin
        .execute(revoke.as_str())
        .await
        .with_context(|| format!("{label}: revoke a required column"))?;
    let denied = db
        .adapter
        .create_node(
            Uuid::new_v4(),
            None,
            "grant-denied.txt",
            NodeKind::Directory,
            None,
            OpCtx::autonomous(Actor::agent("kernel-grant-probe", "1")?),
        )
        .await;
    ensure!(
        denied.is_err_and(|error| error.code == ErrorCode::Backend),
        "{label}: revoked column grant must make the kernel write fail via PostgreSQL"
    );
    let grant = format!(
        "GRANT INSERT ({}) ON {} TO {role_q}",
        arm.nodes_name, arm.nodes_qualified
    );
    admin
        .execute(grant.as_str())
        .await
        .with_context(|| format!("{label}: restore the revoked column grant"))?;
    Ok(())
}

/// Phase 4 acceptance: the generated PG function kernel, through `PgRpcAdapter`, must
/// pass the full existing PG three-arm contract matrix × `{memory, local, s3}` (plus
/// `oss` when credentials are present) with zero assertion changes.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker; run the pg_rpc_kernel_contract_matrix target"]
async fn pg_rpc_kernel_contract_matrix() -> Result<()> {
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

    let minio = ContractMinio::default()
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

    let oss = OssCredentials::require_or_skip()?;
    for (arm_kind, db_kind) in [
        (kernel_fixture::KernelArmKind::Managed, DbKind::Postgres),
        (
            kernel_fixture::KernelArmKind::BoundFull,
            DbKind::PostgresBound,
        ),
        (
            kernel_fixture::KernelArmKind::BoundCurrentOnly,
            DbKind::PostgresBoundCurrentOnly,
        ),
    ] {
        for storage_kind in [StorageKind::Memory, StorageKind::Local, StorageKind::S3] {
            run_kernel_case(
                arm_kind,
                db_kind,
                storage_kind,
                &postgres_url,
                &minio_endpoint,
                None,
            )
            .await?;
        }
        match &oss {
            Some(credentials) => {
                run_kernel_case(
                    arm_kind,
                    db_kind,
                    StorageKind::Oss,
                    &postgres_url,
                    &minio_endpoint,
                    Some(credentials),
                )
                .await?;
            }
            None => eprintln!(
                "kernel matrix: {}+oss skipped — HOLTFS_TEST_OSS_* credentials not set",
                arm_kind.label()
            ),
        }
    }
    Ok(())
}
