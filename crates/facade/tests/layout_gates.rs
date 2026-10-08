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
    let host_schema = unique("host_gates");
    let fixture = holtfs_schema::fixture::emit_file_graph_fixture(&host_schema)?;
    provision_with_fixture(super_conn, fixture).await
}

/// current_only 档位的 gate case：renamed 单表 + 收窄 manifest + v2 claim（0022 Phase 5）。
async fn provision_current_only_case(super_conn: &mut AnyConnection) -> Result<GateCase> {
    let host_schema = unique("host_gates_co");
    let fixture = holtfs_schema::fixture::emit_current_only_fixture(&host_schema)?;
    provision_with_fixture(super_conn, fixture).await
}

/// 两档共用的 provision：fixture DDL + 角色授权（恰为 manifest）+ fingerprint claim。
async fn provision_with_fixture(
    super_conn: &mut AnyConnection,
    fixture: holtfs_schema::fixture::BoundFixture,
) -> Result<GateCase> {
    let managed_schema = unique("holtfs_gates");
    holtfs_schema::migrate(super_conn, Dialect::Postgres, &managed_schema).await?;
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
        // 0021 最小权限模板：control 对 runtime 只读（写 control = claim 权威）。
        format!(
            "REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON {managed_schema}.control FROM \
             {LIMITED_ROLE}"
        ),
        format!(
            "GRANT USAGE ON SCHEMA {} TO {LIMITED_ROLE}",
            fixture.host_schema
        ),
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
    // 0021 最小权限模板：control 对 runtime 只读（写 control = claim 权威）。
    super_conn
        .execute(
            format!(
                "REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON {managed_schema}.control FROM \
                 {LIMITED_ROLE}"
            )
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
// ---------- current_only 档（0022 Phase 5 / schema/0005） ----------

#[tokio::test]
#[ignore = "requires Docker; run `make test-contract`"]
// current_only 正例 + 门禁负例的顺序验收（同 full 档的同文件论证）。
#[allow(clippy::too_many_lines)]
async fn current_only_layout_gates_accept_and_reject() -> Result<()> {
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

    // ---- 负例（配置校验期，先于任何门禁）：current_only 携带 revisions 绑定 ----
    // serde 路径：完整三表绑定 + current_only 档位 → 解析期带字段路径拒绝。
    let full_layout = holtfs_schema::fixture::fixture_layout("host_gates_mixed");
    let mut mixed_json: serde_json::Value = serde_json::from_str(
        &serde_json::to_string(&full_layout).context("serialize the full fixture layout")?,
    )
    .context("parse the full fixture layout")?;
    let root = mixed_json.as_object_mut().context("layout root object")?;
    root.insert(
        "revision_chain".to_string(),
        serde_json::json!("current_only"),
    );
    root.insert("contract_version".to_string(), serde_json::json!(2));
    let error = serde_json::from_value::<holtfs::DbLayout>(mixed_json)
        .expect_err("revision bindings under current_only must fail deserialization");
    ensure!(
        error
            .to_string()
            .contains("database.layout.file_graph.revisions"),
        "deserialization error must carry the field path: {error}"
    );
    // builder 路径：validate 期 layout_invalid。
    let full_binding = full_layout
        .file_graph
        .context("full fixture carries a binding")?;
    let mismatched = holtfs::DbLayout::builder()
        .mode(holtfs::LayoutMode::Bound)
        .contract_version(2)
        .revision_chain(holtfs::RevisionChain::CurrentOnly)
        .file_graph(full_binding)
        .build();
    let error = mismatched
        .validate(Dialect::Postgres)
        .expect_err("current_only with revision bindings must fail validation");
    ensure!(
        error.code == ErrorCode::LayoutInvalid
            && error.constraint.as_deref() == Some("database.layout.file_graph"),
        "revision bindings under current_only returned {error:?}"
    );

    // ---- 正例：收窄 fixture + 收窄 manifest + v2 claim → open 成功，档位如实上报 ----
    let case = provision_current_only_case(&mut super_conn).await?;
    let fs = match open_case(&super_url, &case).await {
        Ok(fs) => fs,
        Err(error) => anyhow::bail!("current_only happy path: open failed: {error:?}"),
    };
    ensure!(
        fs.capabilities().revision_chain == holtfs::RevisionChain::CurrentOnly,
        "current_only open must report the current_only profile"
    );
    fs.mkdir(&holtfs::WorkspacePath::new("/docs")?, true)
        .await?;
    let written = fs
        .write(
            &holtfs::WorkspacePath::new("/docs/a.md")?,
            b"hello current_only".as_slice().into(),
            holtfs::WriteOpts::new(),
        )
        .await?;
    ensure!(
        written.current_revision_id.is_none(),
        "current_only write must not carry a revision id"
    );
    let content = fs.read(&holtfs::WorkspacePath::new("/docs/a.md")?).await?;
    ensure!(content.data.as_ref() == b"hello current_only");

    // ---- 负例：缺内容列（catalog 列形状不降级） ----
    let case = provision_current_only_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "ALTER TABLE {}.workspace_files DROP COLUMN content_hash",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "missing content column",
        open_case(&super_url, &case).await,
        "content_hash",
    )?;

    // ---- 负例：缺条件内容 CHECK（schema/0005 §2 的形状必须被门禁核对） ----
    let case = provision_current_only_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "ALTER TABLE {}.workspace_files DROP CONSTRAINT workspace_files_content_shape",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "missing conditional content CHECK",
        open_case(&super_url, &case).await,
        "content_hash IS NOT NULL",
    )?;

    // ---- 负例：缺 current 指针恒 NULL CHECK ----
    let case = provision_current_only_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "ALTER TABLE {}.workspace_files DROP CONSTRAINT \
                 workspace_files_no_current_revision",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "missing current-pointer CHECK",
        open_case(&super_url, &case).await,
        "current_version_id",
    )?;

    // ---- 负例：缺 parent 自引用 FK ----
    let case = provision_current_only_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "ALTER TABLE {}.workspace_files DROP CONSTRAINT \
                 workspace_files_parent_file_id_fkey",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "missing parent FK",
        open_case(&super_url, &case).await,
        "parent_file_id",
    )?;

    // ---- 负例：缺 sibling 唯一索引 ----
    let case = provision_current_only_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "DROP INDEX {}.workspace_files_uniq_idx",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "missing sibling unique index",
        open_case(&super_url, &case).await,
        "sibling-uniqueness",
    )?;

    // ---- 负例：越权（未映射列授权；ADR-0011 越权规则无档位豁免） ----
    let case = provision_current_only_case(&mut super_conn).await?;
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

    // ---- 负例：表级授权（无档位豁免） ----
    let case = provision_current_only_case(&mut super_conn).await?;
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

    // ---- 负例：少授一列 manifest 必需权限（D-006：收窄 manifest 的缺口检测） ----
    let case = provision_current_only_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "REVOKE UPDATE (content_hash) ON {}.workspace_files FROM {LIMITED_ROLE}",
                case.fixture.host_schema
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "missing manifest privilege",
        open_case(&super_url, &case).await,
        "content_hash",
    )?;

    // ---- 负例：fingerprint 未 claim（current_only 同规） ----
    let case = provision_current_only_case(&mut super_conn).await?;
    super_conn
        .execute(
            format!(
                "DELETE FROM {}.control WHERE key = '{}'",
                case.managed_schema,
                holtfs_schema::bound::LAYOUT_FINGERPRINT_KEY
            )
            .as_str(),
        )
        .await?;
    expect_violation(
        "fingerprint missing",
        open_case(&super_url, &case).await,
        "not claimed",
    )?;

    // ---- 负例：fingerprint 交叉 mismatch（两个方向；v1/v2 无兼容后门） ----
    let case = provision_current_only_case(&mut super_conn).await?;
    let full_same_host = holtfs_schema::fixture::fixture_layout(&case.fixture.host_schema);
    let crossed = GateCase {
        managed_schema: case.managed_schema.clone(),
        layout: full_same_host,
        fixture: case.fixture.clone(),
    };
    expect_violation(
        "v1 config against a v2 claim",
        open_case(&super_url, &crossed).await,
        "fingerprint mismatch",
    )?;
    let case = provision_case(&mut super_conn).await?;
    let current_only_same_host =
        holtfs_schema::fixture::current_only_fixture_layout(&case.fixture.host_schema);
    let crossed = GateCase {
        managed_schema: case.managed_schema.clone(),
        layout: current_only_same_host,
        fixture: case.fixture.clone(),
    };
    expect_violation(
        "v2 config against a v1 claim",
        open_case(&super_url, &crossed).await,
        "fingerprint mismatch",
    )?;

    Ok(())
}

