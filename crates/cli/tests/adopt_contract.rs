//! Real PostgreSQL 17 acceptance contract for `holtfs adopt scan` / `adopt verify`（0021 §3）。
//!
//! 无 Docker 的用例（SQLite 拒绝、越界 schema、非法标识符）在连接前失败，不标记
//! `#[ignore]`；真实 PG 用例走 testcontainers（`make test-contract`）。

use anyhow::{Context as _, Result, ensure};
use clap::Parser as _;
use holtfs_cli::{Cli, CommandResult, execute};
use serde_json::Value;
use sqlx::{Connection as _, Executor as _};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ImageExt as _, runners::AsyncRunner as _},
};
use uuid::Uuid;

const LIMITED_PASSWORD: &str = "holtfs-adopt-limited";

fn rendered(result: &CommandResult, json: bool) -> String {
    String::from_utf8_lossy(&result.render(json)).into_owned()
}

fn rendered_json(result: &CommandResult) -> Result<Value> {
    serde_json::from_str(&rendered(result, true)).context("parse command JSON output")
}

/// 报告 JSON 中一条检查项。
fn check<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|c| c["name"] == name))
        .unwrap_or(&Value::Null)
}

fn check_status<'a>(report: &'a Value, name: &str) -> &'a str {
    check(report, name)["status"].as_str().unwrap_or("missing")
}

fn check_message<'a>(report: &'a Value, name: &str) -> &'a str {
    check(report, name)["message"].as_str().unwrap_or("")
}

// ---------- CLI 入口（与 operator 的真实调用同路径） ----------

fn scan_cli(db: &str, schemas: &[&str], managed_schema: &str) -> Cli {
    let mut args = vec![
        "holtfs".to_string(),
        "adopt".to_string(),
        "scan".to_string(),
        "--operator-db".to_string(),
        db.to_string(),
        "--managed-schema".to_string(),
        managed_schema.to_string(),
    ];
    for schema in schemas {
        args.push("--host-schema".to_string());
        args.push((*schema).to_string());
    }
    args.push("--json".to_string());
    Cli::try_parse_from(&args).expect("parse adopt scan")
}

fn verify_cli(db: &str, layout_path: &std::path::Path, role: &str, managed_schema: &str) -> Cli {
    Cli::try_parse_from([
        "holtfs",
        "adopt",
        "verify",
        "--operator-db",
        db,
        "--layout",
        layout_path.to_str().expect("layout path is UTF-8"),
        "--runtime-role",
        role,
        "--managed-schema",
        managed_schema,
        "--json",
    ])
    .expect("parse adopt verify")
}

fn layout_file(layout: &holtfs::DbLayout) -> Result<tempfile::NamedTempFile> {
    use std::io::Write as _;

    let mut file = tempfile::NamedTempFile::new().context("layout temp file")?;
    // JSON 是 YAML 1.2 子集：config 的 YAML loader 原样接受，布局字段与 DbLayout serde
    // 形状一致（bound.rs 的 layout 测试同形）。
    file.write_all(serde_json::to_string(layout)?.as_bytes())?;
    file.flush()?;
    Ok(file)
}

async fn postgres_container() -> Result<(
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
    String,
)> {
    let container = Postgres::default()
        .with_tag("17.6-alpine")
        .start()
        .await
        .context("start PostgreSQL container")?;
    let host_port = container
        .get_host_port_ipv4(5432)
        .await
        .context("host port for adopt PostgreSQL")?;
    Ok((
        container,
        format!("postgres://postgres:postgres@127.0.0.1:{host_port}/postgres"),
    ))
}

// ---------- scan：越界与 SQLite 拒绝（连接前；无 Docker） ----------

