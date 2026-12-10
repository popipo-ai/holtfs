//! PostgreSQL 静态函数内核的共享底层辅助函数模板（0024 §4 & §5）。
//!
//! 本模块所有输出均满足：
//! - `SECURITY INVOKER` + `SET search_path = ''`；
//! - 零动态 SQL（无 `EXECUTE`、无 `format()`）；
//! - 全部内建函数显式 `pg_catalog.` 限定，防止宿主同名对象劫持。

// SQL 模板天然是长函数；raw string 的 `#` 数量由插值内容决定，统一保留可读形式。
#![allow(clippy::too_many_lines, clippy::unnecessary_wraps)]

use std::fmt::Write as _;

use holtfs_core::{ErrorCode, FsError};

use super::{EmitCtx, NODE_TREE_COLUMNS, sql_string_literal};

/// 发射全部共享底层辅助函数（错误抛出、规范化指纹、UUIDv7、节点名校验、锁、
/// 路径解析、节点/revision JSON 与请求指纹）。
pub(crate) fn emit_helpers(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    emit_default_hint(ctx)?;
    emit_raise_fs_error(ctx)?;
    emit_canonical_fp(ctx)?;
    emit_uuid_v7(ctx)?;
    emit_validate_name(ctx)?;
    emit_lock_idem(ctx)?;
    emit_lock_tree(ctx)?;
    emit_node_json(ctx)?;
    emit_revision_json(ctx)?;
    emit_path_helpers(ctx)?;
    emit_rev_fingerprint(ctx)?;
    Ok(())
}

fn emit_default_hint(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let mut cases = String::new();
    for code in ErrorCode::ALL {
        let _ = writeln!(
            cases,
            "        WHEN {} THEN RETURN {};",
            sql_string_literal(code.as_str()),
            sql_string_literal(code.default_hint()),
        );
    }

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_default_hint"(p_code text)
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
"#,
        ctx.schema_q
    );

    ctx.push("_default_hint", r#""_default_hint"(text)"#, false, sql)?;
    Ok(())
}

fn emit_raise_fs_error(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_raise_fs_error"(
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
    v_hint := COALESCE(p_hint, {}."_default_hint"(p_code));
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
"#,
        ctx.schema_q, ctx.schema_q
    );

    ctx.push(
        "_raise_fs_error",
        r#""_raise_fs_error"(text, text, text, text, text, text, boolean)"#,
        false,
        sql,
    )?;
    Ok(())
}

fn emit_canonical_fp(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    // 0024 §4.2 / D24-2：按严格字节序（COLLATE "C"）与 pg_catalog.to_json(text)::text
    // 拼装无空白紧凑 JSON，与 Rust `holtfs_db::shared::fingerprint` 逐字节一致。
    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_canonical_fp"(p_keys text[], p_vals text[])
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
"#,
        ctx.schema_q
    );

    ctx.push(
        "_canonical_fp",
        r#""_canonical_fp"(text[], text[])"#,
        false,
        sql,
    )?;
    Ok(())
}

fn emit_uuid_v7(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    // 0024 §4.4：纯 SQL RFC 9562 UUIDv7（兼容 PG 15–18，零 C 扩展依赖）。
    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_uuid_v7"()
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
"#,
        ctx.schema_q
    );

    ctx.push("_uuid_v7", r#""_uuid_v7"()"#, false, sql)?;
    Ok(())
}

