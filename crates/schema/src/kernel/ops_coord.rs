//! 协调面函数发射器：staging / upload / object lease / GC 引用扫描
//! （0024 §3.1、§3.2、§4.5；0025 §3 Phase 2 / D-impl-4）。
//!
//! Staging 内层幂等键严格为 `'staging:' || session::text || ':' || op_id::text`
//! （`mkdir parents` 的逐段创建再追加 `:path`，与 `crates/db/src/staging.rs` 对齐）；
//! 绝不使用 `format()`。

// SQL 模板天然是长函数；raw string 的 `#` 数量由插值内容决定，统一保留可读形式。
#![allow(clippy::too_many_lines, clippy::unnecessary_wraps)]

use holtfs_core::{ErrorCode, FsError, capabilities::RevisionChain};

use super::EmitCtx;

/// 发射全部协调面公开函数。
pub(crate) fn emit(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    emit_begin_staging(ctx)?;
    emit_get_staging(ctx)?;
    emit_append_staged(ctx)?;
    emit_commit_staged(ctx)?;
    emit_abort_staged(ctx)?;
    emit_create_upload(ctx)?;
    emit_get_upload(ctx)?;
    emit_commit_upload(ctx)?;
    emit_abort_upload(ctx)?;
    emit_acquire_lease(ctx)?;
    emit_release_lease(ctx)?;
    emit_referenced_object_keys(ctx)?;
    Ok(())
}

/// `StagingSessionInfo` JSON 的 SQL 表达式（变量名固定为 `v_s_*`）。
fn session_json() -> &'static str {
    r"pg_catalog.jsonb_build_object(
        'id', v_s_id,
        'workspace_id', v_s_ws,
        'status', v_s_status,
        'actor', CASE WHEN v_s_actor IS NULL THEN NULL
            ELSE pg_catalog.jsonb_build_object('id', v_s_actor) END,
        'idempotency_key', v_s_idem,
        'request_fingerprint', v_s_fp,
        'expires_at', v_s_expires,
        'result', v_s_result,
        'created_at', v_s_created,
        'finalized_at', v_s_finalized
    )"
}

/// `UploadRequest` JSON 的 SQL 表达式（变量名固定为 `v_u_*`）。
fn upload_json() -> &'static str {
    r"pg_catalog.jsonb_build_object(
        'id', v_u_id,
        'workspace_id', v_u_ws,
        'path', v_u_path,
        'staging_key', v_u_staging_key,
        'expected_hash', v_u_hash,
        'expected_size', v_u_size,
        'mime_type', v_u_mime,
        'base_revision_id', v_u_base,
        'status', v_u_status,
        'actor', CASE WHEN v_u_actor IS NULL THEN NULL
            ELSE pg_catalog.jsonb_build_object('id', v_u_actor) END,
        'idempotency_key', v_u_idem,
        'request_fingerprint', v_u_fp,
        'expires_at', v_u_expires,
        'result', v_u_result,
        'created_at', v_u_created,
        'finalized_at', v_u_finalized
    )"
}

fn emit_begin_staging(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let idem_conflict = ErrorCode::IdempotencyConflict.pg_sqlstate();
    let sessions = ctx.refs.staging_sessions();
    let sessions_from = sessions.qualified().to_string();
    let projection = sessions.projection(ctx.usage, Some("s"))?;
    let insert_cols = sessions.insert_columns(
        ctx.usage,
        &[
            "id",
            "workspace_id",
            "status",
            "actor",
            "idempotency_key",
            "request_fingerprint",
            "expires_at",
            "created_at",
        ],
    )?;
    let s_ws = sessions.col("workspace_id")?;
    let s_idem = sessions.col("idempotency_key")?;
    let s_id = sessions.col("id")?;
    let session_json = session_json();

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_begin_staging"(
    p_ws uuid,
    p_ttl_secs bigint,
    p_ttl_nanos integer,
    p_ctx jsonb
)
RETURNS jsonb
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_ctx jsonb := COALESCE(p_ctx, '{{}}'::jsonb);
    v_actor text := COALESCE(p_ctx, '{{}}'::jsonb)->>'actor';
    v_key text := COALESCE(p_ctx, '{{}}'::jsonb)->>'idempotency_key';
    v_fp text;
    v_id uuid;
    v_created timestamptz;
    v_expires timestamptz;
    v_s_id uuid;
    v_s_ws uuid;
    v_s_status text;
    v_s_actor text;
    v_s_idem text;
    v_s_fp text;
    v_s_expires timestamptz;
    v_s_result jsonb;
    v_s_created timestamptz;
    v_s_finalized timestamptz;
BEGIN
    IF p_ttl_secs IS NULL OR p_ttl_secs < 0
        OR p_ttl_nanos IS NULL OR p_ttl_nanos < 0 OR p_ttl_nanos >= 1000000000 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'staging TTL is out of range',
            'pass a non-zero TTL with nanos in [0, 1e9)',
            NULL, 'staging_ttl', false
        );
    END IF;
    IF p_ttl_secs = 0 AND p_ttl_nanos = 0 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'staging TTL must be non-zero',
            'pass a positive TTL', NULL, 'staging_ttl', false
        );
    END IF;
    v_created := now();
    v_expires := v_created
        + (p_ttl_secs::double precision * interval '1 second')
        + ((p_ttl_nanos::double precision / 1000.0) * interval '1 microsecond');
    v_fp := '{{"ttl_nanos":' || p_ttl_nanos::text
        || ',"ttl_secs":' || p_ttl_secs::text
        || ',"workspace":' || pg_catalog.to_json(p_ws::text)::text || '}}';

    PERFORM {schema_q}."_lock_idem"(p_ws, v_key);
    IF v_key IS NOT NULL THEN
        SELECT {projection}
        INTO v_s_id, v_s_ws, v_s_status, v_s_actor, v_s_idem, v_s_fp,
             v_s_expires, v_s_result, v_s_created, v_s_finalized
        FROM {sessions_from} s
        WHERE s.{s_ws} = p_ws AND s.{s_idem} = v_key
        FOR UPDATE;
        IF FOUND THEN
            IF v_s_fp <> v_fp THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{idem_conflict}', 'idempotency_conflict',
                    'idempotency key reused with a different request: ' || v_key,
                    'use a fresh idempotency key or replay the exact same request',
                    NULL, 'idempotency_key', false
                );
            END IF;
            RETURN {session_json};
        END IF;
    END IF;

    v_id := {schema_q}."_uuid_v7"();
    INSERT INTO {sessions_from} ({insert_cols}) VALUES (
        v_id, p_ws, 'open', v_actor, v_key, v_fp, v_expires, v_created
    );
    SELECT {projection}
    INTO v_s_id, v_s_ws, v_s_status, v_s_actor, v_s_idem, v_s_fp,
         v_s_expires, v_s_result, v_s_created, v_s_finalized
    FROM {sessions_from} s WHERE s.{s_id} = v_id;
    RETURN {session_json};
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_begin_staging",
        r#""op_begin_staging"(uuid, bigint, integer, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_get_staging(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let sessions = ctx.refs.staging_sessions();
    let sessions_from = sessions.qualified().to_string();
    let projection = sessions.projection(ctx.usage, Some("s"))?;
    let s_id = sessions.col("id")?;
    let session_json = session_json();

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_get_staging"(p_session uuid)
RETURNS jsonb
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_s_id uuid;
    v_s_ws uuid;
    v_s_status text;
    v_s_actor text;
    v_s_idem text;
    v_s_fp text;
    v_s_expires timestamptz;
    v_s_result jsonb;
    v_s_created timestamptz;
    v_s_finalized timestamptz;
