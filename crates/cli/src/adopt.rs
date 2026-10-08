//! `holtfs adopt` — LLM 辅助 bound 接管的元数据出口与离线裁决入口（0021）。
//!
//! - `scan`：只读 catalog → 白名单结构化报告。永不读业务行；原始 DEFAULT/CHECK/index/ trigger/rule
//!   定义只在内部判定器消化，不进入任何输出通道（R5；探测与判定纪律见
//!   [`holtfs_schema::catalog_scan`] 的模块文档）。JSON 是唯一机器契约（版本化）， human
//!   渲染从其派生。
//! - `verify`：对**提议的** layout 做 dry-run 门禁（fingerprint 三态/catalog/privileges/ managed
//!   侧授权），附赠 manifest GRANT 草案；自身零写入（不 claim、不执行提议 SQL）。
//!
//! 两者的 `--operator-db` 都是 operator DSN（flag/env，与 runtime 配置分离；不经
//! `config::load`；`--db` 是全局 `--database-url` 的既有别名，故 operator 侧另名）。

use std::path::PathBuf;

use clap::Subcommand;
use holtfs::{
    Dialect, ErrorCode, FsError, ValidatedLayout, database_dialect, validate_schema_name,
};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{Connection as _, Row as _};

use crate::CommandResult;

/// Adoption operations (`holtfs adopt …`).
#[derive(Clone, Debug, Subcommand)]
pub enum AdoptCommand {
    /// Scan host schemas into a whitelisted, versioned catalog report (metadata only).
    Scan {
        /// Operator PostgreSQL DSN; separate from the runtime configuration.
        #[arg(long = "operator-db", env = "HOLTFS_ADOPT_DB", value_name = "DSN")]
        db: String,
        /// Host schema to scan; required and repeatable (`--db`-style global aliases force
        /// the explicit host- prefix). pg_catalog, information_schema, and the managed
        /// schema are rejected.
        #[arg(long = "host-schema", required = true, value_name = "NAME")]
        schemas: Vec<String>,
        /// HoltFS managed namespace; custom deployments must pass the actual value.
        #[arg(long, default_value = "holtfs", value_name = "NAME")]
        managed_schema: String,
    },
    /// Dry-run the bound gates against a proposed layout YAML (zero writes).
    Verify {
        /// Operator PostgreSQL DSN; every privilege probe is parameterized by --runtime-role.
        #[arg(long = "operator-db", env = "HOLTFS_ADOPT_DB", value_name = "DSN")]
        db: String,
        /// Proposed DbLayout YAML file.
        #[arg(long, value_name = "PATH")]
        layout: PathBuf,
        /// Least-privilege runtime role every privilege check targets.
        #[arg(long, value_name = "ROLE")]
        runtime_role: String,
        /// HoltFS managed namespace; custom deployments must pass the actual value.
        #[arg(long, default_value = "holtfs", value_name = "NAME")]
        managed_schema: String,
    },
}

/// Dispatch one `adopt` operation.
pub async fn run(command: &AdoptCommand) -> Result<CommandResult, FsError> {
    match command {
        AdoptCommand::Scan {
            db,
            schemas,
            managed_schema,
        } => scan(db, schemas, managed_schema).await,
        AdoptCommand::Verify {
            db,
            layout,
            runtime_role,
            managed_schema,
        } => verify(db, layout, runtime_role, managed_schema).await,
    }
}

/// 仅 PostgreSQL（0014 D2：bound 仅 PG；SQLite 无接管场景）。
fn require_postgres(db: &str) -> Result<(), FsError> {
    if database_dialect(db)? != Dialect::Postgres {
        return Err(FsError::new(
            ErrorCode::Unsupported,
            "adopt is PostgreSQL-only: bound layouts require PostgreSQL and SQLite has no \
             adoption scenario",
        )
        .with_hint("provide a PostgreSQL operator DSN via --operator-db"));
    }
    Ok(())
}

async fn connect(db: &str) -> Result<sqlx::AnyConnection, FsError> {
    sqlx::any::install_default_drivers();
    sqlx::AnyConnection::connect(db).await.map_err(|_| {
        FsError::new(ErrorCode::Backend, "failed to connect to the database").with_retryable(true)
    })
}

// ---------- adopt scan ----------