fn emit_validate_name(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let invalid_path_state = ErrorCode::InvalidPath.pg_sqlstate();
    // 0024 §4.3：与 `WorkspacePath` / `schema/0001` / `schema/0003` 同源——
    // 字符长度 1..=255、禁 '/'、'.'、'..'、C0/DEL/C1 控制字符（NUL 由 PG text 入口拒绝）。
    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_validate_name"(p_name text)
RETURNS void
LANGUAGE plpgsql
IMMUTABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
BEGIN
    IF p_name IS NULL OR pg_catalog.char_length(p_name) = 0 THEN
        PERFORM {}."_raise_fs_error"(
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
        PERFORM {}."_raise_fs_error"(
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
        PERFORM {}."_raise_fs_error"(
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
        PERFORM {}."_raise_fs_error"(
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
"#,
        ctx.schema_q, ctx.schema_q, ctx.schema_q, ctx.schema_q, ctx.schema_q
    );

    ctx.push("_validate_name", r#""_validate_name"(text)"#, false, sql)?;
    Ok(())
}

fn emit_lock_idem(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    // 0024 §4.1：与 `crates/db/src/postgres/locks.rs` 逐字节一致——`{workspace_id}:{key}`。
    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_lock_idem"(p_ws uuid, p_key text)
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
"#,
        ctx.schema_q
    );

    ctx.push("_lock_idem", r#""_lock_idem"(uuid, text)"#, false, sql)?;
    Ok(())
}

fn emit_lock_tree(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    // 0024 §4.1：与 `crates/db/src/postgres/locks.rs` 逐字节一致——`tree:{workspace_id}`。
    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_lock_tree"(p_ws uuid)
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
"#,
        ctx.schema_q
    );

    ctx.push("_lock_tree", r#""_lock_tree"(uuid)"#, false, sql)?;
    Ok(())
}

fn emit_node_json(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    // 9 个树字段的 canonical Node JSON（与 `holtfs_core::Node` serde 形状一致）。
    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_node_json"(
    p_id uuid,
    p_workspace_id uuid,
    p_parent_id uuid,
    p_name text,
    p_kind text,
    p_current_revision_id uuid,
    p_deleted_at timestamptz,
    p_created_at timestamptz,
    p_modified_at timestamptz
)
RETURNS jsonb
LANGUAGE plpgsql
IMMUTABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
BEGIN
    RETURN pg_catalog.jsonb_build_object(
        'id', p_id,
        'workspace_id', p_workspace_id,
        'parent_id', p_parent_id,
        'name', p_name,
        'kind', p_kind,
        'current_revision_id', p_current_revision_id,
        'deleted_at', p_deleted_at,
        'created_at', p_created_at,
        'modified_at', p_modified_at
    );
END;
$holtfs$;
"#,
        ctx.schema_q
    );

    ctx.push(
        "_node_json",
        r#""_node_json"(uuid, uuid, uuid, text, text, uuid, timestamptz, timestamptz, timestamptz)"#,
        false,
        sql,
    )?;
    Ok(())
}

fn emit_revision_json(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    // 仅在 full 档发射；current_only 不得出现任何 revision 形状的持久/半持久载荷。
    if ctx.refs.profile() != holtfs_core::capabilities::RevisionChain::Full {
        return Ok(());
    }
    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_revision_json"(
    p_id uuid,
    p_node_id uuid,
    p_base_revision_id uuid,
    p_storage text,
    p_content_text text,
    p_content_key text,
    p_content_hash text,
    p_size_bytes bigint,
    p_mime_type text,
    p_status text,
    p_actor text,
    p_created_at timestamptz,
    p_integrity_status text,
    p_content_ownership text
)
RETURNS jsonb
LANGUAGE plpgsql
IMMUTABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_content jsonb;
BEGIN
    IF p_storage = 'inline' THEN
        v_content := pg_catalog.jsonb_build_object('storage', 'inline', 'text', p_content_text);
    ELSE
        v_content := pg_catalog.jsonb_build_object('storage', 'external', 'content_key', p_content_key);
    END IF;
    RETURN pg_catalog.jsonb_build_object(
        'id', p_id,
        'node_id', p_node_id,
        'base_revision_id', p_base_revision_id,
        'content', v_content,
        'content_hash', p_content_hash,
        'size_bytes', p_size_bytes,
        'mime_type', p_mime_type,
        'integrity_status', p_integrity_status,
        'content_ownership', p_content_ownership,
        'status', p_status,
        'actor', p_actor,
        'created_at', p_created_at
    );
END;
$holtfs$;
"#,
        ctx.schema_q
    );

    ctx.push(
        "_revision_json",
        r#""_revision_json"(uuid, uuid, uuid, text, text, text, text, bigint, text, text, text, timestamptz, text, text)"#,
        false,
        sql,
    )?;
    Ok(())
}

