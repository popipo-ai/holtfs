//! bound layout open 门禁的集成验收（`specs/feat/0018-p6-db-layout-impl-plan` Phase 4）。
//!
//! 真实 PG 17 上逐一门禁的正反用例：正例（renamed fixture + manifest 最小授权 +
//! fingerprint claim）open 成功；负例逐一注入（缺列/错类型/nullability 收紧/
//! extra NOT NULL 无 default/trigger/RLS/非 ordinary relkind/契约外约束/表级授权/
//! 未映射列授权/superuser/fingerprint 缺失与 mismatch），全部结构化拒绝且 message 含
//! table/column 定位。

use anyhow::{Context as _, Result, ensure};
use holtfs::{
    Actor, DbConfig, Dialect, ErrorCode, FsConfig, FsError, StorageBackend, StorageConfig,
};
use sqlx::{AnyConnection, Connection as _, Executor as _};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ImageExt as _, runners::AsyncRunner as _},
};
use uuid::Uuid;

const LIMITED_ROLE: &str = "holtfs_limited";
const LIMITED_PASSWORD: &str = "holtfs-limited-password";

struct GateCase {
    managed_schema: String,
    layout: holtfs::DbLayout,
    fixture: holtfs_schema::fixture::BoundFixture,
}

fn unique(prefix: &str) -> String {
    format!("{}_{}", prefix, Uuid::new_v4().simple())
}

async fn provision(
    container: &testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
) -> Result<String> {
    let host_port = container
        .get_host_port_ipv4(5432)
        .await
        .context("host port for contract PostgreSQL")?;
    Ok(format!(
        "postgres://postgres:postgres@127.0.0.1:{host_port}/postgres"
    ))
}

async fn connect(url: &str) -> Result<AnyConnection> {
    sqlx::any::install_default_drivers();
    AnyConnection::connect(url)
        .await
        .context("connect postgres")
}

/// 建一套干净 gate case：managed schema（v4 迁移）+ bound fixture + 最小授权角色 + claim。
async fn provision_case(super_conn: &mut AnyConnection) -> Result<GateCase> {
    let managed_schema = unique("holtfs_gates");
    let host_schema = unique("host_gates");
    holtfs_schema::migrate(super_conn, Dialect::Postgres, &managed_schema).await?;
    let fixture = holtfs_schema::fixture::emit_file_graph_fixture(&host_schema)?;
    for statement in &fixture.ddl {
        super_conn
            .execute(statement.as_str())
            .await
            .with_context(|| format!("execute fixture DDL: {statement}"))?;
    }
    // 角色与授权：managed 全量（HoltFS 自有），host schema USAGE + manifest 列级授权。
    for statement in [
        format!("GRANT USAGE ON SCHEMA {managed_schema} TO {LIMITED_ROLE}"),
        format!("GRANT ALL ON ALL TABLES IN SCHEMA {managed_schema} TO {LIMITED_ROLE}"),
        format!("GRANT USAGE ON SCHEMA {host_schema} TO {LIMITED_ROLE}"),
    ] {
        super_conn.execute(statement.as_str()).await?;
    }
    for statement in fixture.grant_sql(LIMITED_ROLE) {
        super_conn.execute(statement.as_str()).await?;
    }
    // claim fingerprint（schema/0004 §3：open 只读比对，claim 在此显式完成）。
    let validated = fixture.layout.validate(Dialect::Postgres)?;
    holtfs_schema::bound::claim_layout_fingerprint(
        super_conn,
        Dialect::Postgres,
        &managed_schema,
        &validated,
    )
    .await?;
    Ok(GateCase {
        managed_schema,
        layout: fixture.layout.clone(),
        fixture,
    })
}