BEGIN
    SELECT {projection}
    INTO v_s_id, v_s_ws, v_s_status, v_s_actor, v_s_idem, v_s_fp,
         v_s_expires, v_s_result, v_s_created, v_s_finalized
    FROM {sessions_from} s
    WHERE s.{s_id} = p_session;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'staging session not found: ' || COALESCE(p_session::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    RETURN {session_json};
END;
$holtfs$;
"#
    );

    ctx.push("op_get_staging", r#""op_get_staging"(uuid)"#, true, sql)?;
    Ok(())
}

fn emit_append_staged(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let conflict = ErrorCode::Conflict.pg_sqlstate();
    let idem_conflict = ErrorCode::IdempotencyConflict.pg_sqlstate();
    let sessions = ctx.refs.staging_sessions();
    let sessions_from = sessions.qualified().to_string();
    let s_id = sessions.col("id")?;
    let s_ws = sessions.col("workspace_id")?;
    let s_status = sessions.col("status")?;
    let s_expires = sessions.col("expires_at")?;
    let staged = ctx.refs.staged_ops();
    let staged_from = staged.qualified().to_string();
    let projection = staged.projection(ctx.usage, Some("o"))?;
    let insert_cols = staged.insert_columns(
        ctx.usage,
        &[
            "op_id",
            "session_id",
            "ordinal",
            "op",
            "payload",
            "content_key",
            "request_fingerprint",
        ],
    )?;
    let o_session = staged.col("session_id")?;
    let o_op_id = staged.col("op_id")?;
    let o_ordinal = staged.col("ordinal")?;

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_append_staged"(
    p_session uuid,
    p_op_id uuid,
    p_op jsonb,
    p_ctx jsonb
)
RETURNS jsonb
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_ws uuid;
    v_status text;
    v_expires timestamptz;
    v_kind text;
    v_fp text;
    v_content_key text;

    v_o_op_id uuid;
    v_o_session uuid;
    v_o_ordinal bigint;
    v_o_op text;
    v_o_payload jsonb;
    v_o_content_key text;
    v_o_fp text;
    v_o_created timestamptz;
BEGIN
    IF p_op IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'staged operation payload is required',
            'pass a staged operation object', NULL, 'staged_op', false
        );
    END IF;
    v_kind := p_op->>'op';
    IF v_kind IS NULL OR v_kind NOT IN ('write', 'mkdir', 'move', 'delete', 'restore') THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'unknown staged operation variant',
            'use write/mkdir/move/delete/restore',
            NULL, 'staged_op', false
        );
    END IF;

    SELECT s.{s_ws}, s.{s_status}, s.{s_expires}
    INTO v_ws, v_status, v_expires
    FROM {sessions_from} s
    WHERE s.{s_id} = p_session
    FOR UPDATE;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'staging session not found: ' || COALESCE(p_session::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    PERFORM pg_catalog.pg_advisory_xact_lock(
        pg_catalog.hashtextextended('staged-op:' || p_op_id::text, 0)
    );

    v_fp := CASE v_kind
        WHEN 'write' THEN
            '{{"op":"write","path":' || pg_catalog.to_json(p_op->>'path')::text
            || ',"revision":' || pg_catalog.to_json(
                {schema_q}."_revision_fingerprint"(p_op->'revision')
            )::text || '}}'
        WHEN 'mkdir' THEN
            '{{"op":"mkdir","parents":' || COALESCE(p_op->>'parents', 'false')
            || ',"path":' || pg_catalog.to_json(p_op->>'path')::text || '}}'
        WHEN 'move' THEN
            '{{"destination":' || pg_catalog.to_json(p_op->>'destination')::text
            || ',"op":"move","source":' || pg_catalog.to_json(p_op->>'source')::text || '}}'
        WHEN 'delete' THEN
            '{{"op":"delete","path":' || pg_catalog.to_json(p_op->>'path')::text
            || ',"recursive":' || COALESCE(p_op->>'recursive', 'false') || '}}'
        ELSE
            '{{"op":"restore","path":' || pg_catalog.to_json(p_op->>'path')::text || '}}'
    END;
    IF v_kind = 'write' AND p_op#>>'{{revision,content,storage}}' = 'external' THEN
        v_content_key := p_op#>>'{{revision,content,content_key}}';
    ELSE
        v_content_key := NULL;
    END IF;

    SELECT {projection}
    INTO v_o_op_id, v_o_session, v_o_ordinal, v_o_op, v_o_payload,
         v_o_content_key, v_o_fp, v_o_created
    FROM {staged_from} o
    WHERE o.{o_op_id} = p_op_id;
    IF FOUND THEN
        IF v_o_session <> p_session OR v_o_fp <> v_fp THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{idem_conflict}', 'idempotency_conflict',
                'staged operation id reused with a different payload: ' || p_op_id::text,
                'use a fresh op id for a different operation',
                NULL, 'staged_op_id', false
            );
        END IF;
        RETURN pg_catalog.jsonb_build_object(
            'op_id', v_o_op_id,
            'session_id', v_o_session,
            'ordinal', v_o_ordinal,
            'operation', v_o_payload,
            'content_key', v_o_content_key,
            'request_fingerprint', v_o_fp,
            'created_at', v_o_created
        );
    END IF;
    IF v_status <> 'open' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'staging session is ' || v_status || ': ' || p_session::text,
            'terminal staging sessions are immutable',
            NULL, 'staging_status', false
        );
    END IF;
    IF v_expires <= now() THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'staging session has expired: ' || p_session::text,
            'expire or abort the session before starting a replacement',
            NULL, 'staging_expiry', false
        );
    END IF;

    SELECT COALESCE(MAX(o.{o_ordinal}), -1) + 1 INTO v_o_ordinal
    FROM {staged_from} o WHERE o.{o_session} = p_session;
    INSERT INTO {staged_from} ({insert_cols}) VALUES (
        p_op_id, p_session, v_o_ordinal, v_kind, p_op, v_content_key, v_fp
    );
    SELECT {projection}
    INTO v_o_op_id, v_o_session, v_o_ordinal, v_o_op, v_o_payload,
         v_o_content_key, v_o_fp, v_o_created
    FROM {staged_from} o
    WHERE o.{o_op_id} = p_op_id;
    RETURN pg_catalog.jsonb_build_object(
        'op_id', v_o_op_id,
        'session_id', v_o_session,
        'ordinal', v_o_ordinal,
        'operation', v_o_payload,
        'content_key', v_o_content_key,
        'request_fingerprint', v_o_fp,
        'created_at', v_o_created
    );
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_append_staged",
        r#""op_append_staged"(uuid, uuid, jsonb, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_commit_staged(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let conflict = ErrorCode::Conflict.pg_sqlstate();
    let wrong_kind = ErrorCode::WrongKind.pg_sqlstate();
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let sessions = ctx.refs.staging_sessions();
    let sessions_from = sessions.qualified().to_string();
    let projection = sessions.projection(ctx.usage, Some("s"))?;
    let sess_id = sessions.col("id")?;
    let sess_status = sessions.col("status")?;
    let sess_status_col = sessions.col("status")?;
    let sess_result_col = sessions.col("result")?;
    let sess_finalized_col = sessions.col("finalized_at")?;
    sessions.record(
        ctx.usage,
        holtfs_core::contract::UseContext::Update,
        &["status", "result", "finalized_at"],
    )?;
    let staged = ctx.refs.staged_ops();
    let staged_from = staged.qualified().to_string();
    // 登记 staged_ops 全列 SELECT usage（commit 只读取部分列，但 manifest 要求全覆盖）。
    let _staged_projection = staged.projection(ctx.usage, Some("o"))?;
    let o_session = staged.col("session_id")?;
    let o_op_id = staged.col("op_id")?;
    let o_ordinal = staged.col("ordinal")?;
    let o_op = staged.col("op")?;
    let o_payload = staged.col("payload")?;
    let op_log = ctx.refs.op_log();
    let op_log_from = op_log.qualified().to_string();
    let log_cols = op_log.insert_columns(
        ctx.usage,
        &[
            "log_id",
            "workspace_id",
            "node_id",
            "op",
            "actor",
            "idempotency_key",
            "from_revision_id",
            "to_revision_id",
            "detail",
            "created_at",
        ],
    )?;

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_commit_staged"(
    p_session uuid,
    p_ctx jsonb,
    p_max_nodes bigint DEFAULT NULL
)
RETURNS jsonb
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_ctx jsonb := COALESCE(p_ctx, '{{}}'::jsonb);
    v_actor text := COALESCE(p_ctx, '{{}}'::jsonb)->>'actor';
    v_s_id uuid;
    v_s_ws uuid;
    v_s_status text;
    v_s_actor text;
    v_s_idem text;
    v_s_fp text;
    v_s_expires timestamptz;
    v_s_result jsonb;
    v_s_created timestamptz;
    v_s_finalized timestamptz;
    v_committed_at timestamptz;
    v_result jsonb;
    v_ops jsonb := '[]'::jsonb;
    v_op_ctx jsonb;
    v_op_key text;
    v_path text;
    v_parent_path text;
    v_parent jsonb;
    v_node jsonb;
    v_rev jsonb;
    v_write jsonb;
    v_node_id uuid;
    v_revision_id uuid;
    v_affected bigint;
    v_created_count bigint;
    v_segs text[];
    v_cur_parent uuid;
    v_cur_path text;
    v_seg text;
    v_i integer;
    rec record;