#[tokio::test]
async fn adopt_scan_rejects_sqlite_and_out_of_scope_before_connecting() -> Result<()> {
    // SQLite DSN → 结构化 unsupported（bound 仅 PG；0021 §2.2）。
    let cli = Cli::try_parse_from([
        "holtfs",
        "adopt",
        "scan",
        "--operator-db",
        "sqlite::memory:",
        "--host-schema",
        "legacy",
    ])
    .context("parse sqlite scan")?;
    let error = execute(&cli)
        .await
        .expect_err("SQLite scan must be rejected");
    assert_eq!(error.code, holtfs::ErrorCode::Unsupported);

    // pg_catalog / information_schema / managed schema → invalid_input（连接前）。
    let unreachable_pg = "postgres://127.0.0.1:1/unused";
    for schema in ["pg_catalog", "information_schema", "holtfs"] {
        let error = execute(&scan_cli(unreachable_pg, &[schema], "holtfs"))
            .await
            .expect_err("out-of-scope schema must be rejected");
        assert_eq!(error.code, holtfs::ErrorCode::InvalidInput, "{schema}");
        assert_eq!(error.constraint.as_deref(), Some("schema"), "{schema}");
    }
    // 自定义 managed schema 同样拒绝误扫。
    let error = execute(&scan_cli(unreachable_pg, &["legacy"], "legacy"))
        .await
        .expect_err("custom managed schema must be rejected");
    assert_eq!(error.code, holtfs::ErrorCode::InvalidInput);

    // 缺 --schema → clap 拒绝。
    ensure!(
        Cli::try_parse_from(["holtfs", "adopt", "scan", "--operator-db", "postgres://x/y"])
            .is_err(),
        "--schema is required"
    );
    Ok(())
}

#[tokio::test]
async fn adopt_verify_rejects_invalid_identifiers_before_connecting() -> Result<()> {
    let layout = layout_file(&holtfs_schema::fixture::emit_file_graph_fixture("host_x")?.layout)?;
    // 缺 --runtime-role → clap 拒绝。
    ensure!(
        Cli::try_parse_from([
            "holtfs",
            "adopt",
            "verify",
            "--operator-db",
            "postgres://x/y",
            "--layout",
            layout.path().to_str().context("layout path")?,
        ])
        .is_err(),
        "--runtime-role is required"
    );
    // 非法角色标识符 → invalid_input（constraint 指向 runtime_role；连接前）。
    let error = execute(&verify_cli(
        "postgres://127.0.0.1:1/unused",
        layout.path(),
        "bad;role",
        "holtfs",
    ))
    .await
    .expect_err("invalid runtime role must be rejected");
    assert_eq!(error.code, holtfs::ErrorCode::InvalidInput);
    assert_eq!(error.constraint.as_deref(), Some("runtime_role"));
    // SQLite → unsupported。
    let error = execute(&verify_cli(
        "sqlite::memory:",
        layout.path(),
        "runtime_role",
        "holtfs",
    ))
    .await
    .expect_err("SQLite verify must be rejected");
    assert_eq!(error.code, holtfs::ErrorCode::Unsupported);
    Ok(())
}

// ---------- scan：golden 形状（真实 PG） ----------

