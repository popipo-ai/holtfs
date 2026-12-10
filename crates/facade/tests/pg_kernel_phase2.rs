//! Phase 2 PG 17 实跑验收（`specs/feat/0025-pg-kernel-emitter-impl-plan` §3）。
//!
//! 在真实 PostgreSQL 17 容器上安装全量三臂（managed / bound-full / bound-current-only）
//! 内核，并以最小权限 runtime 角色跑通：
//! - `check_bound_open_gates` 正例（fixture manifest GRANT + fingerprint claim）；
//! - tree / write / edit / move / delete / restore / history / staging / upload / lease
//!   全部公开函数的正反用例；
//! - grep 损坏父子环（`CYCLE` → `P0120`）、`limit + 1`（`P0111`）、字节预算（`P0111`）；
//! - 撤销单列必需权限后写入返回 PG `42501`（fail-closed）。

use anyhow::{Context as _, Result, ensure};
use chrono::{Duration, Utc};
use holtfs::{DbLayout, Dialect, ErrorCode};
use holtfs_schema::{
    bound::check_bound_open_gates,
    fixture::{BoundFixture, emit_current_only_fixture, emit_file_graph_fixture},
    kernel::{KernelEmitConfig, PgKernelEmitter, TableRefs},
    migrate,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::{AnyConnection, Connection as _, Executor as _, PgConnection};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ImageExt as _, runners::AsyncRunner as _},
};
use uuid::Uuid;

const ROLE: &str = "holtfs_p2_runtime";
const ROLE_PASS: &str = "holtfs-p2-pass";

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().fold(String::new(), |mut acc, byte| {
        use std::fmt::Write as _;
        let _ = write!(acc, "{byte:02x}");
        acc
    })
}

fn rev_inline(text: &str) -> Value {
    json!({
        "base_revision_id": Value::Null,
        "content": {"storage": "inline", "text": text},
        "content_hash": sha256_hex(text),
        "size_bytes": text.len(),
        "mime_type": "text/plain",
        "integrity_status": "verified",
        "content_ownership": "managed",
        "status": "committed",
        "operation": "write",
    })
}

fn rev_external(hash: &str, size: usize) -> Value {
    json!({
        "base_revision_id": Value::Null,
        "content": {"storage": "external", "content_key": format!("content/{hash}")},
        "content_hash": hash,
        "size_bytes": size,
        "mime_type": "application/octet-stream",
        "integrity_status": "verified",
        "content_ownership": "managed",
        "status": "committed",
        "operation": "write",
    })
}

fn ctx(actor: &str) -> Value {
    json!({"actor": actor})
}

fn ctx_key(actor: &str, key: &str) -> Value {
    json!({"actor": actor, "idempotency_key": key})
}

fn detail_of(error: &sqlx::Error) -> Option<Value> {
    error
        .as_database_error()?
        .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
        .and_then(sqlx::postgres::PgDatabaseError::detail)
        .and_then(|detail| serde_json::from_str(detail).ok())
}

fn expect_state(error: &sqlx::Error, code: ErrorCode) {
    let state = error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .map_or_else(|| "<none>".to_string(), std::borrow::Cow::into_owned);
    assert_eq!(state, code.pg_sqlstate(), "unexpected SQLSTATE: {error}");
    let detail = error
        .as_database_error()
        .and_then(|db| db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>())
        .and_then(sqlx::postgres::PgDatabaseError::detail)
        .unwrap_or("<missing DETAIL>");
    let parsed = holtfs::FsError::from_json_line(detail).expect("DETAIL must be FsError JSON");
    assert_eq!(parsed.code, code, "DETAIL code mismatch: {detail}");
    assert!(!parsed.message.is_empty());
    assert!(parsed.hint.as_deref().is_some_and(|hint| !hint.is_empty()));
}

struct Arm {
    label: &'static str,
    schema: String,
    layout: DbLayout,
    nodes_qualified: String,
    parent_col: String,
    revision_qualified: Option<String>,
    content_hash_col: Option<String>,
}

async fn provision_arm(
    admin: &mut PgConnection,
    any_url: &str,
    runtime_url: &str,
    label: &'static str,
    schema: &str,
    fixture: Option<BoundFixture>,
    layout: DbLayout,
) -> Result<Arm> {
    let validated = layout.validate(Dialect::Postgres)?;
    let mut any = AnyConnection::connect(any_url).await?;
    migrate(&mut any, Dialect::Postgres, schema).await?;

    if let Some(fixture) = &fixture {
        for statement in &fixture.ddl {
            admin
                .execute(statement.as_str())
                .await
                .with_context(|| format!("fixture DDL: {statement}"))?;
        }
        holtfs_schema::bound::claim_layout_fingerprint(
            &mut any,
            Dialect::Postgres,
            schema,
            &validated,
        )
        .await?;
    }
    drop(any);

    let cfg = KernelEmitConfig::from_layout(schema, &layout)?.with_runtime_role(ROLE)?;
    let bundle = PgKernelEmitter::emit(&cfg)?;
    sqlx::raw_sql(&bundle.kernel_sql)
        .execute(&mut *admin)
        .await
        .with_context(|| format!("install kernel for arm {label}"))?;
    for grant in [
        format!("GRANT USAGE ON SCHEMA {schema} TO {ROLE}"),
        // 协调表属于 HoltFS managed 面：runtime 需要最小 DML；测试角色直接全量。
        format!("GRANT ALL ON ALL TABLES IN SCHEMA {schema} TO {ROLE}"),
    ] {
        admin.execute(grant.as_str()).await?;
    }
    for grant in &bundle.grants_sql {
        admin.execute(grant.as_str()).await?;
    }
    if let Some(fixture) = &fixture {
        admin
            .execute(format!("GRANT USAGE ON SCHEMA {} TO {ROLE}", fixture.host_schema).as_str())
            .await?;
        for grant in fixture.grant_sql(ROLE) {
            admin.execute(grant.as_str()).await?;
        }
    }

    let refs = TableRefs::compile(schema, &validated)?;
    let nodes_qualified = refs.nodes().qualified().to_string();
    let parent_col = refs.nodes().col("parent_id")?;

    if fixture.is_some() {
        let mut runtime = AnyConnection::connect(runtime_url).await?;
        check_bound_open_gates(&mut runtime, &validated, schema)
            .await
            .with_context(|| format!("bound open gates must pass for arm {label}"))?;
    }

    Ok(Arm {
        label,
        schema: schema.to_string(),
        layout,
        nodes_qualified,
        parent_col,
        revision_qualified: refs.revisions().map(|r| r.qualified().to_string()),
        content_hash_col: refs
            .revisions()
            .map(|r| r.col("content_hash"))
            .transpose()?,
    })
}