BEGIN
    SELECT {projection}
    INTO v_s_id, v_s_ws, v_s_status, v_s_actor, v_s_idem, v_s_fp,
         v_s_expires, v_s_result, v_s_created, v_s_finalized
    FROM {sessions_from} s
    WHERE s.{sess_id} = p_session
    FOR UPDATE;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'staging session not found: ' || COALESCE(p_session::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    IF v_s_status = 'committed' THEN
        IF v_s_result IS NULL THEN
            PERFORM {schema_q}."_raise_fs_error"(
                'P0120', 'internal', 'committed staging session has no result',
                'the staging session record is corrupted', NULL, 'staging_result', false
            );
        END IF;
        RETURN v_s_result;
    END IF;
    IF v_s_status <> 'open' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'staging session is ' || v_s_status || ': ' || p_session::text,
            'terminal staging sessions are immutable',
            NULL, 'staging_status', false
        );
    END IF;
    IF v_s_expires <= now() THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'staging session has expired: ' || p_session::text,
            'expire the session; expired sessions cannot be committed',
            NULL, 'staging_expiry', false
        );
    END IF;
    PERFORM {schema_q}."_lock_tree"(v_s_ws);

    FOR rec IN
        SELECT o.{o_op}, o.{o_payload}, o.{o_op_id}, o.{o_ordinal}
        FROM {staged_from} o
        WHERE o.{o_session} = p_session
        ORDER BY o.{o_ordinal}, o.{o_op_id}
    LOOP
        v_op_key := 'staging:' || p_session::text || ':' || rec.op_id::text;
        v_op_ctx := pg_catalog.jsonb_build_object(
            'actor', v_actor, 'idempotency_key', v_op_key
        );
        v_node_id := NULL;
        v_revision_id := NULL;
        v_affected := 0;

        IF rec.{o_op} = 'write' THEN
            v_path := rec.{o_payload}->>'path';
            v_rev := rec.{o_payload}->'revision';
            v_node := {schema_q}."_try_resolve_path"(v_s_ws, v_path, false);
            IF v_node IS NOT NULL THEN
                v_write := {schema_q}."op_write_content"(
                    (v_node->>'id')::uuid, v_rev, v_op_ctx
                );
                v_node_id := (v_node->>'id')::uuid;
                IF v_write->>'versioning' = 'versioned' THEN
                    v_revision_id := (v_write->>'id')::uuid;
                END IF;
                v_affected := 1;
            ELSE
                IF (v_rev->>'base_revision_id') IS NOT NULL THEN
                    PERFORM {schema_q}."_raise_fs_error"(
                        '{conflict}', 'conflict',
                        'a base_revision_id was supplied but the target file does not exist',
                        'create the file first or omit base_revision_id',
                        NULL, 'revision_base', false
                    );
                END IF;
                v_parent_path := {schema_q}."_path_parent"(v_path);
                IF v_parent_path = '/' THEN
                    v_parent := NULL;
                ELSE
                    v_parent := {schema_q}."_try_resolve_path"(v_s_ws, v_parent_path, false);
                    IF v_parent IS NULL THEN
                        PERFORM {schema_q}."_raise_fs_error"(
                            '{not_found}', 'not_found',
                            'parent path not found: ' || COALESCE(v_parent_path, ''),
                            'create the parent directory first', v_parent_path, NULL, false
                        );
                    END IF;
                END IF;
                v_node := {schema_q}."op_create_node"(
                    v_s_ws,
                    (v_parent->>'id')::uuid,
                    {schema_q}."_path_name"(v_path),
                    'file', v_rev, v_op_ctx, p_max_nodes
                );
                v_node_id := (v_node->>'id')::uuid;
                IF (v_node->>'current_revision_id') IS NOT NULL THEN
                    v_revision_id := (v_node->>'current_revision_id')::uuid;
                END IF;
                v_affected := 1;
            END IF;
        ELSIF rec.{o_op} = 'mkdir' THEN
            v_path := rec.{o_payload}->>'path';
            IF COALESCE((rec.{o_payload}->>'parents')::boolean, false) THEN
                v_segs := pg_catalog.string_to_array(pg_catalog.substr(v_path, 2), '/');
                v_cur_parent := NULL;
                v_cur_path := '';
                v_created_count := 0;
                v_node := NULL;
                v_i := 1;
                LOOP
                    EXIT WHEN v_i > pg_catalog.array_length(v_segs, 1);
                    v_seg := v_segs[v_i];
                    v_cur_path := v_cur_path || '/' || v_seg;
                    v_node := {schema_q}."_try_resolve_path"(v_s_ws, v_cur_path, false);
                    IF v_node IS NULL THEN
                        v_node := {schema_q}."op_create_node"(
                            v_s_ws, v_cur_parent, v_seg, 'directory', NULL,
                            pg_catalog.jsonb_build_object(
                                'actor', v_actor,
                                'idempotency_key', v_op_key || ':' || v_cur_path
                            ),
                            p_max_nodes
                        );
                        v_created_count := v_created_count + 1;
                    ELSIF v_node->>'kind' <> 'directory' THEN
                        PERFORM {schema_q}."_raise_fs_error"(
                            '{wrong_kind}', 'wrong_kind',
                            v_cur_path || ' exists and is not a directory',
                            'choose a directory path', NULL, 'node_kind', false
                        );
                    END IF;
                    v_cur_parent := (v_node->>'id')::uuid;
                    v_i := v_i + 1;
                END LOOP;
                IF v_node IS NULL THEN
                    PERFORM {schema_q}."_raise_fs_error"(
                        '{invalid}', 'invalid_input', 'mkdir path has no segments',
                        'pass a non-root directory path', NULL, 'staged_op', false
                    );
                END IF;
                v_node_id := (v_node->>'id')::uuid;
                v_affected := v_created_count;
            ELSE
                v_parent_path := {schema_q}."_path_parent"(v_path);
                IF v_parent_path = '/' THEN
                    v_parent := NULL;
                ELSE
                    v_parent := {schema_q}."_try_resolve_path"(v_s_ws, v_parent_path, false);
                    IF v_parent IS NULL THEN
                        PERFORM {schema_q}."_raise_fs_error"(
                            '{not_found}', 'not_found',
                            'parent path not found: ' || COALESCE(v_parent_path, ''),
                            'create the parent directory first', v_parent_path, NULL, false
                        );
                    END IF;
                END IF;
                v_node := {schema_q}."op_create_node"(
                    v_s_ws, (v_parent->>'id')::uuid,
                    {schema_q}."_path_name"(v_path), 'directory', NULL,
                    v_op_ctx, p_max_nodes
                );
                v_node_id := (v_node->>'id')::uuid;
                v_affected := 1;
            END IF;
        ELSIF rec.{o_op} = 'move' THEN
            v_node := {schema_q}."_try_resolve_path"(
                v_s_ws, rec.{o_payload}->>'source', false
            );
            IF v_node IS NULL THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{not_found}', 'not_found',
                    'move source not found: ' || COALESCE(rec.{o_payload}->>'source', ''),
                    NULL, NULL, NULL, false
                );
            END IF;
            v_path := rec.{o_payload}->>'destination';
            v_parent_path := {schema_q}."_path_parent"(v_path);
            IF v_parent_path = '/' THEN
                v_parent := NULL;
            ELSE
                v_parent := {schema_q}."_try_resolve_path"(v_s_ws, v_parent_path, false);
                IF v_parent IS NULL THEN
                    PERFORM {schema_q}."_raise_fs_error"(
                        '{not_found}', 'not_found',
                        'move destination parent not found: ' || COALESCE(v_parent_path, ''),
                        NULL, v_parent_path, NULL, false
                    );
                END IF;
            END IF;
            v_node := {schema_q}."op_move_node"(
                (v_node->>'id')::uuid,
                (v_parent->>'id')::uuid,
                {schema_q}."_path_name"(v_path),
                v_op_ctx
            );
            v_node_id := (v_node->>'id')::uuid;
            v_affected := 1;
        ELSIF rec.{o_op} = 'delete' THEN
            v_node := {schema_q}."_try_resolve_path"(
                v_s_ws, rec.{o_payload}->>'path', false
            );
            IF v_node IS NULL THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{not_found}', 'not_found',
                    'delete path not found: ' || COALESCE(rec.{o_payload}->>'path', ''),
                    NULL, NULL, NULL, false
                );
            END IF;
            v_affected := {schema_q}."op_soft_delete"(
                (v_node->>'id')::uuid,
                COALESCE((rec.{o_payload}->>'recursive')::boolean, false),
                v_op_ctx
            );
            v_node_id := (v_node->>'id')::uuid;
        ELSIF rec.{o_op} = 'restore' THEN
            v_node := {schema_q}."_try_resolve_path"(
                v_s_ws, rec.{o_payload}->>'path', true
            );
            IF v_node IS NULL THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{not_found}', 'not_found',
                    'restore path not found: ' || COALESCE(rec.{o_payload}->>'path', ''),
                    NULL, NULL, NULL, false
                );
            END IF;
            IF v_node->>'deleted_at' IS NULL THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{invalid}', 'invalid_input',
                    'path is not deleted; nothing to restore',
                    'restore only soft-deleted entries', NULL, 'staged_op', false
                );
            END IF;
            PERFORM {schema_q}."op_restore"((v_node->>'id')::uuid, v_op_ctx);
            v_node_id := (v_node->>'id')::uuid;
            v_affected := 1;
        END IF;

        v_ops := v_ops || pg_catalog.jsonb_build_array(
            pg_catalog.jsonb_build_object(
                'op_id', rec.op_id,
                'ordinal', rec.ordinal,
                'node_id', v_node_id,
                'revision_id', v_revision_id,
                'affected_nodes', v_affected
            )
        );
    END LOOP;

    v_committed_at := now();
    v_result := pg_catalog.jsonb_build_object(
        'session_id', p_session,
        'operations', v_ops,
        'committed_at', v_committed_at
    );
    INSERT INTO {op_log_from} ({log_cols}) VALUES (
        {schema_q}."_uuid_v7"(), v_s_ws, NULL, 'commit', v_actor, NULL, NULL, NULL,
        pg_catalog.jsonb_build_object('session_id', p_session, 'result', v_result), now()
    );
    UPDATE {sessions_from} SET
        {sess_status_col} = 'committed',
        {sess_result_col} = v_result,
        {sess_finalized_col} = v_committed_at
    WHERE {sess_id} = p_session AND {sess_status} = 'open';
    RETURN v_result;
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_commit_staged",
        r#""op_commit_staged"(uuid, jsonb, bigint)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_abort_staged(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let conflict = ErrorCode::Conflict.pg_sqlstate();
    let sessions = ctx.refs.staging_sessions();
    let sessions_from = sessions.qualified().to_string();
    let s_id = sessions.col("id")?;
    let s_status = sessions.col("status")?;
    let s_expires = sessions.col("expires_at")?;
    sessions.record(
        ctx.usage,
        holtfs_core::contract::UseContext::Update,
        &["status", "finalized_at"],
    )?;

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_abort_staged"(
    p_session uuid,
    p_expire_before timestamptz DEFAULT NULL,
    p_ctx jsonb DEFAULT '{{}}'::jsonb
)
RETURNS void
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_status text;
    v_expires timestamptz;