#[tokio::test]
#[ignore = "requires Docker; run `make test-contract`"]
// golden 断言按字段线性列出（同 doctor_contract 的论证）。
#[allow(clippy::too_many_lines)]
async fn adopt_scan_reports_the_whitelisted_golden_shape() -> Result<()> {
    let (_container, database_url) = postgres_container().await?;
    sqlx::any::install_default_drivers();
    let mut connection = sqlx::AnyConnection::connect(&database_url)
        .await
        .context("connect scan PostgreSQL")?;
    let host_schema = format!("host_scan_{}", Uuid::new_v4().simple());
    let fixture = holtfs_schema::fixture::emit_file_graph_fixture(&host_schema)?;
    for statement in &fixture.ddl {
        connection.execute(statement.as_str()).await?;
    }

    let result = execute(&scan_cli(&database_url, &[&host_schema], "holtfs")).await?;
    ensure!(result.exit_code() == 0, "scan failed: {result:?}");
    let report = rendered_json(&result)?;
    ensure!(report["command"] == "adopt_scan", "{report}");
    ensure!(report["scan_contract_version"] == 1, "{report}");
    ensure!(
        report["schemas"] == serde_json::json!([host_schema]),
        "{report}"
    );

    let tables = report["tables"].as_array().context("tables array")?;
    ensure!(tables.len() == 3, "fixture emits three tables: {report}");
    let table = |name: &str| {
        tables
            .iter()
            .find(|table| table["name"] == format!("{host_schema}.{name}"))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let files = table("workspace_files");
    ensure!(files["relkind"] == "r", "{files}");
    // 信号：自引用 parent、kind 值域、sibling 唯一、版本链（files → revisions）。
    for (signal, expected) in [
        ("has_name_like", "present"),
        ("has_parent_link", "present"),
        ("has_kind_like", "present"),
        ("has_soft_delete", "present"),
        ("has_workspace_scope", "present"),
        ("sibling_unique_like", "present"),
        ("version_chain_like", "present"),
    ] {
        ensure!(
            files["signals"][signal] == expected,
            "workspace_files.{signal}: {files}"
        );
    }
    // revisions 只有指向 files 的 FK（无 hash+size 形状目标）→ 版本链 absent（可证）。
    let revisions = table("workspace_revisions");
    ensure!(
        revisions["signals"]["version_chain_like"] == "absent",
        "{revisions}"
    );
    // 规则判定：kind/storage/status/integrity/ownership 值域全 conforms。
    let verdicts: Vec<String> = tables
        .iter()
        .flat_map(|table| {
            table["constraints"]
                .as_array()
                .map_or_else(Vec::new, |constraints| {
                    constraints
                        .iter()
                        .flat_map(|constraint| {
                            constraint["checks"]
                                .as_array()
                                .map_or_else(Vec::new, |checks| {
                                    checks
                                        .iter()
                                        .map(|check| {
                                            format!(
                                                "{}:{}",
                                                check["rule"].as_str().unwrap_or(""),
                                                check["result"].as_str().unwrap_or("")
                                            )
                                        })
                                        .collect()
                                })
                        })
                        .collect()
                })
        })
        .collect();
    for expected in [
        "kind_values:conforms",
        "storage_values:conforms",
        "status_values:conforms",
        "integrity_status_values:conforms",
        "content_ownership_values:conforms",
        "name_rules:conforms",
        "storage_content_xor:conforms",
    ] {
        ensure!(
            verdicts.iter().any(|verdict| verdict == expected),
            "missing verdict {expected}: {verdicts:?}"
        );
    }
    // 列事实：rename 映射与类型族、默认值存在性（不输出默认值本身）。
    let basename = files["columns"]
        .as_array()
        .and_then(|columns| columns.iter().find(|c| c["name"] == "basename"))
        .cloned()
        .unwrap_or(Value::Null);
    ensure!(basename["type_family"] == "text", "{basename}");
    ensure!(basename["nullable"] == false, "{basename}");
    let tenant = files["columns"]
        .as_array()
        .and_then(|columns| columns.iter().find(|c| c["name"] == "tenant_slug"))
        .cloned()
        .unwrap_or(Value::Null);
    ensure!(tenant["has_default"] == true, "{tenant}");
    // FK 引用关系以标识符表达（files.current_revision_id → revisions.id）。
    let fk = files["constraints"]
        .as_array()
        .and_then(|constraints| {
            constraints.iter().find(|c| {
                c["kind"] == "foreign_key"
                    && c["columns"] == serde_json::json!(["current_revision_id"])
            })
        })
        .cloned()
        .unwrap_or(Value::Null);
    ensure!(
        fk["references"]["table"] == format!("{host_schema}.workspace_revisions"),
        "{fk}"
    );
    ensure!(
        fk["references"]["columns"] == serde_json::json!(["id"]),
        "{fk}"
    );

    // human 渲染从报告派生：表名与信号计数在，定义原文不在。
    let human = rendered(&result, false);
    ensure!(human.contains("workspace_files"), "{human}");
    ensure!(human.contains("signals:"), "{human}");
    Ok(())
}

// ---------- scan：canary（R5：定义/字面量/行内容零泄漏） ----------

#[tokio::test]
#[ignore = "requires Docker; run `make test-contract`"]
// canary 通道逐类埋设 + 逐通道断言，线性可读优先。
#[allow(clippy::too_many_lines)]
async fn adopt_scan_never_leaks_definitions_literals_or_rows() -> Result<()> {
    const ROW_CANARY: &str = "row-canary-7f3a9b1c";
    const DEFAULT_CANARY: &str = "default-canary-2e8d4f6a";
    const CHECK_CANARY: &str = "check-canary-9c1b5d3e";
    const INDEX_CANARY: &str = "index-canary-4a6f8b2d";
    const TRIGGER_CANARY: &str = "trigger-canary-1d5e9a3f";
    const RULE_CANARY: &str = "rule-canary-6b2c8e4a";
    const ZERO_ROW_CANARY: &str = "zero-row-canary-3f7a1d9b";

    let (_container, database_url) = postgres_container().await?;
    sqlx::any::install_default_drivers();
    let mut connection = sqlx::AnyConnection::connect(&database_url)
        .await
        .context("connect canary PostgreSQL")?;
    let schema = format!("host_canary_{}", Uuid::new_v4().simple());
    // 一张带全部 canary 通道的表 + 一张零行表（行不存在时定义中的秘密也不得导出）。
    for statement in [
        format!("CREATE SCHEMA {schema}"),
        format!(
            "CREATE TABLE {schema}.seeded (
                id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
                note text DEFAULT '{DEFAULT_CANARY}',
                body text CHECK (body <> '{CHECK_CANARY}')
            )"
        ),
        format!("INSERT INTO {schema}.seeded (note, body) VALUES ('{ROW_CANARY}', 'x')"),
        format!(
            "CREATE INDEX seeded_expr_idx ON {schema}.seeded ((note || '{INDEX_CANARY}')) WHERE \
             body <> '{INDEX_CANARY}'"
        ),
        format!(
            "CREATE FUNCTION {schema}.mark() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN \
             NEW; END $$"
        ),
        format!(
            "CREATE TRIGGER seeded_mark BEFORE INSERT ON {schema}.seeded FOR EACH ROW EXECUTE \
             FUNCTION {schema}.mark('{TRIGGER_CANARY}')"
        ),
        format!(
            "CREATE RULE seeded_rule AS ON UPDATE TO {schema}.seeded WHERE old.body = \
             '{RULE_CANARY}' DO INSTEAD NOTHING"
        ),
        format!(
            "CREATE TABLE {schema}.empty (
                id uuid PRIMARY KEY,
                secret text DEFAULT '{ZERO_ROW_CANARY}' CHECK (secret <> '{ZERO_ROW_CANARY}')
            )"
        ),
    ] {
        connection.execute(statement.as_str()).await?;
    }

    let result = execute(&scan_cli(&database_url, &[&schema], "holtfs")).await?;
    ensure!(result.exit_code() == 0, "scan failed: {result:?}");
    let json = rendered(&result, true);
    let human = rendered(&result, false);
    for canary in [
        ROW_CANARY,
        DEFAULT_CANARY,
        CHECK_CANARY,
        INDEX_CANARY,
        TRIGGER_CANARY,
        RULE_CANARY,
        ZERO_ROW_CANARY,
    ] {
        ensure!(
            !json.contains(canary),
            "canary {canary} leaked into JSON: {json}"
        );
        ensure!(
            !human.contains(canary),
            "canary {canary} leaked into human output: {human}"
        );
    }
    // 结构事实仍在（白名单不为保密付出正确性代价）。
    let report = rendered_json(&result)?;
    let tables = report["tables"].as_array().context("tables array")?;
    ensure!(tables.len() == 2, "{report}");
    let seeded = tables
        .iter()
        .find(|table| table["name"] == format!("{schema}.seeded"))
        .cloned()
        .unwrap_or(Value::Null);
    ensure!(seeded["triggers"] == 1, "trigger count is a fact: {seeded}");
    ensure!(seeded["rules"] == 1, "rule count is a fact: {seeded}");
    let note = seeded["columns"]
        .as_array()
        .and_then(|columns| columns.iter().find(|c| c["name"] == "note"))
        .cloned()
        .unwrap_or(Value::Null);
    ensure!(
        note["has_default"] == true,
        "default existence is a fact: {note}"
    );
    let expr_index = seeded["indexes"]
        .as_array()
        .and_then(|indexes| indexes.iter().find(|i| i["has_expressions"] == true))
        .cloned()
        .unwrap_or(Value::Null);
    ensure!(
        expr_index["has_predicate"] == true,
        "index shape facts remain: {expr_index}"
    );
    // 表达式项不进 key_columns（不得解读为完整键）。
    ensure!(
        expr_index["key_columns"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "expression items must not appear as key columns: {expr_index}"
    );
    // 零行表：表在、定义秘密同样不出（reltuples 未分析时为 -1，只钉「估计值非正」）。
    let empty = tables
        .iter()
        .find(|table| table["name"] == format!("{schema}.empty"))
        .cloned()
        .unwrap_or(Value::Null);
    ensure!(
        empty["estimated_rows"]
            .as_i64()
            .is_some_and(|rows| rows <= 0),
        "{empty}"
    );
    Ok(())
}

