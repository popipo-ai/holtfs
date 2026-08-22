//! Read-only database and reversible object-storage diagnostics.

use std::{
    num::{NonZeroU64, NonZeroUsize},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use holtfs::{
    Actor, Dialect, ErrorCode, FsConfig, FsError, StorageAdapter, database_dialect, open,
};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use sqlx::{Connection as _, Row as _};
use uuid::Uuid;

use crate::CommandResult;

/// Outcome category for one doctor check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// The required behavior passed.
    Pass,
    /// The deployment works but should be reviewed.
    Warn,
    /// A required behavior failed.
    Fail,
}

/// Stable, secret-free doctor check result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct DoctorCheck {
    /// Stable check identifier.
    pub name: &'static str,
    /// Pass, warning, or failure.
    pub status: CheckStatus,
    /// Controlled diagnostic text with no backend details.
    pub message: String,
}

/// Complete doctor report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct DoctorReport {
    /// Checks in stable execution order.
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    /// Whether every required check passed.
    #[must_use]
    pub fn healthy(&self) -> bool {
        self.checks
            .iter()
            .all(|check| check.status != CheckStatus::Fail)
    }
}

/// Run all diagnostics without rendering them.
///
/// Operational failures become report entries so independent database and storage checks continue.
pub async fn diagnose(config: &FsConfig) -> DoctorReport {
    let mut checks = Vec::new();
    let database_ready = check_database(config, &mut checks).await;
    check_storage(config, &mut checks).await;
    if database_ready {
        check_orphans(config, &mut checks).await;
    } else {
        checks.push(warn(
            "orphan_scan",
            "skipped because the schema check did not pass",
        ));
    }
    DoctorReport { checks }
}

/// Run only the storage diagnostics against an injected adapter.
///
/// `diagnose` builds the adapter from configuration; this entry point lets conformance
/// tests wrap a real adapter with fault injection (e.g. corrupted reads) while keeping
/// the exact production check sequence.
pub async fn diagnose_storage(storage: &Arc<dyn StorageAdapter>) -> DoctorReport {
    let mut checks = Vec::new();
    check_storage_with(storage, &mut checks).await;
    DoctorReport { checks }
}