BEGIN
    SELECT s.{s_status}, s.{s_expires} INTO v_status, v_expires
    FROM {sessions_from} s
    WHERE s.{s_id} = p_session
    FOR UPDATE;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'staging session not found: ' || COALESCE(p_session::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    IF v_status = 'aborted' THEN
        RETURN;
    END IF;
    IF v_status = 'committed' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'a committed staging session cannot be aborted',
            'committed staging sessions are immutable',
            NULL, 'staging_status', false
        );
    END IF;
    IF p_expire_before IS NULL THEN
        UPDATE {sessions_from} SET status = 'aborted', finalized_at = now()
        WHERE {s_id} = p_session AND {s_status} = 'open';
    ELSE
        IF v_expires > p_expire_before THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{conflict}', 'conflict',
                'staging session has not reached its expiry deadline',
                'wait for the expiry deadline before expiring it',
                NULL, 'staging_expiry', false
            );
        END IF;
        UPDATE {sessions_from} SET status = 'aborted', finalized_at = p_expire_before
        WHERE {s_id} = p_session AND {s_status} = 'open';
    END IF;
    RETURN;
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_abort_staged",
        r#""op_abort_staged"(uuid, timestamptz, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_create_upload(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let idem_conflict = ErrorCode::IdempotencyConflict.pg_sqlstate();
    let unsupported = ErrorCode::Unsupported.pg_sqlstate();
    let uploads = ctx.refs.upload_requests();
    let uploads_from = uploads.qualified().to_string();
    let projection = uploads.projection(ctx.usage, Some("u"))?;
    let insert_cols = uploads.insert_columns(
        ctx.usage,
        &[
            "id",
            "workspace_id",
            "path",
            "staging_key",
            "expected_hash",
            "expected_size",
            "mime_type",
            "base_revision_id",
            "status",
            "actor",
            "idempotency_key",
            "request_fingerprint",
            "expires_at",
        ],
    )?;
    let u_id = uploads.col("id")?;
    let u_ws = uploads.col("workspace_id")?;
    let u_idem = uploads.col("idempotency_key")?;
    let upload_json = upload_json();

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_create_upload"(p_upload jsonb, p_ctx jsonb)
RETURNS jsonb
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_ctx jsonb := COALESCE(p_ctx, '{{}}'::jsonb);
    v_actor text := COALESCE(p_ctx, '{{}}'::jsonb)->>'actor';
    v_key text := COALESCE(p_ctx, '{{}}'::jsonb)->>'idempotency_key';
    v_id uuid;
    v_ws uuid;
    v_path text;
    v_staging_key text;
    v_hash text;
    v_size bigint;
    v_mime text;
    v_base uuid;
    v_expires timestamptz;
    v_fp text;
    v_u_id uuid;
    v_u_ws uuid;
    v_u_path text;
    v_u_staging_key text;
    v_u_hash text;
    v_u_size bigint;
    v_u_mime text;
    v_u_base uuid;
    v_u_status text;
    v_u_actor text;
    v_u_idem text;
    v_u_fp text;
    v_u_expires timestamptz;
    v_u_result jsonb;
    v_u_created timestamptz;
    v_u_finalized timestamptz;
