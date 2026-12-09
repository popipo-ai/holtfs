//! Real PostgreSQL 17 and MinIO acceptance contract for `holtfs doctor`.

use std::{num::NonZeroU64, ops::Range, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, bail, ensure};
use bytes::Bytes;
use clap::Parser as _;
use holtfs::{
    ByteStream, DbConfig, Dialect, FsConfig, FsError, ObjectInfo, ObjectInfoStream, ObjectLocator,
    S3Config, StorageAdapter, StorageBackend, StorageCaps, StorageConfig,
};
use holtfs_cli::{Cli, CommandResult, doctor, execute};
use rusty_s3::{Bucket, Credentials, S3Action as _, UrlStyle};
use sqlx::{Connection as _, Executor as _};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{
        Image, ImageExt as _,
        core::{ContainerPort, WaitFor},
        runners::AsyncRunner as _,
    },
};
use tokio::process::Command;
use uuid::Uuid;

const POSTGRES_PORT: u16 = 5432;
const MINIO_PORT: u16 = 9000;
const S3_ACCESS_KEY: &str = "minioadmin";
const S3_SECRET_KEY: &str = "minioadmin";
const S3_BUCKET: &str = "holtfs-doctor-contract";
const S3_REGION: &str = "us-east-1";

/// MinIO server 的 testcontainers 镜像（Chainguard 构建；与 contract_matrix 同一定义）。
///
/// 上游事实（2026-09）：MinIO 归档社区版仓库并从 Docker Hub/Quay 移除全部官方镜像；
/// 这里用 Chainguard 维护的 minio 构建——同一 MinIO server，S3 语义不变。Chainguard
/// 免费层只有浮动的 `latest`，故以 manifest list digest 钉住（升级 = 显式 bump
/// digest）。该镜像没有 EXPOSE 元数据，故经 `expose_ports` 显式声明 S3 API 端口。
#[derive(Debug, Clone)]
struct DoctorMinio {
    env_vars: std::collections::BTreeMap<String, String>,
}

impl Default for DoctorMinio {
    fn default() -> Self {
        Self {
            env_vars: std::collections::BTreeMap::from([(
                "MINIO_CONSOLE_ADDRESS".to_string(),
                ":9001".to_string(),
            )]),
        }
    }
}