async fn scan(
    db: &str,
    schemas: &[String],
    managed_schema: &str,
) -> Result<CommandResult, FsError> {
    require_postgres(db)?;
    let request =
        holtfs_schema::catalog_scan::ScanRequest::new(schemas, managed_schema.to_string())?;
    let mut connection = connect(db).await?;
    let report = holtfs_schema::catalog_scan::scan_catalog(&mut connection, &request).await?;
    let value = serde_json::to_value(&report)
        .map_err(|_| FsError::new(ErrorCode::Internal, "failed to serialize the scan report"))?;
    let Value::Object(mut object) = value else {
        return Err(FsError::new(
            ErrorCode::Internal,
            "scan report serialization returned an invalid shape",
        ));
    };
    object.insert("command".to_string(), json!("adopt_scan"));
    Ok(CommandResult::success(
        render_scan_human(&report),
        Value::Object(object),
    ))
}

/// human 渲染：只从报告派生（标识符 + 计数 + 三态词汇），无 catalog 原文。
fn render_scan_human(report: &holtfs_schema::catalog_scan::ScanReport) -> String {
    use std::fmt::Write as _;

    let mut out = format!(
        "adopt scan (contract v{}): {} schema(s), {} table(s)",
        report.scan_contract_version,
        report.schemas.len(),
        report.tables.len()
    );
    for table in &report.tables {
        let present = table
            .signals
            .values()
            .filter(|signal| **signal == holtfs_schema::catalog_scan::Signal::Present)
            .count();
        let unknown = table
            .signals
            .values()
            .filter(|signal| **signal == holtfs_schema::catalog_scan::Signal::Unknown)
            .count();
        // write! 到 String 不会失败；格式化串不含任何 catalog 原文。
        let _ = write!(
            out,
            "\n{} (relkind {}, ~{} rows, {} column(s), {} constraint(s), {} index(es))",
            table.name,
            table.relkind,
            table.estimated_rows,
            table.columns.len(),
            table.constraints.len(),
            table.indexes.len(),
        );
        let _ = write!(
            out,
            "\n  signals: {} present, {} unknown, {} absent",
            present,
            unknown,
            table.signals.len() - present - unknown
        );
        if table.rls || table.triggers > 0 || table.rules > 0 {
            let _ = write!(
                out,
                "\n  note: rls={}, trigger(s)={}, rule(s)={} — bound rejects all three (ADR-0011)",
                table.rls, table.triggers, table.rules
            );
        }
    }
    out
}

// ---------- adopt verify（0021 §2.4） ----------

/// verify 检查结论（`pending` 不是失败：control 已 provision 但尚未 claim 是流程正常态）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyStatus {
    /// 检查通过。
    Pass,
    /// 检查失败（证明违反，或探测失败导致尚不能证明满足契约）。
    Fail,
    /// 前置正常但尚未完成（fingerprint 未 claim）——指引下一步，不计 FAIL。
    Pending,
}

/// 一条 verify 检查（doctor 风格；message 只含标识符与固定模板）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct VerifyCheck {
    /// 稳定检查编号。
    pub name: &'static str,
    /// 结论。
    pub status: VerifyStatus,
    /// 受控文本（宿主标识符 + 固定修复模板；无 catalog 原文或后端错误细节）。
    pub message: String,
}

/// verify 报告（JSON 契约；human 渲染从其派生）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct VerifyReport {
    /// 逐项检查（执行序稳定）。
    pub checks: Vec<VerifyCheck>,
    /// 按提议 layout 机械渲染的 bound manifest GRANT 草案（人审后由宿主应用）。
    pub grant_draft: Vec<String>,
}

impl VerifyReport {
    /// 有 FAIL 即未通过（PENDING 不算失败）。
    #[must_use]
    pub fn passed(&self) -> bool {
        self.checks
            .iter()
            .all(|check| check.status != VerifyStatus::Fail)
    }
}

