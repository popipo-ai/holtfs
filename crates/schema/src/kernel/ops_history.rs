//! 历史与审计函数发射器：`op_read_current` / `op_read_revision` / `op_query_ops` /
//! `op_log_operation` / `op_lookup_write_result` / `op_undo_node` / `op_undo_to`
//! （0024 §3.1、§3.2；0013 savepoint 前滚补偿）。
//!
//! `current_only` 档位不编译任何触及 `revisions` / `revision_metadata` 的 SQL：
//! `op_read_revision` / `op_undo_node` / `op_undo_to` 编译为直接抛 `P0105` 的存根；
//! `full` 档位的 `op_lookup_write_result` 同样为 `P0105` 存根。

// SQL 模板天然是长函数；raw string 的 `#` 数量由插值内容决定，统一保留可读形式。
#![allow(clippy::too_many_lines, clippy::unnecessary_wraps)]

use holtfs_core::{ErrorCode, FsError, capabilities::RevisionChain, layout::quote_pg_ident};

use super::EmitCtx;

/// 发射全部历史/审计公开函数。
pub(crate) fn emit(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    emit_read_current(ctx)?;
    emit_read_revision(ctx)?;
    emit_query_ops(ctx)?;
    emit_log_operation(ctx)?;
    emit_lookup_write_result(ctx)?;
    emit_undo_node(ctx)?;
    emit_undo_to(ctx)?;
    Ok(())
}

fn emit_read_current(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let nodes = ctx.refs.nodes();
    let nodes_from = nodes.qualified().to_string();
    let n_id = nodes.col("id")?;
    let n_deleted = nodes.col("deleted_at")?;
    let n_kind = nodes.col("kind")?;
    let n_cur = nodes.col("current_revision_id")?;

    let body = if ctx.refs.profile() == RevisionChain::Full {
        let revisions = ctx
            .refs
            .revisions()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revisions"))?;
        let metadata = ctx
            .refs
            .revision_metadata()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revision_metadata"))?;
        let rev_projection = revisions.projection(ctx.usage, Some("r"))?;
        let meta_projection = metadata.partial_projection(
            ctx.usage,
            Some("m"),
            &["integrity_status", "content_ownership"],
        )?;
        metadata.record(
            ctx.usage,
            holtfs_core::contract::UseContext::Select,
            &["revision_id"],
        )?;
        let r_id = revisions.col("id")?;
        let r_node = revisions.col("node_id")?;
        let r_status = revisions.col("status")?;
        let m_revision = metadata.col("revision_id")?;
        let rev_from = revisions.qualified().to_string();
        let meta_from = metadata.qualified().to_string();
        format!(
            r#"    SELECT {rev_projection}, {meta_projection}
    INTO v_id, v_node_id, v_base_revision_id, v_storage, v_content_text, v_content_key,
         v_content_hash, v_size_bytes, v_mime_type, v_status, v_actor, v_created_at,
         v_integrity_status, v_content_ownership
    FROM {rev_from} r
    JOIN {nodes_from} n ON n.{n_cur} = r.{r_id}
    LEFT JOIN {meta_from} m ON m.{m_revision} = r.{r_id}
    WHERE n.{n_id} = p_node
      AND n.{n_deleted} IS NULL
      AND r.{r_node} = n.{n_id}
      AND r.{r_status} = 'committed';
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'current revision not found for node ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    RETURN {schema_q}."_revision_json"(v_id, v_node_id, v_base_revision_id, v_storage, v_content_text, v_content_key, v_content_hash, v_size_bytes, v_mime_type, v_status, v_actor, v_created_at, v_integrity_status, v_content_ownership)
        || pg_catalog.jsonb_build_object('versioning', 'versioned');"#
        )
    } else {
        let c_text = nodes.col("content_text")?;
        let c_key = nodes.col("content_key")?;
        let c_hash = nodes.col("content_hash")?;
        let c_size = nodes.col("size_bytes")?;
        let c_mime = nodes.col("mime_type")?;
        let c_integrity = nodes.col("integrity_status")?;
        let c_ownership = nodes.col("content_ownership")?;
        let c_actor = nodes.col("actor")?;
        format!(
            r#"    SELECT n.{c_text}, n.{c_key}, n.{c_hash}, n.{c_size}, n.{c_mime},
           n.{c_integrity}, n.{c_ownership}, n.{c_actor}
    INTO v_content_text, v_content_key, v_content_hash, v_size_bytes, v_mime_type,
         v_integrity_status, v_content_ownership, v_actor
    FROM {nodes_from} n
    WHERE n.{n_id} = p_node AND n.{n_deleted} IS NULL AND n.{n_kind} = 'file';
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'current content not found for node ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    IF v_content_key IS NOT NULL THEN
        v_content := pg_catalog.jsonb_build_object(
            'storage', 'external', 'content_key', v_content_key
        );
    ELSE
        v_content := pg_catalog.jsonb_build_object(
            'storage', 'inline', 'text', v_content_text
        );
    END IF;
    RETURN pg_catalog.jsonb_build_object(
        'versioning', 'unversioned',
        'node_id', p_node,
        'content', v_content,
        'content_hash', v_content_hash,
        'size_bytes', v_size_bytes,
        'mime_type', v_mime_type,
        'integrity_status', v_integrity_status,
        'content_ownership', v_content_ownership,
        'actor', v_actor
    );"#
        )
    };

    let declares = if ctx.refs.profile() == RevisionChain::Full {
        ""
    } else {
        "    v_content jsonb;\n"
    };

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_read_current"(p_node uuid)
RETURNS jsonb
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_id uuid;
    v_node_id uuid;
    v_base_revision_id uuid;
    v_storage text;
    v_content_text text;
    v_content_key text;
    v_content_hash text;
    v_size_bytes bigint;
    v_mime_type text;
    v_status text;
    v_actor text;
    v_created_at timestamptz;
    v_integrity_status text;
    v_content_ownership text;
{declares}BEGIN
{body}
END;
$holtfs$;
"#
    );

    ctx.push("op_read_current", r#""op_read_current"(uuid)"#, true, sql)?;
    Ok(())
}

