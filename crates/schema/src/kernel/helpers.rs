//! PostgreSQL 静态函数内核的共享底层辅助函数模板（0024 §4 & §5）。
//!
//! 本模块所有输出均满足：
//! - `SECURITY INVOKER` + `SET search_path = ''`；
//! - 零动态 SQL（无 `EXECUTE`、无 `format()`）；
//! - 全部内建函数显式 `pg_catalog.` 限定，防止宿主同名对象劫持。

use std::fmt::Write as _;

use holtfs_core::ErrorCode;

use super::{EmittedFunction, sql_string_literal};

/// 发射全部共享底层辅助函数（错误抛出、规范化指纹、UUIDv7、节点名校验、锁）。
pub(crate) fn emit_helpers(schema_q: &str, out: &mut String, functions: &mut Vec<EmittedFunction>) {
    emit_default_hint(schema_q, out, functions);
    emit_raise_fs_error(schema_q, out, functions);
    emit_canonical_fp(schema_q, out, functions);
    emit_uuid_v7(schema_q, out, functions);
    emit_validate_name(schema_q, out, functions);
    emit_lock_idem(schema_q, out, functions);
    emit_lock_tree(schema_q, out, functions);
}

fn emit_default_hint(schema_q: &str, out: &mut String, functions: &mut Vec<EmittedFunction>) {
    let mut cases = String::new();
    for code in ErrorCode::ALL {
        let _ = writeln!(
            cases,
            "        WHEN {} THEN RETURN {};",
            sql_string_literal(code.as_str()),
            sql_string_literal(code.default_hint()),
        );
    }

    let _ = writeln!(
        out,
        r#"CREATE OR REPLACE FUNCTION {schema_q}."_default_hint"(p_code text)
RETURNS text
LANGUAGE plpgsql
IMMUTABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
BEGIN
    CASE p_code
{cases}        ELSE RETURN 'unexpected internal error; retry once, then report with the failing operation context';
    END CASE;
END;
$holtfs$;
"#
    );

    functions.push(EmittedFunction {
        name: "_default_hint".to_string(),
        signature: r#""_default_hint"(text)"#.to_string(),
        is_public: false,
    });
}

fn emit_raise_fs_error(schema_q: &str, out: &mut String, functions: &mut Vec<EmittedFunction>) {
    let _ = writeln!(
        out,
        r#"CREATE OR REPLACE FUNCTION {schema_q}."_raise_fs_error"(
    p_sqlstate text,
    p_code text,
    p_message text,
    p_hint text DEFAULT NULL,
    p_path text DEFAULT NULL,
    p_constraint text DEFAULT NULL,
    p_retryable boolean DEFAULT false
)
RETURNS void
LANGUAGE plpgsql
IMMUTABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_hint text;
    v_detail text;
BEGIN
    v_hint := COALESCE(p_hint, {schema_q}."_default_hint"(p_code));
    v_detail := pg_catalog.jsonb_build_object(
        'code', p_code,
        'message', p_message,
        'hint', v_hint,
        'path', p_path,
        'constraint', p_constraint,
        'retryable', COALESCE(p_retryable, false)
    )::text;
    RAISE EXCEPTION USING
        ERRCODE = p_sqlstate,
        MESSAGE = p_message,
        DETAIL = v_detail;
END;
$holtfs$;
"#
    );

    functions.push(EmittedFunction {
        name: "_raise_fs_error".to_string(),
        signature: r#""_raise_fs_error"(text, text, text, text, text, text, boolean)"#.to_string(),
        is_public: false,
    });
}

fn emit_canonical_fp(schema_q: &str, out: &mut String, functions: &mut Vec<EmittedFunction>) {
    // 0024 §4.2 / D24-2：按严格字节序（COLLATE "C"）与 pg_catalog.to_json(text)::text
    // 拼装无空白紧凑 JSON，与 Rust `holtfs_db::shared::fingerprint` 逐字节一致。
    let _ = writeln!(
        out,
        r#"CREATE OR REPLACE FUNCTION {schema_q}."_canonical_fp"(p_keys text[], p_vals text[])
RETURNS text
LANGUAGE plpgsql
IMMUTABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_body text;
BEGIN
    IF p_keys IS NULL OR COALESCE(pg_catalog.array_length(p_keys, 1), 0) = 0 THEN
        RETURN '{{}}';
    END IF;
    SELECT pg_catalog.string_agg(
        pg_catalog.to_json(d.k)::text || ':' || pg_catalog.to_json(d.v)::text,
        ',' ORDER BY d.k COLLATE "C"
    )
    INTO v_body
    FROM (
        SELECT DISTINCT ON (u.k COLLATE "C") u.k, u.v
        FROM ROWS FROM (
            pg_catalog.unnest(p_keys),
            pg_catalog.unnest(p_vals)
        ) WITH ORDINALITY AS u(k, v, ord)
        ORDER BY u.k COLLATE "C", u.ord DESC
    ) AS d;
    RETURN '{{' || COALESCE(v_body, '') || '}}';
END;
$holtfs$;
"#
    );

    functions.push(EmittedFunction {
        name: "_canonical_fp".to_string(),
        signature: r#""_canonical_fp"(text[], text[])"#.to_string(),
        is_public: false,
    });
}