BEGIN
    IF p_upload IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'upload request payload is required',
            'pass an upload request object', NULL, 'upload_request', false
        );
    END IF;
    v_id := (p_upload->>'id')::uuid;
    v_ws := (p_upload->>'workspace_id')::uuid;
    v_path := p_upload->>'path';
    v_staging_key := p_upload->>'staging_key';
    v_hash := p_upload->>'expected_hash';
    v_size := (p_upload->>'expected_size')::bigint;
    v_mime := p_upload->>'mime_type';
    v_base := (p_upload->>'base_revision_id')::uuid;
    v_expires := (p_upload->>'expires_at')::timestamptz;
    IF v_id IS NULL OR v_ws IS NULL OR v_path IS NULL OR v_staging_key IS NULL
        OR v_hash IS NULL OR v_size IS NULL OR v_mime IS NULL OR v_expires IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'upload request is missing required fields',
            'pass id/workspace_id/path/staging_key/expected_hash/expected_size/mime_type/expires_at',
            NULL, 'upload_request', false
        );
    END IF;
    IF v_path = '/' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            'P0108', 'invalid_path', 'cannot upload to the workspace root',
            'choose a file path below the root', v_path, 'workspace_path', false
        );
    END IF;
    IF v_staging_key <> 'staging/' || v_ws::text || '/' || v_id::text THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'upload staging_key does not match its workspace and id',
            'use the canonical staging/<workspace>/<upload> key',
            NULL, 'upload_staging_key', false
        );
    END IF;
    IF v_hash !~ '^[0-9a-f]{{64}}$' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'upload sha256 must be a lowercase hex digest',
            'compute the lowercase sha256 of the uploaded bytes',
            NULL, 'upload_hash', false
        );
    END IF;
    IF v_size < 0 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'upload size must be non-negative',
            'pass a non-negative byte length', NULL, 'upload_size', false
        );
    END IF;
    IF v_mime = '' OR pg_catalog.regexp_like(v_mime, E'[\\x01-\\x1F\\x7F]') THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'upload mime_type must be non-empty and printable',
            'pass a MIME type such as application/octet-stream',
            NULL, 'upload_mime', false
        );
    END IF;
    IF v_expires <= now() THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'upload expiry must be in the future',
            'extend the finalization deadline', NULL, 'upload_expiry', false
        );
    END IF;
    IF v_base IS NOT NULL THEN
        IF '{profile}' <> 'full' THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{unsupported}', 'unsupported',
                'upload with base_revision_id is not available: this workspace has no revision chain',
                'omit base_revision_id on current_only layouts',
                NULL, 'upload_base', false
            );
        END IF;
    END IF;

    v_fp := '{{"base":'
        || CASE WHEN v_base IS NULL THEN 'null'
                ELSE pg_catalog.to_json(v_base::text)::text END
        || ',"hash":' || pg_catalog.to_json(v_hash)::text
        || ',"mime":' || pg_catalog.to_json(v_mime)::text
        || ',"path":' || pg_catalog.to_json(v_path)::text
        || ',"size":' || v_size::text
        || ',"workspace":' || pg_catalog.to_json(v_ws::text)::text || '}}';

    PERFORM {schema_q}."_lock_idem"(v_ws, v_key);
    IF v_key IS NOT NULL THEN
        SELECT {projection}
        INTO v_u_id, v_u_ws, v_u_path, v_u_staging_key, v_u_hash, v_u_size, v_u_mime,
             v_u_base, v_u_status, v_u_actor, v_u_idem, v_u_fp, v_u_expires,
             v_u_result, v_u_created, v_u_finalized
        FROM {uploads_from} u
        WHERE u.{u_ws} = v_ws AND u.{u_idem} = v_key
        FOR UPDATE;
        IF FOUND THEN
            IF v_u_fp <> v_fp THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{idem_conflict}', 'idempotency_conflict',
                    'idempotency key reused with a different request: ' || v_key,
                    'use a fresh idempotency key or replay the exact same request',
                    NULL, 'idempotency_key', false
                );
            END IF;
            RETURN {upload_json};
        END IF;
    END IF;
    SELECT {projection}
    INTO v_u_id, v_u_ws, v_u_path, v_u_staging_key, v_u_hash, v_u_size, v_u_mime,
         v_u_base, v_u_status, v_u_actor, v_u_idem, v_u_fp, v_u_expires,
         v_u_result, v_u_created, v_u_finalized
    FROM {uploads_from} u
    WHERE u.{u_id} = v_id
    FOR UPDATE;
    IF FOUND THEN
        IF v_u_fp <> v_fp THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{idem_conflict}', 'idempotency_conflict',
                'upload id reused with a different request: ' || v_id::text,
                'use a fresh upload id for a different request',
                NULL, 'upload_id', false
            );
        END IF;
        RETURN {upload_json};
    END IF;

    INSERT INTO {uploads_from} ({insert_cols}) VALUES (
        v_id, v_ws, v_path, v_staging_key, v_hash, v_size, v_mime, v_base,
        'pending', v_actor, v_key, v_fp, v_expires
    );
    SELECT {projection}
    INTO v_u_id, v_u_ws, v_u_path, v_u_staging_key, v_u_hash, v_u_size, v_u_mime,
         v_u_base, v_u_status, v_u_actor, v_u_idem, v_u_fp, v_u_expires,
         v_u_result, v_u_created, v_u_finalized
    FROM {uploads_from} u
    WHERE u.{u_id} = v_id;
    RETURN {upload_json};