fn emit_read_revision(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let body = if ctx.refs.profile() == RevisionChain::Full {
        format!(r#"    RETURN {schema_q}."_revision_by_id"(p_revision);"#)
    } else {
        format!(
            r#"    PERFORM {schema_q}."_raise_fs_error"(
        'P0105', 'unsupported',
        'read_revision is not available: this workspace has no revision chain',
        'check capabilities() and use current-content operations instead',
        NULL, 'revision_chain', false
    );"#
        )
    };

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_read_revision"(p_revision uuid)
RETURNS jsonb
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
BEGIN
{body}
END;
$holtfs$;
"#
    );

    ctx.push("op_read_revision", r#""op_read_revision"(uuid)"#, true, sql)?;
    Ok(())
}

fn emit_query_ops(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let op_log = ctx.refs.op_log();
    let op_log_from = op_log.qualified().to_string();
    let projection = op_log.projection(ctx.usage, Some("o"))?;
    let log_id = quote_pg_ident("log_id");
    let workspace = quote_pg_ident("workspace_id");
    let node = quote_pg_ident("node_id");
    let op = quote_pg_ident("op");
    let actor = quote_pg_ident("actor");
    let idem = quote_pg_ident("idempotency_key");
    let from_rev = quote_pg_ident("from_revision_id");
    let to_rev = quote_pg_ident("to_revision_id");
    let detail = quote_pg_ident("detail");
    let created = quote_pg_ident("created_at");

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_query_ops"(p_ws uuid, p_filter jsonb)
RETURNS jsonb
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_filter jsonb := COALESCE(p_filter, '{{}}'::jsonb);
    v_result jsonb;
BEGIN
    IF v_filter->>'node_id' IS NOT NULL
        AND v_filter->>'node_id' !~ '^[0-9a-fA-F-]{{36}}$' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'filter node_id must be a UUID',
            'pass a valid UUID string', NULL, 'op_filter', false
        );
    END IF;
    IF v_filter->>'after' IS NOT NULL
        AND v_filter->>'after' !~ '^[0-9a-fA-F-]{{36}}$' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'filter after must be a UUID',
            'pass a valid UUID string', NULL, 'op_filter', false
        );
    END IF;
    IF v_filter->>'limit' IS NOT NULL
        AND (v_filter->>'limit' !~ '^[0-9]+$' OR (v_filter->>'limit')::bigint < 0) THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'filter limit must be a non-negative integer',
            'pass a non-negative row limit', NULL, 'op_filter', false
        );
    END IF;

    WITH entries AS (
        SELECT {projection}
        FROM {op_log_from} o
        WHERE o.{workspace} = p_ws
          AND (v_filter->>'node_id' IS NULL OR o.{node} = (v_filter->>'node_id')::uuid)
          AND (v_filter->>'op' IS NULL OR o.{op} = v_filter->>'op')
          AND (v_filter->>'actor' IS NULL OR o.{actor} = v_filter->>'actor')
          AND (v_filter->>'after' IS NULL OR o.{log_id} > (v_filter->>'after')::uuid)
          AND (v_filter->>'idempotency_key' IS NULL
               OR o.{idem} = v_filter->>'idempotency_key')
        ORDER BY o.{created} DESC, o.{log_id} DESC
        LIMIT COALESCE((v_filter->>'limit')::bigint, 9223372036854775807)
    )
    SELECT pg_catalog.jsonb_agg(
        pg_catalog.jsonb_build_object(
            'log_id', e.{log_id},
            'workspace_id', e.{workspace},
            'node_id', e.{node},
            'op', e.{op},
            'actor', e.{actor},
            'idempotency_key', e.{idem},
            'from_revision_id', e.{from_rev},
            'to_revision_id', e.{to_rev},
            'detail', e.{detail},
            'created_at', e.{created}
        ) ORDER BY e.{created} DESC, e.{log_id} DESC
    )
    INTO v_result
    FROM entries e;
    RETURN COALESCE(v_result, '[]'::jsonb);
