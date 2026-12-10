//! Phase 1 静态安全门禁、查列 fail-fast 与跨实现一致性测试（0025 §2）。

use holtfs_core::{
    Dialect, ErrorCode, capabilities::RevisionChain, contract::UseContext, layout::DbLayout,
};
use sha2::{Digest as _, Sha256};

use super::{
    EmittedKernelBundle, KERNEL_CONTRACT_VERSION, KernelEmitConfig, PgKernelEmitter, TableRefs,
    canonicalize_sql,
    install::{PgKernelControlRecord, render_control_upsert_sql},
};
use crate::fixture::{emit_current_only_fixture, emit_file_graph_fixture};

/// 剥离 SQL 注释与单引号字符串字面量，便于做零动态 SQL 静态扫描。
fn strip_sql_comments_and_strings(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < bytes.len() {
        let Some(&b) = bytes.get(i) else {
            break;
        };
        // 单行注释 `-- ... \n`
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes.get(i) != Some(&b'\n') {
                i += 1;
            }
            continue;
        }
        // 块注释 `/* ... */`
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len()
                && !(bytes.get(i) == Some(&b'*') && bytes.get(i + 1) == Some(&b'/'))
            {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push(' ');
            continue;
        }
        // 单引号字符串字面量（含 E'...'）
        if b == b'\'' {
            let escaped = i > 0 && matches!(bytes.get(i - 1), Some(b'E' | b'e'));
            i += 1;
            while i < bytes.len() {
                match bytes.get(i) {
                    Some(b'\\') if escaped => {
                        i = (i + 2).min(bytes.len());
                    }
                    Some(b'\'') => {
                        if bytes.get(i + 1) == Some(&b'\'') {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    }
                    _ => i += 1,
                }
            }
            out.push_str("''");
            continue;
        }
        out.push(char::from(b));
        i += 1;
    }
    out
}

fn assert_static_security_gates(bundle: &EmittedKernelBundle, schema: &str) {
    let stripped = strip_sql_comments_and_strings(&bundle.kernel_sql);
    let upper = stripped.to_uppercase();

    // 门禁 1：零动态 SQL、零 SELECT * / RETURNING *
    assert!(
        !upper.contains("EXECUTE "),
        "dynamic SQL EXECUTE found in emitted kernel"
    );
    assert!(
        !upper.contains("FORMAT("),
        "format() call found in emitted kernel"
    );
    assert!(
        !upper.contains("SELECT *"),
        "SELECT * found in emitted kernel"
    );
    assert!(
        !upper.contains("RETURNING *"),
        "RETURNING * found in emitted kernel"
    );

    // 全部函数均为 SECURITY INVOKER + 空 search_path，严禁 SECURITY DEFINER
    assert!(
        !upper.contains("SECURITY DEFINER"),
        "SECURITY DEFINER is forbidden (Red Line 7)"
    );
    let fn_count = upper.matches("CREATE OR REPLACE FUNCTION").count();
    assert_eq!(fn_count, bundle.functions.len());
    assert_eq!(
        upper.matches("SECURITY INVOKER").count(),
        fn_count,
        "every function must declare SECURITY INVOKER"
    );
    assert_eq!(
        upper.matches("SET SEARCH_PATH = ''").count(),
        fn_count,
        "every function must set empty search_path"
    );

    // 所有自定义 schema 限定引用均应加双引号（不能出现裸 `{schema}.`）
    let unquoted_schema_prefix = format!("{schema}.");
    assert!(
        !stripped.contains(&unquoted_schema_prefix),
        "unquoted schema prefix `{unquoted_schema_prefix}` found in kernel SQL"
    );
}

fn three_arm_configs(schema: &str, role: Option<&str>) -> Vec<(&'static str, KernelEmitConfig)> {
    let managed = DbLayout::managed();
    let bound_full = emit_file_graph_fixture("host_full")
        .expect("bound-full fixture")
        .layout;
    let bound_co = emit_current_only_fixture("host_co")
        .expect("bound-current-only fixture")
        .layout;

    [
        ("managed", managed),
        ("bound-full", bound_full),
        ("bound-current-only", bound_co),
    ]
    .into_iter()
    .map(|(arm, layout)| {
        let mut cfg = KernelEmitConfig::from_layout(schema, &layout).expect("valid layout");
        if let Some(r) = role {
            cfg = cfg.with_runtime_role(r).expect("valid role");
        }
        (arm, cfg)
    })
    .collect()
}

