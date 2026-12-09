//! Read-only database and reversible object-storage diagnostics.

use std::{
    num::{NonZeroU64, NonZeroUsize},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use holtfs::{
    Actor, DbAdapter as _, Dialect, ErrorCode, FsConfig, FsError, ObjectLocator, StorageAdapter,
    ValidatedCurrentOnlyFileGraph, ValidatedFileGraph, ValidatedFullFileGraph, ValidatedLayout,
    database_dialect, open, quote_pg_ident,
};
use holtfs_schema::kernel::{
    KernelEmitConfig,
    install::{KernelVerifyStatus, verify_pg_kernel},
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

// 检查序列按执行序线性编排：连接 → 版本 → conformance → layout 分支 → 加速/权限——
// 拆分会割裂「database_ready 驱动后续检查」的可见顺序。
#[allow(clippy::too_many_lines)]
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

    let validated_layout = config.db.layout.validate(dialect).ok();
    let bound = validated_layout.as_ref().filter(|layout| layout.is_bound());
    check_name_integrity(
        &mut connection,
        dialect,
        &config.db.schema,
        bound.and_then(|layout| {
            layout.file_graph().map(|graph| match graph {
                ValidatedFileGraph::Full(full) => (
                    full.nodes().qualified_ref(),
                    full.nodes().columns().name.clone(),
                ),
                ValidatedFileGraph::CurrentOnly(current) => (
                    current.nodes().qualified_ref(),
                    current.nodes().columns().name.clone(),
                ),
            })
        }),
        checks,
    )
    .await;

    if let Some(layout) = bound {
        check_bound_layout(&mut connection, config, layout, checks).await;
    }
    if dialect == Dialect::Postgres {
        check_postgres_acceleration(
            &mut connection,
            &config.db.schema,
            bound.and_then(|layout| {
                layout.file_graph().map(|graph| match graph {
                    ValidatedFileGraph::Full(full) => (
                        full.revisions().table().to_string(),
                        full.revisions().columns().content_text.clone(),
                    ),
                    // current_only 的内容列在 nodes 表上（schema/0005 §2）。
                    ValidatedFileGraph::CurrentOnly(current) => (
                        current.nodes().table().to_string(),
                        current.nodes().columns().content_text.clone(),
                    ),
                })
            }),
            checks,
        )
        .await;
        check_table_permissions(
            &mut connection,
            &config.db.schema,
            bound.map(|layout| {
                layout
                    .file_graph()
                    .map(|graph| match graph {
                        ValidatedFileGraph::Full(full) => vec![
                            full.nodes().qualified_ref(),
                            full.revisions().qualified_ref(),
                            full.revision_metadata().qualified_ref(),
                        ],
                        ValidatedFileGraph::CurrentOnly(current) => {
                            vec![current.nodes().qualified_ref()]
                        }
                    })
                    .unwrap_or_default()
            }),
            checks,
        )
        .await;
    }
    // PG 函数内核漂移检查（0024 §6.2 / §7）：只读核对 `holtfs.control['pg_kernel']`、
    // `capabilities()` 与 `pg_proc`。未安装保持 WARN（既有纯 Rust adapter 部署仍健康）。
    if dialect == Dialect::Postgres && schema_ready {
        check_pg_kernel(config, checks).await;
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
    physical_target: Option<(String, String)>,
    checks: &mut Vec<DoctorCheck>,
) {
    // bound 时指向宿主物理表的物理 name 列；managed 为 canonical。
    let (table, name_column) =
        physical_target.unwrap_or_else(|| (format!("{schema}.nodes"), "name".to_string()));
    let query = match dialect {
        Dialect::Postgres => {
            format!("SELECT id::text AS id FROM {table} WHERE {name_column} ~ '[\\x01-\\x1F\\x7F]'")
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

/// PG 函数内核诊断（0024 §6.2 / §7）：只读验证控制行、`capabilities()` 与 `pg_proc`。
///
/// 未安装是 WARN 而非 FAIL：既有纯 Rust adapter 部署不因未启用函数内核而变红。
/// 真正的漂移（半安装、`SECURITY DEFINER`、`search_path` 违规、checksum 漂移）FAIL，
/// 消息逐条带上函数名或控制字段名，且不含驱动原文。
async fn check_pg_kernel(config: &FsConfig, checks: &mut Vec<DoctorCheck>) {
    let emit_config = match KernelEmitConfig::from_layout(&config.db.schema, &config.db.layout) {
        Ok(emit_config) => emit_config,
        Err(error) => {
            checks.push(failure("pg_kernel", "configuration", &error));
            return;
        }
    };
    let Ok(mut connection) = sqlx::postgres::PgConnection::connect(&config.db.url).await else {
        checks.push(warn(
            "pg_kernel",
            "kernel verification could not open a PostgreSQL connection",
        ));
        return;
    };
    match verify_pg_kernel(&mut connection, &emit_config).await {
        Ok(report) => match report.status {
            KernelVerifyStatus::Installed => checks.push(pass(
                "pg_kernel",
                &format!(
                    "kernel v{} is installed and matches the pg_kernel control record ({} \
                     functions)",
                    report.kernel_version.as_deref().unwrap_or("unknown"),
                    report.expected_function_count
                ),
            )),
            KernelVerifyStatus::NotInstalled => checks.push(warn(
                "pg_kernel",
                "PostgreSQL kernel functions are not installed; the Rust adapter remains usable \
                 (run `holtfs migrate up` to install the kernel)",
            )),
            KernelVerifyStatus::Drifted { reasons } => checks.push(DoctorCheck {
                name: "pg_kernel",
                status: CheckStatus::Fail,
                message: format!("installed kernel drifted: {}", reasons.join("; ")),
            }),
            _ => checks.push(warn(
                "pg_kernel",
                "kernel verification returned an unsupported status",
            )),
        },
        Err(_) => checks.push(warn(
            "pg_kernel",
            "kernel verification could not be completed (backend)",
        )),
    }
}

async fn check_postgres_acceleration(
    connection: &mut sqlx::AnyConnection,
    schema: &str,
    physical_content: Option<(String, String)>,
    checks: &mut Vec<DoctorCheck>,
) {
    // bound 时按物理 content 列检查 trgm 索引；managed 按 canonical 索引名。
    let index_probe = match &physical_content {
        Some((table, column)) => {
            format!(
                    "EXISTS (SELECT 1 FROM pg_indexes WHERE tablename = '{table}' AND indexdef \
                     ILIKE              '%{column}% gin_trgm_ops%') AS index_present"
                )
        }
        None => "EXISTS (SELECT 1 FROM pg_indexes WHERE schemaname = $1 AND indexname = \
                 'revisions_content_trgm_idx') AS index_present"
            .to_string(),
    };
    let query = format!(
        "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'pg_trgm') AS \
         extension_present, {index_probe}"
    );
    let result = sqlx::query(&query)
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
    expected_bound: Option<Vec<String>>,
    checks: &mut Vec<DoctorCheck>,
) {
    // 返回越权表名清单：bound 物理表是预期可达（列级授权），从「schema 外可达」排除。
    let query = "SELECT n.nspname::text AS schema_name, c.relname::text AS table_name FROM \
                 pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN \
                 ('r', 'p', 'v', 'm', 'f') AND n.nspname NOT IN ('pg_catalog', \
                 'information_schema') AND n.nspname <> $1 AND (has_table_privilege(c.oid, \
                 'SELECT') OR has_table_privilege(c.oid, 'INSERT') OR has_table_privilege(c.oid, \
                 'UPDATE') OR has_table_privilege(c.oid, 'DELETE'))";
    let result = sqlx::query(query).bind(schema).fetch_all(connection).await;
    let Ok(rows) = result else {
        checks.push(warn(
            "database_permissions",
            "excess table permissions could not be checked",
        ));
        return;
    };
    let excluded = expected_bound.unwrap_or_default();
    let mut offenders = Vec::new();
    for row in rows {
        let schema_name: String = row
            .try_get("schema_name")
            .unwrap_or_else(|_| "?".to_string());
        let table_name: String = row
            .try_get("table_name")
            .unwrap_or_else(|_| "?".to_string());
        let qualified = format!(
            "{}.{}",
            quote_pg_ident(&schema_name),
            quote_pg_ident(&table_name)
        );
        if !excluded.contains(&qualified) {
            offenders.push(qualified);
        }
    }
    if offenders.is_empty() {
        checks.push(pass(
            "database_permissions",
            "role access is confined to the configured schema and declared bound tables",
        ));
    } else {
        checks.push(warn(
            "database_permissions",
            &format!(
                "role can access {} table(s) outside the configured schema: {}",
                offenders.len(),
                offenders.join(", ")
            ),
        ));
    }
}

/// bound layout 的诊断分支（0014 §7.2）：fingerprint/catalog/privileges 与 open 门禁
/// 共用同一套探测代码；invariants 全量扫描与事务内 write probes 只在 doctor 执行。
async fn check_bound_layout(
    connection: &mut sqlx::AnyConnection,
    config: &FsConfig,
    layout: &ValidatedLayout,
    checks: &mut Vec<DoctorCheck>,
) {
    // 1. fingerprint（schema/0004 §3）。
    match holtfs_schema::bound::check_fingerprint(
        connection,
        &config.db.schema,
        layout.fingerprint(),
    )
    .await
    {
        Ok(()) => checks.push(pass(
            "layout_fingerprint",
            "layout fingerprint matches the claimed control row",
        )),
        Err(error) => checks.push(layout_failure("layout_fingerprint", &error)),
    }

    // 2. catalog（relkind/RLS/trigger/rule/约束/列形状/extra-column）。
    match holtfs_schema::bound::bound_catalog_status(connection, layout).await {
        Ok(()) => checks.push(pass(
            "layout_catalog",
            "bound tables match the logical contract shape",
        )),
        Err(error) => checks.push(layout_failure("layout_catalog", &error)),
    }

    // 3. privileges（superuser/owner/表级授权/未映射列权限/manifest 缺口）+ provenance。
    match holtfs_schema::bound::bound_privileges_status(connection, layout).await {
        // 措辞与门禁实际强度对齐：manifest 权限齐全 + 未映射列零权限。映射列上的
        // 多余权限不构成失败（9000 D-006），故不宣称「恰好持有」。
        Ok(()) => checks.push(pass(
            "layout_privileges",
            "runtime role holds every per-column manifest privilege and no access to unmapped \
             columns",
        )),
        Err(error) => {
            let mut message = format!("privilege gate failed: {}", error.message);
            if let Some(graph) = layout.file_graph() {
                if let Ok(provenance) = privilege_provenance(connection, graph).await {
                    if !provenance.is_empty() {
                        use std::fmt::Write as _;
                        let _ = write!(message, "; current grants: {}", provenance.join(", "));
                    }
                }
            }
            checks.push(DoctorCheck {
                name: "layout_privileges",
                status: CheckStatus::Fail,
                message,
            });
        }
    }

    // 4–5. 约束按定义核对 + 存量行不变量，按档位分形（0022 Phase 6 / schema/0005 §2）：
    // current_only 收窄为 nodes 单表——revision 链扫描不适用（无表可查），替换为
    // 目录/文件内容形状与空 current 指针的行级扫描。
    match layout.file_graph() {
        Some(ValidatedFileGraph::Full(full)) => {
            // 4. 约束按定义核对（PK/sibling 唯一/单元内 FK/契约 CHECK；不按名字）。
            check_layout_constraints(connection, full, checks).await;
            // 5. 存量行不变量（只读扫描，报告计数与样例 id，不回显内容）。
            check_layout_data_invariants(connection, full, checks).await;
        }
        Some(ValidatedFileGraph::CurrentOnly(current)) => {
            check_current_only_layout_constraints(connection, current, checks).await;
            check_current_only_data_invariants(connection, current, checks).await;
        }
        None => {}
    }

    // 6. 事务内 representative write probes（结尾 ROLLBACK；两档共用编排）。
    check_layout_write_probes(config, checks).await;

    // 7. 物理 content 列的 trgm 加速（仅性能提示）。
    // （已由 check_postgres_acceleration 的 layout 感知分支覆盖，这里不重复。）
}

/// privilege provenance：bound 表上当前生效的列级授权（grantor/privilege/column）。
/// 按档位收窄表集（0022 Phase 5）：current_only 只有 nodes 单表。
async fn privilege_provenance(
    connection: &mut sqlx::AnyConnection,
    graph: &ValidatedFileGraph,
) -> Result<Vec<String>, sqlx::Error> {
    let tables: Vec<(&str, &str)> = match graph {
        ValidatedFileGraph::Full(full) => vec![
            (full.nodes().schema(), full.nodes().table()),
            (full.revisions().schema(), full.revisions().table()),
            (
                full.revision_metadata().schema(),
                full.revision_metadata().table(),
            ),
        ],
        ValidatedFileGraph::CurrentOnly(current) => {
            vec![(current.nodes().schema(), current.nodes().table())]
        }
    };
    let mut out = Vec::new();
    for (schema, table) in tables {
        let rows = sqlx::query(
            "SELECT grantor::text AS grantor, privilege_type::text AS privilege,
                    column_name::text AS column_name
             FROM information_schema.column_privileges
             WHERE table_schema = $1 AND table_name = $2 AND grantee = current_user
             ORDER BY column_name, privilege_type LIMIT 20",
        )
        .bind(schema)
        .bind(table)
        .fetch_all(&mut *connection)
        .await?;
        for row in rows {
            let grantor: String = row.try_get("grantor")?;
            let privilege: String = row.try_get("privilege")?;
            let column: String = row.try_get("column_name")?;
            out.push(format!("{table}.{column}:{privilege}←{grantor}"));
        }
    }
    Ok(out)
}

/// 约束按定义核对（0014 §7.2.1）：PK 恰为逻辑 id、sibling 唯一索引按列集与谓词、
/// 单元内 FK 按列对、契约 CHECK 按定义 token——全部不按 constraint/index 名。
// 四组期望线性列出：每组都有独立的注入用例在 doctor_contract 覆盖。
#[allow(clippy::too_many_lines)]
async fn check_layout_constraints(
    connection: &mut sqlx::AnyConnection,
    graph: &ValidatedFullFileGraph,
    checks: &mut Vec<DoctorCheck>,
) {
    let nodes = graph.nodes().qualified_ref();
    let revisions = graph.revisions().qualified_ref();
    let metadata = graph.revision_metadata().qualified_ref();
    let mut problems: Vec<String> = Vec::new();

    // ---- PK：每表主键恰覆盖逻辑 id 列 ----
    let pk_expectations = [
        (&nodes, &graph.nodes().columns().id),
        (&revisions, &graph.revisions().columns().id),
        (&metadata, &graph.revision_metadata().columns().revision_id),
    ];
    for (table, id_column) in pk_expectations {
        match pk_covers(connection, table, id_column).await {
            Ok(true) => {}
            Ok(false) => problems.push(format!(
                "{table}: no primary key on logical id column {id_column}"
            )),
            Err(_) => problems.push(format!("{table}: primary key probe failed")),
        }
    }

    // ---- sibling 唯一索引：列集 (workspace_id, parent, name) + 软删除谓词 + NULLS NOT DISTINCT
    // ----
    let nodes_cols = graph.nodes().columns();
    if !sibling_unique_index_present(
        connection,
        graph.nodes().schema(),
        graph.nodes().table(),
        &nodes_cols.workspace_id,
        &nodes_cols.parent_id,
        &nodes_cols.name,
        &nodes_cols.deleted_at,
    )
    .await
    {
        problems.push(format!(
            "{}: no unique index on (workspace_id, parent, name) with the soft-delete predicate",
            graph.nodes().table()
        ));
    }

    // ---- 单元内 FK 按列对（attnum → attname 解析） ----
    let fk_expectations = [
        (
            graph.nodes().qualified_ref(),
            &graph.nodes().columns().parent_id,
            graph.nodes().qualified_ref(),
            &graph.nodes().columns().id,
        ),
        (
            graph.revisions().qualified_ref(),
            &graph.revisions().columns().node_id,
            graph.nodes().qualified_ref(),
            &graph.nodes().columns().id,
        ),
        (
            graph.nodes().qualified_ref(),
            &graph.nodes().columns().current_revision_id,
            graph.revisions().qualified_ref(),
            &graph.revisions().columns().id,
        ),
        (
            graph.revision_metadata().qualified_ref(),
            &graph.revision_metadata().columns().revision_id,
            graph.revisions().qualified_ref(),
            &graph.revisions().columns().id,
        ),
    ];
    for (from_table, from_col, to_table, to_col) in fk_expectations {
        match fk_exists(connection, &from_table, from_col, &to_table, to_col).await {
            Ok(true) => {}
            Ok(false) => problems.push(format!(
                "{from_table}: missing foreign key {from_col} -> {to_table}({to_col})"
            )),
            Err(_) => problems.push(format!("{from_table}: foreign key probe failed")),
        }
    }

    // ---- 契约 CHECK 按定义 token（pg_get_constraintdef） ----
    for (table, tokens) in contract_check_tokens(&ValidatedFileGraph::Full(graph.clone())) {
        let tokens: Vec<&str> = tokens.iter().map(String::as_str).collect();
        match check_tokens_present(connection, &table, &tokens).await {
            Ok(missing) if !missing.is_empty() => {
                problems.push(format!(
                    "{table}: contract CHECK definitions missing token(s): {}",
                    missing.join(", ")
                ));
            }
            Ok(_) => {}
            Err(_) => problems.push(format!("{table}: CHECK probe failed")),
        }
    }

    if problems.is_empty() {
        checks.push(pass(
            "layout_constraints",
            "primary keys, sibling uniqueness, foreign keys, and contract CHECK constraints all \
             hold by definition",
        ));
    } else {
        checks.push(DoctorCheck {
            name: "layout_constraints",
            status: CheckStatus::Fail,
            message: format!("constraint verification failed: {}", problems.join("; ")),
        });
    }
}

/// current_only 的约束按定义核对（0022 Phase 6 / schema/0005 §2）：单表——PK 恰为
/// 逻辑 id、sibling 唯一索引、parent 自引用 FK、条件内容 CHECK + name/kind CHECK +
/// 空 current 指针的 token 集。revision 系 FK/CHECK 在本档位不存在、不要求。
async fn check_current_only_layout_constraints(
    connection: &mut sqlx::AnyConnection,
    graph: &ValidatedCurrentOnlyFileGraph,
    checks: &mut Vec<DoctorCheck>,
) {
    let nodes = graph.nodes().qualified_ref();
    let c = graph.nodes().columns();
    let mut problems: Vec<String> = Vec::new();

    // PK：恰覆盖逻辑 id 列。
    match pk_covers(connection, &nodes, &c.id).await {
        Ok(true) => {}
        Ok(false) => problems.push(format!(
            "{nodes}: no primary key on logical id column {}",
            c.id
        )),
        Err(_) => problems.push(format!("{nodes}: primary key probe failed")),
    }

    // sibling 唯一索引（与 full 同一探测）。
    if !sibling_unique_index_present(
        connection,
        graph.nodes().schema(),
        graph.nodes().table(),
        &c.workspace_id,
        &c.parent_id,
        &c.name,
        &c.deleted_at,
    )
    .await
    {
        problems.push(format!(
            "{}: no unique index on (workspace_id, parent, name) with the soft-delete predicate",
            graph.nodes().table()
        ));
    }

    // parent 自引用 FK（列对核对；revision 系 FK 不适用）。
    match fk_exists(connection, &nodes, &c.parent_id, &nodes, &c.id).await {
        Ok(true) => {}
        Ok(false) => problems.push(format!(
            "{nodes}: missing foreign key {} -> {nodes}({})",
            c.parent_id, c.id
        )),
        Err(_) => problems.push(format!("{nodes}: foreign key probe failed")),
    }

    // 条件内容 CHECK + name/kind CHECK + 空 current 指针（与 open 门禁同源 token）。
    let tokens = holtfs_schema::bound::current_only_check_tokens(c);
    let tokens: Vec<&str> = tokens.iter().map(String::as_str).collect();
    match check_tokens_present(connection, &nodes, &tokens).await {
        Ok(missing) if !missing.is_empty() => {
            problems.push(format!(
                "{nodes}: contract CHECK definitions missing token(s): {}",
                missing.join(", ")
            ));
        }
        Ok(_) => {}
        Err(_) => problems.push(format!("{nodes}: CHECK probe failed")),
    }

    if problems.is_empty() {
        checks.push(pass(
            "layout_constraints",
            "primary key, sibling uniqueness, parent foreign key, and the conditional content \
             CHECK constraints all hold by definition",
        ));
    } else {
        checks.push(DoctorCheck {
            name: "layout_constraints",
            status: CheckStatus::Fail,
            message: format!("constraint verification failed: {}", problems.join("; ")),
        });
    }
}

/// 契约 CHECK 的期望 token，按 `(qualified table, tokens)` 给出，按档位分形（0022
/// Phase 6）：`full` 为三表闭包的既有 token 集；`current_only` 为 nodes 单表的条件
/// 形状 token（与 open 门禁共用 `holtfs_schema::bound::current_only_check_tokens`）。
///
/// token 全部由 layout 映射生成（与 sibling 唯一索引检查同源）：写死 fixture 的物理列名
/// 会让任何不用 fixture 命名的 bound layout 在此误报 FAIL，与「按定义不按名」的设计相悖。
/// `!~~` 与 `x01-` 是 PG 对 `NOT LIKE` 与控制字符类的规范化渲染，与列名无关，保持字面量。
fn contract_check_tokens(graph: &ValidatedFileGraph) -> Vec<(String, Vec<String>)> {
    match graph {
        ValidatedFileGraph::Full(full) => {
            let nodes = full.nodes().columns();
            let revisions = full.revisions().columns();
            let metadata = full.revision_metadata().columns();
            vec![
                (
                    full.nodes().qualified_ref(),
                    vec![
                        format!("length({})", nodes.name),
                        "!~~".to_string(),
                        nodes.kind.clone(),
                        "x01-".to_string(),
                    ],
                ),
                (
                    full.revisions().qualified_ref(),
                    vec![
                        revisions.storage.clone(),
                        revisions.size_bytes.clone(),
                        revisions.status.clone(),
                        format!("{} IS NOT NULL", revisions.content_text),
                    ],
                ),
                (
                    full.revision_metadata().qualified_ref(),
                    vec![
                        metadata.integrity_status.clone(),
                        metadata.content_ownership.clone(),
                    ],
                ),
            ]
        }
        // schema/0005 §2：目录 8 内容列全 NULL、file 必填/XOR/值域枚举、current 恒
        // NULL、name/kind CHECK——token 集与 open 门禁同源（bound.rs）。
        ValidatedFileGraph::CurrentOnly(current) => vec![(
            current.nodes().qualified_ref(),
            holtfs_schema::bound::current_only_check_tokens(current.nodes().columns()),
        )],
    }
}

async fn pk_covers(
    connection: &mut sqlx::AnyConnection,
    qualified: &str,
    id_column: &str,
) -> Result<bool, sqlx::Error> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT (
             SELECT string_agg(a.attname::text, ',' ORDER BY a.attname)
             FROM pg_constraint con
             JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = ANY(con.conkey)
             WHERE con.conrelid = $1::regclass AND con.contype = 'p'
         )",
    )
    .bind(qualified)
    .fetch_one(&mut *connection)
    .await?;
    Ok(found.as_deref() == Some(id_column))
}

/// sibling 唯一索引探测（两档共用）：列集 + `NULLS NOT DISTINCT` + 软删除谓词，
/// 不按索引名。探测失败按「未找到」处理（fail-closed 的保守方向由调用方裁决）。
async fn sibling_unique_index_present(
    connection: &mut sqlx::AnyConnection,
    schema: &str,
    table: &str,
    workspace_id: &str,
    parent_id: &str,
    name: &str,
    deleted_at: &str,
) -> bool {
    sqlx::query(
        "SELECT indexdef::text AS def FROM pg_indexes WHERE schemaname = $1 AND tablename = $2",
    )
    .bind(schema)
    .bind(table)
    .fetch_all(&mut *connection)
    .await
    .is_ok_and(|rows| {
        rows.iter().any(|row| {
            let def: String = row.try_get("def").unwrap_or_default();
            def.contains("UNIQUE INDEX")
                && def.contains(workspace_id)
                && def.contains(parent_id)
                && def.contains(name)
                && def.contains("NULLS NOT DISTINCT")
                && def.contains(deleted_at)
        })
    })
}

async fn fk_exists(
    connection: &mut sqlx::AnyConnection,
    from_table: &str,
    from_col: &str,
    to_table: &str,
    to_col: &str,
) -> Result<bool, sqlx::Error> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM pg_constraint con
             JOIN pg_attribute fa ON fa.attrelid = con.conrelid AND fa.attnum = ANY(con.conkey)
             JOIN pg_attribute ta ON ta.attrelid = con.confrelid AND ta.attnum = ANY(con.confkey)
             WHERE con.conrelid = $1::regclass AND con.contype = 'f'
               AND fa.attname = $2 AND con.confrelid = $3::regclass AND ta.attname = $4
         )",
    )
    .bind(from_table)
    .bind(from_col)
    .bind(to_table)
    .bind(to_col)
    .fetch_one(&mut *connection)
    .await?;
    Ok(exists)
}