// ---------- scan：三态判定（真实 PG 的 pg_get_constraintdef 渲染） ----------

#[tokio::test]
#[ignore = "requires Docker; run `make test-contract`"]
async fn adopt_scan_verdicts_and_signals_are_three_state() -> Result<()> {
    let (_container, database_url) = postgres_container().await?;
    sqlx::any::install_default_drivers();
    let mut connection = sqlx::AnyConnection::connect(&database_url)
        .await
        .context("connect three-state PostgreSQL")?;
    let schema = format!("host_states_{}", Uuid::new_v4().simple());
    for statement in [
        format!("CREATE SCHEMA {schema}"),
        // conforms：PG 规范化渲染为 `= ANY (ARRAY[...])` 的 canonical 值域。
        format!(
            "CREATE TABLE {schema}.t_conforms (
                id uuid PRIMARY KEY,
                kind text NOT NULL CHECK (kind IN ('file','directory'))
            )"
        ),
        // violates：与已知值域相交但不相等（可证偏离）。
        format!(
            "CREATE TABLE {schema}.t_violates (
                id uuid PRIMARY KEY,
                kind text NOT NULL CHECK (kind IN ('file','directory','folder'))
            )"
        ),
        // unknown：表达式项（非字面量集合）——判定器不得猜。
        format!(
            "CREATE TABLE {schema}.t_unknown (
                id uuid PRIMARY KEY,
                kind text NOT NULL CHECK (kind = ANY (ARRAY[lower(kind)]))
            )"
        ),
    ] {
        connection.execute(statement.as_str()).await?;
    }

    let result = execute(&scan_cli(&database_url, &[&schema], "holtfs")).await?;
    ensure!(result.exit_code() == 0, "scan failed: {result:?}");
    let report = rendered_json(&result)?;
    let tables = report["tables"].as_array().context("tables array")?;
    let verdict_of = |table: &str, rule: &str| -> String {
        tables
            .iter()
            .find(|t| t["name"] == format!("{schema}.{table}"))
            .and_then(|t| t["constraints"].as_array())
            .and_then(|constraints| {
                constraints.iter().find_map(|c| {
                    c["checks"].as_array().and_then(|checks| {
                        checks
                            .iter()
                            .find(|check| check["rule"] == rule)
                            .map(|check| check["result"].as_str().unwrap_or("").to_string())
                    })
                })
            })
            .unwrap_or_else(|| "missing".to_string())
    };
    ensure!(verdict_of("t_conforms", "kind_values") == "conforms");
    ensure!(verdict_of("t_violates", "kind_values") == "violates");
    ensure!(verdict_of("t_unknown", "enum_domain") == "unknown");
    // 信号三态：conforms → present；unknown 不得读作 absent。
    let signal_of = |table: &str| -> String {
        tables
            .iter()
            .find(|t| t["name"] == format!("{schema}.{table}"))
            .map_or_else(
                || "missing".to_string(),
                |t| {
                    t["signals"]["has_kind_like"]
                        .as_str()
                        .unwrap_or("missing")
                        .to_string()
                },
            )
    };
    ensure!(signal_of("t_conforms") == "present");
    ensure!(signal_of("t_violates") == "absent");
    ensure!(signal_of("t_unknown") == "unknown");
    Ok(())
}