async fn verify(
    db: &str,
    layout_path: &std::path::Path,
    runtime_role: &str,
    managed_schema: &str,
) -> Result<CommandResult, FsError> {
    require_postgres(db)?;
    // 连接前校验：layout 文件、角色与 managed schema 标识符（0021 §2.4「直接拒绝」）。
    let layout = crate::config::load_layout_file(layout_path)?.validate(Dialect::Postgres)?;
    validate_schema_name(managed_schema).map_err(|error| {
        FsError::new(error.code, error.message).with_constraint("managed_schema")
    })?;
    validate_schema_name(runtime_role)
        .map_err(|error| FsError::new(error.code, error.message).with_constraint("runtime_role"))?;

    let mut connection = connect(db).await?;
    let role_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_roles WHERE rolname=$1)")
            .bind(runtime_role)
            .fetch_one(&mut connection)
            .await
            .map_err(|_| FsError::new(ErrorCode::Backend, "failed to probe the runtime role"))?;
    if !role_exists {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("runtime role {runtime_role} does not exist in the target database"),
        )
        .with_constraint("runtime_role"));
    }

    let mut checks = vec![VerifyCheck {
        name: "layout_valid",
        status: VerifyStatus::Pass,
        message: format!(
            "layout YAML parses and validates (mode {}, contract v{})",
            if layout.is_bound() {
                "bound"
            } else {
                "managed"
            },
            layout.contract_version()
        ),
    }];
    let provisioned = check_managed_provision(&mut connection, managed_schema, &mut checks).await;
    check_fingerprint(
        &mut connection,
        &layout,
        managed_schema,
        provisioned,
        &mut checks,
    )
    .await;
    check_catalog(&mut connection, &layout, &mut checks).await;
    check_privileges(&mut connection, &layout, runtime_role, &mut checks).await;
    check_managed_privileges(
        &mut connection,
        &layout,
        managed_schema,
        runtime_role,
        provisioned,
        &mut checks,
    )
    .await;

    let report = VerifyReport {
        checks,
        grant_draft: holtfs_schema::bound::grant_statements(&layout, runtime_role)?,
    };
    let human = render_verify_human(&report);
    let value = serde_json::to_value(&report)
        .map_err(|_| FsError::new(ErrorCode::Internal, "failed to serialize the verify report"))?;
    let Value::Object(mut object) = value else {
        return Err(FsError::new(
            ErrorCode::Internal,
            "verify report serialization returned an invalid shape",
        ));
    };
    object.insert("command".to_string(), json!("adopt_verify"));
    object.insert("ok".to_string(), json!(report.passed()));
    // 与 doctor 同规：存在 FAIL → exit 5；PENDING 不算失败。
    Ok(CommandResult::new(
        human,
        Value::Object(object),
        if report.passed() { 0 } else { 5 },
    ))
}

/// managed provision 前置（0021 §2.1/§2.4）：namespace + control + 契约版本 ≥ 当前。
/// 返回 provision 是否完成（fingerprint/managed_privileges 的求值前置）。
async fn check_managed_provision(
    connection: &mut sqlx::AnyConnection,
    managed_schema: &str,
    checks: &mut Vec<VerifyCheck>,
) -> bool {
    let namespace: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname=$1)")
            .bind(managed_schema)
            .fetch_one(&mut *connection)
            .await
            .unwrap_or(false);
    let control: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
        .bind(format!("{managed_schema}.control"))
        .fetch_one(&mut *connection)
        .await
        .ok()
        .flatten();
    let version = holtfs_schema::schema_version(connection, Dialect::Postgres, managed_schema)
        .await
        .unwrap_or(0);
    let ready = namespace && control.is_some() && version >= holtfs_schema::SCHEMA_VERSION;
    checks.push(VerifyCheck {
        name: "managed_provision",
        status: if ready {
            VerifyStatus::Pass
        } else {
            VerifyStatus::Fail
        },
        message: if ready {
            format!(
                "managed coordination schema {managed_schema} is provisioned at contract \
                 v{version}"
            )
        } else {
            format!(
                "managed provision prerequisite is incomplete (schema present: {namespace}, \
                 control table present: {}, contract version: {version}); run `holtfs migrate up` \
                 with a managed-mode config first (0021 §2.1)",
                control.is_some()
            )
        },
    });
    ready
}