END;
$holtfs$;
"#,
        profile = if ctx.refs.profile() == RevisionChain::Full {
            "full"
        } else {
            "current_only"
        }
    );

    ctx.push(
        "op_create_upload",
        r#""op_create_upload"(jsonb, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_get_upload(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let uploads = ctx.refs.upload_requests();
    let uploads_from = uploads.qualified().to_string();
    let projection = uploads.projection(ctx.usage, Some("u"))?;
    let u_id = uploads.col("id")?;
    let upload_json = upload_json();

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_get_upload"(p_upload uuid)
RETURNS jsonb
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_u_id uuid;
    v_u_ws uuid;
    v_u_path text;
    v_u_staging_key text;
    v_u_hash text;
    v_u_size bigint;
    v_u_mime text;
    v_u_base uuid;
    v_u_status text;
    v_u_actor text;
    v_u_idem text;
    v_u_fp text;
    v_u_expires timestamptz;
    v_u_result jsonb;
    v_u_created timestamptz;
    v_u_finalized timestamptz;
BEGIN
    SELECT {projection}
    INTO v_u_id, v_u_ws, v_u_path, v_u_staging_key, v_u_hash, v_u_size, v_u_mime,
         v_u_base, v_u_status, v_u_actor, v_u_idem, v_u_fp, v_u_expires,
         v_u_result, v_u_created, v_u_finalized
    FROM {uploads_from} u
    WHERE u.{u_id} = p_upload;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'upload request not found: ' || COALESCE(p_upload::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    RETURN {upload_json};
END;
$holtfs$;
"#
    );

    ctx.push("op_get_upload", r#""op_get_upload"(uuid)"#, true, sql)?;
    Ok(())
}

fn emit_commit_upload(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let conflict = ErrorCode::Conflict.pg_sqlstate();
    let unsupported = ErrorCode::Unsupported.pg_sqlstate();
    let uploads = ctx.refs.upload_requests();
    let uploads_from = uploads.qualified().to_string();
    let projection = uploads.projection(ctx.usage, Some("u"))?;
    let u_id = uploads.col("id")?;
    let u_status = uploads.col("status")?;
    let u_result = uploads.col("result")?;
    let u_finalized = uploads.col("finalized_at")?;
    uploads.record(
        ctx.usage,
        holtfs_core::contract::UseContext::Update,
        &["status", "result", "finalized_at"],
    )?;

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_commit_upload"(
    p_upload uuid,
    p_rev jsonb,
    p_ctx jsonb
)
RETURNS jsonb
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_ctx jsonb := COALESCE(p_ctx, '{{}}'::jsonb);
    v_actor text := COALESCE(p_ctx, '{{}}'::jsonb)->>'actor';
    v_key text := COALESCE(p_ctx, '{{}}'::jsonb)->>'idempotency_key';
    v_u_id uuid;
    v_u_ws uuid;
    v_u_path text;
    v_u_staging_key text;
    v_u_hash text;
    v_u_size bigint;
    v_u_mime text;
    v_u_base uuid;
    v_u_status text;
    v_u_actor text;
    v_u_idem text;
    v_u_fp text;
    v_u_expires timestamptz;
    v_u_result jsonb;
    v_u_created timestamptz;
    v_u_finalized timestamptz;
    v_committed_at timestamptz;
    v_result jsonb;
    v_op_ctx jsonb;
    v_node jsonb;
    v_write jsonb;
    v_node_id uuid;
    v_revision_id uuid;
    v_parent jsonb;
    v_parent_path text;
BEGIN
    SELECT {projection}
    INTO v_u_id, v_u_ws, v_u_path, v_u_staging_key, v_u_hash, v_u_size, v_u_mime,
         v_u_base, v_u_status, v_u_actor, v_u_idem, v_u_fp, v_u_expires,
         v_u_result, v_u_created, v_u_finalized
    FROM {uploads_from} u
    WHERE u.{u_id} = p_upload
    FOR UPDATE;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            'P0101', 'not_found',
            'upload request not found: ' || COALESCE(p_upload::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    IF v_u_status = 'committed' THEN
        IF v_u_result IS NULL THEN
            PERFORM {schema_q}."_raise_fs_error"(
                'P0120', 'internal', 'committed upload request has no result',
                'the upload request record is corrupted', NULL, 'upload_result', false
            );
        END IF;
        RETURN v_u_result;
    END IF;
    IF v_u_status <> 'pending' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'upload request is ' || v_u_status || ': ' || p_upload::text,
            'terminal upload requests are immutable', NULL, 'upload_status', false
        );
    END IF;
    IF v_u_expires <= now() THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'upload request has expired: ' || p_upload::text,
            'start a fresh upload request', NULL, 'upload_expiry', false
        );
    END IF;
    PERFORM {schema_q}."_validate_revision"(p_rev);
    IF (p_rev->>'operation') IS DISTINCT FROM 'write' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'an uploaded revision operation must be write',
            'finalize with a write revision', NULL, 'upload_revision', false
        );
    END IF;
    IF ((p_rev->>'base_revision_id')::uuid) IS DISTINCT FROM v_u_base THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'upload base_revision_id differs from the pending request',
            'finalize with a revision matching the request base', NULL, 'upload_base', false
        );
    END IF;
    IF (p_rev->>'content_hash') <> v_u_hash
        OR (p_rev->>'size_bytes')::bigint <> v_u_size
        OR (p_rev->>'mime_type') <> v_u_mime THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'verified upload metadata differs from the pending request',
            'verify the staging object hash, size, and MIME type before finalizing',
            NULL, 'upload_metadata', false
        );
    END IF;
    IF p_rev#>>'{{content,storage}}' <> 'external'
        OR p_rev#>>'{{content,content_key}}' <> 'content/' || v_u_hash THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input',
            'uploaded revision must reference its canonical managed content key',
            'use content/<sha256> as the external content key',
            NULL, 'upload_content_key', false
        );
    END IF;
    IF v_u_base IS NOT NULL AND '{profile}' <> 'full' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{unsupported}', 'unsupported',
            'upload finalize with base_revision_id is not available: this workspace has no revision chain',
            'omit base_revision_id on current_only layouts', NULL, 'upload_base', false
        );
    END IF;

    PERFORM {schema_q}."_lock_tree"(v_u_ws);
    v_op_ctx := pg_catalog.jsonb_build_object(
        'actor', v_actor,
        'idempotency_key', COALESCE(v_key, 'upload:' || p_upload::text)
    );
    v_node := {schema_q}."_try_resolve_path"(v_u_ws, v_u_path, false);
    IF v_node IS NOT NULL THEN
        v_write := {schema_q}."op_write_content"(
            (v_node->>'id')::uuid, p_rev, v_op_ctx
        );
        v_node_id := (v_node->>'id')::uuid;
        IF v_write->>'versioning' = 'versioned' THEN
            v_revision_id := (v_write->>'id')::uuid;
        END IF;
        v_node := {schema_q}."op_get_node"(v_u_ws, v_node_id, true);
    ELSE
        IF (p_rev->>'base_revision_id') IS NOT NULL THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{conflict}', 'conflict',
                'a base_revision_id was supplied but the target file does not exist',
                'create the file first or omit base_revision_id', NULL, 'revision_base', false
            );
        END IF;
        v_parent_path := {schema_q}."_path_parent"(v_u_path);
        IF v_parent_path = '/' THEN
            v_parent := NULL;
        ELSE
            v_parent := {schema_q}."_try_resolve_path"(v_u_ws, v_parent_path, false);
            IF v_parent IS NULL THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    'P0101', 'not_found',
                    'upload destination parent not found: ' || COALESCE(v_parent_path, ''),
                    'create the destination directory first', v_parent_path, NULL, false
                );
            END IF;
        END IF;
        v_node := {schema_q}."op_create_node"(
            v_u_ws, (v_parent->>'id')::uuid,
            {schema_q}."_path_name"(v_u_path), 'file', p_rev, v_op_ctx, NULL
        );
        v_node_id := (v_node->>'id')::uuid;
        IF (v_node->>'current_revision_id') IS NOT NULL THEN
            v_revision_id := (v_node->>'current_revision_id')::uuid;
        END IF;
    END IF;

    v_committed_at := now();
    IF v_revision_id IS NOT NULL THEN
        v_result := pg_catalog.jsonb_build_object(
            'upload_id', p_upload,
            'node_id', v_node_id,
            'revision_id', v_revision_id,
            'committed_at', v_committed_at
        );
    ELSE
        v_result := pg_catalog.jsonb_build_object(
            'upload_id', p_upload,
            'node_id', v_node_id,
            'revision_id', NULL,
            'committed_at', v_committed_at,
            'current_only_result', pg_catalog.jsonb_build_object(
                'version', 1, 'node', v_node
            )
        );
    END IF;
    UPDATE {uploads_from} SET
        {u_status} = 'committed',
        {u_result} = v_result,
        {u_finalized} = v_committed_at
    WHERE {u_id} = p_upload AND {u_status} = 'pending';
    RETURN v_result;
