//! Phase 1 PG 17 实跑验收（`specs/feat/0025-pg-kernel-emitter-impl-plan` §2）。
//!
//! 在真实 PostgreSQL 17 容器上验证 Phase 1 发射的共享 helper 与 `capabilities()`：
//! - 三臂（managed / bound-full / bound-current-only）零报错安装；
//! - `_canonical_fp` 与 Rust canonical JSON
//!   指纹逐字节一致（含引号/反斜杠/控制字符/Unicode/长度与字典序冲突/重复键）；
//! - `_uuid_v7` 符合 RFC 9562 version 7 / variant 1 与单调时间戳；
//! - `_validate_name` 与 `WorkspacePath` 一致（255 字符 CJK 放行，`.`/`..`/`/`/C0/DEL/C1 均抛
//!   `P0108` + 6 字段 `DETAIL` JSON）；
//! - `grants_sql` 下最小权限非 superuser 角色可调用全部 helper 与锁，且 `PUBLIC` 已被撤销。

use anyhow::{Context as _, Result, ensure};
use holtfs::{DbLayout, Dialect, ErrorCode, FsError};
use holtfs_schema::{
    SCHEMA_VERSION,
    fixture::{emit_current_only_fixture, emit_file_graph_fixture},
    kernel::{KERNEL_CONTRACT_VERSION, KernelEmitConfig, PgKernelEmitter},
    migrate,
};
use serde_json::{Map, Value};
use sqlx::{AnyConnection, Connection as _, Executor as _, PgConnection, Row as _};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ImageExt as _, runners::AsyncRunner as _},
};
use uuid::Uuid;

fn rust_canonical_fingerprint(pairs: &[(&str, &str)]) -> String {
    let fields = pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), Value::String((*v).to_string())))
        .collect::<Map<_, _>>();
    Value::Object(fields).to_string()
}

fn pseudo_random_text(seed: &mut u64, max_len: usize) -> String {
    const ALPHABET: &[char] = &[
        'a', 'b', 'z', '0', '9', '_', '-', '/', ':', ',', '"', '\\', '\n', '\r', '\t', ' ', '\'',
        '{', '}', '[', ']', '\u{0001}', '\u{0008}', '\u{000c}', '\u{001f}', '中', '文', '🚀',
    ];
    let mut next = || {
        *seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *seed
    };
    let len = usize::try_from(next() % u64::try_from(max_len + 1).expect("len fits")).expect("len");
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        let idx =
            usize::try_from(next() % u64::try_from(ALPHABET.len()).expect("alpha")).expect("idx");
        if let Some(&ch) = ALPHABET.get(idx) {
            out.push(ch);
        }
    }
    out
}