/// fingerprint 三态（0021 §2.4）：未 claim = PENDING（正常流程态）；mismatch = FAIL；
/// provision 未完成则不可求值（FAIL 指向前置）。
async fn check_fingerprint(
    connection: &mut sqlx::AnyConnection,
    layout: &ValidatedLayout,
    managed_schema: &str,
    provisioned: bool,
    checks: &mut Vec<VerifyCheck>,
) {
    if !layout.is_bound() {
        checks.push(VerifyCheck {
            name: "fingerprint",
            status: VerifyStatus::Pass,
            message: "managed layout does not claim a layout fingerprint (schema/0004 D4-5)"
                .to_string(),
        });
        return;
    }
    if !provisioned {
        checks.push(VerifyCheck {
            name: "fingerprint",
            status: VerifyStatus::Fail,
            message: "cannot be evaluated until managed provision completes (see \
                      managed_provision)"
                .to_string(),
        });
        return;
    }
    let row = sqlx::query(&format!(
        "SELECT value->>'sha256' AS fp FROM {managed_schema}.control WHERE key=$1"
    ))
    .bind(holtfs_schema::bound::LAYOUT_FINGERPRINT_KEY)
    .fetch_optional(&mut *connection)
    .await;
    let expected = layout.fingerprint();
    let shorten = |fp: &str| fp.chars().take(12).collect::<String>();
    let check = match row {
        Ok(None) => VerifyCheck {
            name: "fingerprint",
            status: VerifyStatus::Pending,
            message: format!(
                "layout fingerprint is not claimed yet (expected {}…); claim it with `holtfs \
                 migrate up` using this verified bound config (schema/0004 §3)",
                shorten(expected)
            ),
        },
        Ok(Some(row)) => {
            let actual: Option<String> = row.try_get("fp").unwrap_or(None);
            match actual {
                Some(actual) if actual == expected => VerifyCheck {
                    name: "fingerprint",
                    status: VerifyStatus::Pass,
                    message: "layout fingerprint matches the claimed control row".to_string(),
                },
                Some(actual) => VerifyCheck {
                    name: "fingerprint",
                    status: VerifyStatus::Fail,
                    message: format!(
                        "layout fingerprint mismatch: proposal {}… vs claimed {}…; another layout \
                         claimed this database — re-claim only if the change is intended",
                        shorten(expected),
                        shorten(&actual)
                    ),
                },
                None => VerifyCheck {
                    name: "fingerprint",
                    status: VerifyStatus::Fail,
                    message: "the fingerprint control row is malformed; conformance is not proven"
                        .to_string(),
                },
            }
        }
        Err(_) => VerifyCheck {
            name: "fingerprint",
            status: VerifyStatus::Fail,
            message: "fingerprint probe failed; conformance is not proven".to_string(),
        },
    };
    checks.push(check);
}

/// catalog 门（复用 open 门禁的同一探测；0021 §2.4 / D21-6 零写入离线入口）。
async fn check_catalog(
    connection: &mut sqlx::AnyConnection,
    layout: &ValidatedLayout,
    checks: &mut Vec<VerifyCheck>,
) {
    if !layout.is_bound() {
        return;
    }
    checks.push(gate_check(
        "catalog",
        holtfs_schema::bound::bound_catalog_status(connection, layout).await,
        "bound tables match the logical contract shape",
    ));
}

/// privilege 门（角色参数化；operator 权限不混入结论）。
async fn check_privileges(
    connection: &mut sqlx::AnyConnection,
    layout: &ValidatedLayout,
    runtime_role: &str,
    checks: &mut Vec<VerifyCheck>,
) {
    if !layout.is_bound() {
        return;
    }
    checks.push(gate_check(
        "privileges",
        holtfs_schema::bound::bound_privileges_status_for_role(connection, layout, runtime_role)
            .await,
        "runtime role holds every per-column manifest privilege and no access to unmapped columns",
    ));
}

/// 门禁结果的统一映射：`layout_contract_violation` 保留 message（只含 layout 自带标识符
/// 与固定模板）；backend/internal 不回显细节——探测失败 = 尚不能证明满足契约，不是反例。
fn gate_check(name: &'static str, outcome: Result<(), FsError>, pass_message: &str) -> VerifyCheck {
    match outcome {
        Ok(()) => VerifyCheck {
            name,
            status: VerifyStatus::Pass,
            message: pass_message.to_string(),
        },
        Err(error) if error.code == ErrorCode::LayoutContractViolation => VerifyCheck {
            name,
            status: VerifyStatus::Fail,
            message: error.message,
        },
        Err(_) => VerifyCheck {
            name,
            status: VerifyStatus::Fail,
            message: format!("{name} gate could not be evaluated; conformance is not proven"),
        },
    }
}