END;
$holtfs$;
"#
    );

    ctx.push("op_query_ops", r#""op_query_ops"(uuid, jsonb)"#, true, sql)?;
    Ok(())
}

fn emit_log_operation(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let op_log = ctx.refs.op_log();
    let op_log_from = op_log.qualified().to_string();
    let insert_cols = op_log.insert_columns(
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
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_log_operation"(
    p_ws uuid,
    p_record jsonb,
    p_ctx jsonb
)
RETURNS uuid
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_record jsonb := COALESCE(p_record, '{{}}'::jsonb);
    v_op text := COALESCE(p_record, '{{}}'::jsonb)->>'op';
    v_log_id uuid;
BEGIN
    IF v_op IS NULL OR v_op NOT IN (
        'create', 'write', 'mkdir', 'move', 'delete', 'restore', 'commit', 'undo'
    ) THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'log record op is invalid',
            'pass one of create/write/mkdir/move/delete/restore/commit/undo',
            NULL, 'op_log_record', false
        );
    END IF;
    IF v_record->>'node' IS NOT NULL
        AND v_record->>'node' !~ '^[0-9a-fA-F-]{{36}}$' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'log record node must be a UUID',
            'pass a valid UUID or omit node', NULL, 'op_log_record', false
        );
    END IF;
    IF v_record->>'from_revision' IS NOT NULL
        AND v_record->>'from_revision' !~ '^[0-9a-fA-F-]{{36}}$' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'log record from_revision must be a UUID',
            'pass a valid UUID or omit from_revision', NULL, 'op_log_record', false
        );
    END IF;
    IF v_record->>'to_revision' IS NOT NULL
        AND v_record->>'to_revision' !~ '^[0-9a-fA-F-]{{36}}$' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'log record to_revision must be a UUID',
            'pass a valid UUID or omit to_revision', NULL, 'op_log_record', false
        );
    END IF;

    v_log_id := {schema_q}."_uuid_v7"();
    INSERT INTO {op_log_from} ({insert_cols}) VALUES (
        v_log_id, p_ws,
        (v_record->>'node')::uuid,
        v_op,
        COALESCE(v_record->>'actor', COALESCE(p_ctx, '{{}}'::jsonb)->>'actor'),
        COALESCE(v_record->>'idempotency_key', COALESCE(p_ctx, '{{}}'::jsonb)->>'idempotency_key'),
        (v_record->>'from_revision')::uuid,
        (v_record->>'to_revision')::uuid,
        COALESCE(v_record->'detail', '{{}}'::jsonb),
        now()
    );
    RETURN v_log_id;
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_log_operation",
        r#""op_log_operation"(uuid, jsonb, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_lookup_write_result(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let idem_conflict = ErrorCode::IdempotencyConflict.pg_sqlstate();
    let op_log_from = ctx.refs.op_log().qualified().to_string();

    let body = if ctx.refs.profile() == RevisionChain::CurrentOnly {
        format!(
            r#"    IF p_key IS NULL THEN
        RETURN NULL;
    END IF;
    SELECT o.detail INTO v_detail
    FROM {op_log_from} o
    WHERE o.workspace_id = p_ws AND o.idempotency_key = p_key
    ORDER BY o.created_at DESC, o.log_id DESC
    LIMIT 1;
    IF NOT FOUND THEN
        RETURN NULL;
    END IF;
    IF COALESCE(v_detail->>'request_fingerprint', '') <> p_fingerprint THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{idem_conflict}', 'idempotency_conflict',
            'idempotency key reused with a different request: ' || p_key,
            'use a fresh idempotency key for a different request, or replay the exact same one',
            NULL, 'idempotency_key', false
        );
    END IF;
    v_node := v_detail->'current_only_result'->'node';
    IF v_node IS NULL
        OR COALESCE(v_detail->'current_only_result'->>'version', '') <> '1' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            'P0120', 'internal',
            'committed current_only write is missing or has an unknown result receipt',
            'the op_log idempotency record is corrupted', NULL, 'op_log_detail', false
        );
    END IF;
    RETURN v_node;"#
        )
    } else {
        format!(
            r#"    PERFORM {schema_q}."_raise_fs_error"(
        'P0105', 'unsupported',
        'lookup_write_result is only available on current_only layouts',
        'use read_current / query_ops on full revision chains',
        NULL, 'revision_chain', false
    );"#
        )
    };

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_lookup_write_result"(
    p_ws uuid,
    p_key text,
    p_fingerprint text
)
RETURNS jsonb
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_detail jsonb;
    v_node jsonb;