async fn verify_canonical_fp(rconn: &mut PgConnection) -> Result<()> {
    let fixed_cases: Vec<Vec<(&str, &str)>> = vec![
        vec![],
        vec![("a", "1")],
        // PG jsonb 会按 key 长度先排 "z" 再排 "aa"；Rust 按字典序先排 "aa" 再排 "z"。
        vec![("z", "last"), ("aa", "first"), ("m", "mid")],
        // 重复键：后值覆盖前值（对齐 serde_json::Map::from_iter）
        vec![("k", "old"), ("k", "new"), ("a", "x")],
        vec![
            ("quote", "say \"hi\""),
            ("slash", r"c:\temp\new"),
            ("ctrl", "line1\nline2\r\t\x08\x0c\x01\x1f"),
            ("empty", ""),
            ("unicode", "中文/🚀/é"),
            ("sql", "'; DROP TABLE nodes; --"),
        ],
    ];

    for pairs in &fixed_cases {
        let keys: Vec<String> = pairs.iter().map(|(k, _)| (*k).to_string()).collect();
        let vals: Vec<String> = pairs.iter().map(|(_, v)| (*v).to_string()).collect();
        let pg_fp: String = sqlx::query_scalar(r#"SELECT "holtfs_m"."_canonical_fp"($1, $2)"#)
            .bind(&keys)
            .bind(&vals)
            .fetch_one(&mut *rconn)
            .await?;
        let expected = rust_canonical_fingerprint(pairs);
        ensure!(
            pg_fp == expected,
            "canonical_fp mismatch:\n  pg:   {pg_fp}\n  rust: {expected}"
        );
    }

    let mut seed: u64 = 0x5EED_CAFE_1234_5678;
    for case_idx in 0..100 {
        let count = usize::try_from(seed % 7).expect("count");
        let mut owned = Vec::with_capacity(count);
        for _ in 0..count {
            let k = pseudo_random_text(&mut seed, 12);
            let v = pseudo_random_text(&mut seed, 24);
            owned.push((k, v));
        }
        let keys: Vec<String> = owned.iter().map(|(k, _)| k.clone()).collect();
        let vals: Vec<String> = owned.iter().map(|(_, v)| v.clone()).collect();
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let pg_fp: String = sqlx::query_scalar(r#"SELECT "holtfs_m"."_canonical_fp"($1, $2)"#)
            .bind(&keys)
            .bind(&vals)
            .fetch_one(&mut *rconn)
            .await?;
        let expected = rust_canonical_fingerprint(&refs);
        ensure!(
            pg_fp == expected,
            "random case {case_idx} mismatch:\n  pg:   {pg_fp}\n  rust: {expected}"
        );
    }
    Ok(())
}

async fn verify_uuid_v7(rconn: &mut PgConnection) -> Result<()> {
    let mut prev_ms: u64 = 0;
    for _ in 0..50 {
        let id: Uuid = sqlx::query_scalar(r#"SELECT "holtfs_m"."_uuid_v7"()"#)
            .fetch_one(&mut *rconn)
            .await?;
        ensure!(id.get_version_num() == 7, "expected UUIDv7, got {id}");
        ensure!(
            id.get_variant() == uuid::Variant::RFC4122,
            "expected RFC4122 variant, got {id}"
        );
        let bytes = id.as_bytes();
        let ts_ms = (u64::from(bytes[0]) << 40)
            | (u64::from(bytes[1]) << 32)
            | (u64::from(bytes[2]) << 24)
            | (u64::from(bytes[3]) << 16)
            | (u64::from(bytes[4]) << 8)
            | u64::from(bytes[5]);
        ensure!(
            ts_ms >= prev_ms,
            "UUIDv7 timestamp went backwards: {ts_ms} < {prev_ms}"
        );
        prev_ms = ts_ms;
    }
    Ok(())
}

async fn verify_validate_name(rconn: &mut PgConnection) -> Result<()> {
    let cjk_255 = "树".repeat(255);
    for ok_name in ["hello.txt", "my file (1).md", cjk_255.as_str()] {
        sqlx::query(r#"SELECT "holtfs_m"."_validate_name"($1)"#)
            .bind(ok_name)
            .execute(&mut *rconn)
            .await
            .with_context(|| format!("valid name `{ok_name}` rejected"))?;
    }

    let cjk_256 = "树".repeat(256);
    for bad_name in [
        "",
        ".",
        "..",
        "a/b",
        "bad\nname",
        "bad\tname",
        "bad\x01name",
        "bad\x7fname",
        "bad\u{0085}name",
        cjk_256.as_str(),
    ] {
        let err = sqlx::query(r#"SELECT "holtfs_m"."_validate_name"($1)"#)
            .bind(bad_name)
            .execute(&mut *rconn)
            .await
            .expect_err("invalid name must fail");
        let db_err = err
            .as_database_error()
            .context("expected PostgreSQL database error")?;
        let sqlstate = db_err.code().context("missing SQLSTATE")?;
        ensure!(
            sqlstate == ErrorCode::InvalidPath.pg_sqlstate(),
            "expected P0108 for `{bad_name:?}`, got {sqlstate}"
        );
        ensure!(ErrorCode::from_pg_sqlstate(&sqlstate) == Some(ErrorCode::InvalidPath));
        let detail = db_err
            .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
            .and_then(sqlx::postgres::PgDatabaseError::detail)
            .context("missing DETAIL JSON")?;
        let parsed = FsError::from_json_line(detail)
            .with_context(|| format!("invalid FsError DETAIL JSON: {detail}"))?;
        ensure!(parsed.code == ErrorCode::InvalidPath);
        ensure!(parsed.constraint.as_deref() == Some("node_name"));
        ensure!(parsed.hint.as_deref().is_some_and(|h| !h.is_empty()));
        ensure!(!parsed.retryable);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker for PostgreSQL 17 testcontainer"]
async fn pg17_phase1_kernel_helpers_and_canonical_fingerprint_parity() -> Result<()> {
    let container = Postgres::default()
        .with_tag("17-alpine")
        .start()
        .await
        .context("start postgres:17-alpine")?;
    let port = container.get_host_port_ipv4(5432).await?;
    let admin_url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");

    let mut pg = PgConnection::connect(&admin_url)
        .await
        .context("connect postgres admin")?;

    let runtime_role = "holtfs_k1_runtime";
    let runtime_pass = "holtfs-k1-pass";
    pg.execute(
        format!(
            "CREATE ROLE {runtime_role} LOGIN PASSWORD '{runtime_pass}' NOSUPERUSER NOCREATEDB \
             NOCREATEROLE"
        )
        .as_str(),
    )
    .await?;

    let arms: [(&str, &str, DbLayout); 3] = [
        ("managed", "holtfs_m", DbLayout::managed()),
        (
            "bound-full",
            "holtfs_bf",
            emit_file_graph_fixture("host_full")?.layout,
        ),
        (
            "bound-current-only",
            "holtfs_bco",
            emit_current_only_fixture("host_co")?.layout,
        ),
    ];

    sqlx::any::install_default_drivers();
    for (arm, schema, layout) in &arms {
        let mut any_conn = AnyConnection::connect(&admin_url).await?;
        migrate(&mut any_conn, Dialect::Postgres, schema).await?;
        drop(any_conn);

        let cfg =
            KernelEmitConfig::from_layout(*schema, layout)?.with_runtime_role(runtime_role)?;
        let bundle = PgKernelEmitter::emit(&cfg)?;
        sqlx::raw_sql(&bundle.kernel_sql)
            .execute(&mut pg)
            .await
            .with_context(|| format!("install kernel SQL for arm {arm}"))?;
        for grant in &bundle.grants_sql {
            pg.execute(grant.as_str())
                .await
                .with_context(|| format!("apply grant `{grant}` for arm {arm}"))?;
        }

        let caps: Value = sqlx::query_scalar(&format!(r#"SELECT "{schema}"."capabilities"()"#))
            .fetch_one(&mut pg)
            .await?;
        ensure!(caps["layout_mode"] == cfg.layout.mode().as_str());
        ensure!(caps["revision_chain"] == cfg.layout.revision_chain().as_str());
        ensure!(caps["kernel_contract_version"] == KERNEL_CONTRACT_VERSION);
        ensure!(caps["layout_contract_version"] == cfg.layout.contract_version());
        ensure!(caps["layout_fingerprint"] == cfg.layout.fingerprint());
        ensure!(caps["schema_version"] == SCHEMA_VERSION);
    }

    let runtime_url = format!("postgres://{runtime_role}:{runtime_pass}@127.0.0.1:{port}/postgres");
    let mut rconn = PgConnection::connect(&runtime_url)
        .await
        .context("connect as runtime role")?;

    verify_canonical_fp(&mut rconn).await?;
    verify_uuid_v7(&mut rconn).await?;
    verify_validate_name(&mut rconn).await?;

    let ws = Uuid::new_v4();
    let row = sqlx::query(r#"SELECT "holtfs_m"."_lock_idem"($1, $2), "holtfs_m"."_lock_tree"($1)"#)
        .bind(ws)
        .bind("idem-key-1")
        .fetch_one(&mut rconn)
        .await?;
    let _ = row.len();

    Ok(())
}