fn emit_uuid_v7(schema_q: &str, out: &mut String, functions: &mut Vec<EmittedFunction>) {
    // 0024 §4.4：纯 SQL RFC 9562 UUIDv7（兼容 PG 15–18，零 C 扩展依赖）。
    let _ = writeln!(
        out,
        r#"CREATE OR REPLACE FUNCTION {schema_q}."_uuid_v7"()
RETURNS uuid
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_ms bigint;
    v_rand bytea;
    v_bytes bytea;
BEGIN
    v_ms := pg_catalog.floor(
        pg_catalog.date_part('epoch', pg_catalog.clock_timestamp()) * 1000.0
    )::bigint;
    v_rand := pg_catalog.decode(
        pg_catalog.replace(pg_catalog.gen_random_uuid()::text, '-', ''),
        'hex'
    );
    v_bytes := pg_catalog.substr(pg_catalog.int8send(v_ms), 3, 6)
        || pg_catalog.substr(v_rand, 7, 10);
    v_bytes := pg_catalog.set_byte(v_bytes, 6, (pg_catalog.get_byte(v_bytes, 6) & 15) | 112);
    v_bytes := pg_catalog.set_byte(v_bytes, 8, (pg_catalog.get_byte(v_bytes, 8) & 63) | 128);
    RETURN pg_catalog.encode(v_bytes, 'hex')::uuid;
END;
$holtfs$;
"#
    );

    functions.push(EmittedFunction {
        name: "_uuid_v7".to_string(),
        signature: r#""_uuid_v7"()"#.to_string(),
        is_public: false,
    });
}

fn emit_validate_name(schema_q: &str, out: &mut String, functions: &mut Vec<EmittedFunction>) {
    let invalid_path_state = ErrorCode::InvalidPath.pg_sqlstate();
    // 0024 §4.3：与 `WorkspacePath` / `schema/0001` / `schema/0003` 同源——
    // 字符长度 1..=255、禁 '/'、'.'、'..'、C0/DEL/C1 控制字符（NUL 由 PG text 入口拒绝）。
    let _ = writeln!(
        out,
        r#"CREATE OR REPLACE FUNCTION {schema_q}."_validate_name"(p_name text)
RETURNS void
LANGUAGE plpgsql
IMMUTABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
BEGIN
    IF p_name IS NULL OR pg_catalog.char_length(p_name) = 0 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid_path_state}',
            'invalid_path',
            'node name must not be empty',
            'provide a non-empty entry name without `/` or control characters',
            NULL,
            'node_name',
            false
        );
    END IF;
    IF pg_catalog.char_length(p_name) > 255 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid_path_state}',
            'invalid_path',
            'node name exceeds 255 characters',
            'shorten the entry name to 255 characters or fewer',
            NULL,
            'node_name',
            false
        );
    END IF;
    IF p_name = '.' OR p_name = '..' OR pg_catalog.strpos(p_name, '/') > 0 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid_path_state}',
            'invalid_path',
            'node name must not be `.`, `..`, or contain `/`',
            'resolve relative segments before calling and pass a single basename',
            NULL,
            'node_name',
            false
        );
    END IF;
    IF pg_catalog.regexp_like(p_name, E'[\\x01-\\x1F\\x7F\\u0080-\\u009F]') THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid_path_state}',
            'invalid_path',
            'node name contains a control character',
            'control characters are rejected, not escaped; remove them from the name',
            NULL,
            'node_name',
            false
        );
    END IF;
END;
$holtfs$;
"#
    );

    functions.push(EmittedFunction {
        name: "_validate_name".to_string(),
        signature: r#""_validate_name"(text)"#.to_string(),
        is_public: false,
    });
}

fn emit_lock_idem(schema_q: &str, out: &mut String, functions: &mut Vec<EmittedFunction>) {
    // 0024 §4.1：与 `crates/db/src/postgres/locks.rs` 逐字节一致——`{workspace_id}:{key}`。
    let _ = writeln!(
        out,
        r#"CREATE OR REPLACE FUNCTION {schema_q}."_lock_idem"(p_ws uuid, p_key text)
RETURNS void
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
BEGIN
    IF p_key IS NULL THEN
        RETURN;
    END IF;
    PERFORM pg_catalog.pg_advisory_xact_lock(
        pg_catalog.hashtextextended(p_ws::text || ':' || p_key, 0)
    );
END;
$holtfs$;
"#
    );

    functions.push(EmittedFunction {
        name: "_lock_idem".to_string(),
        signature: r#""_lock_idem"(uuid, text)"#.to_string(),
        is_public: false,
    });
}

fn emit_lock_tree(schema_q: &str, out: &mut String, functions: &mut Vec<EmittedFunction>) {
    // 0024 §4.1：与 `crates/db/src/postgres/locks.rs` 逐字节一致——`tree:{workspace_id}`。
    let _ = writeln!(
        out,
        r#"CREATE OR REPLACE FUNCTION {schema_q}."_lock_tree"(p_ws uuid)
RETURNS void
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
BEGIN
    PERFORM pg_catalog.pg_advisory_xact_lock(
        pg_catalog.hashtextextended('tree:' || p_ws::text, 0)
    );
END;
$holtfs$;
"#
    );

    functions.push(EmittedFunction {
        name: "_lock_tree".to_string(),
        signature: r#""_lock_tree"(uuid)"#.to_string(),
        is_public: false,
    });
}
