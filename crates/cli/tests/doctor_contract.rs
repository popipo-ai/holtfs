//! Real PostgreSQL 17 and MinIO acceptance contract for `holtfs doctor`.

use std::{num::NonZeroU64, ops::Range, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, bail, ensure};
use bytes::Bytes;
use clap::Parser as _;
use holtfs::{
    ByteStream, DbConfig, Dialect, FsConfig, FsError, ObjectInfo, ObjectInfoStream, S3Config,
    StorageAdapter, StorageBackend, StorageCaps, StorageConfig,
};
use holtfs_cli::{Cli, CommandResult, doctor, execute};
use rusty_s3::{Bucket, Credentials, S3Action as _, UrlStyle};
use sqlx::{Connection as _, Executor as _};
use testcontainers_modules::{
    minio::MinIO,
    postgres::Postgres,
    testcontainers::{ImageExt as _, runners::AsyncRunner as _},
};
use tokio::process::Command;
use uuid::Uuid;

const POSTGRES_PORT: u16 = 5432;
const MINIO_PORT: u16 = 9000;
const S3_ACCESS_KEY: &str = "minioadmin";
const S3_SECRET_KEY: &str = "minioadmin";
const S3_BUCKET: &str = "holtfs-doctor-contract";
const S3_REGION: &str = "us-east-1";

fn rendered(result: &CommandResult, json: bool) -> String {
    String::from_utf8_lossy(&result.render(json)).into_owned()
}

async fn create_bucket(endpoint: &str) -> Result<()> {
    let endpoint = endpoint.parse().context("parse MinIO endpoint")?;
    let bucket = Bucket::new(endpoint, UrlStyle::Path, S3_BUCKET, S3_REGION)
        .context("build bucket request")?;
    let credentials = Credentials::new(S3_ACCESS_KEY, S3_SECRET_KEY);
    let response = reqwest::Client::new()
        .put(
            bucket
                .create_bucket(&credentials)
                .sign(Duration::from_mins(1)),
        )
        .send()
        .await
        .context("create MinIO bucket")?;
    if !response.status().is_success() {
        bail!("MinIO create bucket returned {}", response.status());
    }
    Ok(())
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

    async fn put(&self, key: &str, data: Bytes, mime: &str) -> std::result::Result<(), FsError> {
        self.inner.put(key, data, mime).await
    }

    async fn get(
        &self,
        key: &str,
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

    async fn head(&self, key: &str) -> std::result::Result<ObjectInfo, FsError> {
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &str) -> std::result::Result<ByteStream, FsError> {
        self.inner.get_stream(key).await
    }

    fn list_stream(&self, prefix: &str) -> ObjectInfoStream {
        self.inner.list_stream(prefix)
    }

    async fn copy(&self, from: &str, to: &str) -> std::result::Result<(), FsError> {
        self.inner.copy(from, to).await
    }

    async fn presign_get(&self, key: &str, ttl: Duration) -> std::result::Result<String, FsError> {
        self.inner.presign_get(key, ttl).await
    }

    async fn presign_put(&self, key: &str, ttl: Duration) -> std::result::Result<String, FsError> {
        self.inner.presign_put(key, ttl).await
    }

    async fn delete(&self, key: &str) -> std::result::Result<(), FsError> {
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

    let minio = MinIO::default()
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