async fn check_tokens_present(
    connection: &mut sqlx::AnyConnection,
    qualified: &str,
    tokens: &[&str],
) -> Result<Vec<String>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT pg_get_constraintdef(oid)::text AS def FROM pg_constraint
         WHERE conrelid = $1::regclass AND contype = 'c'",
    )
    .bind(qualified)
    .fetch_all(&mut *connection)
    .await?;
    let defs: Vec<String> = rows
        .iter()
        .filter_map(|row| row.try_get::<String, _>("def").ok())
        // token 由未加引号的物理列名构造，而 PG 对需转义的 identifier 渲染成 `"col"`；
        // 去掉引号让两侧同形，否则 `length("base-name")` 匹配不到 `length(base-name)`。
        .map(|def| def.replace('"', ""))
        .collect();
    Ok(tokens
        .iter()
        .filter(|token| !defs.iter().any(|def| def.contains(**token)))
        .map(|token| (*token).to_string())
        .collect())
}

/// sibling collision 扫描 SQL（两档共用：current_only 的树列与 full 同形）。
fn sibling_collision_scan(
    nodes: &str,
    node_id: &str,
    workspace_id: &str,
    parent_id: &str,
    name: &str,
    deleted_at: &str,
) -> String {
    format!(
        "SELECT n.{node_id}::text AS id FROM {nodes} n JOIN (
           SELECT {workspace_id}, {parent_id}, {name} FROM {nodes}
           WHERE {deleted_at} IS NULL
           GROUP BY {workspace_id}, {parent_id}, {name} HAVING count(*) > 1
         ) dup ON n.{workspace_id} IS NOT DISTINCT FROM dup.{workspace_id}
              AND n.{parent_id} IS NOT DISTINCT FROM dup.{parent_id}
              AND n.{name} = dup.{name}
         WHERE n.{deleted_at} IS NULL LIMIT 5"
    )
}