BEGIN
{body}
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_lookup_write_result",
        r#""op_lookup_write_result"(uuid, text, text)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_undo_node(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let conflict = ErrorCode::Conflict.pg_sqlstate();
    let idem_conflict = ErrorCode::IdempotencyConflict.pg_sqlstate();
    let internal = ErrorCode::Internal.pg_sqlstate();

    let body = if ctx.refs.profile() == RevisionChain::Full {
        let nodes = ctx.refs.nodes();
        let nodes_from = nodes.qualified().to_string();
        let n_id = nodes.col("id")?;
        let n_ws = nodes.col("workspace_id")?;
        let n_kind = nodes.col("kind")?;
        let n_cur = nodes.col("current_revision_id")?;
        let n_deleted = nodes.col("deleted_at")?;
        let revisions = ctx
            .refs
            .revisions()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revisions"))?;
        let metadata = ctx
            .refs
            .revision_metadata()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revision_metadata"))?;
        let rev_from = revisions.qualified().to_string();
        let meta_from = metadata.qualified().to_string();
        let r_id = revisions.col("id")?;
        let r_node = revisions.col("node_id")?;
        let r_status = revisions.col("status")?;
        let r_storage = revisions.col("storage")?;
        let r_text = revisions.col("content_text")?;
        let r_key = revisions.col("content_key")?;
        let r_hash = revisions.col("content_hash")?;
        let r_size = revisions.col("size_bytes")?;
        let r_mime = revisions.col("mime_type")?;
        let m_revision = metadata.col("revision_id")?;
        let m_integrity = metadata.col("integrity_status")?;
        let m_ownership = metadata.col("content_ownership")?;
        let set_current = nodes.col("current_revision_id")?;
        let rev_insert_cols = revisions.insert_columns(
            ctx.usage,
            &[
                "id",
                "node_id",
                "base_revision_id",
                "storage",
                "content_text",
                "content_key",
                "content_hash",
                "size_bytes",
                "mime_type",
                "status",
                "actor",
            ],
        )?;
        let meta_insert_cols = metadata.insert_columns(
            ctx.usage,
            &["revision_id", "integrity_status", "content_ownership"],
        )?;
        let log_insert_cols = ctx.refs.op_log().insert_columns(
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
        let op_log_from = ctx.refs.op_log().qualified().to_string();
        format!(
            r#"    SELECT n.{n_ws}, n.{n_kind}, n.{n_cur}
    INTO v_ws, v_kind, v_cur
    FROM {nodes_from} n
    WHERE n.{n_id} = p_node AND n.{n_deleted} IS NULL
    FOR UPDATE;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'node not found: ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    IF v_kind <> 'file' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            'P0109', 'wrong_kind', 'node is not a file',
            'undo only applies to files', NULL, 'node_kind', false
        );
    END IF;
    IF p_to_revision IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found', 'target revision is required',
            'pass the revision whose content should be restored', NULL, NULL, false
        );
    END IF;
    SELECT r.{r_node}, r.{r_status}, r.{r_storage}, r.{r_text}, r.{r_key},
           r.{r_hash}, r.{r_size}, r.{r_mime}, m.{m_integrity}, m.{m_ownership}
    INTO v_target_node, v_target_status, v_storage, v_content_text, v_content_key,
         v_hash, v_size, v_mime, v_integrity, v_ownership
    FROM {rev_from} r
    LEFT JOIN {meta_from} m ON m.{m_revision} = r.{r_id}
    WHERE r.{r_id} = p_to_revision;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'target revision not found: ' || COALESCE(p_to_revision::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    IF v_target_node <> p_node OR v_target_status <> 'committed' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'target revision is not a committed revision of this node',
            'choose a committed revision that belongs to the node',
            NULL, 'revision_ownership', false
        );
    END IF;

    v_rev := pg_catalog.jsonb_build_object(
        'base_revision_id', v_cur,
        'content', CASE WHEN v_storage = 'inline'
            THEN pg_catalog.jsonb_build_object('storage', 'inline', 'text', v_content_text)
            ELSE pg_catalog.jsonb_build_object('storage', 'external', 'content_key', v_content_key)
        END,
        'content_hash', v_hash,
        'size_bytes', v_size,
        'mime_type', v_mime,
        'integrity_status', v_integrity,
        'content_ownership', v_ownership,
        'status', 'committed',
        'operation', 'undo'
    );
    v_rev_fp := {schema_q}."_revision_fingerprint"(v_rev);
    v_fp := COALESCE(
        v_ctx->>'semantic_fingerprint',
        {schema_q}."_canonical_fp"(
            ARRAY['node', 'op', 'revision'],
            ARRAY[p_node::text, 'undo', v_rev_fp]
        )
    );
    PERFORM {schema_q}."_lock_idem"(v_ws, v_key);
    IF v_key IS NOT NULL THEN
        SELECT o.to_revision_id, o.detail INTO v_replay_rev, v_detail
        FROM {op_log_from} o
        WHERE o.workspace_id = v_ws AND o.idempotency_key = v_key
        ORDER BY o.created_at DESC, o.log_id DESC
        LIMIT 1;
        IF FOUND THEN
            IF COALESCE(v_detail->>'request_fingerprint', '') <> v_fp THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{idem_conflict}', 'idempotency_conflict',
                    'idempotency key reused with a different request: ' || v_key,
                    'use a fresh idempotency key for a different request, or replay the exact same one',
                    NULL, 'idempotency_key', false
                );
            END IF;
            RETURN {schema_q}."_revision_by_id"(v_replay_rev)
                || pg_catalog.jsonb_build_object('versioning', 'versioned');
        END IF;
    END IF;
    IF v_cur IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{internal}', 'internal', 'file has no committed revision',
            'the workspace tree is inconsistent; run `holtfs doctor`',
            NULL, 'current_revision_id', false
        );
    END IF;

    v_rid := pg_catalog.gen_random_uuid();
    INSERT INTO {rev_from} ({rev_insert_cols}) VALUES (
        v_rid, p_node, v_cur, v_storage, v_content_text, v_content_key,
        v_hash, v_size, v_mime, 'committed', v_actor
    );
    INSERT INTO {meta_from} ({meta_insert_cols}) VALUES (v_rid, v_integrity, v_ownership);
    UPDATE {nodes_from} SET {set_current} = v_rid
    WHERE {n_id} = p_node AND {n_cur} = v_cur;
    GET DIAGNOSTICS v_rows = ROW_COUNT;
    IF v_rows <> 1 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict', 'current revision changed during undo',
            're-read the file and retry', NULL, 'current_revision_id', false
        );
    END IF;
    INSERT INTO {op_log_from} ({log_insert_cols}) VALUES (
        {schema_q}."_uuid_v7"(), v_ws, p_node, 'undo', v_actor, v_key, v_cur, v_rid,
        pg_catalog.jsonb_build_object('request_fingerprint', v_fp), now()
    );
    RETURN {schema_q}."_revision_by_id"(v_rid)
        || pg_catalog.jsonb_build_object('versioning', 'versioned');"#
        )
    } else {
        format!(
            r#"    PERFORM {schema_q}."_raise_fs_error"(
        'P0105', 'unsupported',
        'undo_node is not available: this workspace has no revision chain',
        'check capabilities() and use current-content operations instead',
        NULL, 'revision_chain', false
    );"#
        )
    };

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_undo_node"(
    p_node uuid,
    p_to_revision uuid,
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
    v_ws uuid;
    v_kind text;
    v_cur uuid;
    v_target_node uuid;
    v_target_status text;
    v_storage text;
    v_content_text text;
    v_content_key text;
    v_hash text;
    v_size bigint;
    v_mime text;
    v_integrity text;
    v_ownership text;
    v_rev jsonb;
    v_rev_fp text;
    v_fp text;
    v_rid uuid;
    v_replay_rev uuid;
    v_detail jsonb;
    v_rows bigint;