// ---------- verify：门禁三态与角色参数化（真实 PG，layout_gates 模式） ----------

struct VerifyCase {
    managed_schema: String,
    host_schema: String,
    role: String,
    fixture: holtfs_schema::fixture::BoundFixture,
}

/// provision 前置（0021 §2.1 顺序）：managed migrate + 宿主 fixture DDL + runtime 角色；
/// 不 claim、不授权（调用方按需补授权/claim）。
async fn provision_verify_case(
    connection: &mut sqlx::AnyConnection,
    current_only: bool,
) -> Result<VerifyCase> {
    let managed_schema = format!("holtfs_verify_{}", Uuid::new_v4().simple());
    let host_schema = format!("host_verify_{}", Uuid::new_v4().simple());
    let role = format!("holtfs_verify_{}", Uuid::new_v4().simple());
    holtfs_schema::migrate(connection, holtfs::Dialect::Postgres, &managed_schema)
        .await
        .context("migrate verify managed schema")?;
    let fixture = if current_only {
        holtfs_schema::fixture::emit_current_only_fixture(&host_schema)?
    } else {
        holtfs_schema::fixture::emit_file_graph_fixture(&host_schema)?
    };
    for statement in &fixture.ddl {
        connection.execute(statement.as_str()).await?;
    }
    connection
        .execute(format!("CREATE ROLE {role} LOGIN PASSWORD '{LIMITED_PASSWORD}'").as_str())
        .await?;
    Ok(VerifyCase {
        managed_schema,
        host_schema,
        role,
        fixture,
    })
}