fn emit_path_helpers(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let invalid_path = ErrorCode::InvalidPath.pg_sqlstate();
    let internal_state = ErrorCode::Internal.pg_sqlstate();

    let nodes = ctx.refs.nodes();
    let n_id = nodes.pcol("n", "id")?;
    let n_ws = nodes.pcol("n", "workspace_id")?;
    let n_name = nodes.pcol("n", "name")?;
    let n_parent = nodes.pcol("n", "parent_id")?;
    let n_deleted = nodes.pcol("n", "deleted_at")?;
    let n_modified = nodes.pcol("n", "modified_at")?;
    let nodes_from = nodes.qualified();

    let path_of_sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_path_of"(p_ws uuid, p_node uuid)
RETURNS text
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_segments text[] := ARRAY[]::text[];
    v_cur uuid := p_node;
    v_seen uuid[] := ARRAY[p_node];
    v_name text;
    v_parent uuid;
BEGIN
    LOOP
        SELECT {n_name}, {n_parent} INTO v_name, v_parent
        FROM {nodes_from} n
        WHERE {n_id} = v_cur AND {n_ws} = p_ws;
        IF NOT FOUND THEN
            PERFORM {}."_raise_fs_error"(
                '{internal_state}',
                'internal',
                'node references a missing parent while building its path',
                'the workspace tree is corrupted; run `holtfs doctor`',
                NULL,
                'node_tree',
                false
            );
        END IF;
        v_segments := v_name || v_segments;
        IF v_parent IS NULL THEN
            EXIT;
        END IF;
        IF v_parent = ANY(v_seen) THEN
            PERFORM {}."_raise_fs_error"(
                '{internal_state}',
                'internal',
                'cycle detected in workspace node tree',
                'the workspace tree is corrupted; run `holtfs doctor`',
                NULL,
                'node_tree',
                false
            );
        END IF;
        v_seen := v_seen || v_parent;
        v_cur := v_parent;
    END LOOP;
    RETURN '/' || pg_catalog.array_to_string(v_segments, '/');
END;
$holtfs$;
"#,
        ctx.schema_q, ctx.schema_q, ctx.schema_q
    );
    ctx.push("_path_of", r#""_path_of"(uuid, uuid)"#, false, path_of_sql)?;

    let parent_sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_path_parent"(p_path text)
RETURNS text
LANGUAGE plpgsql
IMMUTABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_parent text;
BEGIN
    IF p_path IS NULL OR p_path = '/' THEN
        RETURN NULL;
    END IF;
    v_parent := pg_catalog.regexp_replace(p_path, '/[^/]*$', '');
    IF v_parent = '' THEN
        RETURN '/';
    END IF;
    RETURN v_parent;
END;
$holtfs$;
"#,
        ctx.schema_q
    );
    ctx.push("_path_parent", r#""_path_parent"(text)"#, false, parent_sql)?;

    let name_sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_path_name"(p_path text)
RETURNS text
LANGUAGE plpgsql
IMMUTABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
BEGIN
    IF p_path IS NULL OR p_path = '/' THEN
        RETURN NULL;
    END IF;
    RETURN pg_catalog.regexp_replace(p_path, '^.*/', '');
END;
$holtfs$;
"#,
        ctx.schema_q
    );
    ctx.push("_path_name", r#""_path_name"(text)"#, false, name_sql)?;

    // `_try_resolve_path`：返回 NULL 表示未命中（供内部写路径与 commit_staged 复用）；
    // 公开 `op_resolve_path` 负责把 NULL 转成结构化 not_found。
    let tree_projection = nodes.partial_projection(ctx.usage, Some("n"), &NODE_TREE_COLUMNS)?;
    let try_resolve_sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_try_resolve_path"(
    p_ws uuid,
    p_path text,
    p_include_deleted boolean
)
RETURNS jsonb
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_segments text[];
    v_seg text;
    v_parent uuid := NULL;
    v_seg_parent uuid := NULL;
    v_id uuid;
    v_workspace_id uuid;
    v_name text;
    v_kind text;
    v_current_revision_id uuid;
    v_deleted_at timestamptz;
    v_created_at timestamptz;
    v_modified_at timestamptz;
