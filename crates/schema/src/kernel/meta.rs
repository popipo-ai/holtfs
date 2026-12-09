//! 内核自省函数（`capabilities()`）与最小权限函数授权生成（0024 §3.1 & §6.1）。

use std::fmt::Write as _;

use holtfs_core::layout::quote_pg_ident;

use super::{EmittedFunction, KERNEL_CONTRACT_VERSION, KernelEmitConfig, sql_string_literal};
use crate::SCHEMA_VERSION;

/// 发射 `capabilities()` 只读自省函数。
pub(crate) fn emit_capabilities(
    schema_q: &str,
    config: &KernelEmitConfig,
    out: &mut String,
    functions: &mut Vec<EmittedFunction>,
) {
    let layout_mode = sql_string_literal(config.layout.mode().as_str());
    let revision_chain = sql_string_literal(config.layout.revision_chain().as_str());
    let kernel_version = sql_string_literal(&config.kernel_version);
    let layout_contract_version = config.layout.contract_version();
    let layout_fingerprint = sql_string_literal(config.layout.fingerprint());

    let _ = writeln!(
        out,
        r#"CREATE OR REPLACE FUNCTION {schema_q}."capabilities"()
RETURNS jsonb
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
BEGIN
    RETURN pg_catalog.jsonb_build_object(
        'layout_mode', {layout_mode},
        'revision_chain', {revision_chain},
        'kernel_version', {kernel_version},
        'kernel_contract_version', {KERNEL_CONTRACT_VERSION},
        'layout_contract_version', {layout_contract_version},
        'layout_fingerprint', {layout_fingerprint},
        'schema_version', {SCHEMA_VERSION}
    );
END;
$holtfs$;
"#
    );

    functions.push(EmittedFunction {
        name: "capabilities".to_string(),
        signature: r#""capabilities"()"#.to_string(),
        is_public: true,
    });
}

/// 生成 `runtime_role` 对已发射函数的最小 `EXECUTE` 授权（含 `USAGE ON SCHEMA`）。
///
/// 因全部函数采用 `SECURITY INVOKER`，公开函数内部调用的辅助函数同样需要授予
/// `EXECUTE`，同时先显式撤销 `PUBLIC` 的默认执行权以守住最小权限边界。
pub(crate) fn emit_grants(
    schema_q: &str,
    runtime_role: &str,
    functions: &[EmittedFunction],
) -> Vec<String> {
    let role_q = quote_pg_ident(runtime_role);
    let mut stmts = Vec::with_capacity(functions.len() * 2 + 2);
    stmts.push(format!("GRANT USAGE ON SCHEMA {schema_q} TO {role_q};"));
    for func in functions {
        stmts.push(format!(
            "REVOKE ALL ON FUNCTION {schema_q}.{} FROM PUBLIC;",
            func.signature
        ));
        stmts.push(format!(
            "GRANT EXECUTE ON FUNCTION {schema_q}.{} TO {role_q};",
            func.signature
        ));
    }
    stmts.push(format!(
        "GRANT SELECT ON TABLE {schema_q}.\"control\" TO {role_q};"
    ));
    stmts
}