/// 既有最小权限模板（0021 §2.1）：managed USAGE + 协调表授权 + control 只读收紧 +
/// bound schema USAGE + manifest 列授权。
async fn apply_grant_template(
    connection: &mut sqlx::AnyConnection,
    case: &VerifyCase,
) -> Result<()> {
    for statement in [
        format!(
            "GRANT USAGE ON SCHEMA {} TO {}",
            case.managed_schema, case.role
        ),
        format!(
            "GRANT ALL ON ALL TABLES IN SCHEMA {} TO {}",
            case.managed_schema, case.role
        ),
        format!(
            "REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON {}.control FROM {}",
            case.managed_schema, case.role
        ),
        format!(
            "GRANT USAGE ON SCHEMA {} TO {}",
            case.host_schema, case.role
        ),
    ] {
        connection.execute(statement.as_str()).await?;
    }
    for statement in case.fixture.grant_sql(&case.role) {
        connection.execute(statement.as_str()).await?;
    }
    Ok(())
}

async fn claim(connection: &mut sqlx::AnyConnection, case: &VerifyCase) -> Result<()> {
    let validated = case.fixture.layout.validate(holtfs::Dialect::Postgres)?;
    holtfs_schema::bound::claim_layout_fingerprint(
        connection,
        holtfs::Dialect::Postgres,
        &case.managed_schema,
        &validated,
    )
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker; run `make test-contract`"]
// 基线 → provision → 授权 → claim → mismatch → superuser → current_only/managed 变体的
// 顺序验收（同 layout_gates 的论证；operator 全程是 superuser postgres，证明角色参数化）。
#[allow(clippy::too_many_lines)]
async fn adopt_verify_reports_gate_states() -> Result<()> {
    let (_container, database_url) = postgres_container().await?;
    sqlx::any::install_default_drivers();
    let mut connection = sqlx::AnyConnection::connect(&database_url)
        .await
        .context("connect verify PostgreSQL")?;

    // ---- Case 1：只有 legacy baseline（无 managed schema、无宿主表、无授权）→ 全 FAIL ----
    let role = format!("holtfs_verify_{}", Uuid::new_v4().simple());
    connection
        .execute(format!("CREATE ROLE {role} LOGIN PASSWORD '{LIMITED_PASSWORD}'").as_str())
        .await?;
    let fixture = holtfs_schema::fixture::emit_file_graph_fixture(&format!(
        "host_verify_{}",
        Uuid::new_v4().simple()
    ))?;
    let managed_schema = format!("holtfs_verify_{}", Uuid::new_v4().simple());
    let layout = layout_file(&fixture.layout)?;
    let result = execute(&verify_cli(
        &database_url,
        layout.path(),
        &role,
        &managed_schema,
    ))
    .await?;
    ensure!(result.exit_code() == 5, "baseline must fail: {result:?}");
    let report = rendered_json(&result)?;
    ensure!(report["command"] == "adopt_verify", "{report}");
    ensure!(report["ok"] == false, "{report}");
    ensure!(check_status(&report, "layout_valid") == "pass", "{report}");
    ensure!(
        check_status(&report, "managed_provision") == "fail",
        "{report}"
    );
    ensure!(
        check_message(&report, "managed_provision").contains("provision prerequisite"),
        "{report}"
    );
    // 缺 schema/control ≠ 正常未 claim：fingerprint 不可求值而非 PENDING。
    ensure!(check_status(&report, "fingerprint") == "fail", "{report}");
    ensure!(check_status(&report, "catalog") == "fail", "{report}");
    // 缺表时既有门禁的 regclass 探测先失败（PG 提前求值 cast）——verify 不回显后端
    // 原文，FAIL + 「尚不能证明满足契约」即§2.4 的措辞。
    ensure!(
        check_message(&report, "catalog").contains("conformance is not proven"),
        "{report}"
    );
    ensure!(check_status(&report, "privileges") == "fail", "{report}");
    ensure!(
        check_status(&report, "managed_privileges") == "fail",
        "{report}"
    );

    // ---- Case 2：provision 完成、未授权未 claim → fingerprint PENDING、权限两项 FAIL ----
    let case = provision_verify_case(&mut connection, false).await?;
    let layout = layout_file(&case.fixture.layout)?;
    let result = execute(&verify_cli(
        &database_url,
        layout.path(),
        &case.role,
        &case.managed_schema,
    ))
    .await?;
    ensure!(
        result.exit_code() == 5,
        "ungranted case must fail: {result:?}"
    );
    let report = rendered_json(&result)?;
    ensure!(
        check_status(&report, "managed_provision") == "pass",
        "{report}"
    );
    // 空 control 表 = PENDING（流程正常态），指引 migrate up claim，不算 FAIL。
    ensure!(
        check_status(&report, "fingerprint") == "pending",
        "{report}"
    );
    ensure!(
        check_message(&report, "fingerprint").contains("not claimed"),
        "{report}"
    );
    ensure!(check_status(&report, "catalog") == "pass", "{report}");
    ensure!(check_status(&report, "privileges") == "fail", "{report}");
    ensure!(
        check_message(&report, "privileges").contains("lacks"),
        "privileges must name the manifest gap: {report}"
    );
    ensure!(
        check_status(&report, "managed_privileges") == "fail",
        "{report}"
    );
    ensure!(
        check_message(&report, "managed_privileges").contains("USAGE on schema"),
        "{report}"
    );
    // 附赠产物：GRANT 草案与 fixture 渲染器逐字节一致（同源 descriptor manifest）。
    let draft: Vec<String> = serde_json::from_value(report["grant_draft"].clone())?;
    ensure!(
        draft == case.fixture.grant_sql(&case.role),
        "grant draft must equal the fixture renderer: {draft:?}"
    );
    // verify 零写入：control 仍无 fingerprint 行。
    let control_rows: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM {}.control",
        case.managed_schema
    ))
    .fetch_one(&mut connection)
    .await?;
    ensure!(control_rows == 0, "verify must not claim or write");

    // ---- Case 3：补授权（operator 是 superuser，runtime role 干净）→ 仅 fingerprint
    // PENDING，exit 0——证明结论按 --runtime-role 而非 operator 权限 ----
    apply_grant_template(&mut connection, &case).await?;
    let result = execute(&verify_cli(
        &database_url,
        layout.path(),
        &case.role,
        &case.managed_schema,
    ))
    .await?;
    ensure!(
        result.exit_code() == 0,
        "granted case must pass with fingerprint pending: {}",
        rendered(&result, false)
    );
    let report = rendered_json(&result)?;
    for name in [
        "layout_valid",
        "managed_provision",
        "catalog",
        "privileges",
        "managed_privileges",
    ] {
        ensure!(check_status(&report, name) == "pass", "{name}: {report}");
    }
    ensure!(
        check_status(&report, "fingerprint") == "pending",
        "{report}"
    );

    // ---- Case 4：claim 后全 PASS ----
    claim(&mut connection, &case).await?;
    let result = execute(&verify_cli(
        &database_url,
        layout.path(),
        &case.role,
        &case.managed_schema,
    ))
    .await?;
    ensure!(
        result.exit_code() == 0,
        "claimed case must pass: {result:?}"
    );
    let report = rendered_json(&result)?;
    ensure!(check_status(&report, "fingerprint") == "pass", "{report}");
    ensure!(report["ok"] == true, "{report}");

    // ---- Case 5：另一份 layout claim 同一库 → fingerprint mismatch FAIL ----
    let other = provision_verify_case(&mut connection, false).await?;
    // 复用同一 managed schema 的 claim 目标：用不同 layout 覆盖 case 的 claim。
    let other_layout = other.fixture.layout.validate(holtfs::Dialect::Postgres)?;
    holtfs_schema::bound::claim_layout_fingerprint(
        &mut connection,
        holtfs::Dialect::Postgres,
        &case.managed_schema,
        &other_layout,
    )
    .await?;
    let result = execute(&verify_cli(
        &database_url,
        layout.path(),
        &case.role,
        &case.managed_schema,
    ))
    .await?;
    ensure!(result.exit_code() == 5, "mismatch must fail: {result:?}");
    let report = rendered_json(&result)?;
    ensure!(check_status(&report, "fingerprint") == "fail", "{report}");
    ensure!(
        check_message(&report, "fingerprint").contains("mismatch"),
        "{report}"
    );

    // ---- Case 6：runtime role 是 superuser → privileges FAIL（operator 权限不救命） ----
    let case = provision_verify_case(&mut connection, false).await?;
    connection
        .execute(format!("ALTER ROLE {} SUPERUSER", case.role).as_str())
        .await?;
    apply_grant_template(&mut connection, &case).await?;
    let layout = layout_file(&case.fixture.layout)?;
    let result = execute(&verify_cli(
        &database_url,
        layout.path(),
        &case.role,
        &case.managed_schema,
    ))
    .await?;
    ensure!(result.exit_code() == 5, "superuser runtime role must fail");
    let report = rendered_json(&result)?;
    ensure!(check_status(&report, "privileges") == "fail", "{report}");
    ensure!(
        check_message(&report, "privileges").contains("superuser"),
        "{report}"
    );

    // ---- Case 7：current_only 完整 profile 合规 → 零追加 bound DDL 即 catalog PASS，
    // GRANT 草案收窄到单表（R8 机制） ----
    let case = provision_verify_case(&mut connection, true).await?;
    apply_grant_template(&mut connection, &case).await?;
    let layout = layout_file(&case.fixture.layout)?;
    let result = execute(&verify_cli(
        &database_url,
        layout.path(),
        &case.role,
        &case.managed_schema,
    ))
    .await?;
    ensure!(
        result.exit_code() == 0,
        "conformant current_only table must verify: {}",
        rendered(&result, false)
    );
    let report = rendered_json(&result)?;
    ensure!(check_status(&report, "catalog") == "pass", "{report}");
    let draft: Vec<String> = serde_json::from_value(report["grant_draft"].clone())?;
    ensure!(
        draft == case.fixture.grant_sql(&case.role),
        "current_only draft must equal the narrowed fixture renderer: {draft:?}"
    );
    let joined = draft.join("\n");
    ensure!(
        joined.contains("workspace_files") && !joined.contains("workspace_revisions"),
        "current_only draft must be narrowed to the nodes table: {joined}"
    );

    // ---- Case 8：managed 提议 → fingerprint/catalog/privileges 不适用，managed 侧照常
    // 评估（verify 不是 bound 专用路径的盲目复制） ----
    let case = provision_verify_case(&mut connection, false).await?;
    apply_grant_template(&mut connection, &case).await?;
    let managed_layout: holtfs::DbLayout = serde_json::from_str(r#"{"mode": "managed"}"#)?;
    let layout = layout_file(&managed_layout)?;
    let result = execute(&verify_cli(
        &database_url,
        layout.path(),
        &case.role,
        &case.managed_schema,
    ))
    .await?;
    ensure!(
        result.exit_code() == 0,
        "managed proposal with grants must pass: {}",
        rendered(&result, false)
    );
    let report = rendered_json(&result)?;
    ensure!(check_status(&report, "fingerprint") == "pass", "{report}");
    ensure!(
        check_message(&report, "fingerprint").contains("does not claim"),
        "{report}"
    );
    ensure!(check(&report, "catalog").is_null(), "{report}");
    ensure!(check(&report, "privileges").is_null(), "{report}");
    ensure!(
        report["grant_draft"].as_array().is_some_and(Vec::is_empty),
        "managed proposal carries no bound grants: {report}"
    );
    Ok(())
}