END;
$holtfs$;
"#,
        profile = if ctx.refs.profile() == RevisionChain::Full {
            "full"
        } else {
            "current_only"
        }
    );

    ctx.push(
        "op_commit_upload",
        r#""op_commit_upload"(uuid, jsonb, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_abort_upload(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let conflict = ErrorCode::Conflict.pg_sqlstate();
    let uploads = ctx.refs.upload_requests();
    let uploads_from = uploads.qualified().to_string();
    let u_id = uploads.col("id")?;
    let u_status = uploads.col("status")?;
    let u_expires = uploads.col("expires_at")?;
    uploads.record(
        ctx.usage,
        holtfs_core::contract::UseContext::Update,
        &["status", "finalized_at"],
    )?;

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_abort_upload"(
    p_upload uuid,
    p_expire_before timestamptz DEFAULT NULL,
    p_ctx jsonb DEFAULT '{{}}'::jsonb
)
RETURNS void
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_status text;
    v_expires timestamptz;
BEGIN
    SELECT u.{u_status}, u.{u_expires} INTO v_status, v_expires
    FROM {uploads_from} u
    WHERE u.{u_id} = p_upload
    FOR UPDATE;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'upload request not found: ' || COALESCE(p_upload::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    IF v_status = 'aborted' THEN
        RETURN;
    END IF;
    IF v_status = 'committed' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'a committed upload request cannot be aborted',
            'committed upload requests are immutable', NULL, 'upload_status', false
        );
    END IF;
    IF p_expire_before IS NULL THEN
        UPDATE {uploads_from} SET status = 'aborted', finalized_at = now()
        WHERE {u_id} = p_upload AND {u_status} = 'pending';
    ELSE
        IF v_expires > p_expire_before THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{conflict}', 'conflict',
                'upload request has not reached its expiry deadline',
                'wait for the expiry deadline before expiring it',
                NULL, 'upload_expiry', false
            );
        END IF;
        UPDATE {uploads_from} SET status = 'aborted', finalized_at = p_expire_before
        WHERE {u_id} = p_upload AND {u_status} = 'pending';
    END IF;
    RETURN;
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_abort_upload",
        r#""op_abort_upload"(uuid, timestamptz, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_acquire_lease(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let idem_conflict = ErrorCode::IdempotencyConflict.pg_sqlstate();
    let leases = ctx.refs.object_leases();
    let leases_from = leases.qualified().to_string();
    let projection = leases.projection(ctx.usage, Some("l"))?;
    let insert_cols = leases.insert_columns(
        ctx.usage,
        &[
            "id",
            "workspace_id",
            "content_key",
            "expires_at",
            "created_at",
        ],
    )?;
    let l_id = leases.col("id")?;

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_acquire_lease"(p_lease jsonb, p_ctx jsonb)
RETURNS void
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_id uuid;
    v_ws uuid;
    v_key text;
    v_expires timestamptz;
    v_created timestamptz;
    v_l_id uuid;
    v_l_ws uuid;
    v_l_key text;
    v_l_expires timestamptz;
    v_l_created timestamptz;