/// managed 侧授权（0021 §2.4）：runtime role 对 managed schema USAGE、协调表四权限、
/// schema_migrations 只读、control 只读且无写（既有最小权限模板）；bound 表所在 schema
/// 也要 USAGE。全部探测绑定 runtime-role，不看 operator。
// 检查项按执行序线性编排：schema USAGE → 协调表 → control 只读。
#[allow(clippy::too_many_lines)]
async fn check_managed_privileges(
    connection: &mut sqlx::AnyConnection,
    layout: &ValidatedLayout,
    managed_schema: &str,
    runtime_role: &str,
    provisioned: bool,
    checks: &mut Vec<VerifyCheck>,
) {
    if !provisioned {
        checks.push(VerifyCheck {
            name: "managed_privileges",
            status: VerifyStatus::Fail,
            message: "cannot be evaluated until managed provision completes (see \
                      managed_provision)"
                .to_string(),
        });
        return;
    }
    let mut gaps: Vec<String> = Vec::new();

    // schema USAGE（managed + bound 表所在 schema，layout 已校验标识符）。
    let mut schemas = vec![managed_schema.to_string()];
    if let Some(graph) = layout.file_graph() {
        let bound_schemas: &[&str] = match graph {
            holtfs::ValidatedFileGraph::Full(full) => &[
                full.nodes().schema(),
                full.revisions().schema(),
                full.revision_metadata().schema(),
            ],
            holtfs::ValidatedFileGraph::CurrentOnly(current) => &[current.nodes().schema()],
        };
        for schema in bound_schemas {
            if !schemas.iter().any(|known| known == schema) {
                schemas.push((*schema).to_string());
            }
        }
    }
    for schema in &schemas {
        match sqlx::query_scalar::<_, bool>("SELECT has_schema_privilege($1, $2, 'USAGE')")
            .bind(runtime_role)
            .bind(schema)
            .fetch_one(&mut *connection)
            .await
        {
            Ok(true) => {}
            Ok(false) => gaps.push(format!("USAGE on schema {schema}")),
            Err(_) => {
                checks.push(VerifyCheck {
                    name: "managed_privileges",
                    status: VerifyStatus::Fail,
                    message: "privilege probe failed; conformance is not proven".to_string(),
                });
                return;
            }
        }
    }

    // 协调表四权限 + schema_migrations 只读（表名来自 contract descriptor 常量）。
    // control 除外——它走下面的只读规则（写权限等于 claim 权威）。
    for table in holtfs::LOGICAL_TABLES
        .iter()
        .filter(|table| table.name != "control")
    {
        for privilege in ["SELECT", "INSERT", "UPDATE", "DELETE"] {
            if !table_privilege(
                connection,
                managed_schema,
                table.name,
                privilege,
                runtime_role,
            )
            .await
            {
                gaps.push(format!("{privilege} on {managed_schema}.{}", table.name));
            }
        }
    }
    if !table_privilege(
        connection,
        managed_schema,
        "schema_migrations",
        "SELECT",
        runtime_role,
    )
    .await
    {
        gaps.push(format!("SELECT on {managed_schema}.schema_migrations"));
    }

    // control：runtime 只需只读——写权限等于 claim 权威，必须为零（0021 §2.4）。
    if !table_privilege(
        connection,
        managed_schema,
        "control",
        "SELECT",
        runtime_role,
    )
    .await
    {
        gaps.push(format!("SELECT on {managed_schema}.control"));
    }
    for privilege in ["INSERT", "UPDATE", "DELETE", "TRUNCATE"] {
        if table_privilege(
            connection,
            managed_schema,
            "control",
            privilege,
            runtime_role,
        )
        .await
        {
            gaps.push(format!(
                "{privilege} on {managed_schema}.control must be revoked (control is read-only \
                 for the runtime role)"
            ));
        }
    }

    checks.push(if gaps.is_empty() {
        VerifyCheck {
            name: "managed_privileges",
            status: VerifyStatus::Pass,
            message: "runtime role holds USAGE and coordination-table DML on the managed schema, \
                      and control is read-only"
                .to_string(),
        }
    } else {
        VerifyCheck {
            name: "managed_privileges",
            status: VerifyStatus::Fail,
            message: format!(
                "managed-side grants are incomplete: {}; apply the least-privilege template \
                 (GRANT USAGE ON SCHEMA, GRANT SELECT/INSERT/UPDATE/DELETE on the coordination \
                 tables, GRANT SELECT on control) after human review",
                gaps.join(", ")
            ),
        }
    });
}