/// 不变量扫描结果的统一报告（两档共用）：只报计数与样例 id，不回显内容。
fn report_invariant_results(
    problems: &[String],
    scan_failed: bool,
    pass_message: &str,
    checks: &mut Vec<DoctorCheck>,
) {
    if problems.is_empty() {
        checks.push(pass("layout_data_invariants", pass_message));
    } else if scan_failed {
        checks.push(warn(
            "layout_data_invariants",
            &format!("some invariant scans failed: {}", problems.join("; ")),
        ));
    } else {
        checks.push(DoctorCheck {
            name: "layout_data_invariants",
            status: CheckStatus::Fail,
            message: format!("existing rows violate invariants: {}", problems.join("; ")),
        });
    }
}

/// 逐条执行不变量扫描并汇总问题（两档共用）。
async fn run_invariant_scans(
    connection: &mut sqlx::AnyConnection,
    scans: &[(&str, String)],
) -> (Vec<String>, bool) {
    let mut problems = Vec::new();
    let mut scan_failed = false;
    for (label, query) in scans {
        match sqlx::query(query).fetch_all(&mut *connection).await {
            Ok(rows) if !rows.is_empty() => {
                let sample: Vec<String> = rows
                    .iter()
                    .take(3)
                    .filter_map(|row| row.try_get::<String, _>("id").ok())
                    .collect();
                problems.push(format!(
                    "{label}: {} row(s) (sample: {})",
                    rows.len(),
                    sample.join(", ")
                ));
            }
            Ok(_) => {}
            Err(_) => {
                scan_failed = true;
                problems.push(format!("{label}: scan failed (backend)"));
            }
        }
    }
    (problems, scan_failed)
}