BEGIN
{body}
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_undo_node",
        r#""op_undo_node"(uuid, uuid, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_undo_to(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let idem_conflict = ErrorCode::IdempotencyConflict.pg_sqlstate();
    let conflict = ErrorCode::Conflict.pg_sqlstate();
    let op_log_from = ctx.refs.op_log().qualified().to_string();

    let body = if ctx.refs.profile() == RevisionChain::Full {
        let nodes = ctx.refs.nodes();
        let nodes_from = nodes.qualified().to_string();
        let n_id = nodes.col("id")?;
        let n_parent = nodes.col("parent_id")?;
        let n_name = nodes.col("name")?;
        let n_deleted = nodes.col("deleted_at")?;
        let revisions = ctx
            .refs
            .revisions()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revisions"))?;
        let metadata = ctx
            .refs
            .revision_metadata()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revision_metadata"))?;
        let rev_from = revisions.qualified().to_string();
        let meta_from = metadata.qualified().to_string();
        let r_id = revisions.col("id")?;
        let r_node = revisions.col("node_id")?;
        let r_status = revisions.col("status")?;
        let r_storage = revisions.col("storage")?;
        let r_text = revisions.col("content_text")?;
        let r_key = revisions.col("content_key")?;
        let r_hash = revisions.col("content_hash")?;
        let r_size = revisions.col("size_bytes")?;
        let r_mime = revisions.col("mime_type")?;
        let m_revision = metadata.col("revision_id")?;
        let m_integrity = metadata.col("integrity_status")?;
        let m_ownership = metadata.col("content_ownership")?;
        let log_insert_cols = ctx.refs.op_log().insert_columns(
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
        format!(
            r#"    v_batch_fp := pg_catalog.encode(
        pg_catalog.sha256(pg_catalog.convert_to(
            'undo_to|' || p_ws::text || '|' || p_watermark_log_id::text || '|' || v_policy,
            'UTF8'
        )), 'hex'
    );
    PERFORM {schema_q}."_lock_tree"(p_ws);
    PERFORM {schema_q}."_lock_idem"(p_ws, v_key);
    IF v_key IS NOT NULL THEN
        SELECT o.detail INTO v_detail
        FROM {op_log_from} o
        WHERE o.workspace_id = p_ws AND o.op = 'undo' AND o.idempotency_key = v_key
        ORDER BY o.created_at DESC, o.log_id DESC
        LIMIT 1;
        IF FOUND THEN
            IF COALESCE(v_detail->>'request_fingerprint', '') <> v_batch_fp THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{idem_conflict}', 'idempotency_conflict',
                    'idempotency key reused with a different undo request: ' || v_key,
                    'use a fresh idempotency key or replay the exact same undo',
                    NULL, 'idempotency_key', false
                );
            END IF;
            RETURN COALESCE(v_detail->'report', '{{}}'::jsonb);
        END IF;
    END IF;
    v_batch_key := COALESCE(v_key, 'undo-' || pg_catalog.gen_random_uuid()::text);

    SELECT COALESCE(
        pg_catalog.array_agg(DISTINCT (pg_catalog.split_part(o.idempotency_key, ':undo-comp:', 2))::uuid),
        ARRAY[]::uuid[]
    )
    INTO v_compensated
    FROM {op_log_from} o
    WHERE o.workspace_id = p_ws
      AND o.log_id > p_watermark_log_id
      AND o.idempotency_key LIKE '%:undo-comp:%'
      AND pg_catalog.split_part(o.idempotency_key, ':undo-comp:', 2)
          ~ '^[0-9a-fA-F-]{{36}}$';

    FOR rec IN
        SELECT o.log_id, o.node_id, o.op, o.from_revision_id, o.to_revision_id, o.detail
        FROM {op_log_from} o
        WHERE o.workspace_id = p_ws AND o.log_id > p_watermark_log_id
        ORDER BY o.created_at DESC, o.log_id DESC
    LOOP
        IF rec.log_id = ANY(v_compensated) THEN
            CONTINUE;
        END IF;
        IF rec.node_id IS NULL THEN
            CONTINUE;
        END IF;
        v_comp_key := v_batch_key || ':undo-comp:' || rec.log_id::text;
        v_comp_ctx := pg_catalog.jsonb_build_object(
            'actor', v_actor, 'idempotency_key', v_comp_key
        );
        BEGIN
            IF rec.op IN ('create', 'mkdir', 'restore') THEN
                PERFORM {schema_q}."op_soft_delete"(rec.node_id, false, v_comp_ctx);
            ELSIF rec.op = 'delete' THEN
                PERFORM {schema_q}."op_restore"(rec.node_id, v_comp_ctx);
            ELSIF rec.op IN ('write', 'undo') THEN
                IF rec.from_revision_id IS NULL THEN
                    PERFORM {schema_q}."op_soft_delete"(rec.node_id, false, v_comp_ctx);
                ELSE
                    SELECT r.{r_node}, r.{r_status}, r.{r_storage}, r.{r_text},
                           r.{r_key}, r.{r_hash}, r.{r_size}, r.{r_mime},
                           m.{m_integrity}, m.{m_ownership}
                    INTO v_target_node, v_target_status, v_storage, v_content_text,
                         v_content_key, v_hash, v_size, v_mime, v_integrity, v_ownership
                    FROM {rev_from} r
                    LEFT JOIN {meta_from} m ON m.{m_revision} = r.{r_id}
                    WHERE r.{r_id} = rec.from_revision_id;
                    IF NOT FOUND OR v_target_node <> rec.node_id
                        OR v_target_status <> 'committed' THEN
                        PERFORM {schema_q}."_raise_fs_error"(
                            '{conflict}', 'conflict',
                            'write compensation target is not a committed revision of the node',
                            'the op_log window is inconsistent', NULL, 'undo_target', false
                        );
                    END IF;
                    v_rev := pg_catalog.jsonb_build_object(
                        'base_revision_id', rec.to_revision_id,
                        'content', CASE WHEN v_storage = 'inline'
                            THEN pg_catalog.jsonb_build_object('storage', 'inline', 'text', v_content_text)
                            ELSE pg_catalog.jsonb_build_object('storage', 'external', 'content_key', v_content_key)
                        END,
                        'content_hash', v_hash,
                        'size_bytes', v_size,
                        'mime_type', v_mime,
                        'integrity_status', v_integrity,
                        'content_ownership', v_ownership,
                        'status', 'committed',
                        'operation', 'undo'
                    );
                    PERFORM {schema_q}."op_write_content"(rec.node_id, v_rev, v_comp_ctx);
                END IF;
            ELSIF rec.op = 'move' THEN
                SELECT n.{n_parent}, n.{n_name} INTO v_current_parent, v_current_name
                FROM {nodes_from} n WHERE n.{n_id} = rec.node_id AND n.{n_deleted} IS NULL;
                IF NOT FOUND
                    OR ((rec.detail->>'new_parent')::uuid IS DISTINCT FROM v_current_parent)
                    OR ((rec.detail->>'new_name') IS DISTINCT FROM v_current_name) THEN
                    PERFORM {schema_q}."_raise_fs_error"(
                        '{conflict}', 'conflict',
                        'node moved after the original move; cannot compensate safely',
                        'inspect the workspace and undo manually', NULL, 'undo_move', false
                    );
                END IF;
                PERFORM {schema_q}."op_move_node"(
                    rec.node_id,
                    (rec.detail->>'from_parent')::uuid,
                    rec.detail->>'from_name',
                    v_comp_ctx
                );
            ELSE
                CONTINUE;
            END IF;
            v_reverted := v_reverted || pg_catalog.jsonb_build_array(
                pg_catalog.jsonb_build_object(
                    'source_log_id', rec.log_id,
                    'op', rec.op,
                    'node_id', rec.node_id,
                    'compensation_idempotency_key', v_comp_key
                )
            );
        EXCEPTION
            WHEN SQLSTATE 'P0103' OR SQLSTATE 'P0101' OR SQLSTATE 'P0110' THEN
                IF v_policy = 'abort' THEN
                    RAISE;
                END IF;
                v_conflicts := v_conflicts || pg_catalog.jsonb_build_array(
                    pg_catalog.jsonb_build_object(
                        'source_log_id', rec.log_id,
                        'op', rec.op,
                        'node_id', rec.node_id,
                        'expected', 'post-state of ' || rec.op || ' op',
                        'actual', SQLERRM
                    )
                );
        END;
    END LOOP;

    v_report := pg_catalog.jsonb_build_object(
        'reverted', v_reverted,
        'conflicts', v_conflicts,
        'completed', pg_catalog.jsonb_array_length(v_conflicts) = 0
    );
    INSERT INTO {op_log_from} ({log_insert_cols}) VALUES (
        {schema_q}."_uuid_v7"(), p_ws, NULL, 'undo', v_actor, v_key, NULL, NULL,
        pg_catalog.jsonb_build_object(
            'request_fingerprint', v_batch_fp,
            'report', v_report,
            'watermark_ops', pg_catalog.jsonb_array_length(v_reverted)
                + pg_catalog.jsonb_array_length(v_conflicts)
        ), now()
    );
    RETURN v_report;"#
        )
    } else {
        format!(
            r#"    PERFORM {schema_q}."_raise_fs_error"(
        'P0105', 'unsupported',
        'undo_to is not available: this workspace has no revision chain',
        'check capabilities() and use current-content operations instead',
        NULL, 'revision_chain', false
    );"#
        )
    };

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_undo_to"(
    p_ws uuid,
    p_watermark_log_id uuid,
    p_policy text,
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
    v_policy text := LOWER(COALESCE(p_policy, 'skip'));
    v_batch_fp text;
    v_batch_key text;
    v_detail jsonb;
    v_report jsonb;
    v_reverted jsonb := '[]'::jsonb;
    v_conflicts jsonb := '[]'::jsonb;
    v_compensated uuid[] := ARRAY[]::uuid[];
    v_comp_ctx jsonb;
    v_comp_key text;
    v_ws uuid;
    v_target_node uuid;
    v_target_status text;
    v_storage text;
    v_content_text text;
    v_content_key text;
    v_hash text;
    v_size bigint;
    v_mime text;
    v_integrity text;
    v_ownership text;
    v_rev jsonb;
    v_current_parent uuid;
    v_current_name text;
    rec record;
BEGIN
    IF v_policy NOT IN ('skip', 'abort') THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'undo conflict policy must be skip or abort',
            'pass policy skip or abort', NULL, 'undo_policy', false
        );
    END IF;
{body}
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_undo_to",
        r#""op_undo_to"(uuid, uuid, text, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}