BEGIN
    IF p_path IS NULL OR pg_catalog.char_length(p_path) = 0
        OR pg_catalog.left(p_path, 1) <> '/' THEN
        PERFORM {}."_raise_fs_error"(
            '{invalid_path}',
            'invalid_path',
            'path must be absolute and non-empty',
            'pass a canonical absolute workspace path such as `/notes/a.md`',
            p_path,
            'workspace_path',
            false
        );
    END IF;
    IF p_path = '/' THEN
        RETURN NULL;
    END IF;
    IF pg_catalog.regexp_like(p_path, E'[\\x01-\\x1F\\x7F\\u0080-\\u009F]') THEN
        PERFORM {}."_raise_fs_error"(
            '{invalid_path}',
            'invalid_path',
            'path contains a control character',
            'control characters are rejected, not escaped; remove them from the path',
            p_path,
            'workspace_path',
            false
        );
    END IF;
    v_segments := pg_catalog.string_to_array(pg_catalog.substr(p_path, 2), '/');
    FOREACH v_seg IN ARRAY v_segments LOOP
        IF v_seg IS NULL OR v_seg = '' OR v_seg = '.' OR v_seg = '..' THEN
            PERFORM {}."_raise_fs_error"(
                '{invalid_path}',
                'invalid_path',
                'path contains an empty, `.` or `..` segment',
                'resolve relative segments before calling and pass a canonical path',
                p_path,
                'workspace_path',
                false
            );
        END IF;
        IF p_include_deleted THEN
            SELECT {tree_projection}
            INTO v_id, v_workspace_id, v_seg_parent, v_name, v_kind,
                 v_current_revision_id, v_deleted_at, v_created_at, v_modified_at
            FROM {nodes_from} n
            WHERE {n_ws} = p_ws
              AND {n_parent} IS NOT DISTINCT FROM v_parent
              AND {n_name} = v_seg
            ORDER BY {n_deleted} NULLS FIRST, {n_modified} DESC
            LIMIT 1;
        ELSE
            SELECT {tree_projection}
            INTO v_id, v_workspace_id, v_seg_parent, v_name, v_kind,
                 v_current_revision_id, v_deleted_at, v_created_at, v_modified_at
            FROM {nodes_from} n
            WHERE {n_ws} = p_ws
              AND {n_parent} IS NOT DISTINCT FROM v_parent
              AND {n_name} = v_seg
              AND {n_deleted} IS NULL
            LIMIT 1;
        END IF;
        IF NOT FOUND THEN
            RETURN NULL;
        END IF;
        v_parent := v_id;
    END LOOP;
    RETURN {}."_node_json"(
        v_id, v_workspace_id, v_seg_parent, v_name, v_kind,
        v_current_revision_id, v_deleted_at, v_created_at, v_modified_at
    );
END;
$holtfs$;
"#,
        ctx.schema_q, ctx.schema_q, ctx.schema_q, ctx.schema_q, ctx.schema_q
    );
    ctx.push(
        "_try_resolve_path",
        r#""_try_resolve_path"(uuid, text, boolean)"#,
        false,
        try_resolve_sql,
    )?;
    Ok(())
}

fn emit_rev_fingerprint(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    // 与 `NewRevision::request_fingerprint` 逐字节一致：serde_json 的 Map 以 key
    // 字典序输出，值经 JSON 转义（UUID 为小写连字符串、size 为数字、base 可为 null）。
    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {}."_revision_fingerprint"(p_rev jsonb)
RETURNS text
LANGUAGE plpgsql
IMMUTABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_base text;
BEGIN
    IF p_rev IS NULL THEN
        RETURN 'none';
    END IF;
    IF p_rev->>'base_revision_id' IS NULL THEN
        v_base := 'null';
    ELSE
        v_base := pg_catalog.to_json(p_rev->>'base_revision_id')::text;
    END IF;
    RETURN '{{"base":' || v_base
        || ',"hash":' || pg_catalog.to_json(p_rev->>'content_hash')::text
        || ',"integrity":' || pg_catalog.to_json(p_rev->>'integrity_status')::text
        || ',"mime":' || pg_catalog.to_json(p_rev->>'mime_type')::text
        || ',"operation":' || pg_catalog.to_json(p_rev->>'operation')::text
        || ',"ownership":' || pg_catalog.to_json(p_rev->>'content_ownership')::text
        || ',"size":' || COALESCE(p_rev->>'size_bytes', 'null')
        || ',"status":' || pg_catalog.to_json(p_rev->>'status')::text
        || ',"storage":' || pg_catalog.to_json(p_rev#>>'{{content,storage}}')::text
        || '}}';
END;
$holtfs$;
"#,
        ctx.schema_q
    );

    ctx.push(
        "_revision_fingerprint",
        r#""_revision_fingerprint"(jsonb)"#,
        false,
        sql,
    )?;
    Ok(())
}