impl Image for DoctorMinio {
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

fn rendered(result: &CommandResult, json: bool) -> String {
    String::from_utf8_lossy(&result.render(json)).into_owned()
}

async fn create_bucket(endpoint: &str) -> Result<()> {
    let endpoint = endpoint.parse().context("parse MinIO endpoint")?;
    let bucket = Bucket::new(endpoint, UrlStyle::Path, S3_BUCKET, S3_REGION)
        .context("build bucket request")?;
    let credentials = Credentials::new(S3_ACCESS_KEY, S3_SECRET_KEY);
    // Chainguard 构建在 "API:" 日志之后到 S3 网关可写之间仍有窗口
    //（XMinioServerNotInitialized 503）；有界重试收敛之。
    let client = reqwest::Client::new();
    let mut last_status = None;
    for _ in 0..20 {
        let response = client
            .put(
                bucket
                    .create_bucket(&credentials)
                    .sign(Duration::from_mins(1)),
            )
            .send()
            .await
            .context("create MinIO bucket")?;
        if response.status().is_success() {
            return Ok(());
        }
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        last_status = Some(status);
        if !body.contains("ServerNotInitialized") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    bail!(
        "MinIO create bucket returned {}",
        last_status.map_or_else(|| "unknown".to_string(), |s| s.to_string())
    )
}

fn config(database_url: &str, schema: &str, endpoint: &str, bucket: &str) -> FsConfig {
    FsConfig::builder()
        .db(DbConfig::builder().url(database_url).schema(schema).build())
        .storage(
            StorageConfig::builder()
                .backend(StorageBackend::S3(
                    S3Config::builder()
                        .endpoint(endpoint)
                        .region(S3_REGION)
                        .bucket(bucket)
                        .access_key_id(S3_ACCESS_KEY)
                        .secret_access_key(S3_SECRET_KEY)
                        .prefix(format!("doctor/{}", Uuid::new_v4()))
                        .build(),
                ))
                .build(),
        )
        .build()
}

async fn verify_limited_role_migration(
    connection: &mut sqlx::AnyConnection,
    limited_url: &str,
    endpoint: &str,
) -> Result<()> {
    let schema = format!("holtfs_limited_{}", Uuid::new_v4().simple());
    connection
        .execute("CREATE ROLE holtfs_doctor_limited LOGIN PASSWORD 'limited-pass'")
        .await
        .context("create limited migration role")?;
    connection
        .execute(format!("CREATE SCHEMA {schema} AUTHORIZATION holtfs_doctor_limited").as_str())
        .await
        .context("create limited role schema")?;
    let mut limited_connection = sqlx::AnyConnection::connect(limited_url)
        .await
        .context("connect limited migration role")?;
    holtfs_schema::migrate(&mut limited_connection, Dialect::Postgres, &schema).await?;
    let report = doctor::run(&config(limited_url, &schema, endpoint, S3_BUCKET)).await;
    let output = rendered(&report, false);
    ensure!(
        report.exit_code() == 0,
        "optional pg_trgm failure blocked migration:\n{output}"
    );
    ensure!(
        output.contains("[WARN] postgres_trgm"),
        "limited role did not report missing acceleration:\n{output}"
    );
    Ok(())
}

async fn verify_postgres_cli_migration(database_url: &str, schema: &str) -> Result<()> {
    let up = Cli::try_parse_from([
        "holtfs",
        "migrate",
        "up",
        "--database-url",
        database_url,
        "--database-schema",
        schema,
        "--json",
    ])
    .context("parse PostgreSQL migrate up")?;
    let up = execute(&up).await?;
    ensure!(up.exit_code() == 0);
    ensure!(rendered(&up, true).contains(&format!(
        "\"current_version\":{}",
        holtfs_schema::SCHEMA_VERSION
    )));

    let status = Cli::try_parse_from([
        "holtfs",
        "migrate",
        "status",
        "--database-url",
        database_url,
        "--database-schema",
        schema,
        "--json",
    ])
    .context("parse PostgreSQL migration status")?;
    let status = execute(&status).await?;
    ensure!(status.exit_code() == 0);
    ensure!(rendered(&status, true).contains("\"pending\":[]"));
    Ok(())
}

async fn verify_postgres_s3_shell(database_url: &str, schema: &str, endpoint: &str) -> Result<()> {
    let workspace = Uuid::new_v4().to_string();
    let prefix = format!("shell-contract/{}", Uuid::new_v4());
    let source = "mkdir -- /shell; echo 0123456789012345678901234567890123456789 > \
                  /shell/external.txt; cat -- /shell/external.txt | grep 2345; cp -- \
                  /shell/external.txt /shell/copy.txt; rm -- /shell/copy.txt; restore -- \
                  /shell/copy.txt; cat -- /shell/copy.txt; url --ttl 60 -- /shell/external.txt";
    let output = Command::new(env!("CARGO_BIN_EXE_holtfs"))
        .args([
            "--database-url",
            database_url,
            "--database-schema",
            schema,
            "--storage",
            "s3",
            "--s3-endpoint",
            endpoint,
            "--s3-region",
            S3_REGION,
            "--s3-bucket",
            S3_BUCKET,
            "--s3-access-key-id",
            S3_ACCESS_KEY,
            "--s3-secret-access-key",
            S3_SECRET_KEY,
            "--s3-prefix",
            &prefix,
            "--inline-threshold",
            "8",
            "sh",
            "--workspace",
            &workspace,
            "-c",
            source,
        ])
        .output()
        .await
        .context("execute PostgreSQL + S3 shell workflow")?;
    ensure!(
        output.status.success(),
        "real-endpoint shell failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(output.stderr.is_empty(), "shell success emitted stderr");
    let stdout = String::from_utf8(output.stdout).context("shell stdout was not UTF-8")?;
    ensure!(
        stdout
            .matches("0123456789012345678901234567890123456789\n")
            .count()
            == 2,
        "external grep/copy/restore output mismatch: {stdout}"
    );
    ensure!(
        stdout.lines().any(|line| line.starts_with("http")),
        "real S3 shell URL was not emitted: {stdout}"
    );
    Ok(())
}

/// Fault-injection boundary: forwards every call to the real MinIO-backed adapter but
/// flips one byte on each read, simulating silent content corruption at the endpoint.
struct CorruptGetStorage {
    inner: Arc<dyn StorageAdapter>,
}

#[async_trait::async_trait]
impl StorageAdapter for CorruptGetStorage {
    fn capabilities(&self) -> StorageCaps {
        self.inner.capabilities()
    }

    async fn put(
        &self,
        key: &ObjectLocator,
        data: Bytes,
        mime: &str,
    ) -> std::result::Result<(), FsError> {
        self.inner.put(key, data, mime).await
    }

    async fn get(
        &self,
        key: &ObjectLocator,
        range: Option<Range<u64>>,
        max_bytes: NonZeroU64,
    ) -> std::result::Result<Bytes, FsError> {
        let read = self.inner.get(key, range, max_bytes).await?;
        let mut corrupted = read.to_vec();
        if let Some(first) = corrupted.first_mut() {
            *first ^= 0xFF;
        }
        Ok(Bytes::from(corrupted))
    }

    async fn head(&self, key: &ObjectLocator) -> std::result::Result<ObjectInfo, FsError> {
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &ObjectLocator) -> std::result::Result<ByteStream, FsError> {
        self.inner.get_stream(key).await
    }

    fn list_stream(&self, prefix: &str) -> ObjectInfoStream {
        self.inner.list_stream(prefix)
    }

    async fn copy(
        &self,
        from: &ObjectLocator,
        to: &ObjectLocator,
    ) -> std::result::Result<(), FsError> {
        self.inner.copy(from, to).await
    }

    async fn presign_get(
        &self,
        key: &ObjectLocator,
        ttl: Duration,
    ) -> std::result::Result<String, FsError> {
        self.inner.presign_get(key, ttl).await
    }

    async fn presign_put(
        &self,
        key: &ObjectLocator,
        ttl: Duration,
    ) -> std::result::Result<String, FsError> {
        self.inner.presign_put(key, ttl).await
    }

    async fn delete(&self, key: &ObjectLocator) -> std::result::Result<(), FsError> {
        self.inner.delete(key).await
    }
}

async fn verify_storage_integrity_detection(config: &FsConfig) -> Result<()> {
    let storage = holtfs::build_storage(&config.storage).context("build real S3 adapter")?;
    let corrupting: Arc<dyn StorageAdapter> = Arc::new(CorruptGetStorage { inner: storage });
    let report = doctor::diagnose_storage(&corrupting).await;
    let round_trip = report
        .checks
        .iter()
        .find(|check| check.name == "storage_round_trip")
        .context("storage round trip check missing")?;
    ensure!(
        !report.healthy(),
        "content corruption did not fail the doctor report"
    );
    ensure!(
        round_trip.status == holtfs_cli::doctor::CheckStatus::Fail,
        "corrupted reads were not detected by the storage probe: {round_trip:?}"
    );
    ensure!(
        round_trip.message.contains("storage_integrity"),
        "integrity failures must surface the public constraint token: {round_trip:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker; run `make test-contract`"]
async fn doctor_detects_real_endpoint_failures_and_warnings() -> Result<()> {
    let postgres = Postgres::default()
        .with_tag("17.6-alpine")
        .start()
        .await
        .context("start PostgreSQL 17")?;
    let postgres_host = postgres.get_host().await.context("PostgreSQL host")?;
    let postgres_port = postgres
        .get_host_port_ipv4(POSTGRES_PORT)
        .await
        .context("PostgreSQL port")?;
    let database_url =
        format!("postgres://postgres:postgres@{postgres_host}:{postgres_port}/postgres");

    let minio = DoctorMinio::default()
        .with_env_var("MINIO_ROOT_USER", S3_ACCESS_KEY)
        .with_env_var("MINIO_ROOT_PASSWORD", S3_SECRET_KEY)
        .start()
        .await
        .context("start MinIO")?;
    let minio_host = minio.get_host().await.context("MinIO host")?;
    let minio_port = minio
        .get_host_port_ipv4(MINIO_PORT)
        .await
        .context("MinIO port")?;
    let endpoint = format!("http://{minio_host}:{minio_port}");
    create_bucket(&endpoint).await?;

    sqlx::any::install_default_drivers();
    let schema = format!("holtfs_doctor_{}", Uuid::new_v4().simple());
    let mut connection = sqlx::AnyConnection::connect(&database_url)
        .await
        .context("connect PostgreSQL fixture")?;
    let limited_url = format!(
        "postgres://holtfs_doctor_limited:limited-pass@{postgres_host}:{postgres_port}/postgres"
    );
    verify_limited_role_migration(&mut connection, &limited_url, &endpoint).await?;

    verify_postgres_cli_migration(&database_url, &schema).await?;
    verify_postgres_s3_shell(&database_url, &schema, &endpoint).await?;
    connection
        .execute("CREATE TABLE public.host_business_fixture (id bigint PRIMARY KEY)")
        .await
        .context("create excessive-permission fixture")?;

    let healthy_config = config(&database_url, &schema, &endpoint, S3_BUCKET);
    let healthy = doctor::run(&healthy_config).await;
    let healthy_output = rendered(&healthy, false);
    ensure!(healthy.exit_code() == 0, "doctor failed:\n{healthy_output}");
    ensure!(
        healthy_output.contains("[WARN] database_permissions"),
        "excess permissions were not warned:\n{healthy_output}"
    );
    ensure!(
        healthy_output.contains("[PASS] storage_presign"),
        "real presign HTTP was not exercised:\n{healthy_output}"
    );
    ensure!(
        healthy_output.contains("nothing deleted"),
        "orphan check was not a dry scan:\n{healthy_output}"
    );

    connection
        .execute(format!("DROP INDEX {schema}.revisions_content_trgm_idx").as_str())
        .await
        .context("drop optional pg_trgm index")?;
    let degraded = doctor::run(&healthy_config).await;
    let degraded_output = rendered(&degraded, false);
    ensure!(degraded.exit_code() == 0, "optional index became fatal");
    ensure!(
        degraded_output.contains("[WARN] postgres_trgm"),
        "missing optional index was not warned:\n{degraded_output}"
    );

    let migration_table = format!("{schema}.schema_migrations");
    sqlx::query(&format!(
        "UPDATE {migration_table} SET checksum = 'corrupted' WHERE version = 2"
    ))
    .execute(&mut connection)
    .await
    .context("corrupt migration checksum")?;
    let drift = doctor::run(&healthy_config).await;
    ensure!(drift.exit_code() == 5, "schema drift was not fatal");
    ensure!(rendered(&drift, false).contains("schema drift detected"));

    let plan = holtfs_schema::plan(Dialect::Postgres, &schema)?;
    let checksum = plan
        .migrations
        .iter()
        .find(|migration| migration.version == 2)
        .context("missing v2 migration")?
        .checksum
        .clone();
    sqlx::query(&format!(
        "UPDATE {migration_table} SET checksum = $1 WHERE version = 2"
    ))
    .bind(checksum)
    .execute(&mut connection)
    .await
    .context("restore migration checksum")?;

    let missing_bucket = config(&database_url, &schema, &endpoint, "holtfs-doctor-missing");
    let storage_failure = doctor::run(&missing_bucket).await;
    ensure!(storage_failure.exit_code() == 5);
    ensure!(rendered(&storage_failure, false).contains("[FAIL] storage_round_trip"));

    verify_storage_integrity_detection(&healthy_config).await?;
    Ok(())
}

// ---- bound layout doctor 分支（0018 Phase 6） ----

struct BoundDoctorCase {
    managed_schema: String,
    role: String,
    layout: holtfs::DbLayout,
    fixture: holtfs_schema::fixture::BoundFixture,
}

async fn provision_bound_case(connection: &mut sqlx::AnyConnection) -> Result<BoundDoctorCase> {
    let managed_schema = format!("holtfs_doctor_bound_{}", Uuid::new_v4().simple());
    let host_schema = format!("host_doctor_bound_{}", Uuid::new_v4().simple());
    // 每案独立角色：越权检查按「配置 schema 之外」计数，共享角色会被其他 case 的
    // managed schema 污染（生产中一个角色对应一个 managed schema）。
    let role = format!("holtfs_doctor_{}", Uuid::new_v4().simple());
    holtfs_schema::migrate(connection, holtfs::Dialect::Postgres, &managed_schema)
        .await
        .context("migrate bound doctor managed schema")?;
    let fixture = holtfs_schema::fixture::emit_file_graph_fixture(&host_schema)
        .context("emit bound doctor fixture")?;
    for statement in &fixture.ddl {
        connection.execute(statement.as_str()).await?;
    }
    connection
        .execute(format!("CREATE ROLE {role} LOGIN PASSWORD '{LIMITED_PASSWORD}'").as_str())
        .await?;
    for statement in [
        format!("GRANT USAGE ON SCHEMA {managed_schema} TO {role}"),
        format!("GRANT ALL ON ALL TABLES IN SCHEMA {managed_schema} TO {role}"),
        // 0021 最小权限模板：control 对 runtime 只读（写 control = claim 权威）。
        format!("REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON {managed_schema}.control FROM {role}"),
        format!("GRANT USAGE ON SCHEMA {host_schema} TO {role}"),
    ] {
        connection.execute(statement.as_str()).await?;
    }
    for statement in fixture.grant_sql(&role) {
        connection.execute(statement.as_str()).await?;
    }
    let validated = fixture.layout.validate(holtfs::Dialect::Postgres)?;
    holtfs_schema::bound::claim_layout_fingerprint(
        connection,
        holtfs::Dialect::Postgres,
        &managed_schema,
        &validated,
    )
    .await
    .context("claim bound doctor fingerprint")?;
    Ok(BoundDoctorCase {
        managed_schema,
        role,
        layout: fixture.layout.clone(),
        fixture,
    })
}

fn bound_doctor_config(database_url: &str, case: &BoundDoctorCase) -> FsConfig {
    let url = database_url.replacen(
        "postgres://postgres:postgres@",
        &format!("postgres://{}:{LIMITED_PASSWORD}@", case.role),
        1,
    );
    FsConfig::builder()
        .db(DbConfig::builder()
            .url(url)
            .schema(case.managed_schema.clone())
            .layout(case.layout.clone())
            .build())
        .storage(
            StorageConfig::builder()
                .backend(StorageBackend::Memory)
                .build(),
        )
        .build()
}

fn check_status(
    report: &holtfs_cli::doctor::DoctorReport,
    name: &str,
) -> Option<holtfs_cli::doctor::CheckStatus> {
    report
        .checks
        .iter()
        .find(|check| check.name == name)
        .map(|check| check.status)
}

fn check_message<'a>(report: &'a holtfs_cli::doctor::DoctorReport, name: &str) -> &'a str {
    report
        .checks
        .iter()
        .find(|check| check.name == name)
        .map_or("", |check| check.message.as_str())
}

const LIMITED_PASSWORD: &str = "holtfs-doctor-limited";

#[tokio::test]
#[ignore = "requires Docker; run `make test-contract`"]
// 基线 + 6 个 sabotage 的顺序验收（同 layout_gates 的论证）。
#[allow(clippy::too_many_lines)]
async fn doctor_reports_bound_layout_checks() -> Result<()> {
    use sqlx::Connection as _;

    let container = Postgres::default()
        .with_tag("17.6-alpine")
        .start()
        .await
        .context("start PostgreSQL container")?;
    let host_port = container
        .get_host_port_ipv4(5432)
        .await
        .context("host port for doctor PostgreSQL")?;
    let database_url = format!("postgres://postgres:postgres@127.0.0.1:{host_port}/postgres");
    sqlx::any::install_default_drivers();
    let mut connection = sqlx::AnyConnection::connect(&database_url)
        .await
        .context("connect doctor PostgreSQL")?;
    // ---- 基线：全部 layout_* 检查 PASS，报告健康 ----
    let case = provision_bound_case(&mut connection).await?;
    let report = doctor::diagnose(&bound_doctor_config(&database_url, &case)).await;
    for name in [
        "layout_fingerprint",
        "layout_catalog",
        "layout_privileges",
        "layout_constraints",
        "layout_data_invariants",
        "layout_write_probes",
    ] {
        ensure!(
            check_status(&report, name) == Some(holtfs_cli::doctor::CheckStatus::Pass),
            "baseline: {name} must pass, got: {report:?}"
        );
    }
    ensure!(
        report.healthy(),
        "baseline: report must be healthy: {report:?}"
    );

    // ---- sabotage：撤一列 UPDATE 授权 → layout_privileges FAIL ----
    let case = provision_bound_case(&mut connection).await?;
    connection
        .execute(
            format!(
                "REVOKE UPDATE (basename) ON {}.workspace_files FROM {}",
                case.fixture.host_schema, case.role
            )
            .as_str(),
        )
        .await?;
    let report = doctor::diagnose(&bound_doctor_config(&database_url, &case)).await;
    ensure!(
        check_status(&report, "layout_privileges") == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "revoked grant must fail layout_privileges: {report:?}"
    );

    // ---- sabotage：sibling 唯一索引缺失 → layout_constraints FAIL ----
    let case = provision_bound_case(&mut connection).await?;
    connection
        .execute(
            format!(
                "DROP INDEX {}.workspace_files_uniq_idx",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    let report = doctor::diagnose(&bound_doctor_config(&database_url, &case)).await;
    ensure!(
        check_status(&report, "layout_constraints") == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "dropped unique index must fail layout_constraints: {report:?}"
    );

    // ---- sabotage：注入 sibling collision → layout_data_invariants FAIL ----
    connection
        .execute(
            format!(
                "INSERT INTO {}.workspace_files (id, workspace_id, basename, node_kind) VALUES
             (gen_random_uuid(), gen_random_uuid(), 'dup.txt', 'file')",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    connection
        .execute(
            format!(
                "INSERT INTO {}.workspace_files (id, workspace_id, basename, node_kind)
             SELECT gen_random_uuid(), workspace_id, 'dup.txt', 'file' FROM {}.workspace_files",
                case.fixture.host_schema, case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    let report = doctor::diagnose(&bound_doctor_config(&database_url, &case)).await;
    ensure!(
        check_status(&report, "layout_data_invariants")
            == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "injected collision must fail layout_data_invariants: {report:?}"
    );

    // ---- sabotage：契约外 CHECK 拒绝合法写入 → layout_write_probes FAIL（catalog 拦不住，F6）
    // ----
    let case = provision_bound_case(&mut connection).await?;
    connection
        .execute(
            format!(
                "ALTER TABLE {}.workspace_files ADD CONSTRAINT no_probe_names CHECK (basename <> \
                 'probe.md')",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    let report = doctor::diagnose(&bound_doctor_config(&database_url, &case)).await;
    ensure!(
        check_status(&report, "layout_write_probes") == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "hostile CHECK must fail layout_write_probes: {report:?}"
    );
    // catalog 门仍通过（额外 CHECK 在 allowlist 内）——write probes 正是为它存在的。
    ensure!(
        check_status(&report, "layout_catalog") == Some(holtfs_cli::doctor::CheckStatus::Pass),
        "catalog must still pass with an allowlisted extra CHECK: {report:?}"
    );

    // ---- sabotage：丢一个映射列 → layout_catalog FAIL，且 message 定位到 table/column ----
    // `layout_contract_violation` 的 hint 承诺「跑 doctor 拿 exact table/column」，这里钉死
    // 那条定位信息不被 doctor 的错误包装吞掉——遗留库适配全靠它排障。
    let case = provision_bound_case(&mut connection).await?;
    connection
        .execute(
            format!(
                "ALTER TABLE {}.workspace_revisions DROP COLUMN mime",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    let report = doctor::diagnose(&bound_doctor_config(&database_url, &case)).await;
    ensure!(
        check_status(&report, "layout_catalog") == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "dropped mapped column must fail layout_catalog: {report:?}"
    );
    let catalog_message = check_message(&report, "layout_catalog");
    ensure!(
        catalog_message.contains("workspace_revisions") && catalog_message.contains("mime"),
        "layout_catalog must locate the offending table and column: {catalog_message}"
    );

    // ---- sabotage：删掉 layout 控制行 → layout_fingerprint FAIL 并说明未 claim ----
    let case = provision_bound_case(&mut connection).await?;
    connection
        .execute(
            format!(
                "DELETE FROM {}.control WHERE key = '{}'",
                case.managed_schema,
                holtfs_schema::bound::LAYOUT_FINGERPRINT_KEY
            )
            .as_str(),
        )
        .await?;
    let report = doctor::diagnose(&bound_doctor_config(&database_url, &case)).await;
    ensure!(
        check_status(&report, "layout_fingerprint") == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "missing control row must fail layout_fingerprint: {report:?}"
    );
    ensure!(
        check_message(&report, "layout_fingerprint").contains("not claimed"),
        "layout_fingerprint must say the layout is unclaimed: {report:?}"
    );

    Ok(())
}

// ---- current_only 档位的 doctor 证据（0022 Phase 5 / D-006） ----

struct CurrentOnlyDoctorCase {
    managed_schema: String,
    role: String,
    layout: holtfs::DbLayout,
    fixture: holtfs_schema::fixture::BoundFixture,
}

async fn provision_current_only_doctor_case(
    connection: &mut sqlx::AnyConnection,
) -> Result<CurrentOnlyDoctorCase> {
    let managed_schema = format!("holtfs_doctor_co_{}", Uuid::new_v4().simple());
    let host_schema = format!("host_doctor_co_{}", Uuid::new_v4().simple());
    let role = format!("holtfs_doctor_{}", Uuid::new_v4().simple());
    holtfs_schema::migrate(connection, holtfs::Dialect::Postgres, &managed_schema)
        .await
        .context("migrate current_only doctor managed schema")?;
    let fixture = holtfs_schema::fixture::emit_current_only_fixture(&host_schema)
        .context("emit current_only doctor fixture")?;
    for statement in &fixture.ddl {
        connection.execute(statement.as_str()).await?;
    }
    connection
        .execute(format!("CREATE ROLE {role} LOGIN PASSWORD '{LIMITED_PASSWORD}'").as_str())
        .await?;
    for statement in [
        format!("GRANT USAGE ON SCHEMA {managed_schema} TO {role}"),
        format!("GRANT ALL ON ALL TABLES IN SCHEMA {managed_schema} TO {role}"),
        // 0021 最小权限模板：control 对 runtime 只读（写 control = claim 权威）。
        format!("REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON {managed_schema}.control FROM {role}"),
        format!("GRANT USAGE ON SCHEMA {host_schema} TO {role}"),
    ] {
        connection.execute(statement.as_str()).await?;
    }
    for statement in fixture.grant_sql(&role) {
        connection.execute(statement.as_str()).await?;
    }
    let validated = fixture.layout.validate(holtfs::Dialect::Postgres)?;
    holtfs_schema::bound::claim_layout_fingerprint(
        connection,
        holtfs::Dialect::Postgres,
        &managed_schema,
        &validated,
    )
    .await
    .context("claim current_only doctor fingerprint")?;
    Ok(CurrentOnlyDoctorCase {
        managed_schema,
        role,
        layout: fixture.layout.clone(),
        fixture,
    })
}

fn current_only_doctor_config(database_url: &str, case: &CurrentOnlyDoctorCase) -> FsConfig {
    let url = database_url.replacen(
        "postgres://postgres:postgres@",
        &format!("postgres://{}:{LIMITED_PASSWORD}@", case.role),
        1,
    );
    FsConfig::builder()
        .db(DbConfig::builder()
            .url(url)
            .schema(case.managed_schema.clone())
            .layout(case.layout.clone())
            .build())
        .storage(
            StorageConfig::builder()
                .backend(StorageBackend::Memory)
                .build(),
        )
        .build()
}

#[tokio::test]
#[ignore = "requires Docker; run `make test-contract`"]
async fn doctor_reports_current_only_layout_privileges() -> Result<()> {
    use sqlx::Connection as _;

    let container = Postgres::default()
        .with_tag("17.6-alpine")
        .start()
        .await
        .context("start PostgreSQL container")?;
    let host_port = container
        .get_host_port_ipv4(5432)
        .await
        .context("host port for doctor PostgreSQL")?;
    let database_url = format!("postgres://postgres:postgres@127.0.0.1:{host_port}/postgres");
    sqlx::any::install_default_drivers();
    let mut connection = sqlx::AnyConnection::connect(&database_url)
        .await
        .context("connect doctor PostgreSQL")?;

    // ---- 基线：收窄 manifest 的最小授权角色下，六项 layout_* 检查全 PASS ----
    //（0022 Phase 6：约束定义核对/存量行扫描/写探测的 current_only 分支已落地）。
    let case = provision_current_only_doctor_case(&mut connection).await?;
    let report = doctor::diagnose(&current_only_doctor_config(&database_url, &case)).await;
    for name in [
        "layout_fingerprint",
        "layout_catalog",
        "layout_privileges",
        "layout_constraints",
        "layout_data_invariants",
        "layout_write_probes",
    ] {
        ensure!(
            check_status(&report, name) == Some(holtfs_cli::doctor::CheckStatus::Pass),
            "current_only baseline: {name} must pass, got: {report:?}"
        );
    }
    ensure!(
        report.healthy(),
        "current_only baseline: report must be healthy: {report:?}"
    );

    // ---- D-006：多授一个未映射列 → layout_privileges FAIL 且 provenance 定位该列 ----
    let case = provision_current_only_doctor_case(&mut connection).await?;
    connection
        .execute(
            format!(
                "GRANT SELECT (asset_name) ON {}.workspace_files TO {}",
                case.fixture.host_schema, case.role
            )
            .as_str(),
        )
        .await?;
    let report = doctor::diagnose(&current_only_doctor_config(&database_url, &case)).await;
    ensure!(
        check_status(&report, "layout_privileges") == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "an unmapped-column grant must fail layout_privileges: {report:?}"
    );
    let message = check_message(&report, "layout_privileges");
    ensure!(
        message.contains("asset_name") && message.contains("current grants:"),
        "privilege failure must carry provenance locating the unmapped column: {message}"
    );

    Ok(())
}

/// current_only 的约束/不变量/写探测负例（0022 Phase 6）：每门一个 sabotage——
/// 缺条件 CHECK 与缺 sibling 索引 → layout_constraints FAIL；注入 sibling
/// collision / 目录携内容 / file 缺必填 / current 指针非空 → layout_data_invariants
/// FAIL（报计数与样例 id，不回显内容）；契约外 CHECK 拦截合法写入 →
/// layout_write_probes FAIL 而 catalog 仍 PASS（F6：catalog 看不见的机制）。
#[tokio::test]
#[ignore = "requires Docker; run `make test-contract`"]
#[allow(clippy::too_many_lines)]
async fn doctor_current_only_constraint_invariant_and_probe_negatives() -> Result<()> {
    use sqlx::Connection as _;

    let container = Postgres::default()
        .with_tag("17.6-alpine")
        .start()
        .await
        .context("start PostgreSQL container")?;
    let host_port = container
        .get_host_port_ipv4(5432)
        .await
        .context("host port for doctor PostgreSQL")?;
    let database_url = format!("postgres://postgres:postgres@127.0.0.1:{host_port}/postgres");
    sqlx::any::install_default_drivers();
    let mut connection = sqlx::AnyConnection::connect(&database_url)
        .await
        .context("connect doctor PostgreSQL")?;

    // ---- sabotage：缺条件内容 CHECK + 缺空指针 CHECK → layout_constraints FAIL ----
    let case = provision_current_only_doctor_case(&mut connection).await?;
    for constraint in [
        "workspace_files_content_shape",
        "workspace_files_no_current_revision",
    ] {
        connection
            .execute(
                format!(
                    "ALTER TABLE {}.workspace_files DROP CONSTRAINT {constraint}",
                    case.fixture.host_schema
                )
                .as_str(),
            )
            .await?;
    }
    let report = doctor::diagnose(&current_only_doctor_config(&database_url, &case)).await;
    ensure!(
        check_status(&report, "layout_constraints") == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "dropped conditional CHECK constraints must fail layout_constraints: {report:?}"
    );
    let message = check_message(&report, "layout_constraints");
    ensure!(
        message.contains("missing token(s)") && message.contains("content_hash IS NOT NULL"),
        "layout_constraints must name the missing definition tokens: {message}"
    );

    // 同一 case 继续注入坏行（CHECK 已删，注入才可行）：
    // 目录携内容、file 缺 content_hash、目录 current 指针非空。
    let workspace = Uuid::new_v4();
    for statement in [
        format!(
            "INSERT INTO {}.workspace_files (id, workspace_id, basename, node_kind, content_hash, \
             size, mime, integrity_status, content_ownership) VALUES (gen_random_uuid(), \
             '{workspace}', 'dir-with-content', 'directory', '{}', 2, 'text/plain', 'verified', \
             'managed')",
            case.fixture.host_schema,
            "c".repeat(64),
        ),
        format!(
            "INSERT INTO {}.workspace_files (id, workspace_id, basename, node_kind, content, \
             size, mime, integrity_status, content_ownership) VALUES (gen_random_uuid(), \
             '{workspace}', 'missing-hash.txt', 'file', 'x', 1, 'text/plain', 'verified', \
             'managed')",
            case.fixture.host_schema,
        ),
        format!(
            "INSERT INTO {}.workspace_files (id, workspace_id, basename, node_kind, \
             current_version_id) VALUES (gen_random_uuid(), '{workspace}', 'pointed', \
             'directory', gen_random_uuid())",
            case.fixture.host_schema,
        ),
    ] {
        connection.execute(statement.as_str()).await?;
    }
    let report = doctor::diagnose(&current_only_doctor_config(&database_url, &case)).await;
    ensure!(
        check_status(&report, "layout_data_invariants")
            == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "injected shape violations must fail layout_data_invariants: {report:?}"
    );
    let message = check_message(&report, "layout_data_invariants");
    for label in [
        "directory_with_content",
        "file_shape_violation",
        "non_null_current_pointer",
    ] {
        ensure!(
            message.contains(label),
            "invariants report must name {label}: {message}"
        );
    }

    // ---- sabotage：缺 sibling 唯一索引 → layout_constraints FAIL；随后注入 sibling
    // collision → layout_data_invariants FAIL（同 full 档的注入模式） ----
    let case = provision_current_only_doctor_case(&mut connection).await?;
    connection
        .execute(
            format!(
                "DROP INDEX {}.workspace_files_uniq_idx",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    let report = doctor::diagnose(&current_only_doctor_config(&database_url, &case)).await;
    ensure!(
        check_status(&report, "layout_constraints") == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "dropped unique index must fail layout_constraints: {report:?}"
    );
    let collision_workspace = Uuid::new_v4();
    for _ in 0..2 {
        connection
            .execute(
                format!(
                    "INSERT INTO {}.workspace_files (id, workspace_id, basename, node_kind) \
                     VALUES (gen_random_uuid(), '{collision_workspace}', 'dup-dir', 'directory')",
                    case.fixture.host_schema
                )
                .as_str(),
            )
            .await?;
    }
    let report = doctor::diagnose(&current_only_doctor_config(&database_url, &case)).await;
    ensure!(
        check_status(&report, "layout_data_invariants")
            == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "injected collision must fail layout_data_invariants: {report:?}"
    );
    ensure!(
        check_message(&report, "layout_data_invariants").contains("sibling_collision"),
        "invariants report must name the sibling collision: {report:?}"
    );

    // ---- sabotage：契约外 CHECK 拒绝探测写入 → layout_write_probes FAIL，
    // catalog 仍 PASS（额外 CHECK 在 allowlist 内；write probes 正是为它存在的） ----
    let case = provision_current_only_doctor_case(&mut connection).await?;
    connection
        .execute(
            format!(
                "ALTER TABLE {}.workspace_files ADD CONSTRAINT no_probe_names CHECK (basename <> \
                 'probe.md')",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    let report = doctor::diagnose(&current_only_doctor_config(&database_url, &case)).await;
    ensure!(
        check_status(&report, "layout_write_probes") == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "hostile CHECK must fail layout_write_probes: {report:?}"
    );
    ensure!(
        check_status(&report, "layout_catalog") == Some(holtfs_cli::doctor::CheckStatus::Pass),
        "catalog must still pass with an allowlisted extra CHECK: {report:?}"
    );

    Ok(())
}

// ---- PG 函数内核控制面（0025 Phase 3） ----

fn kernel_doctor_config(database_url: &str, schema: &str) -> FsConfig {
    FsConfig::builder()
        .db(DbConfig::builder().url(database_url).schema(schema).build())
        .storage(
            StorageConfig::builder()
                .backend(StorageBackend::Memory)
                .build(),
        )
        .build()
}

async fn migrate_up(database_url: &str, schema: &str, no_kernel: bool) -> Result<()> {
    let mut args = vec![
        "holtfs",
        "migrate",
        "up",
        "--database-url",
        database_url,
        "--database-schema",
        schema,
        "--json",
    ];
    if no_kernel {
        args.push("--no-kernel");
    }
    let cli = Cli::try_parse_from(&args).context("parse PostgreSQL migrate up")?;
    let result = execute(&cli).await?;
    ensure!(
        result.exit_code() == 0,
        "migrate up failed for schema {schema}"
    );
    Ok(())
}

async fn kernel_drift_report(
    connection: &mut sqlx::AnyConnection,
    database_url: &str,
    statement: &str,
) -> Result<holtfs_cli::doctor::DoctorReport> {
    let schema = format!("holtfs_kernel_{}", Uuid::new_v4().simple());
    migrate_up(database_url, &schema, false).await?;
    let sql = statement.replace("{schema}", &schema);
    connection
        .execute(sql.as_str())
        .await
        .context("apply kernel sabotage")?;
    Ok(doctor::diagnose(&kernel_doctor_config(database_url, &schema)).await)
}

const SECURITY_DEFINER_SABOTAGE: &str =
    r#"ALTER FUNCTION "{schema}"."op_resolve_path"(uuid, text, boolean) SECURITY DEFINER"#;

const BODY_CHECKSUM_SABOTAGE: &str = r#"CREATE OR REPLACE FUNCTION "{schema}"."_uuid_v7"()
RETURNS uuid LANGUAGE plpgsql SECURITY INVOKER SET search_path = ''
AS $x$ BEGIN RETURN pg_catalog.gen_random_uuid(); END; $x$"#;

const MISSING_FUNCTION_SABOTAGE: &str =
    r#"DROP FUNCTION "{schema}"."op_find"(uuid, uuid, text, bigint)"#;

const SEARCH_PATH_SABOTAGE: &str =
    r#"ALTER FUNCTION "{schema}"."op_list_children"(uuid, uuid) RESET search_path"#;

#[tokio::test]
#[ignore = "requires Docker; run `make test-contract`"]
#[allow(clippy::too_many_lines)]
async fn doctor_reports_pg_kernel_install_and_drift() -> Result<()> {
    use sqlx::Connection as _;

    ensure!(
        holtfs_schema::SCHEMA_VERSION == 4,
        "pg_kernel must not change the schema contract version"
    );
    let container = Postgres::default()
        .with_tag("17.6-alpine")
        .start()
        .await
        .context("start PostgreSQL container")?;
    let host_port = container
        .get_host_port_ipv4(5432)
        .await
        .context("host port for kernel doctor PostgreSQL")?;
    let database_url = format!("postgres://postgres:postgres@127.0.0.1:{host_port}/postgres");
    sqlx::any::install_default_drivers();
    let mut connection = sqlx::AnyConnection::connect(&database_url)
        .await
        .context("connect kernel doctor PostgreSQL")?;

    // ---- 安装后：PASS ----
    let installed_schema = format!("holtfs_kernel_{}", Uuid::new_v4().simple());
    migrate_up(&database_url, &installed_schema, false).await?;
    let report = doctor::diagnose(&kernel_doctor_config(&database_url, &installed_schema)).await;
    ensure!(
        check_status(&report, "pg_kernel") == Some(holtfs_cli::doctor::CheckStatus::Pass),
        "installed kernel must pass: {report:?}"
    );
    ensure!(
        check_message(&report, "pg_kernel").contains("matches the pg_kernel control record"),
        "PASS message must state the control record matched"
    );
    ensure!(report.healthy(), "installed kernel report must be healthy");

    // ---- --no-kernel：WARN 且报告仍健康（纯 Rust adapter 部署） ----
    let skipped_schema = format!("holtfs_kernel_{}", Uuid::new_v4().simple());
    migrate_up(&database_url, &skipped_schema, true).await?;
    let report = doctor::diagnose(&kernel_doctor_config(&database_url, &skipped_schema)).await;
    ensure!(
        check_status(&report, "pg_kernel") == Some(holtfs_cli::doctor::CheckStatus::Warn),
        "--no-kernel must be a WARN: {report:?}"
    );
    ensure!(
        report.healthy(),
        "an uninstalled kernel must not make a Rust-only deployment unhealthy"
    );

    // ---- sabotage 1：SECURITY DEFINER ----
    let report =
        kernel_drift_report(&mut connection, &database_url, SECURITY_DEFINER_SABOTAGE).await?;
    ensure!(
        check_status(&report, "pg_kernel") == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "SECURITY DEFINER must fail the kernel check: {report:?}"
    );
    let message = check_message(&report, "pg_kernel");
    ensure!(
        message.contains("op_resolve_path") && message.contains("SECURITY DEFINER"),
        "SECURITY DEFINER drift must name the function and the violation: {message}"
    );

    // ---- sabotage 2：函数体 checksum 漂移 ----
    let report =
        kernel_drift_report(&mut connection, &database_url, BODY_CHECKSUM_SABOTAGE).await?;
    ensure!(
        check_status(&report, "pg_kernel") == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "body checksum drift must fail the kernel check: {report:?}"
    );
    let message = check_message(&report, "pg_kernel");
    ensure!(
        message.contains("_uuid_v7") && message.contains("checksum"),
        "checksum drift must name the function and the violation: {message}"
    );

    // ---- sabotage 3：DROP FUNCTION 删除公开函数 ----
    let report =
        kernel_drift_report(&mut connection, &database_url, MISSING_FUNCTION_SABOTAGE).await?;
    ensure!(
        check_status(&report, "pg_kernel") == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "a missing public function must fail the kernel check: {report:?}"
    );
    let message = check_message(&report, "pg_kernel");
    ensure!(
        message.contains("op_find") && message.contains("missing"),
        "missing-function drift must name the function: {message}"
    );

    // ---- sabotage 4：RESET search_path ----
    let report = kernel_drift_report(&mut connection, &database_url, SEARCH_PATH_SABOTAGE).await?;
    ensure!(
        check_status(&report, "pg_kernel") == Some(holtfs_cli::doctor::CheckStatus::Fail),
        "a missing empty search_path must fail the kernel check: {report:?}"
    );
    let message = check_message(&report, "pg_kernel");
    ensure!(
        message.contains("op_list_children") && message.contains("search_path"),
        "search_path drift must name the function and the violation: {message}"
    );

    Ok(())
}