/// 存量行不变量扫描（0014 §7.2.3）：sibling collision、断裂 revision 链、悬空或
/// 非 committed current pointer、缺失 provenance。只报计数与样例 id。
async fn check_layout_data_invariants(
    connection: &mut sqlx::AnyConnection,
    graph: &ValidatedFullFileGraph,
    checks: &mut Vec<DoctorCheck>,
) {
    let nodes = graph.nodes().qualified_ref();
    let revisions = graph.revisions().qualified_ref();
    let metadata = graph.revision_metadata().qualified_ref();
    let (node_id, workspace_id, parent_id, name, deleted_at, current_revision_id) = (
        quote_pg_ident(&graph.nodes().columns().id),
        quote_pg_ident(&graph.nodes().columns().workspace_id),
        quote_pg_ident(&graph.nodes().columns().parent_id),
        quote_pg_ident(&graph.nodes().columns().name),
        quote_pg_ident(&graph.nodes().columns().deleted_at),
        quote_pg_ident(&graph.nodes().columns().current_revision_id),
    );
    let (rev_id, _rev_node_id, rev_base, rev_status) = (
        quote_pg_ident(&graph.revisions().columns().id),
        quote_pg_ident(&graph.revisions().columns().node_id),
        quote_pg_ident(&graph.revisions().columns().base_revision_id),
        quote_pg_ident(&graph.revisions().columns().status),
    );
    let meta_revision = quote_pg_ident(&graph.revision_metadata().columns().revision_id);

    let scans: [(&str, String); 4] = [
        (
            "sibling_collision",
            sibling_collision_scan(
                &nodes,
                &node_id,
                &workspace_id,
                &parent_id,
                &name,
                &deleted_at,
            ),
        ),
        (
            "broken_base_revision",
            format!(
                "SELECT r.{rev_id}::text AS id FROM {revisions} r LEFT JOIN {revisions} b ON \
                 b.{rev_id} = r.{rev_base} WHERE r.{rev_base} IS NOT NULL AND b.{rev_id} IS NULL \
                 LIMIT 5"
            ),
        ),
        (
            "dangling_current",
            format!(
                "SELECT n.{node_id}::text AS id FROM {nodes} n LEFT JOIN {revisions} r ON \
                 r.{rev_id} = n.{current_revision_id} WHERE n.{current_revision_id} IS NOT NULL \
                 AND (r.{rev_id} IS NULL OR r.{rev_status} <> 'committed') LIMIT 5"
            ),
        ),
        (
            "missing_provenance",
            format!(
                "SELECT r.{rev_id}::text AS id FROM {revisions} r LEFT JOIN {metadata} m ON \
                 m.{meta_revision} = r.{rev_id} WHERE m.{meta_revision} IS NULL LIMIT 5"
            ),
        ),
    ];
    let (problems, scan_failed) = run_invariant_scans(connection, &scans).await;
    report_invariant_results(
        &problems,
        scan_failed,
        "no sibling collisions, broken revision links, dangling current pointers, or missing \
         provenance",
        checks,
    );
}