#[test]
fn static_security_gates_pass_for_all_three_arms() {
    for (arm, cfg) in three_arm_configs("holtfs", Some("holtfs_runtime")) {
        let bundle = PgKernelEmitter::emit(&cfg).expect("emit kernel");
        assert_static_security_gates(&bundle, "holtfs");
        assert_eq!(bundle.kernel_sql_sha256.len(), 64, "arm={arm}");
        assert!(
            !bundle.grants_sql.is_empty(),
            "grants_sql must be emitted when runtime_role is set ({arm})"
        );
        // 确定性：重复发射逐字节一致
        let second = PgKernelEmitter::emit(&cfg).expect("re-emit kernel");
        assert_eq!(bundle.kernel_sql, second.kernel_sql, "arm={arm}");
        assert_eq!(
            bundle.kernel_sql_sha256, second.kernel_sql_sha256,
            "arm={arm}"
        );
    }
}

#[test]
fn parameterized_schema_and_role_are_quoted_everywhere() {
    for (arm, cfg) in three_arm_configs("custom_fs_ns", Some("app_runtime_role")) {
        let bundle = PgKernelEmitter::emit(&cfg).expect("emit with custom schema/role");
        assert_static_security_gates(&bundle, "custom_fs_ns");
        assert!(
            bundle
                .kernel_sql
                .contains(r#""custom_fs_ns"."capabilities""#),
            "arm={arm}"
        );
        assert!(
            bundle
                .grants_sql
                .iter()
                .all(|stmt| stmt.contains(r#""custom_fs_ns""#)),
            "all grants must reference parameterized schema ({arm})"
        );
        assert!(
            bundle
                .grants_sql
                .iter()
                .any(|stmt| stmt.contains(r#""app_runtime_role""#)),
            "grants must target parameterized runtime_role ({arm})"
        );
    }

    let invalid_schema = KernelEmitConfig::from_layout("bad;schema", &DbLayout::managed());
    assert!(invalid_schema.is_err());

    let invalid_role = KernelEmitConfig::from_layout("holtfs", &DbLayout::managed())
        .expect("valid schema")
        .with_runtime_role("bad role");
    assert!(invalid_role.is_err());
}

#[test]
fn lock_keys_match_postgres_adapter_convention() {
    let cfg = KernelEmitConfig::from_layout("holtfs", &DbLayout::managed()).expect("valid");
    let bundle = PgKernelEmitter::emit(&cfg).expect("emit");
    assert!(
        bundle.kernel_sql.contains("p_ws::text || ':' || p_key"),
        "idem lock key must match `{{workspace_id}}:{{key}}`"
    );
    assert!(
        bundle.kernel_sql.contains("'tree:' || p_ws::text"),
        "tree lock key must match `tree:{{workspace_id}}`"
    );
    assert!(
        !bundle.kernel_sql.contains("holtfs:tree:") && !bundle.kernel_sql.contains("holtfs:idem:"),
        "prototype lock keys must never be emitted"
    );
}

#[test]
fn default_hints_cover_all_error_codes() {
    let cfg = KernelEmitConfig::from_layout("holtfs", &DbLayout::managed()).expect("valid");
    let bundle = PgKernelEmitter::emit(&cfg).expect("emit");
    for code in ErrorCode::ALL {
        let needle = format!("WHEN '{}'", code.as_str());
        assert!(
            bundle.kernel_sql.contains(&needle),
            "_default_hint missing case for `{code}`"
        );
    }
    assert!(bundle.kernel_sql.contains(&format!(
        "'kernel_contract_version', {KERNEL_CONTRACT_VERSION}"
    )));
}

#[test]
fn table_refs_fail_fast_on_unknown_or_cross_profile_columns() {
    let co_layout = emit_current_only_fixture("host_co")
        .expect("bound-current-only fixture")
        .layout
        .validate(Dialect::Postgres)
        .expect("valid current_only layout");
    let mut refs = TableRefs::compile("holtfs", &co_layout).expect("compile current_only refs");
    assert_eq!(refs.profile(), RevisionChain::CurrentOnly);
    assert!(refs.revisions().is_none());
    assert!(refs.revision_metadata().is_none());

    // current_only 内容列正常解析为物理列名
    assert_eq!(
        refs.nodes().col("content_text").expect("content_text"),
        r#""content""#
    );
    assert_eq!(refs.nodes().col("name").expect("name"), r#""basename""#);

    // 未知列或 full-only revisions 列在 nodes 上 fail-fast 返回 Internal
    let unknown = refs
        .nodes()
        .col("nonexistent_col")
        .expect_err("unknown column must fail");
    assert_eq!(unknown.code, ErrorCode::Internal);

    let full_only = refs
        .nodes()
        .col("status")
        .expect_err("revision status is not a current_only nodes column");
    assert_eq!(full_only.code, ErrorCode::Internal);

    // 投影自动登记 SELECT usage
    let nodes = refs.nodes().clone();
    let proj = nodes
        .partial_projection(refs.usage_mut(), Some("n"), &["id", "name", "content_text"])
        .expect("partial projection");
    assert_eq!(
        proj,
        r#"n."id" AS "id", n."basename" AS "name", n."content" AS "content_text""#
    );
    let usage = refs.into_usage();
    let nodes_usage = usage.get("nodes").expect("nodes usage recorded");
    assert!(nodes_usage.get("name").expect("name").select);
    assert!(
        nodes_usage
            .get("content_text")
            .expect("content_text")
            .select
    );

    // record 同样拒绝未知列
    let mut usage2 = super::ColumnUsageMap::new();
    let bad_record = nodes
        .record(&mut usage2, UseContext::Update, &["ghost"])
        .expect_err("ghost column usage must fail");
    assert_eq!(bad_record.code, ErrorCode::Internal);
}

// ---------- Phase 2：column_usage 与 ContractDescriptor manifest 机械核对 ----------

/// 与 `plan.rs` 同款核对：发射器触达的每个 `(table, column, privilege)` 必须与
/// descriptor 按 profile 聚合的 manifest 逐表逐列完全一致；档位外的 file_graph 表
/// （current_only 的 revisions / revision_metadata）必须零触达。
#[test]
fn column_usage_matches_descriptor_manifest_for_all_arms() {
    use std::collections::BTreeMap;

    use holtfs_core::contract::{ColumnUse, table_for};

    for (arm, cfg) in three_arm_configs("holtfs", Some("holtfs_runtime")) {
        let profile = cfg.layout.revision_chain();
        let bundle = PgKernelEmitter::emit(&cfg).expect("emit kernel");
        let usage: BTreeMap<(&str, &str), ColumnUse> = bundle
            .column_usage
            .iter()
            .flat_map(|(table, cols)| cols.iter().map(move |(col, use_)| ((*table, *col), *use_)))
            .collect();

        for table_name in [
            "nodes",
            "revisions",
            "revision_metadata",
            "op_log",
            "staging_sessions",
            "staged_ops",
            "upload_requests",
            "object_leases",
        ] {
            let Some(table) = table_for(table_name, profile) else {
                let touched: Vec<_> = usage
                    .keys()
                    .filter(|(table, _)| *table == table_name)
                    .collect();
                assert!(
                    touched.is_empty(),
                    "arm={arm}: profile-outside table {table_name} was touched: {touched:?}"
                );
                continue;
            };
            for column in table.columns {
                let rendered = usage
                    .get(&(table_name, column.name))
                    .copied()
                    .unwrap_or_else(|| ColumnUse::new(false, false, false));
                assert_eq!(
                    rendered, column.usage,
                    "arm={arm}: {table_name}.{} usage mismatch (emitter={rendered:?} \
                     descriptor={:?})",
                    column.name, column.usage
                );
            }
        }
        // 反向：不得触达 descriptor 之外的列。
        for (table_name, column) in usage.keys() {
            let descriptor = table_for(table_name, profile).unwrap_or_else(|| {
                panic!("arm={arm}: usage references unknown table {table_name}")
            });
            assert!(
                descriptor.column(column).is_some(),
                "arm={arm}: usage references unknown column {table_name}.{column}"
            );
        }
    }
}

// ---------- Phase 2：函数级 golden 快照对比 ----------

fn parse_function_blocks(sql: &str) -> std::collections::BTreeMap<String, String> {
    use sha2::{Digest as _, Sha256};

    let marker = "CREATE OR REPLACE FUNCTION ";
    let mut out = std::collections::BTreeMap::new();
    let mut rest = sql;
    while let Some(start) = rest.find(marker) {
        let after = &rest[start + marker.len()..];
        let Some(paren) = after.find('(') else {
            break;
        };
        let name_part = &after[..paren];
        let name = name_part
            .rsplit('"')
            .nth(1)
            .unwrap_or(name_part)
            .to_string();
        let next = rest[start + 1..]
            .find(marker)
            .map_or(rest.len(), |offset| start + 1 + offset);
        let block = &rest[start..next];
        let digest = Sha256::digest(block.as_bytes());
        let hex = digest.iter().fold(String::new(), |mut acc, byte| {
            use std::fmt::Write as _;
            let _ = write!(acc, "{byte:02x}");
            acc
        });
        out.insert(name, hex);
        rest = &rest[next..];
    }
    out
}

#[test]
fn phase2_function_level_golden_snapshot_is_stable() {
    let mut all = std::collections::BTreeMap::new();
    for (arm, cfg) in three_arm_configs("holtfs", Some("holtfs_runtime")) {
        let bundle = PgKernelEmitter::emit(&cfg).expect("emit kernel");
        assert_eq!(
            bundle.public_function_count(),
            31,
            "arm={arm}: public function count drifted"
        );
        all.insert(arm.to_string(), parse_function_blocks(&bundle.kernel_sql));
    }
    let actual = format!(
        "{}\n",
        serde_json::to_string_pretty(&all).expect("serialize golden")
    );
    let expected = include_str!("../../tests/golden/kernel_phase2_functions.json");
    assert_eq!(
        actual, expected,
        "Phase 2 golden snapshot drifted; review the per-function SQL diff"
    );
}

/// `current_only` 臂绝不编译任何引用 `revisions` / `revision_metadata` 的 SQL。
#[test]
fn current_only_arm_never_references_revision_tables() {
    let layout = emit_current_only_fixture("host_co")
        .expect("bound-current-only fixture")
        .layout;
    let cfg = KernelEmitConfig::from_layout("holtfs", &layout).expect("valid layout");
    let bundle = PgKernelEmitter::emit(&cfg).expect("emit kernel");
    for table in ["revisions", "revision_metadata"] {
        let needle = format!("\"{table}\"");
        assert!(
            !bundle.kernel_sql.contains(&needle),
            "current_only kernel must not reference {needle}"
        );
        assert!(
            !bundle.column_usage.contains_key(table),
            "current_only column_usage must not touch {table}"
        );
    }
}

// ---------- Phase 3：函数体 checksum 与控制面载荷确定性 ----------

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut acc, byte| {
            use std::fmt::Write as _;
            let _ = write!(acc, "{byte:02x}");
            acc
        })
}

fn extract_body(sql: &str) -> &str {
    const DELIMITER: &str = "$holtfs$";
    let open = sql.find(DELIMITER).expect("opening delimiter");
    let start = open + DELIMITER.len();
    let close = sql[start..].find(DELIMITER).expect("closing delimiter");
    &sql[start..start + close]
}

#[test]
fn emitted_function_body_checksums_are_deterministic_and_match_kernel_sql() {
    for (arm, cfg) in three_arm_configs("holtfs", Some("holtfs_runtime")) {
        let first = PgKernelEmitter::emit(&cfg).expect("emit kernel");
        let second = PgKernelEmitter::emit(&cfg).expect("re-emit kernel");
        assert_eq!(first.functions.len(), second.functions.len(), "arm={arm}");
        for (left, right) in first.functions.iter().zip(second.functions.iter()) {
            assert_eq!(left.name, right.name, "arm={arm}");
            assert_eq!(left.body_sha256, right.body_sha256, "arm={arm}");
            assert_eq!(left.sql, right.sql, "arm={arm}");
            assert_eq!(left.body_sha256.len(), 64, "arm={arm}: not a sha256 hex");
            assert_eq!(
                left.body_sha256,
                sha256_hex(canonicalize_sql(extract_body(&left.sql)).as_bytes()),
                "arm={arm}: body checksum must hash the canonical `$holtfs$` body"
            );
            assert!(
                left.sql.starts_with("CREATE OR REPLACE FUNCTION "),
                "arm={arm}: per-function sql must be a single CREATE OR REPLACE FUNCTION"
            );
            assert_eq!(
                left.sql.matches("CREATE OR REPLACE FUNCTION").count(),
                1,
                "arm={arm}: per-function sql must contain exactly one statement"
            );
        }
        // 每个 per-function sql 都必须是 kernel_sql 的逐字节子串，保证安装与整体
        // checksum 来自同一份文本。
        for function in &first.functions {
            assert!(
                first.kernel_sql.contains(&function.sql),
                "arm={arm}: {} is not embedded verbatim in kernel_sql",
                function.name
            );
        }
    }
}

#[test]
fn control_upsert_sql_is_deterministic_and_carries_the_expected_record() {
    for (arm, cfg) in three_arm_configs("holtfs", Some("holtfs_runtime")) {
        let bundle = PgKernelEmitter::emit(&cfg).expect("emit kernel");
        let first = render_control_upsert_sql("holtfs", &bundle, &cfg).expect("render control");
        let second = render_control_upsert_sql("holtfs", &bundle, &cfg).expect("re-render");
        assert_eq!(
            first, second,
            "arm={arm}: control SQL must be deterministic"
        );
        assert!(
            first.starts_with("INSERT INTO \"holtfs\".\"control\""),
            "arm={arm}: unexpected control SQL shape: {first}"
        );
        assert!(first.contains("'pg_kernel'"), "arm={arm}");
        assert!(
            first.contains(&bundle.kernel_sql_sha256),
            "arm={arm}: kernel checksum missing from control row"
        );
        assert!(
            first.contains(&format!("\"function_count\":{}", bundle.functions.len())),
            "arm={arm}: function_count missing from control row"
        );
        assert!(
            first.contains(&format!(
                "\"kernel_contract_version\":{KERNEL_CONTRACT_VERSION}"
            )),
            "arm={arm}"
        );
        assert!(
            first.contains(&format!(
                "\"layout_mode\":\"{}\"",
                cfg.layout.mode().as_str()
            )),
            "arm={arm}"
        );
        assert!(
            first.contains(&format!(
                "\"revision_chain\":\"{}\"",
                cfg.layout.revision_chain().as_str()
            )),
            "arm={arm}"
        );
        assert!(
            first.contains(cfg.layout.fingerprint()),
            "arm={arm}: layout fingerprint missing from control row"
        );
        // 反序列化回同一载荷，钉死控制行与验证器的字段契约。
        let payload = extract_control_payload(&first).expect("control payload");
        let record: PgKernelControlRecord =
            serde_json::from_str(&payload).expect("control payload must deserialize");
        assert_eq!(record.function_count, bundle.functions.len(), "arm={arm}");
        assert_eq!(
            record.kernel_sql_sha256, bundle.kernel_sql_sha256,
            "arm={arm}"
        );
        assert_eq!(
            record.layout_fingerprint,
            cfg.layout.fingerprint(),
            "arm={arm}"
        );
    }
}

/// 从 `VALUES ('pg_kernel', '<json>'::jsonb, ...)` 中取出 JSON 字面量并反转义。
fn extract_control_payload(sql: &str) -> Option<String> {
    let key = "VALUES ('pg_kernel', '";
    let start = sql.find(key)? + key.len();
    let end = sql[start..].find("'::jsonb")? + start;
    Some(sql[start..end].replace("''", "'"))
}

/// `op_grep` 的行级 JSON 键必须与 `holtfs_core::GrepHit` 的 serde 形状一致；
/// `line`/`text` 的历史偏差会让 `PgRpcAdapter::grep` 在反序列化时失败。
#[test]
fn grep_result_keys_match_the_core_hit_shape() {
    let cfg = KernelEmitConfig::from_layout("holtfs", &DbLayout::managed()).expect("valid");
    let bundle = PgKernelEmitter::emit(&cfg).expect("emit");
    assert!(
        bundle.kernel_sql.contains(r#"'line_number', b."line_no""#),
        "op_grep must emit `line_number`"
    );
    assert!(
        bundle.kernel_sql.contains(r#"'line', b."line""#),
        "op_grep must emit `line`"
    );
    assert!(
        !bundle.kernel_sql.contains(r#"'text', b."line""#),
        "op_grep must not emit the legacy `text` key"
    );
}

/// schema/0005 §3.2：current_only 回执的未知版本必须 fail-closed，而不是把
/// `version=2` 当成有效快照返回。四个回执读取点全部要带版本门。
#[test]
fn current_only_receipt_replays_validate_the_version_gate() {
    let layout = emit_current_only_fixture("host_co")
        .expect("bound-current-only fixture")
        .layout;
    let cfg = KernelEmitConfig::from_layout("holtfs", &layout).expect("valid layout");
    let bundle = PgKernelEmitter::emit(&cfg).expect("emit current_only kernel");
    assert_eq!(
        bundle
            .kernel_sql
            .matches("current_only_result'->>'version', '') <> '1'")
            .count(),
        4,
        "create_node / write_content / edit_text / lookup_write_result must all gate the receipt \
         version"
    );
}

#[test]
fn control_upsert_sql_rejects_invalid_schema_identifiers() {
    let cfg = KernelEmitConfig::from_layout("holtfs", &DbLayout::managed()).expect("valid config");
    let bundle = PgKernelEmitter::emit(&cfg).expect("emit kernel");
    assert!(render_control_upsert_sql("bad;schema", &bundle, &cfg).is_err());
}