/// R4（schema/0005 §5）：升级前的 full/version 1 固定 claim——手工写入的旧形状
/// 控制行（golden fingerprint，不含 `revision_chain` 键）必须被新 runtime 直接
/// open，不要求 re-claim。golden 值是 `fixture_layout("host_r4_legacy")` 的 canonical
/// sha256（0022 之前的算法字节；`layout.rs` 的 golden 测试钉死同一算法）。
#[tokio::test]
#[ignore = "requires Docker; run `make test-contract`"]
async fn legacy_full_v1_claim_opens_directly() -> Result<()> {
    const GOLDEN_FULL_V1_FINGERPRINT: &str =
        "613f2ce3560e5679bf98c01a6520fdeb0eb026e1f0206cf9a01def55072bfbfb";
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

    let managed_schema = unique("holtfs_r4");
    let host_schema = "host_r4_legacy";
    holtfs_schema::migrate(&mut super_conn, Dialect::Postgres, &managed_schema).await?;
    let fixture = holtfs_schema::fixture::emit_file_graph_fixture(host_schema)?;
    for statement in &fixture.ddl {
        super_conn.execute(statement.as_str()).await?;
    }
    for statement in [
        format!("GRANT USAGE ON SCHEMA {managed_schema} TO {LIMITED_ROLE}"),
        format!("GRANT ALL ON ALL TABLES IN SCHEMA {managed_schema} TO {LIMITED_ROLE}"),
        // 0021 最小权限模板：control 对 runtime 只读（写 control = claim 权威）。
        format!(
            "REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON {managed_schema}.control FROM \
             {LIMITED_ROLE}"
        ),
        format!("GRANT USAGE ON SCHEMA {host_schema} TO {LIMITED_ROLE}"),
    ] {
        super_conn.execute(statement.as_str()).await?;
    }
    for statement in fixture.grant_sql(LIMITED_ROLE) {
        super_conn.execute(statement.as_str()).await?;
    }
    let validated = fixture.layout.validate(Dialect::Postgres)?;
    // canonical 字节钉死：运行时重算的 fingerprint 必须等于 golden 字面量。
    ensure!(
        validated.fingerprint() == GOLDEN_FULL_V1_FINGERPRINT,
        "full v1 fingerprint drifted from the pre-0022 golden value"
    );
    // 旧 runtime 的 claim 形状：手工控制行（不经新 runtime 的 claim 路径）。
    sqlx::query(&format!(
        "INSERT INTO {managed_schema}.control (key, value, updated_at) VALUES ($1, $2::jsonb, \
         now())"
    ))
    .bind(holtfs_schema::bound::LAYOUT_FINGERPRINT_KEY)
    .bind(format!(
        "{{\"sha256\":\"{GOLDEN_FULL_V1_FINGERPRINT}\",\"layout_contract_version\":1}}"
    ))
    .execute(&mut super_conn)
    .await?;
    let case = GateCase {
        managed_schema,
        layout: fixture.layout.clone(),
        fixture,
    };
    let fs = match open_case(&super_url, &case).await {
        Ok(fs) => fs,
        Err(error) => anyhow::bail!("legacy v1 claim must open directly: {error:?}"),
    };
    ensure!(
        fs.capabilities().revision_chain == holtfs::RevisionChain::Full,
        "a legacy v1 claim must open as the full profile"
    );
    fs.mkdir(&holtfs::WorkspacePath::new("/legacy")?, true)
        .await?;
    Ok(())
}