#[allow(clippy::too_many_arguments)] // 测试辅助：显式绑定内核函数参数，避免隐藏 fixture
async fn create_node(
    conn: &mut PgConnection,
    schema: &str,
    ws: Uuid,
    parent: Option<Uuid>,
    name: &str,
    kind: &str,
    rev: Option<Value>,
    ctx: &Value,
    idem: Option<&str>,
) -> Result<Value> {
    let sql =
        format!(r#"SELECT "{schema}"."op_create_node"($1, $2, $3, $4, $5::jsonb, $6::jsonb, $7)"#);
    let ctx = idem.map_or_else(|| ctx.clone(), |key| ctx_key("agent:t/1", key));
    sqlx::query_scalar(&sql)
        .bind(ws)
        .bind(parent)
        .bind(name)
        .bind(kind)
        .bind(rev)
        .bind(ctx)
        .bind(Option::<i64>::None)
        .fetch_one(&mut *conn)
        .await
        .context("op_create_node")
}

async fn resolve(conn: &mut PgConnection, schema: &str, ws: Uuid, path: &str) -> Result<Value> {
    let sql = format!(r#"SELECT "{schema}"."op_resolve_path"($1, $2, false)"#);
    sqlx::query_scalar(&sql)
        .bind(ws)
        .bind(path)
        .fetch_one(&mut *conn)
        .await
        .context("op_resolve_path")
}

async fn resolve_missing(
    conn: &mut PgConnection,
    schema: &str,
    ws: Uuid,
    path: &str,
) -> Result<()> {
    let sql = format!(r#"SELECT "{schema}"."op_resolve_path"($1, $2, false)"#);
    let error = sqlx::query_scalar::<_, Value>(&sql)
        .bind(ws)
        .bind(path)
        .fetch_one(&mut *conn)
        .await
        .expect_err("resolve must fail");
    expect_state(&error, ErrorCode::NotFound);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker for PostgreSQL 17 testcontainer"]
async fn pg17_phase2_all_arms_end_to_end() -> Result<()> {
    let container = Postgres::default()
        .with_tag("17-alpine")
        .start()
        .await
        .context("start postgres:17-alpine")?;
    let port = container.get_host_port_ipv4(5432).await?;
    let admin_url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let runtime_url = format!("postgres://{ROLE}:{ROLE_PASS}@127.0.0.1:{port}/postgres");

    let mut admin = PgConnection::connect(&admin_url).await?;
    admin
        .execute(
            format!(
                "CREATE ROLE {ROLE} LOGIN PASSWORD '{ROLE_PASS}' NOSUPERUSER NOCREATEDB \
                 NOCREATEROLE"
            )
            .as_str(),
        )
        .await?;
    sqlx::any::install_default_drivers();

    let bound_full = emit_file_graph_fixture("host_full_p2")?;
    let bound_co = emit_current_only_fixture("host_co_p2")?;

    let arms = vec![
        provision_arm(
            &mut admin,
            &admin_url,
            &runtime_url,
            "managed",
            "holtfs_p2_m",
            None,
            DbLayout::managed(),
        )
        .await?,
        provision_arm(
            &mut admin,
            &admin_url,
            &runtime_url,
            "bound-full",
            "holtfs_p2_bf",
            Some(bound_full),
            emit_file_graph_fixture("host_full_p2")?.layout,
        )
        .await?,
        provision_arm(
            &mut admin,
            &admin_url,
            &runtime_url,
            "bound-current-only",
            "holtfs_p2_co",
            Some(bound_co),
            emit_current_only_fixture("host_co_p2")?.layout,
        )
        .await?,
    ];
    for arm in &arms {
        let mut conn = PgConnection::connect(&runtime_url).await?;
        exercise_arm(arm, &mut conn, &mut admin).await?;
    }
    Ok(())
}

#[allow(clippy::too_many_lines)] // 单个 arm 的全函数正反用例顺序脚本
async fn exercise_arm(arm: &Arm, conn: &mut PgConnection, admin: &mut PgConnection) -> Result<()> {
    let schema = &arm.schema;
    let ws = Uuid::new_v4();
    let validated = arm.layout.clone().validate(Dialect::Postgres)?;
    let profile = validated.revision_chain();
    let full = profile == holtfs::RevisionChain::Full;
    let label = arm.label;

    // ---- capabilities ----
    let caps: Value = sqlx::query_scalar(&format!(r#"SELECT "{schema}"."capabilities"()"#))
        .fetch_one(&mut *conn)
        .await?;
    ensure!(caps["layout_mode"] == validated.mode().as_str(), "{label}");
    ensure!(
        caps["revision_chain"] == profile.as_str(),
        "{label}: revision_chain"
    );

    // ---- tree: mkdir + create + resolve/get/list ----
    let docs = create_node(
        conn,
        schema,
        ws,
        None,
        "docs",
        "directory",
        None,
        &ctx("agent:t/1"),
        None,
    )
    .await?;
    let docs_id = Uuid::parse_str(docs["id"].as_str().context("docs id")?)?;
    let a = create_node(
        conn,
        schema,
        ws,
        Some(docs_id),
        "a.txt",
        "file",
        Some(rev_inline("hello world\nsecond line\n")),
        &ctx("agent:t/1"),
        None,
    )
    .await?;
    let a_id = Uuid::parse_str(a["id"].as_str().context("a id")?)?;

    let resolved = resolve(conn, schema, ws, "/docs/a.txt").await?;
    ensure!(resolved["id"] == a["id"], "{label}: resolve");
    ensure!(
        resolved["parent_id"] == docs["id"] && resolved["parent_id"] != resolved["id"],
        "{label}: resolve must report the real parent, not the node itself"
    );
    let got: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_get_node"($1, $2, false)"#
    ))
    .bind(ws)
    .bind(a_id)
    .fetch_one(&mut *conn)
    .await?;
    ensure!(got["name"] == "a.txt", "{label}: get_node");
    ensure!(
        got["parent_id"] == docs["id"],
        "{label}: get_node must report the real parent"
    );

    let root_children: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_list_children"($1, NULL)"#
    ))
    .bind(ws)
    .fetch_one(&mut *conn)
    .await?;
    ensure!(
        root_children
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["node"]["name"] == "docs")),
        "{label}: list root"
    );
    let docs_children: Value =
        sqlx::query_scalar(&format!(r#"SELECT "{schema}"."op_list_children"($1, $2)"#))
            .bind(ws)
            .bind(docs_id)
            .fetch_one(&mut *conn)
            .await?;
    ensure!(
        docs_children.as_array().is_some_and(|rows| rows.len() == 1),
        "{label}: list docs"
    );

    // ---- find ----
    let found: Value =
        sqlx::query_scalar(&format!(r#"SELECT "{schema}"."op_find"($1, $2, $3, $4)"#))
            .bind(ws)
            .bind(docs_id)
            .bind("*.txt")
            .bind(10_i64)
            .fetch_one(&mut *conn)
            .await?;
    ensure!(
        found.as_array().is_some_and(|rows| rows.len() == 1),
        "{label}: find"
    );
    let bad_limit = sqlx::query_scalar::<_, Value>(&format!(
        r#"SELECT "{schema}"."op_find"($1, NULL, '*', 0)"#
    ))
    .bind(ws)
    .fetch_one(&mut *conn)
    .await
    .expect_err("find limit 0 must fail");
    expect_state(&bad_limit, ErrorCode::InvalidInput);

    // limit + 1 → quota
    let extra = create_node(
        conn,
        schema,
        ws,
        Some(docs_id),
        "b.txt",
        "file",
        Some(rev_inline("beta\n")),
        &ctx("agent:t/1"),
        None,
    )
    .await?;
    ensure!(extra["id"].is_string(), "{label}: extra");
    let over =
        sqlx::query_scalar::<_, Value>(&format!(r#"SELECT "{schema}"."op_find"($1, $2, '*', 1)"#))
            .bind(ws)
            .bind(docs_id)
            .fetch_one(&mut *conn)
            .await
            .expect_err("find over limit must fail");
    expect_state(&over, ErrorCode::QuotaExceeded);
    let detail = detail_of(&over).context("find quota detail")?;
    ensure!(
        detail["constraint"] == "max_find_results",
        "{label}: find constraint"
    );

    // ---- grep ----
    let hits: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_grep"($1, $2, $3, false, 10, NULL)"#
    ))
    .bind(ws)
    .bind(docs_id)
    .bind("second")
    .fetch_one(&mut *conn)
    .await?;
    ensure!(
        hits.as_array().is_some_and(|rows| rows.len() == 1),
        "{label}: grep"
    );
    let empty_pattern = sqlx::query_scalar::<_, Value>(&format!(
        r#"SELECT "{schema}"."op_grep"($1, NULL, '', false, 10, NULL)"#
    ))
    .bind(ws)
    .fetch_one(&mut *conn)
    .await
    .expect_err("empty pattern must fail");
    expect_state(&empty_pattern, ErrorCode::InvalidInput);
    let grep_over = sqlx::query_scalar::<_, Value>(&format!(
        r#"SELECT "{schema}"."op_grep"($1, $2, 'e', false, 1, NULL)"#
    ))
    .bind(ws)
    .bind(docs_id)
    .fetch_one(&mut *conn)
    .await
    .expect_err("grep over limit must fail");
    expect_state(&grep_over, ErrorCode::QuotaExceeded);
    ensure!(
        detail_of(&grep_over).context("grep quota detail")?["constraint"] == "max_grep_results",
        "{label}: grep quota constraint"
    );
    let budget = sqlx::query_scalar::<_, Value>(&format!(
        r#"SELECT "{schema}"."op_grep"($1, $2, 'second', false, 10, 1)"#
    ))
    .bind(ws)
    .bind(docs_id)
    .fetch_one(&mut *conn)
    .await
    .expect_err("byte budget must fail");
    expect_state(&budget, ErrorCode::QuotaExceeded);
    ensure!(
        detail_of(&budget).context("budget detail")?["constraint"] == "max_output_bytes",
        "{label}: grep budget constraint"
    );

    // ---- read_current / read_revision ----
    let current: Value = sqlx::query_scalar(&format!(r#"SELECT "{schema}"."op_read_current"($1)"#))
        .bind(a_id)
        .fetch_one(&mut *conn)
        .await?;
    if full {
        ensure!(
            current["versioning"] == "versioned",
            "{label}: read_current"
        );
        ensure!(current["content"]["text"] == "hello world\nsecond line\n");
        let rev_id = current["id"].as_str().context("revision id")?;
        let revision: Value =
            sqlx::query_scalar(&format!(r#"SELECT "{schema}"."op_read_revision"($1)"#))
                .bind(Uuid::parse_str(rev_id)?)
                .fetch_one(&mut *conn)
                .await?;
        ensure!(revision["id"] == current["id"], "{label}: read_revision");
    } else {
        ensure!(
            current["versioning"] == "unversioned",
            "{label}: read_current"
        );
        ensure!(current["content"]["text"] == "hello world\nsecond line\n");
        let un =
            sqlx::query_scalar::<_, Value>(&format!(r#"SELECT "{schema}"."op_read_revision"($1)"#))
                .bind(Uuid::new_v4())
                .fetch_one(&mut *conn)
                .await
                .expect_err("read_revision stub must fail");
        expect_state(&un, ErrorCode::Unsupported);
    }

    // ---- edit_text ----
    let edited: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_edit_text"($1, $2, $3, $4, $5::jsonb, NULL)"#
    ))
    .bind(a_id)
    .bind("world")
    .bind("there")
    .bind(Option::<Uuid>::None)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    ensure!(edited["versioning"].is_string(), "{label}: edit_text");
    let missing = sqlx::query_scalar::<_, Value>(&format!(
        r#"SELECT "{schema}"."op_edit_text"($1, 'not-present', 'x', NULL, $2::jsonb, NULL)"#
    ))
    .bind(a_id)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await
    .expect_err("edit missing pattern must fail");
    expect_state(&missing, ErrorCode::NotFound);

    let dup = create_node(
        conn,
        schema,
        ws,
        Some(docs_id),
        "dup.txt",
        "file",
        Some(rev_inline("aaa aaa")),
        &ctx("agent:t/1"),
        None,
    )
    .await?;
    let dup_id = Uuid::parse_str(dup["id"].as_str().context("dup id")?)?;
    let conflict = sqlx::query_scalar::<_, Value>(&format!(
        r#"SELECT "{schema}"."op_edit_text"($1, 'aaa', 'b', NULL, $2::jsonb, NULL)"#
    ))
    .bind(dup_id)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await
    .expect_err("edit duplicate pattern must fail");
    expect_state(&conflict, ErrorCode::Conflict);

    // ---- write_content (CAS full / overwrite current_only) ----
    let base = if full {
        let current: Value =
            sqlx::query_scalar(&format!(r#"SELECT "{schema}"."op_read_current"($1)"#))
                .bind(a_id)
                .fetch_one(&mut *conn)
                .await?;
        Some(Uuid::parse_str(current["id"].as_str().context("base")?)?)
    } else {
        None
    };
    let mut write_rev = rev_inline("hello there\nsecond line\n");
    if let Some(base) = base {
        write_rev["base_revision_id"] = Value::String(base.to_string());
        write_rev["operation"] = Value::String("write".to_string());
    }
    let written: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_write_content"($1, $2::jsonb, $3::jsonb)"#
    ))
    .bind(a_id)
    .bind(&write_rev)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    ensure!(written["versioning"].is_string(), "{label}: write_content");
    if full {
        let mut stale = write_rev.clone();
        stale["base_revision_id"] = Value::String(Uuid::new_v4().to_string());
        let conflict = sqlx::query_scalar::<_, Value>(&format!(
            r#"SELECT "{schema}"."op_write_content"($1, $2::jsonb, $3::jsonb)"#
        ))
        .bind(a_id)
        .bind(&stale)
        .bind(ctx("agent:t/1"))
        .fetch_one(&mut *conn)
        .await
        .expect_err("stale CAS must fail");
        expect_state(&conflict, ErrorCode::Conflict);
    } else {
        let mut with_base = write_rev.clone();
        with_base["base_revision_id"] = Value::String(Uuid::new_v4().to_string());
        let unsupported = sqlx::query_scalar::<_, Value>(&format!(
            r#"SELECT "{schema}"."op_write_content"($1, $2::jsonb, $3::jsonb)"#
        ))
        .bind(a_id)
        .bind(&with_base)
        .bind(ctx("agent:t/1"))
        .fetch_one(&mut *conn)
        .await
        .expect_err("current_only base must fail");
        expect_state(&unsupported, ErrorCode::Unsupported);
    }

    // ---- move + soft_delete + restore ----
    let moved: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_move_node"($1, $2, $3, $4::jsonb)"#
    ))
    .bind(a_id)
    .bind(docs_id)
    .bind("renamed.txt")
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    ensure!(moved["name"] == "renamed.txt", "{label}: move");
    let cycle = sqlx::query_scalar::<_, Value>(&format!(
        r#"SELECT "{schema}"."op_move_node"($1, $2, 'docs', $3::jsonb)"#
    ))
    .bind(docs_id)
    .bind(docs_id)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await
    .expect_err("move into self must fail");
    expect_state(&cycle, ErrorCode::InvalidInput);

    let not_empty = sqlx::query_scalar::<_, Value>(&format!(
        r#"SELECT "{schema}"."op_soft_delete"($1, false, $2::jsonb)"#
    ))
    .bind(docs_id)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await
    .expect_err("non-recursive non-empty delete must fail");
    expect_state(&not_empty, ErrorCode::NotEmpty);

    let affected: i64 = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_soft_delete"($1, true, $2::jsonb)"#
    ))
    .bind(docs_id)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    ensure!(affected >= 1, "{label}: recursive delete");
    resolve_missing(conn, schema, ws, "/docs/renamed.txt").await?;
    sqlx::query(&format!(r#"SELECT "{schema}"."op_restore"($1, $2::jsonb)"#))
        .bind(docs_id)
        .bind(ctx("agent:t/1"))
        .execute(&mut *conn)
        .await?;
    ensure!(
        resolve(conn, schema, ws, "/docs/renamed.txt")
            .await?
            .is_object(),
        "{label}: restore"
    );

    // ---- history / audit ----
    let ops: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_query_ops"($1, $2::jsonb)"#
    ))
    .bind(ws)
    .bind(json!({"op": "create", "limit": 10}))
    .fetch_one(&mut *conn)
    .await?;
    ensure!(
        ops.as_array().is_some_and(|rows| !rows.is_empty()),
        "{label}: query_ops"
    );
    let log_id: Uuid = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_log_operation"($1, $2::jsonb, $3::jsonb)"#
    ))
    .bind(ws)
    .bind(json!({"op": "commit", "actor": "agent:t/1", "detail": {"marker": label}}))
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    ensure!(!log_id.is_nil(), "{label}: log_operation");

    // ---- lookup_write_result ----
    if full {
        let stub = sqlx::query_scalar::<_, Value>(&format!(
            r#"SELECT "{schema}"."op_lookup_write_result"($1, 'k', 'fp')"#
        ))
        .bind(ws)
        .fetch_one(&mut *conn)
        .await
        .expect_err("full lookup stub must fail");
        expect_state(&stub, ErrorCode::Unsupported);
    } else {
        let none: Option<Value> = sqlx::query_scalar(&format!(
            r#"SELECT "{schema}"."op_lookup_write_result"($1, 'absent', 'fp')"#
        ))
        .bind(ws)
        .fetch_one(&mut *conn)
        .await?;
        ensure!(none.is_none(), "{label}: lookup absent");
        let key = format!("lookup-{}", Uuid::new_v4());
        let fp = format!("fp-{key}");
        let _ = create_node(
            conn,
            schema,
            ws,
            None,
            "lookup.txt",
            "file",
            Some(rev_inline("lookup body")),
            &json!({"actor": "agent:t/1", "idempotency_key": key, "semantic_fingerprint": fp}),
            None,
        )
        .await?;
        let replay: Value = sqlx::query_scalar(&format!(
            r#"SELECT "{schema}"."op_lookup_write_result"($1, $2, $3)"#
        ))
        .bind(ws)
        .bind(&key)
        .bind(&fp)
        .fetch_one(&mut *conn)
        .await?;
        ensure!(replay["name"] == "lookup.txt", "{label}: lookup replay");
    }

    // ---- undo_node ----
    if full {
        let current: Value =
            sqlx::query_scalar(&format!(r#"SELECT "{schema}"."op_read_current"($1)"#))
                .bind(a_id)
                .fetch_one(&mut *conn)
                .await?;
        let target = Uuid::parse_str(current["id"].as_str().context("undo target")?)?;
        let undone: Value = sqlx::query_scalar(&format!(
            r#"SELECT "{schema}"."op_undo_node"($1, $2, $3::jsonb)"#
        ))
        .bind(a_id)
        .bind(target)
        .bind(ctx("agent:t/1"))
        .fetch_one(&mut *conn)
        .await?;
        ensure!(undone["versioning"] == "versioned", "{label}: undo_node");
    } else {
        let stub = sqlx::query_scalar::<_, Value>(&format!(
            r#"SELECT "{schema}"."op_undo_node"($1, $2, $3::jsonb)"#
        ))
        .bind(a_id)
        .bind(Uuid::new_v4())
        .bind(ctx("agent:t/1"))
        .fetch_one(&mut *conn)
        .await
        .expect_err("current_only undo_node stub must fail");
        expect_state(&stub, ErrorCode::Unsupported);
    }

    // ---- staging (all 5 variants + replay + rollback) ----
    let session: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_begin_staging"($1, 60, 0, $2::jsonb)"#
    ))
    .bind(ws)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    let session_id = Uuid::parse_str(session["id"].as_str().context("session id")?)?;
    let staged: Value = sqlx::query_scalar(&format!(r#"SELECT "{schema}"."op_get_staging"($1)"#))
        .bind(session_id)
        .fetch_one(&mut *conn)
        .await?;
    ensure!(staged["status"] == "open", "{label}: get_staging");

    let mut ops = vec![
        json!({"op": "mkdir", "path": "/stage", "parents": false}),
        json!({"op": "write", "path": "/stage/a.txt", "revision": rev_inline("staged")}),
        json!({"op": "mkdir", "path": "/stage2", "parents": true}),
        json!({"op": "move", "source": "/stage/a.txt", "destination": "/stage2/b.txt"}),
        json!({"op": "write", "path": "/stage2/c.txt", "revision": rev_inline("c")}),
        json!({"op": "delete", "path": "/stage2/c.txt", "recursive": false}),
        json!({"op": "restore", "path": "/stage2/c.txt"}),
    ];
    for op in ops.drain(..) {
        sqlx::query_scalar::<_, Value>(&format!(
            r#"SELECT "{schema}"."op_append_staged"($1, $2, $3::jsonb, $4::jsonb)"#
        ))
        .bind(session_id)
        .bind(Uuid::new_v4())
        .bind(&op)
        .bind(ctx("agent:t/1"))
        .fetch_one(&mut *conn)
        .await
        .with_context(|| format!("append staged {op}"))?;
    }
    let commit: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_commit_staged"($1, $2::jsonb, NULL)"#
    ))
    .bind(session_id)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    ensure!(
        commit["operations"]
            .as_array()
            .is_some_and(|rows| rows.len() == 7),
        "{label}: commit_staged operations"
    );
    ensure!(
        resolve(conn, schema, ws, "/stage2/b.txt")
            .await?
            .is_object(),
        "{label}: staged move"
    );
    ensure!(
        resolve(conn, schema, ws, "/stage2/c.txt")
            .await?
            .is_object(),
        "{label}: staged restore"
    );
    let replay: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_commit_staged"($1, $2::jsonb, NULL)"#
    ))
    .bind(session_id)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    ensure!(replay == commit, "{label}: commit replay");

    // 失败整事务回滚：缺失父目录的 staged write 不得留下任何节点。
    let failing: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_begin_staging"($1, 60, 0, $2::jsonb)"#
    ))
    .bind(ws)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    let failing_id = Uuid::parse_str(failing["id"].as_str().context("failing id")?)?;
    sqlx::query_scalar::<_, Value>(&format!(
        r#"SELECT "{schema}"."op_append_staged"($1, $2, $3::jsonb, $4::jsonb)"#
    ))
    .bind(failing_id)
    .bind(Uuid::new_v4())
    .bind(json!({"op": "write", "path": "/missing/child.txt", "revision": rev_inline("x")}))
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    let failed_commit = sqlx::query_scalar::<_, Value>(&format!(
        r#"SELECT "{schema}"."op_commit_staged"($1, $2::jsonb, NULL)"#
    ))
    .bind(failing_id)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await
    .expect_err("commit with missing parent must fail");
    expect_state(&failed_commit, ErrorCode::NotFound);
    let still_open: Value =
        sqlx::query_scalar(&format!(r#"SELECT "{schema}"."op_get_staging"($1)"#))
            .bind(failing_id)
            .fetch_one(&mut *conn)
            .await?;
    ensure!(
        still_open["status"] == "open",
        "{label}: failed commit keeps session open"
    );
    sqlx::query(&format!(
        r#"SELECT "{schema}"."op_abort_staged"($1, NULL, $2::jsonb)"#
    ))
    .bind(failing_id)
    .bind(ctx("agent:t/1"))
    .execute(&mut *conn)
    .await?;

    // expire 分支：未到期的 expire 必须拒绝；越过 deadline 后落 aborted。
    let expiring: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_begin_staging"($1, 60, 0, $2::jsonb)"#
    ))
    .bind(ws)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    let expiring_id = Uuid::parse_str(expiring["id"].as_str().context("expiring id")?)?;
    let too_early = sqlx::query(&format!(
        r#"SELECT "{schema}"."op_abort_staged"($1, $2, $3::jsonb)"#
    ))
    .bind(expiring_id)
    .bind(Utc::now())
    .bind(ctx("agent:t/1"))
    .execute(&mut *conn)
    .await
    .expect_err("expire before the deadline must fail");
    expect_state(&too_early, ErrorCode::Conflict);
    sqlx::query(&format!(
        r#"SELECT "{schema}"."op_abort_staged"($1, $2, $3::jsonb)"#
    ))
    .bind(expiring_id)
    .bind(Utc::now() + Duration::seconds(120))
    .bind(ctx("agent:t/1"))
    .execute(&mut *conn)
    .await?;
    let expired: Value = sqlx::query_scalar(&format!(r#"SELECT "{schema}"."op_get_staging"($1)"#))
        .bind(expiring_id)
        .fetch_one(&mut *conn)
        .await?;
    ensure!(expired["status"] == "aborted", "{label}: staged expire");

    // ---- upload lifecycle ----
    let upload_id = Uuid::new_v4();
    let body = "upload-bytes";
    let hash = sha256_hex(body);
    let upload = json!({
        "id": upload_id,
        "workspace_id": ws,
        "path": "/uploaded.bin",
        "staging_key": format!("staging/{ws}/{upload_id}"),
        "expected_hash": hash,
        "expected_size": body.len(),
        "mime_type": "application/octet-stream",
        "base_revision_id": Value::Null,
        "expires_at": (Utc::now() + Duration::seconds(60)).to_rfc3339(),
    });
    let created: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_create_upload"($1::jsonb, $2::jsonb)"#
    ))
    .bind(&upload)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    ensure!(created["status"] == "pending", "{label}: create_upload");
    let fetched: Value = sqlx::query_scalar(&format!(r#"SELECT "{schema}"."op_get_upload"($1)"#))
        .bind(upload_id)
        .fetch_one(&mut *conn)
        .await?;
    ensure!(fetched["id"] == created["id"], "{label}: get_upload");
    let upload_rev = rev_external(&hash, body.len());
    let uploaded: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_commit_upload"($1, $2::jsonb, $3::jsonb)"#
    ))
    .bind(upload_id)
    .bind(&upload_rev)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    ensure!(uploaded["node_id"].is_string(), "{label}: commit_upload");
    if full {
        ensure!(
            uploaded["revision_id"].is_string(),
            "{label}: upload revision"
        );
        ensure!(uploaded.get("current_only_result").is_none());
    } else {
        ensure!(uploaded["revision_id"].is_null());
        ensure!(
            uploaded["current_only_result"]["node"]["name"] == "uploaded.bin",
            "{label}: upload receipt"
        );
    }
    let upload_replay: Value = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_commit_upload"($1, $2::jsonb, $3::jsonb)"#
    ))
    .bind(upload_id)
    .bind(&upload_rev)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    ensure!(upload_replay == uploaded, "{label}: upload replay");

    // upload abort/expire 分支 + 不存在 id 的负例。
    let abort_upload_id = Uuid::new_v4();
    let abort_upload = json!({
        "id": abort_upload_id,
        "workspace_id": ws,
        "path": "/abort-me.bin",
        "staging_key": format!("staging/{ws}/{abort_upload_id}"),
        "expected_hash": sha256_hex("abort"),
        "expected_size": 5,
        "mime_type": "application/octet-stream",
        "base_revision_id": Value::Null,
        "expires_at": (Utc::now() + Duration::seconds(60)).to_rfc3339(),
    });
    sqlx::query_scalar::<_, Value>(&format!(
        r#"SELECT "{schema}"."op_create_upload"($1::jsonb, $2::jsonb)"#
    ))
    .bind(&abort_upload)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    let too_early_upload = sqlx::query(&format!(
        r#"SELECT "{schema}"."op_abort_upload"($1, $2, $3::jsonb)"#
    ))
    .bind(abort_upload_id)
    .bind(Utc::now())
    .bind(ctx("agent:t/1"))
    .execute(&mut *conn)
    .await
    .expect_err("upload expire before deadline must fail");
    expect_state(&too_early_upload, ErrorCode::Conflict);
    sqlx::query(&format!(
        r#"SELECT "{schema}"."op_abort_upload"($1, $2, $3::jsonb)"#
    ))
    .bind(abort_upload_id)
    .bind(Utc::now() + Duration::seconds(120))
    .bind(ctx("agent:t/1"))
    .execute(&mut *conn)
    .await?;
    let aborted_upload: Value =
        sqlx::query_scalar(&format!(r#"SELECT "{schema}"."op_get_upload"($1)"#))
            .bind(abort_upload_id)
            .fetch_one(&mut *conn)
            .await?;
    ensure!(
        aborted_upload["status"] == "aborted",
        "{label}: upload expire"
    );
    let missing_upload =
        sqlx::query_scalar::<_, Value>(&format!(r#"SELECT "{schema}"."op_get_upload"($1)"#))
            .bind(Uuid::new_v4())
            .fetch_one(&mut *conn)
            .await
            .expect_err("unknown upload must fail");
    expect_state(&missing_upload, ErrorCode::NotFound);

    // ---- lease + referenced_object_keys ----
    let lease_id = Uuid::new_v4();
    let lease = json!({
        "id": lease_id,
        "workspace_id": ws,
        "content_key": format!("content/{hash}"),
        "expires_at": (Utc::now() + Duration::seconds(60)).to_rfc3339(),
        "created_at": Utc::now().to_rfc3339(),
    });
    sqlx::query(&format!(
        r#"SELECT "{schema}"."op_acquire_lease"($1::jsonb, $2::jsonb)"#
    ))
    .bind(&lease)
    .bind(ctx("agent:t/1"))
    .execute(&mut *conn)
    .await?;
    sqlx::query(&format!(
        r#"SELECT "{schema}"."op_acquire_lease"($1::jsonb, $2::jsonb)"#
    ))
    .bind(&lease)
    .bind(ctx("agent:t/1"))
    .execute(&mut *conn)
    .await
    .context("lease replay must succeed")?;
    let keys: Vec<String> = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_referenced_object_keys"($1, $2)"#
    ))
    .bind(vec![
        format!("content/{hash}"),
        "content/absent".to_string(),
    ])
    .bind(Utc::now())
    .fetch_one(&mut *conn)
    .await?;
    ensure!(
        keys == vec![format!("content/{hash}")],
        "{label}: referenced keys via lease"
    );
    sqlx::query(&format!(
        r#"SELECT "{schema}"."op_release_lease"($1, $2::jsonb)"#
    ))
    .bind(lease_id)
    .bind(ctx("agent:t/1"))
    .execute(&mut *conn)
    .await?;

    // ---- undo_to (full only) ----
    if full {
        let watermark: Value = sqlx::query_scalar(&format!(
            r#"SELECT "{schema}"."op_query_ops"($1, $2::jsonb)"#
        ))
        .bind(ws)
        .bind(json!({"limit": 1}))
        .fetch_one(&mut *conn)
        .await?;
        let watermark_id = watermark
            .as_array()
            .and_then(|rows| rows.first())
            .and_then(|row| row["log_id"].as_str())
            .context("watermark")?;
        let doomed = create_node(
            conn,
            schema,
            ws,
            None,
            "doomed.txt",
            "file",
            Some(rev_inline("doomed")),
            &ctx("agent:t/1"),
            None,
        )
        .await?;
        let _ = doomed;
        let batch_key = format!("undo-{}", Uuid::new_v4());
        let report: Value = sqlx::query_scalar(&format!(
            r#"SELECT "{schema}"."op_undo_to"($1, $2, 'skip', $3::jsonb)"#
        ))
        .bind(ws)
        .bind(Uuid::parse_str(watermark_id)?)
        .bind(ctx_key("agent:t/1", &batch_key))
        .fetch_one(&mut *conn)
        .await?;
        ensure!(report["completed"] == true, "{label}: undo_to");
        resolve_missing(conn, schema, ws, "/doomed.txt").await?;
        let replay: Value = sqlx::query_scalar(&format!(
            r#"SELECT "{schema}"."op_undo_to"($1, $2, 'skip', $3::jsonb)"#
        ))
        .bind(ws)
        .bind(Uuid::parse_str(watermark_id)?)
        .bind(ctx_key("agent:t/1", &batch_key))
        .fetch_one(&mut *conn)
        .await?;
        ensure!(replay == report, "{label}: undo_to replay");
    }

    // ---- referenced_object_keys：current_only tombstone 保护 ----
    let tomb_body = "tombstone-body";
    let tomb_hash = sha256_hex(tomb_body);
    let tomb = create_node(
        conn,
        schema,
        ws,
        None,
        "tomb.bin",
        "file",
        Some(rev_external(&tomb_hash, tomb_body.len())),
        &ctx("agent:t/1"),
        None,
    )
    .await?;
    let tomb_id = Uuid::parse_str(tomb["id"].as_str().context("tomb id")?)?;
    let _: i64 = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_soft_delete"($1, false, $2::jsonb)"#
    ))
    .bind(tomb_id)
    .bind(ctx("agent:t/1"))
    .fetch_one(&mut *conn)
    .await?;
    let tomb_keys: Vec<String> = sqlx::query_scalar(&format!(
        r#"SELECT "{schema}"."op_referenced_object_keys"($1, $2)"#
    ))
    .bind(vec![format!("content/{tomb_hash}")])
    .bind(Utc::now())
    .fetch_one(&mut *conn)
    .await?;
    ensure!(
        tomb_keys == vec![format!("content/{tomb_hash}")],
        "{label}: tombstone content key must stay referenced"
    );

    // ---- grep cycle detection (fail-closed) ----
    let cyc = create_node(
        conn,
        schema,
        ws,
        None,
        "cyc",
        "directory",
        None,
        &ctx("agent:t/1"),
        None,
    )
    .await?;
    let cyc_id = Uuid::parse_str(cyc["id"].as_str().context("cyc id")?)?;
    let child = create_node(
        conn,
        schema,
        ws,
        Some(cyc_id),
        "child",
        "directory",
        None,
        &ctx("agent:t/1"),
        None,
    )
    .await?;
    let child_id = Uuid::parse_str(child["id"].as_str().context("child id")?)?;
    let update = format!(
        "UPDATE {} SET {} = $1 WHERE id = $2",
        arm.nodes_qualified, arm.parent_col
    );
    sqlx::query(&update)
        .bind(child_id)
        .bind(cyc_id)
        .execute(&mut *conn)
        .await?;
    let cycle_hit = sqlx::query_scalar::<_, Value>(&format!(
        r#"SELECT "{schema}"."op_grep"($1, $2, 'x', false, 10, NULL)"#
    ))
    .bind(ws)
    .bind(cyc_id)
    .fetch_one(&mut *conn)
    .await
    .expect_err("grep on a cycle must fail closed");
    expect_state(&cycle_hit, ErrorCode::Internal);
    sqlx::query(&format!(
        "UPDATE {} SET {} = NULL WHERE id = $1",
        arm.nodes_qualified, arm.parent_col
    ))
    .bind(cyc_id)
    .execute(&mut *conn)
    .await?;

    // ---- 反向：撤销单列必需权限 → PG 42501（仅 bound-full） ----
    if label == "bound-full" {
        let revision = arm
            .revision_qualified
            .as_ref()
            .context("bound revision table")?;
        let hash_col = arm.content_hash_col.as_ref().context("content_hash col")?;
        admin
            .execute(format!(r"REVOKE INSERT ({hash_col}) ON {revision} FROM {ROLE}").as_str())
            .await?;
        let denied = create_node(
            conn,
            schema,
            ws,
            None,
            "denied.txt",
            "file",
            Some(rev_inline("denied")),
            &ctx("agent:t/1"),
            None,
        )
        .await
        .expect_err("revoked column must fail closed");
        let sqlx_err = denied
            .downcast_ref::<sqlx::Error>()
            .context("expected a PostgreSQL error")?;
        let state = sqlx_err
            .as_database_error()
            .and_then(sqlx::error::DatabaseError::code)
            .map(std::borrow::Cow::into_owned)
            .unwrap_or_default();
        ensure!(
            state == "42501",
            "{label}: expected PG 42501 after revoking {hash_col}, got {state}: {denied}"
        );
        admin
            .execute(format!(r"GRANT INSERT ({hash_col}) ON {revision} TO {ROLE}").as_str())
            .await?;
    }
    Ok(())
}