/// current_only 的存量行不变量（0022 Phase 6 / schema/0005 §2）：revision 链扫描
///（断裂 base / 悬空 current / 缺失 provenance）在本档位不适用——没有 revision 表
/// 可查。保留 sibling collision，新增条件内容形状的行级扫描：目录携内容、file 缺
/// 必填事实/XOR 破缺/负 size/非法枚举、current 指针非空。只报计数与样例 id。
async fn check_current_only_data_invariants(
    connection: &mut sqlx::AnyConnection,
    graph: &ValidatedCurrentOnlyFileGraph,
    checks: &mut Vec<DoctorCheck>,
) {
    let nodes = graph.nodes().qualified_ref();
    let c = graph.nodes().columns();
    let (node_id, workspace_id, parent_id, name, kind, deleted_at, current) = (
        quote_pg_ident(&c.id),
        quote_pg_ident(&c.workspace_id),
        quote_pg_ident(&c.parent_id),
        quote_pg_ident(&c.name),
        quote_pg_ident(&c.kind),
        quote_pg_ident(&c.deleted_at),
        quote_pg_ident(&c.current_revision_id),
    );
    let (ct, ck, hash, size, mime, actor, integrity, ownership) = (
        quote_pg_ident(&c.content_text),
        quote_pg_ident(&c.content_key),
        quote_pg_ident(&c.content_hash),
        quote_pg_ident(&c.size_bytes),
        quote_pg_ident(&c.mime_type),
        quote_pg_ident(&c.actor),
        quote_pg_ident(&c.integrity_status),
        quote_pg_ident(&c.content_ownership),
    );
    let scans: [(&str, String); 4] = [
        (
            "sibling_collision",
            sibling_collision_scan(
                &nodes,
                &node_id,
                &workspace_id,
                &parent_id,
                &name,
                &deleted_at,
            ),
        ),
        // 目录的 8 内容列必须全 NULL（schema/0005 §2）。
        (
            "directory_with_content",
            format!(
                "SELECT {node_id}::text AS id FROM {nodes} WHERE {kind} = 'directory' AND (
                   {ct} IS NOT NULL OR {ck} IS NOT NULL OR {hash} IS NOT NULL
                   OR {size} IS NOT NULL OR {mime} IS NOT NULL OR {actor} IS NOT NULL
                   OR {integrity} IS NOT NULL OR {ownership} IS NOT NULL
                 ) LIMIT 5"
            ),
        ),
        // file：必填事实非空 + text/key 严格 XOR + 非负 size + provenance 枚举。
        (
            "file_shape_violation",
            format!(
                "SELECT {node_id}::text AS id FROM {nodes} WHERE {kind} = 'file' AND (
                   {hash} IS NULL OR {size} IS NULL OR {mime} IS NULL
                   OR {integrity} IS NULL OR {ownership} IS NULL
                   OR ({ct} IS NULL) = ({ck} IS NULL)
                   OR {size} < 0
                   OR {integrity} NOT IN ('declared','verified')
                   OR {ownership} NOT IN ('managed','borrowed')
                 ) LIMIT 5"
            ),
        ),
        // current 指针恒 NULL（D19-4）。
        (
            "non_null_current_pointer",
            format!(
                "SELECT {node_id}::text AS id FROM {nodes} WHERE {current} IS NOT NULL LIMIT 5"
            ),
        ),
    ];
    let (problems, scan_failed) = run_invariant_scans(connection, &scans).await;
    report_invariant_results(
        &problems,
        scan_failed,
        "no sibling collisions, directory content leakage, file shape violations, or non-null \
         current pointers",
        checks,
    );
}