/// Run all diagnostics and prepare CLI output.
pub async fn run(config: &FsConfig) -> CommandResult {
    let report = diagnose(config).await;
    let human = report
        .checks
        .iter()
        .map(|check| {
            format!(
                "[{}] {}: {}",
                match check.status {
                    CheckStatus::Pass => "PASS",
                    CheckStatus::Warn => "WARN",
                    CheckStatus::Fail => "FAIL",
                },
                check.name,
                check.message
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let exit_code = if report.healthy() { 0 } else { 5 };
    CommandResult::new(
        human,
        json!({
            "command": "doctor",
            "healthy": report.healthy(),
            "checks": report.checks,
        }),
        exit_code,
    )
}

async fn check_database(config: &FsConfig, checks: &mut Vec<DoctorCheck>) -> bool {
    let dialect = match database_dialect(&config.db.url) {
        Ok(dialect) => dialect,
        Err(error) => {
            checks.push(failure("database_connectivity", "configuration", &error));
            return false;
        }
    };
    sqlx::any::install_default_drivers();
    let Ok(mut connection) = sqlx::AnyConnection::connect(&config.db.url).await else {
        checks.push(DoctorCheck {
            name: "database_connectivity",
            status: CheckStatus::Fail,
            message: "database connection failed (backend)".to_string(),
        });
        return false;
    };
    checks.push(pass(
        "database_connectivity",
        "database connection succeeded",
    ));

    if dialect == Dialect::Postgres {
        check_postgres_version(&mut connection, checks).await;
    }

    let schema_ready =
        match holtfs_schema::ensure_schema(&mut connection, dialect, &config.db.schema).await {
            Ok(()) => {
                match holtfs_schema::verify(&mut connection, dialect, &config.db.schema).await {
                    Ok(drifts) if drifts.is_empty() => {
                        checks.push(pass(
                            "schema_conformance",
                            "schema v2 contract is conformant",
                        ));
                        true
                    }
                    Ok(drifts) => {
                        checks.push(DoctorCheck {
                            name: "schema_conformance",
                            status: CheckStatus::Fail,
                            message: format!(
                                "schema drift detected in {} contract item(s)",
                                drifts.len()
                            ),
                        });
                        false
                    }
                    Err(error) => {
                        checks.push(failure("schema_conformance", "verification", &error));
                        false
                    }
                }
            }
            Err(error) => {
                checks.push(failure("schema_conformance", "contract check", &error));
                false
            }
        };

    check_name_integrity(&mut connection, dialect, &config.db.schema, checks).await;

    if dialect == Dialect::Postgres {
        check_postgres_acceleration(&mut connection, &config.db.schema, checks).await;
        check_table_permissions(&mut connection, &config.db.schema, checks).await;
    }
    schema_ready
}

/// 契约 v3 迁移前置检查：报告 `nodes.name` 中含控制字符的存量行。
///
/// PG 的 v3 `ALTER TABLE … ADD CONSTRAINT` 会全表校验并因这些行失败（契约 v3 §3，
/// 这是设计意图而非缺陷）；本检查让运维在迁移前就能定位它们。
///
/// **不回显 name 本身**——它含控制字符，打印会污染 doctor 自己的输出行，正是
/// INV-1 要消灭的形态。只报数量与 `node_id` / `workspace_id`。
async fn check_name_integrity(
    connection: &mut sqlx::AnyConnection,
    dialect: Dialect,
    schema: &str,
    checks: &mut Vec<DoctorCheck>,
) {
    let query = match dialect {
        Dialect::Postgres => {
            format!("SELECT id::text AS id FROM {schema}.nodes WHERE name ~ '[\\x01-\\x1F\\x7F]'")
        }
        // SQLite 无正则；GLOB 字符类表达同一集合（C0 范围 + DEL）。
        Dialect::Sqlite => "SELECT id AS id FROM holtfs_nodes WHERE name GLOB '*[' || char(1) || \
                            '-' || char(31) || char(127) || ']*'"
            .to_string(),
    };
    let rows = sqlx::query(&query).fetch_all(connection).await;
    match rows {
        Ok(rows) if rows.is_empty() => checks.push(pass(
            "node_name_integrity",
            "no node name contains control characters",
        )),
        Ok(rows) => {
            let sample: Vec<String> = rows
                .iter()
                .take(5)
                .filter_map(|row| row.try_get::<String, _>("id").ok())
                .collect();
            checks.push(DoctorCheck {
                name: "node_name_integrity",
                status: CheckStatus::Fail,
                message: format!(
                    "{} node name(s) contain control characters and block the contract v3 \
                     migration; rename or soft-delete these node ids: {}",
                    rows.len(),
                    sample.join(", ")
                ),
            });
        }
        Err(_) => checks.push(warn(
            "node_name_integrity",
            "node name integrity could not be checked",
        )),
    }
}

async fn check_postgres_version(
    connection: &mut sqlx::AnyConnection,
    checks: &mut Vec<DoctorCheck>,
) {
    let result = sqlx::query("SELECT current_setting('server_version_num') AS version")
        .fetch_one(&mut *connection)
        .await
        .and_then(|row| row.try_get::<String, _>("version"));
    match result.and_then(|value| {
        value
            .parse::<u32>()
            .map_err(|error| sqlx::Error::Decode(Box::new(error)))
    }) {
        Ok(version) => checks.push(postgres_version_result(version)),
        Err(_) => checks.push(DoctorCheck {
            name: "postgres_version",
            status: CheckStatus::Fail,
            message: "PostgreSQL version check failed (backend)".to_string(),
        }),
    }
}

fn postgres_version_result(version: u32) -> DoctorCheck {
    if version >= 150_000 {
        pass(
            "postgres_version",
            &format!("PostgreSQL major version {} is supported", version / 10_000),
        )
    } else {
        DoctorCheck {
            name: "postgres_version",
            status: CheckStatus::Fail,
            message: format!(
                "PostgreSQL major version {} is older than required version 15",
                version / 10_000
            ),
        }
    }
}

async fn check_postgres_acceleration(
    connection: &mut sqlx::AnyConnection,
    schema: &str,
    checks: &mut Vec<DoctorCheck>,
) {
    let result = sqlx::query(
        "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'pg_trgm') AS \
         extension_present, EXISTS (SELECT 1 FROM pg_indexes WHERE schemaname = $1 AND indexname \
         = 'revisions_content_trgm_idx') AS index_present",
    )
    .bind(schema)
    .fetch_one(connection)
    .await
    .and_then(|row| {
        Ok((
            row.try_get::<bool, _>("extension_present")?,
            row.try_get::<bool, _>("index_present")?,
        ))
    });
    match result {
        Ok((true, true)) => checks.push(pass(
            "postgres_trgm",
            "pg_trgm and the content index are available",
        )),
        Ok(_) => checks.push(warn(
            "postgres_trgm",
            "pg_trgm acceleration is incomplete; substring search remains correct but may be \
             slower",
        )),
        Err(_) => checks.push(warn(
            "postgres_trgm",
            "extension availability could not be checked",
        )),
    }
}

async fn check_table_permissions(
    connection: &mut sqlx::AnyConnection,
    schema: &str,
    checks: &mut Vec<DoctorCheck>,
) {
    let query = "SELECT count(*)::bigint AS table_count FROM pg_class c JOIN pg_namespace n ON \
                 n.oid = c.relnamespace WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND \
                 n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname <> $1 AND \
                 (has_table_privilege(c.oid, 'SELECT') OR has_table_privilege(c.oid, 'INSERT') OR \
                 has_table_privilege(c.oid, 'UPDATE') OR has_table_privilege(c.oid, 'DELETE'))";
    let result = sqlx::query(query)
        .bind(schema)
        .fetch_one(connection)
        .await
        .and_then(|row| row.try_get::<i64, _>("table_count"));
    match result {
        Ok(0) => checks.push(pass(
            "database_permissions",
            "role access is confined to the configured schema",
        )),
        Ok(count) => checks.push(warn(
            "database_permissions",
            &format!("role can access {count} table(s) outside the configured schema"),
        )),
        Err(_) => checks.push(warn(
            "database_permissions",
            "excess table permissions could not be checked",
        )),
    }
}

async fn check_storage(config: &FsConfig, checks: &mut Vec<DoctorCheck>) {
    let storage = match holtfs::build_storage(&config.storage) {
        Ok(storage) => storage,
        Err(error) => {
            checks.push(failure("storage_round_trip", "initialization", &error));
            return;
        }
    };
    check_storage_with(&storage, checks).await;
}

async fn check_storage_with(storage: &Arc<dyn StorageAdapter>, checks: &mut Vec<DoctorCheck>) {
    let adapter: &dyn StorageAdapter = &**storage;
    let suffix = Uuid::new_v4();
    let source = format!("doctor/{suffix}/source");
    let copy = format!("doctor/{suffix}/copy");
    let presigned = format!("doctor/{suffix}/presigned");
    let result = storage_round_trip(adapter, &source, &copy).await;
    match result {
        Ok(()) => checks.push(pass(
            "storage_round_trip",
            "put/get/head/list/copy/delete behavior passed",
        )),
        Err(error) => checks.push(failure("storage_round_trip", "probe", &error)),
    }

    if adapter.capabilities().presign_get && adapter.capabilities().presign_put {
        match presign_round_trip(adapter, &presigned).await {
            Ok(()) => checks.push(pass(
                "storage_presign",
                "presigned HTTP PUT and GET behavior passed",
            )),
            Err(error) => checks.push(failure("storage_presign", "HTTP probe", &error)),
        }
    } else {
        checks.push(pass(
            "storage_presign",
            "backend declares presign unsupported; no HTTP probe is required",
        ));
    }
    cleanup(storage, [&source, &copy, &presigned]).await;
}

async fn storage_round_trip(
    storage: &dyn StorageAdapter,
    source: &str,
    copy: &str,
) -> Result<(), FsError> {
    let payload = Bytes::from_static(b"holtfs-doctor-storage-probe-v1");
    storage
        .put(source, payload.clone(), "application/octet-stream")
        .await?;
    let head = storage.head(source).await?;
    let expected_size = u64::try_from(payload.len())
        .map_err(|_| FsError::new(ErrorCode::Internal, "probe payload size overflow"))?;
    if head.key != source || head.size_bytes != expected_size {
        return Err(integrity_error());
    }
    let limit = NonZeroU64::new(expected_size)
        .ok_or_else(|| FsError::new(ErrorCode::Internal, "probe payload is empty"))?;
    let read = storage.get(source, None, limit).await?;
    verify_payload(&payload, &read)?;
    storage.copy(source, copy).await?;
    let copied = storage.get(copy, None, limit).await?;
    verify_payload(&payload, &copied)?;
    let list_limit = NonZeroUsize::new(16)
        .ok_or_else(|| FsError::new(ErrorCode::Internal, "invalid probe list limit"))?;
    let listed = storage
        .list(&format!("doctor/{}/", parent_id(source)?), list_limit)
        .await?;
    if !listed.iter().any(|key| key == source) || !listed.iter().any(|key| key == copy) {
        return Err(FsError::new(
            ErrorCode::Backend,
            "storage listing did not return the probe objects",
        ));
    }
    storage.delete(copy).await?;
    storage.delete(source).await?;
    for deleted in [copy, source] {
        match storage.head(deleted).await {
            Err(error) if error.code == ErrorCode::NotFound => {}
            Ok(_) => {
                return Err(FsError::new(
                    ErrorCode::Backend,
                    "storage delete left a probe object visible",
                ));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn parent_id(key: &str) -> Result<&str, FsError> {
    key.strip_prefix("doctor/")
        .and_then(|value| value.split('/').next())
        .ok_or_else(|| FsError::new(ErrorCode::Internal, "invalid doctor probe key"))
}

async fn presign_round_trip(storage: &dyn StorageAdapter, key: &str) -> Result<(), FsError> {
    let payload = Bytes::from_static(b"holtfs-doctor-presign-probe-v1");
    let ttl = Duration::from_mins(5);
    let put_url = storage.presign_put(key, ttl).await?;
    let response = reqwest::Client::new()
        .put(put_url)
        .body(payload.clone())
        .send()
        .await
        .map_err(|_| FsError::new(ErrorCode::Backend, "presigned PUT request failed"))?;
    if !response.status().is_success() {
        return Err(FsError::new(
            ErrorCode::Backend,
            "presigned PUT returned a non-success status",
        ));
    }
    let get_url = storage.presign_get(key, ttl).await?;
    let response = reqwest::Client::new()
        .get(get_url)
        .send()
        .await
        .map_err(|_| FsError::new(ErrorCode::Backend, "presigned GET request failed"))?;
    if !response.status().is_success() {
        return Err(FsError::new(
            ErrorCode::Backend,
            "presigned GET returned a non-success status",
        ));
    }
    let received = response
        .bytes()
        .await
        .map_err(|_| FsError::new(ErrorCode::Backend, "presigned GET body read failed"))?;
    verify_payload(&payload, &received)
}

fn verify_payload(expected: &[u8], received: &[u8]) -> Result<(), FsError> {
    if expected.len() != received.len()
        || Sha256::digest(expected).as_slice() != Sha256::digest(received).as_slice()
    {
        return Err(integrity_error());
    }
    Ok(())
}

fn integrity_error() -> FsError {
    FsError::new(
        ErrorCode::Backend,
        "storage probe content hash or size mismatch",
    )
    .with_constraint("storage_integrity")
}

async fn cleanup<const N: usize>(storage: &Arc<dyn StorageAdapter>, keys: [&str; N]) {
    for key in keys {
        let _ = storage.delete(key).await;
    }
}

async fn check_orphans(config: &FsConfig, checks: &mut Vec<DoctorCheck>) {
    match open(config.clone(), Uuid::new_v4(), Actor::system()).await {
        Ok(filesystem) => match filesystem.default_gc_options(true) {
            Ok(options) => match filesystem.gc_orphans(options).await {
                Ok(report) => checks.push(pass(
                    "orphan_scan",
                    &format!(
                        "dry scan completed: {} object(s), {} candidate(s); nothing deleted",
                        report.scanned_objects,
                        report.would_delete_keys.len()
                    ),
                )),
                Err(error) => checks.push(failure("orphan_scan", "dry scan", &error)),
            },
            Err(error) => checks.push(failure("orphan_scan", "configuration", &error)),
        },
        Err(error) => checks.push(failure("orphan_scan", "facade open", &error)),
    }
}

fn pass(name: &'static str, message: &str) -> DoctorCheck {
    DoctorCheck {
        name,
        status: CheckStatus::Pass,
        message: message.to_string(),
    }
}

fn warn(name: &'static str, message: &str) -> DoctorCheck {
    DoctorCheck {
        name,
        status: CheckStatus::Warn,
        message: message.to_string(),
    }
}

fn failure(name: &'static str, stage: &str, error: &FsError) -> DoctorCheck {
    let detail = match error.constraint.as_deref() {
        Some(constraint) => format!("{stage} failed ({}, {constraint})", error.code),
        None => format!("{stage} failed ({})", error.code),
    };
    DoctorCheck {
        name,
        status: CheckStatus::Fail,
        message: detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_hash_mismatch_is_structured() {
        let error = verify_payload(b"expected", b"corrupted").expect_err("mismatch must fail");
        assert_eq!(error.code, ErrorCode::Backend);
        assert_eq!(error.constraint.as_deref(), Some("storage_integrity"));
    }

    #[test]
    fn postgres_older_than_15_is_a_hard_failure() {
        let check = postgres_version_result(140_012);
        assert_eq!(check.status, CheckStatus::Fail);
        assert!(check.message.contains("required version 15"));
    }
}