fn open_config(super_url: &str, case: &GateCase) -> FsConfig {
    let url = super_url.replacen(
        "postgres://postgres:postgres@",
        &format!("postgres://{LIMITED_ROLE}:{LIMITED_PASSWORD}@"),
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

async fn open_case(super_url: &str, case: &GateCase) -> Result<holtfs::WorkspaceFs, FsError> {
    let workspace = Uuid::new_v4();
    let actor = Actor::system();
    holtfs::open(open_config(super_url, case), workspace, actor).await
}

fn expect_violation(
    label: &str,
    result: Result<holtfs::WorkspaceFs, FsError>,
    needle: &str,
) -> Result<()> {
    let Err(error) = result else {
        anyhow::bail!("{label}: open unexpectedly succeeded")
    };
    ensure!(
        error.code == ErrorCode::LayoutContractViolation,
        "{label}: expected layout_contract_violation, got {error:?}"
    );
    ensure!(
        error.message.contains(needle),
        "{label}: message must locate {needle}: {}",
        error.message
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker; run `make test-contract`"]
// 正例 + 13 个负例的顺序验收：每例一句话、一处 sabotage、一次 open——拆 fn 反而割裂
// 「同一 fixture 生命周期」的可视性（house 契约测试同例）。
#[allow(clippy::too_many_lines)]
async fn layout_gates_accept_and_reject() -> Result<()> {
    let container = Postgres::default()
        .with_tag("17.6-alpine")
        .start()
        .await
        .context("start PostgreSQL container")?;
    let super_url = provision(&container).await?;
    let mut super_conn = connect(&super_url).await?;
    super_conn
        .execute(format!("CREATE ROLE {LIMITED_ROLE} LOGIN PASSWORD '{LIMITED_PASSWORD}'").as_str())
        .await?;

    // ---- 正例：renamed fixture + manifest 最小授权 + claim，open 成功并可读路径 ----
    let case = provision_case(&mut super_conn).await?;
    let fs = open_case(&super_url, &case).await;
    let fs = match fs {
        Ok(fs) => fs,
        Err(error) => anyhow::bail!("happy path: open failed: {error:?}"),
    };
    fs.mkdir(&holtfs::WorkspacePath::new("/docs")?, true)
        .await?;
    fs.write(
        &holtfs::WorkspacePath::new("/docs/a.md")?,
        b"hello bound layout".as_slice().into(),
        holtfs::WriteOpts::new(),
    )
    .await?;
    let content = fs.read(&holtfs::WorkspacePath::new("/docs/a.md")?).await?;
    ensure!(content.data.as_ref() == b"hello bound layout");
    fs.remove(&holtfs::WorkspacePath::new("/docs/a.md")?, false)
        .await?;
    fs.restore(&holtfs::WorkspacePath::new("/docs/a.md")?)
        .await?;
    fs.r#move(
        &holtfs::WorkspacePath::new("/docs/a.md")?,
        &holtfs::WorkspacePath::new("/docs/b.md")?,
    )
    .await?;

    // ---- 负例：缺映射列 ----
    let case = provision_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "ALTER TABLE {}.workspace_files DROP COLUMN basename",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "missing column",
        open_case(&super_url, &case).await,
        "basename",
    )?;

    // ---- 负例：错类型（timestamptz → text；挑无 FK 的列，避免 sabotage 自身先违约） ----
    let case = provision_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "ALTER TABLE {}.workspace_files ALTER COLUMN deleted_at TYPE text USING \
                 deleted_at::text",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "wrong type",
        open_case(&super_url, &case).await,
        "deleted_at",
    )?;

    // ---- 负例：nullability 收紧（deleted_at NOT NULL） ----
    let case = provision_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "ALTER TABLE {}.workspace_files ALTER COLUMN deleted_at SET NOT NULL",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "stricter nullability",
        open_case(&super_url, &case).await,
        "nullability mismatch",
    )?;

    // ---- 负例：extra NOT NULL 无 default ----
    let case = provision_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "ALTER TABLE {}.workspace_files ADD COLUMN legacy_flag text NOT NULL",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "unfillable extra column",
        open_case(&super_url, &case).await,
        "legacy_flag",
    )?;

    // ---- 负例：用户 trigger（ADR-0011 fail-closed） ----
    let case = provision_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "CREATE OR REPLACE FUNCTION {}.noop_trigger() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN RETURN NEW; END; $$",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    super_conn
        .execute(
            format!(
                "CREATE TRIGGER t BEFORE INSERT ON {}.workspace_files FOR EACH ROW EXECUTE \
                 FUNCTION {}.noop_trigger()",
                case.fixture.host_schema, case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "user trigger",
        open_case(&super_url, &case).await,
        "trigger",
    )?;

    // ---- 负例：RLS 启用 ----
    let case = provision_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "ALTER TABLE {}.workspace_files ENABLE ROW LEVEL SECURITY",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "rls enabled",
        open_case(&super_url, &case).await,
        "row-level security",
    )?;

    // ---- 负例：非 ordinary relkind（view 顶替） ----
    let case = provision_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "DROP TABLE {}.workspace_revisions CASCADE",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    super_conn
        .execute(
            format!(
                "CREATE VIEW {}.workspace_revisions AS SELECT NULL::uuid AS id",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "view relkind",
        open_case(&super_url, &case).await,
        "ordinary table",
    )?;

    // ---- 负例：契约外约束（EXCLUDE） ----
    let case = provision_case(&mut super_conn).await?;
    super_conn
        .execute("CREATE EXTENSION IF NOT EXISTS btree_gist")
        .await?;
    super_conn
        .execute(
            format!(
                "ALTER TABLE {}.workspace_files ADD CONSTRAINT ex EXCLUDE USING gist \
                 (workspace_id WITH =)",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "exclude constraint",
        open_case(&super_url, &case).await,
        "constraint type",
    )?;

    // ---- 负例：表级授权（直接 GRANT） ----
    let case = provision_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "GRANT SELECT ON {}.workspace_files TO {LIMITED_ROLE}",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "table grant",
        open_case(&super_url, &case).await,
        "table-level",
    )?;

    // ---- 负例：未映射列授权 ----
    let case = provision_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "GRANT SELECT (asset_name) ON {}.workspace_files TO {LIMITED_ROLE}",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "unmapped column grant",
        open_case(&super_url, &case).await,
        "asset_name",
    )?;

    // ---- 负例：superuser（同时也是表 owner——F4 的有意语义） ----
    let case = provision_case(&mut super_conn).await?;
    let workspace = Uuid::new_v4();
    let actor = Actor::system();
    let superuser_attempt = holtfs::open(
        FsConfig::builder()
            .db(DbConfig::builder()
                .url(super_url.clone())
                .schema(case.managed_schema.clone())
                .layout(case.layout.clone())
                .build())
            .storage(
                StorageConfig::builder()
                    .backend(StorageBackend::Memory)
                    .build(),
            )
            .build(),
        workspace,
        actor,
    )
    .await;
    expect_violation("superuser", superuser_attempt, "superuser")?;

    // ---- 负例：fingerprint 缺失（未 claim 的第二套 managed schema） ----
    let managed_schema = unique("holtfs_unclaimed");
    holtfs_schema::migrate(&mut super_conn, Dialect::Postgres, &managed_schema).await?;
    super_conn
        .execute(format!("GRANT USAGE ON SCHEMA {managed_schema} TO {LIMITED_ROLE}").as_str())
        .await?;
    super_conn
        .execute(
            format!("GRANT ALL ON ALL TABLES IN SCHEMA {managed_schema} TO {LIMITED_ROLE}")
                .as_str(),
        )
        .await?;
    let unclaimed = GateCase {
        managed_schema,
        layout: case.layout.clone(),
        fixture: case.fixture.clone(),
    };
    expect_violation(
        "fingerprint missing",
        open_case(&super_url, &unclaimed).await,
        "not claimed",
    )?;

    // ---- 负例：fingerprint mismatch（另一 layout 先 claim） ----
    let case = provision_case(&mut super_conn).await?;
    let other = holtfs_schema::fixture::fixture_layout("other_schema");
    let other_validated = other.validate(Dialect::Postgres)?;
    holtfs_schema::bound::claim_layout_fingerprint(
        &mut super_conn,
        Dialect::Postgres,
        &case.managed_schema,
        &other_validated,
    )
    .await?;
    expect_violation(
        "fingerprint mismatch",
        open_case(&super_url, &case).await,
        "fingerprint mismatch",
    )?;

    Ok(())
}