BEGIN
    IF p_lease IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'object lease payload is required',
            'pass an object lease object', NULL, 'object_lease', false
        );
    END IF;
    v_id := (p_lease->>'id')::uuid;
    v_ws := (p_lease->>'workspace_id')::uuid;
    v_key := p_lease->>'content_key';
    v_expires := (p_lease->>'expires_at')::timestamptz;
    v_created := (p_lease->>'created_at')::timestamptz;
    IF v_id IS NULL OR v_ws IS NULL OR v_key IS NULL OR v_key = ''
        OR v_expires IS NULL OR v_created IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'object lease is missing required fields',
            'pass id/workspace_id/content_key/expires_at/created_at',
            NULL, 'object_lease', false
        );
    END IF;
    IF v_expires <= now() THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'object lease expiry must be in the future',
            'extend the lease deadline', NULL, 'lease_expiry', false
        );
    END IF;
    PERFORM pg_catalog.pg_advisory_xact_lock(
        pg_catalog.hashtextextended('object-lease:' || v_id::text, 0)
    );
    SELECT {projection}
    INTO v_l_id, v_l_ws, v_l_key, v_l_expires, v_l_created
    FROM {leases_from} l
    WHERE l.{l_id} = v_id;
    IF FOUND THEN
        IF v_l_ws <> v_ws OR v_l_key <> v_key
            OR pg_catalog.date_trunc('microseconds', v_l_expires)
               <> pg_catalog.date_trunc('microseconds', v_expires)
            OR pg_catalog.date_trunc('microseconds', v_l_created)
               <> pg_catalog.date_trunc('microseconds', v_created) THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{idem_conflict}', 'idempotency_conflict',
                'object lease id reused with different fields: ' || v_id::text,
                'use a fresh lease id', NULL, 'object_lease_id', false
            );
        END IF;
        RETURN;
    END IF;
    INSERT INTO {leases_from} ({insert_cols}) VALUES (
        v_id, v_ws, v_key, v_expires, v_created
    );
    RETURN;
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_acquire_lease",
        r#""op_acquire_lease"(jsonb, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_release_lease(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let leases = ctx.refs.object_leases();
    let leases_from = leases.qualified().to_string();
    let l_id = leases.col("id")?;

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_release_lease"(p_lease_id uuid, p_ctx jsonb)
RETURNS void
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
BEGIN
    DELETE FROM {leases_from} l WHERE l.{l_id} = p_lease_id;
    RETURN;
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_release_lease",
        r#""op_release_lease"(uuid, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_referenced_object_keys(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let max_batch = holtfs_core::MAX_REFERENCE_KEY_BATCH;
    let nodes_from = ctx.refs.nodes().qualified().to_string();
    let staged_from = ctx.refs.staged_ops().qualified().to_string();
    let staged = ctx.refs.staged_ops();
    let so_session = staged.col("session_id")?;
    let so_key = staged.col("content_key")?;
    let sessions_from = ctx.refs.staging_sessions().qualified().to_string();
    let sessions = ctx.refs.staging_sessions();
    let ss_id = sessions.col("id")?;
    let ss_status = sessions.col("status")?;
    let ss_expires = sessions.col("expires_at")?;
    let uploads_from = ctx.refs.upload_requests().qualified().to_string();
    let uploads = ctx.refs.upload_requests();
    let ur_status = uploads.col("status")?;
    let ur_expires = uploads.col("expires_at")?;
    let ur_key = uploads.col("staging_key")?;
    let leases_from = ctx.refs.object_leases().qualified().to_string();
    let leases = ctx.refs.object_leases();
    let l_key = leases.col("content_key")?;
    let l_expires = leases.col("expires_at")?;

    let rev_seg = if ctx.refs.profile() == RevisionChain::Full {
        let revisions = ctx
            .refs
            .revisions()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revisions"))?;
        let rev_from = revisions.qualified().to_string();
        let r_status = revisions.col("status")?;
        let r_key = revisions.col("content_key")?;
        format!(
            "EXISTS (SELECT 1 FROM {rev_from} r WHERE r.{r_status} = 'committed' AND r.{r_key} = \
             c.key)"
        )
    } else {
        let n_key = ctx.refs.nodes().col("content_key")?;
        format!("EXISTS (SELECT 1 FROM {nodes_from} n WHERE n.{n_key} = c.key)")
    };

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_referenced_object_keys"(
    p_keys text[],
    p_now timestamptz
)
RETURNS text[]
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_now timestamptz := COALESCE(p_now, now());
    v_out text[];
BEGIN
    IF p_keys IS NULL THEN
        RETURN ARRAY[]::text[];
    END IF;
    IF COALESCE(pg_catalog.array_length(p_keys, 1), 0) > {max_batch} THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input',
            'object reference batch exceeds the configured maximum',
            'split the key batch into smaller chunks',
            NULL, 'max_reference_keys', false
        );
    END IF;
    WITH candidates(key) AS (
        SELECT DISTINCT u.k FROM pg_catalog.unnest(p_keys) AS u(k)
    )
    SELECT pg_catalog.array_agg(DISTINCT c.key ORDER BY c.key) INTO v_out
    FROM candidates c
    WHERE {rev_seg}
       OR EXISTS (
            SELECT 1 FROM {staged_from} o
            JOIN {sessions_from} s ON s.{ss_id} = o.{so_session}
            WHERE s.{ss_status} = 'open' AND s.{ss_expires} > v_now
              AND o.{so_key} = c.key
       )
       OR EXISTS (
            SELECT 1 FROM {uploads_from} u
            WHERE u.{ur_status} = 'pending' AND u.{ur_expires} > v_now
              AND u.{ur_key} = c.key
       )
       OR EXISTS (
            SELECT 1 FROM {leases_from} l
            WHERE l.{l_key} = c.key AND l.{l_expires} > v_now
       );
    RETURN COALESCE(v_out, ARRAY[]::text[]);
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_referenced_object_keys",
        r#""op_referenced_object_keys"(text[], timestamptz)"#,
        true,
        sql,
    )?;
    Ok(())
}