/// has_table_privilege 的角色参数化封装（qualified 名由已校验标识符构造并绑定）。
async fn table_privilege(
    connection: &mut sqlx::AnyConnection,
    schema: &str,
    table: &str,
    privilege: &str,
    role: &str,
) -> bool {
    sqlx::query_scalar("SELECT has_table_privilege($1, $2::regclass, $3)")
        .bind(role)
        .bind(format!("{schema}.{table}"))
        .bind(privilege)
        .fetch_one(connection)
        .await
        .unwrap_or(false)
}

/// human 渲染：从报告派生（检查编号 + 模板文本 + GRANT 草案）。
fn render_verify_human(report: &VerifyReport) -> String {
    use std::fmt::Write as _;

    let mut out = report
        .checks
        .iter()
        .map(|check| {
            format!(
                "[{}] {}: {}",
                match check.status {
                    VerifyStatus::Pass => "PASS",
                    VerifyStatus::Fail => "FAIL",
                    VerifyStatus::Pending => "PENDING",
                },
                check.name,
                check.message
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    if !report.grant_draft.is_empty() {
        out.push_str("\n\nbound manifest GRANT draft (review, then apply as the table owner):");
        for statement in &report.grant_draft {
            let _ = write!(out, "\n  {statement};");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;

    const SKILL: &str = include_str!("../../../skills/holtfs-adoption/SKILL.md");
    const REFERENCE: &str = include_str!("../../../skills/holtfs-adoption/reference.md");

    fn adopt_subcommand(name: &str) -> clap::Command {
        crate::Cli::command()
            .find_subcommand("adopt")
            .and_then(|adopt| adopt.find_subcommand(name))
            .unwrap_or_else(|| panic!("adopt {name} is not registered"))
            .clone()
    }

    fn defined_flags(name: &str) -> Vec<String> {
        adopt_subcommand(name)
            .get_arguments()
            .filter_map(|arg| arg.get_long().map(|long| format!("--{long}")))
            .collect()
    }

    /// AGENTS.md「Skill 同步」：adopt 命令面（子命令/flag 拼写）与
    /// `skills/holtfs-adoption/` 互相钉死——任一侧漂移即红。
    #[test]
    fn skill_documents_the_adopt_command_surface() {
        for subcommand in ["scan", "verify"] {
            let usage = format!("adopt {subcommand}");
            assert!(SKILL.contains(&usage), "SKILL.md is missing `{usage}`");
            for flag in defined_flags(subcommand) {
                if flag == "--help" {
                    continue;
                }
                assert!(
                    SKILL.contains(&flag) || REFERENCE.contains(&flag),
                    "skills/holtfs-adoption does not document `{flag}`"
                );
            }
        }
        // 反向：流程图引用的每个 flag 必须是真实定义（防文档写了不存在的 flag）。
        for flag in [
            "--operator-db",
            "--host-schema",
            "--managed-schema",
            "--runtime-role",
            "--layout",
        ] {
            let real = ["scan", "verify"]
                .iter()
                .any(|name| defined_flags(name).iter().any(|defined| defined == flag));
            assert!(real, "{flag} is not a real adopt flag");
            assert!(
                SKILL.contains(flag),
                "SKILL.md must reference {flag} in the flow"
            );
        }
        // scan 输出契约版本与 reference 同步。
        assert!(
            REFERENCE.contains(&format!(
                "currently `{}`",
                holtfs_schema::catalog_scan::SCAN_CONTRACT_VERSION
            )),
            "reference.md scan_contract_version drifted from the code"
        );
        // 契约关键措辞：PENDING 语义与「探测失败≠违反」。
        assert!(REFERENCE.contains("PENDING is not a failure"));
        assert!(REFERENCE.contains("conformance is not proven"));
    }
}