/// representative write probes：真实 HoltFS mutation 走 host 事务，结尾 ROLLBACK——
/// 证明「HoltFS 合法写入」不被 catalog 看不见的机制（契约外 CHECK 等）拒绝（0017 F6）。
///
/// 场景（0022 Phase 6 扩充）：目录创建、首次 inline 写、首次 external 写（超过
/// inline 阈值）、覆写互斥列清空（external → inline）、remove/restore/move——不以
/// catalog PASS 代替实际可写证据。两档共用同一编排：current_only 的条件内容 CHECK
/// 正是由这些真实写入行使。
// 探测序列按执行序线性编排（mkdir → 双形态写 → 覆写 → 删除/恢复/移动）。
#[allow(clippy::too_many_lines)]
async fn check_layout_write_probes(config: &FsConfig, checks: &mut Vec<DoctorCheck>) {
    use std::str::FromStr as _;

    use holtfs::{MemoryAdapter, PostgresAdapter, WorkspaceFs, WorkspacePath, WriteOpts};
    use sqlx::ConnectOptions as _;

    let probe = async || -> Result<(), FsError> {
        let adapter = PostgresAdapter::connect_with_layout(
            &config.db.url,
            &config.db.schema,
            std::num::NonZeroU32::MIN,
            &config.db.layout,
        )
        .await?;
        let probe_storage = MemoryAdapter::new();
        let capabilities = holtfs::Capabilities::new(
            adapter.revision_chain(),
            holtfs::PresignSupport::from(probe_storage.capabilities()),
        );
        let fs = WorkspaceFs::new(
            std::sync::Arc::new(adapter),
            std::sync::Arc::new(probe_storage),
            Uuid::new_v4(),
            Actor::system(),
            config.runtime_options()?,
            capabilities,
        )?;
        let mut connection = sqlx::postgres::PgConnectOptions::from_str(&config.db.url)
            .map_err(|_| FsError::new(ErrorCode::Backend, "parse probe URL"))?
            .connect()
            .await
            .map_err(|_| FsError::new(ErrorCode::Backend, "connect probe"))?;
        let mut tx = connection
            .begin()
            .await
            .map_err(|_| FsError::new(ErrorCode::Backend, "begin probe tx"))?;
        let outcome: Result<(), FsError> = async {
            let scoped = fs.with_tx(&mut *tx);
            let dir = WorkspacePath::new("/__holtfs_doctor_probe__")?;
            let file = WorkspacePath::new("/__holtfs_doctor_probe__/probe.md")?;
            let moved = WorkspacePath::new("/__holtfs_doctor_probe__/probe-2.md")?;
            let object = WorkspacePath::new("/__holtfs_doctor_probe__/probe.bin")?;
            let mut scoped = scoped;
            scoped
                .mkdir(&dir, false)
                .await
                .map_err(|e| FsError::new(e.code, format!("probe mkdir: {}", e.message)))?;
            // 首次 inline 写。
            scoped
                .write(&file, bytes::Bytes::from_static(b"probe"), WriteOpts::new())
                .await
                .map_err(|e| FsError::new(e.code, format!("probe write: {}", e.message)))?;
            // 首次 external 写（128 KiB 超过默认 64 KiB inline 阈值）。
            scoped
                .write(
                    &object,
                    bytes::Bytes::from(vec![0xA5u8; 128 * 1024]),
                    WriteOpts::new(),
                )
                .await
                .map_err(|e| {
                    FsError::new(e.code, format!("probe external write: {}", e.message))
                })?;
            // 覆写互斥列清空：external → inline（current_only 的条件形状由本条行使）。
            scoped
                .write(
                    &object,
                    bytes::Bytes::from_static(b"probe back to inline"),
                    WriteOpts::new(),
                )
                .await
                .map_err(|e| {
                    FsError::new(e.code, format!("probe overwrite to inline: {}", e.message))
                })?;
            scoped
                .remove(&file, false)
                .await
                .map_err(|e| FsError::new(e.code, format!("probe remove: {}", e.message)))?;
            scoped
                .restore(&file)
                .await
                .map_err(|e| FsError::new(e.code, format!("probe restore: {}", e.message)))?;
            scoped
                .r#move(&file, &moved)
                .await
                .map_err(|e| FsError::new(e.code, format!("probe move: {}", e.message)))?;
            Ok(())
        }
        .await;
        tx.rollback()
            .await
            .map_err(|_| FsError::new(ErrorCode::Backend, "rollback probe tx"))?;
        outcome
    };
    match probe().await {
        Ok(()) => checks.push(pass(
            "layout_write_probes",
            "representative mutations (mkdir/inline+external write/overwrite/remove/restore/move) \
             commit and roll back cleanly",
        )),
        Err(error) => checks.push(DoctorCheck {
            name: "layout_write_probes",
            status: CheckStatus::Fail,
            message: format!(
                "representative mutation failed: {} ({})",
                error.message, error.code
            ),
        }),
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
    // D-impl-5：探针 key 落在 staging/ 命名空间——presign_put 只签 staging/ Managed
    //（0015 §2.4），异常残留由孤儿 GC 兜底收敛。
    let source = format!("staging/doctor/{suffix}/source");
    let copy = format!("staging/doctor/{suffix}/copy");
    let presigned = format!("staging/doctor/{suffix}/presigned");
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
    let source_locator = ObjectLocator::managed(source)?;
    let copy_locator = ObjectLocator::managed(copy)?;
    storage
        .put(&source_locator, payload.clone(), "application/octet-stream")
        .await?;
    let head = storage.head(&source_locator).await?;
    let expected_size = u64::try_from(payload.len())
        .map_err(|_| FsError::new(ErrorCode::Internal, "probe payload size overflow"))?;
    if head.key != source || head.size_bytes != expected_size {
        return Err(integrity_error());
    }
    let limit = NonZeroU64::new(expected_size)
        .ok_or_else(|| FsError::new(ErrorCode::Internal, "probe payload is empty"))?;
    let read = storage.get(&source_locator, None, limit).await?;
    verify_payload(&payload, &read)?;
    storage.copy(&source_locator, &copy_locator).await?;
    let copied = storage.get(&copy_locator, None, limit).await?;
    verify_payload(&payload, &copied)?;
    let list_limit = NonZeroUsize::new(16)
        .ok_or_else(|| FsError::new(ErrorCode::Internal, "invalid probe list limit"))?;
    let listed = storage
        .list(
            &format!("staging/doctor/{}/", parent_id(source)?),
            list_limit,
        )
        .await?;
    if !listed.iter().any(|key| key == source) || !listed.iter().any(|key| key == copy) {
        return Err(FsError::new(
            ErrorCode::Backend,
            "storage listing did not return the probe objects",
        ));
    }
    storage.delete(&copy_locator).await?;
    storage.delete(&source_locator).await?;
    for deleted in [&copy_locator, &source_locator] {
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
    key.strip_prefix("staging/doctor/")
        .and_then(|value| value.split('/').next())
        .ok_or_else(|| FsError::new(ErrorCode::Internal, "invalid doctor probe key"))
}

async fn presign_round_trip(storage: &dyn StorageAdapter, key: &str) -> Result<(), FsError> {
    let payload = Bytes::from_static(b"holtfs-doctor-presign-probe-v1");
    let ttl = Duration::from_mins(5);
    let locator = ObjectLocator::managed(key)?;
    let put_url = storage.presign_put(&locator, ttl).await?;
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
    let get_url = storage.presign_get(&locator, ttl).await?;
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
        if let Ok(locator) = ObjectLocator::managed(key) {
            let _ = storage.delete(&locator).await;
        }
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

/// bound layout 门禁失败：在 `failure` 之上保留 `error.message`。
///
/// message 定位到具体 table/column，且只含宿主自己在 layout 里配置的 identifier。
/// `layout_contract_violation` 的 hint 明文让运维「跑 doctor 拿 exact table/column」，
/// 丢掉它会让遗留库适配失去唯一排障入口；`layout_privileges` 分支一直是这个做法。
fn layout_failure(name: &'static str, error: &FsError) -> DoctorCheck {
    let mut check = failure(name, "bound layout", error);
    if !error.message.is_empty() {
        check.message = format!("{}: {}", check.message, error.message);
    }
    check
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

    /// CHECK 探针必须跟随 layout 映射，而不是任何一份 fixture 的命名。这里的物理列名
    /// 与 `holtfs_schema::fixture` 全不相同，故写死 fixture 列名的实现会在此失败。
    #[test]
    fn contract_check_tokens_follow_the_layout_mapping() {
        let layout: holtfs::DbLayout = serde_json::from_str(
            r#"{
              "mode": "bound",
              "file_graph": {
                "nodes": {
                  "table": "legacy.tree_entry",
                  "columns": {
                    "id": "entry_id", "workspace_id": "tenant", "parent_id": "folder",
                    "name": "label", "kind": "entry_type", "current_revision_id": "head_rev",
                    "deleted_at": "trashed_at", "created_at": "born_at", "modified_at": "touched_at"
                  }
                },
                "revisions": {
                  "table": "legacy.tree_blob",
                  "columns": {
                    "id": "blob_id", "node_id": "entry_ref", "base_revision_id": "parent_blob",
                    "storage": "store_kind", "content_text": "inline_body",
                    "content_key": "remote_key", "content_hash": "digest",
                    "size_bytes": "byte_count", "mime_type": "media_type",
                    "status": "blob_state", "actor": "author", "created_at": "born_at"
                  }
                },
                "revision_metadata": {
                  "table": "legacy.tree_blob_audit",
                  "columns": {
                    "revision_id": "blob_ref", "integrity_status": "verify_state",
                    "content_ownership": "owned_by_us", "created_at": "born_at"
                  }
                }
              }
            }"#,
        )
        .expect("valid bound layout");
        let validated = layout
            .validate(Dialect::Postgres)
            .expect("layout must validate");
        let graph = validated.file_graph().expect("bound graph").clone();
        let tokens = contract_check_tokens(&graph);

        let (nodes_table, nodes_tokens) = &tokens[0];
        assert!(nodes_table.contains("tree_entry"), "{nodes_table}");
        assert!(
            nodes_tokens.contains(&"length(label)".to_string()),
            "{nodes_tokens:?}"
        );
        assert!(
            nodes_tokens.contains(&"entry_type".to_string()),
            "{nodes_tokens:?}"
        );

        let (_, revision_tokens) = &tokens[1];
        assert!(
            revision_tokens.contains(&"inline_body IS NOT NULL".to_string()),
            "{revision_tokens:?}"
        );
        assert!(
            revision_tokens.contains(&"byte_count".to_string()),
            "{revision_tokens:?}"
        );
        assert!(
            revision_tokens.contains(&"blob_state".to_string()),
            "{revision_tokens:?}"
        );

        let (_, metadata_tokens) = &tokens[2];
        assert!(
            metadata_tokens.contains(&"verify_state".to_string()),
            "{metadata_tokens:?}"
        );

        // 任何 fixture 专有的物理列名都不得出现在 token 里。
        let flat = format!("{tokens:?}");
        for fixture_only in [
            "basename",
            "node_kind",
            "commit_status",
            "content IS NOT NULL",
        ] {
            assert!(
                !flat.contains(fixture_only),
                "fixture naming leaked: {flat}"
            );
        }
    }

    /// current_only 的 token 同样跟随 layout 映射（0022 Phase 6）：物理列名与
    /// `holtfs_schema::fixture` 全不相同，写死 fixture 列名的实现会在此失败。
    #[test]
    fn current_only_check_tokens_follow_the_layout_mapping() {
        let layout: holtfs::DbLayout = serde_json::from_str(
            r#"{
              "mode": "bound",
              "contract_version": 2,
              "revision_chain": "current_only",
              "file_graph": {
                "nodes": {
                  "table": "legacy.entries",
                  "columns": {
                    "id": "entry_id", "workspace_id": "tenant", "parent_id": "folder",
                    "name": "label", "kind": "entry_type", "current_revision_id": "head_rev",
                    "deleted_at": "trashed_at", "created_at": "born_at", "modified_at": "touched_at",
                    "content_text": "inline_body", "content_key": "remote_key",
                    "content_hash": "digest", "size_bytes": "byte_count",
                    "mime_type": "media_type", "actor": "author",
                    "integrity_status": "verify_state", "content_ownership": "owned_by_us"
                  }
                }
              }
            }"#,
        )
        .expect("valid current_only layout");
        let validated = layout
            .validate(Dialect::Postgres)
            .expect("layout must validate");
        let graph = validated.file_graph().expect("bound graph").clone();
        let tokens = contract_check_tokens(&graph);
        assert_eq!(tokens.len(), 1, "current_only has exactly one bound table");
        let (table, tokens) = &tokens[0];
        assert!(table.contains("entries"), "{table}");
        for expected in [
            "length(label)",
            "entry_type = ANY",
            "head_rev IS NULL",
            "inline_body IS NULL",
            "digest IS NOT NULL",
            "byte_count >= 0",
            "verify_state = ANY",
            "owned_by_us = ANY",
        ] {
            assert!(tokens.contains(&expected.to_string()), "{tokens:?}");
        }
        // fixture 专有的物理列名不得出现。
        let flat = format!("{tokens:?}");
        for fixture_only in ["basename", "node_kind", "current_version_id"] {
            assert!(
                !flat.contains(fixture_only),
                "fixture naming leaked: {flat}"
            );
        }
    }
}
