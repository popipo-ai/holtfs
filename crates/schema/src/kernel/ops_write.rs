//! 写与树变更函数发射器：`op_create_node` / `op_write_content` / `op_edit_text` /
//! `op_move_node` / `op_soft_delete` / `op_restore`（0024 §3.1、§3.2、§4）。
//!
//! 加锁顺序与 Rust `PostgresAdapter` 逐字节对齐，防止混部死锁：
//! 树结构变更一律 **先 `_lock_tree(ws)`、再 `_lock_idem(ws, key)`**；内容写先读节点
//! 取 `ws`，再取幂等锁。语义指纹复用 `_canonical_fp`，键集与 adapter 完全一致。

// SQL 模板天然是长函数；raw string 的 `#` 数量由插值内容决定，统一保留可读形式。
#![allow(clippy::too_many_lines, clippy::unnecessary_wraps)]

use holtfs_core::{ErrorCode, FsError, capabilities::RevisionChain};

use super::EmitCtx;

/// 发射全部写/树变更公开函数（含内部 revision 校验/读取 helper）。
pub(crate) fn emit(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    emit_validate_revision(ctx)?;
    if ctx.refs.profile() == RevisionChain::Full {
        emit_revision_by_id(ctx)?;
    }
    emit_create_node(ctx)?;
    emit_write_content(ctx)?;
    emit_edit_text(ctx)?;
    emit_move_node(ctx)?;
    emit_soft_delete(ctx)?;
    emit_restore(ctx)?;
    Ok(())
}

fn emit_validate_revision(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let invalid_path = ErrorCode::InvalidPath.pg_sqlstate();
    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."_validate_revision"(p_rev jsonb)
RETURNS void
LANGUAGE plpgsql
IMMUTABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_status text;
    v_operation text;
    v_storage text;
    v_integrity text;
    v_ownership text;
    v_hash text;
    v_mime text;
    v_size bigint;
    v_text text;
    v_key text;
BEGIN
    IF p_rev IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'revision payload is required',
            'pass a committed revision object in the revision argument',
            NULL, 'revision', false
        );
    END IF;
    v_status := p_rev->>'status';
    IF v_status IS DISTINCT FROM 'committed' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input',
            'only committed revisions are accepted on the write path',
            'use the staging API for non-committed revisions',
            NULL, 'revision_status', false
        );
    END IF;
    v_operation := p_rev->>'operation';
    IF v_operation IS NULL OR v_operation NOT IN ('write', 'undo') THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'revision operation must be write or undo',
            'set operation to write (or undo for compensation writes)',
            NULL, 'revision_operation', false
        );
    END IF;
    IF p_rev->>'size_bytes' IS NULL OR p_rev->>'size_bytes' !~ '^-?[0-9]+$' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'revision size_bytes must be an integer',
            'pass a non-negative byte length', NULL, 'revision_size', false
        );
    END IF;
    v_size := (p_rev->>'size_bytes')::bigint;
    IF v_size < 0 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'revision size_bytes must be non-negative',
            'pass a non-negative byte length', NULL, 'revision_size', false
        );
    END IF;
    v_mime := p_rev->>'mime_type';
    IF v_mime IS NULL OR v_mime = ''
        OR pg_catalog.regexp_like(v_mime, E'[\\x01-\\x1F\\x7F]') THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input',
            'revision mime_type must be non-empty and free of control characters',
            'pass a printable MIME type such as text/plain',
            NULL, 'revision_mime', false
        );
    END IF;
    v_hash := p_rev->>'content_hash';
    IF v_hash IS NULL OR v_hash !~ '^[0-9a-f]{{64}}$' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input',
            'revision content_hash must be a lowercase sha256 hex digest',
            'compute the lowercase sha256 of the content bytes',
            NULL, 'revision_hash', false
        );
    END IF;
    v_storage := p_rev#>>'{{content,storage}}';
    v_integrity := p_rev->>'integrity_status';
    v_ownership := p_rev->>'content_ownership';
    IF v_storage = 'inline' THEN
        v_text := p_rev#>>'{{content,text}}';
        IF v_text IS NULL THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{invalid}', 'invalid_input', 'inline content text is required',
                'provide content.text for inline revisions',
                NULL, 'revision_content', false
            );
        END IF;
        IF v_integrity IS DISTINCT FROM 'verified'
            OR v_ownership IS DISTINCT FROM 'managed' THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{invalid}', 'invalid_input',
                'inline content must be verified and managed',
                'inline revisions always carry verified integrity and managed ownership',
                NULL, 'revision_provenance', false
            );
        END IF;
        IF pg_catalog.octet_length(v_text) <> v_size THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{invalid}', 'invalid_input',
                'inline content size does not match size_bytes',
                'recompute size_bytes from the content text',
                NULL, 'revision_size', false
            );
        END IF;
        IF pg_catalog.encode(
            pg_catalog.sha256(pg_catalog.convert_to(v_text, 'UTF8')), 'hex'
        ) <> v_hash THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{invalid}', 'invalid_input',
                'inline content hash does not match content_text',
                'recompute content_hash from the content text',
                NULL, 'revision_hash', false
            );
        END IF;
    ELSIF v_storage = 'external' THEN
        v_key := p_rev#>>'{{content,content_key}}';
        IF v_key IS NULL OR v_key = ''
            OR pg_catalog.left(v_key, 1) = '/'
            OR pg_catalog.strpos(v_key, '..') > 0 THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{invalid_path}', 'invalid_path', 'invalid external content key',
                'content keys are relative, canonical object keys',
                NULL, 'content_key', false
            );
        END IF;
        IF v_ownership = 'managed' THEN
            IF v_integrity IS DISTINCT FROM 'verified' THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{invalid}', 'invalid_input',
                    'managed external content must be verified',
                    'managed objects are verified by HoltFS before commit',
                    NULL, 'revision_provenance', false
                );
            END IF;
            IF v_key <> 'content/' || v_hash THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{invalid}', 'invalid_input',
                    'managed external content key must be content/<sha256>',
                    'use the canonical content/<hash> key for managed objects',
                    NULL, 'content_key', false
                );
            END IF;
        ELSIF v_ownership = 'borrowed' THEN
            IF pg_catalog.left(v_key, 8) = 'content/'
                OR pg_catalog.left(v_key, 8) = 'staging/' THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{invalid}', 'invalid_input',
                    'borrowed content cannot use a reserved object prefix',
                    'borrowed keys must not start with content/ or staging/',
                    NULL, 'content_key', false
                );
            END IF;
        ELSE
            PERFORM {schema_q}."_raise_fs_error"(
                '{invalid}', 'invalid_input',
                'content_ownership must be managed or borrowed',
                'set content_ownership explicitly', NULL, 'revision_provenance', false
            );
        END IF;
    ELSE
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'content storage must be inline or external',
            'set content.storage explicitly', NULL, 'revision_content', false
        );
    END IF;
END;
$holtfs$;
"#
    );

    ctx.push(
        "_validate_revision",
        r#""_validate_revision"(jsonb)"#,
        false,
        sql,
    )?;
    Ok(())
}

fn emit_revision_by_id(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let revisions = ctx
        .refs
        .revisions()
        .ok_or_else(|| FsError::new(ErrorCode::Internal, "full profile missing revisions table"))?;
    let metadata = ctx
        .refs
        .revision_metadata()
        .ok_or_else(|| FsError::new(ErrorCode::Internal, "full profile missing metadata table"))?;

    let rev_projection = revisions.projection(ctx.usage, Some("r"))?;
    let meta_projection = metadata.partial_projection(
        ctx.usage,
        Some("m"),
        &["integrity_status", "content_ownership"],
    )?;
    let m_revision = metadata.col("revision_id")?;
    let r_id = revisions.col("id")?;
    let rev_from = revisions.qualified().to_string();
    let meta_from = metadata.qualified().to_string();
    // JOIN 列必须登记 SELECT 权限。
    metadata.record(
        ctx.usage,
        holtfs_core::contract::UseContext::Select,
        &["revision_id"],
    )?;

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."_revision_by_id"(p_revision uuid)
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
BEGIN
    SELECT {rev_projection}, {meta_projection}
    INTO v_id, v_node_id, v_base_revision_id, v_storage, v_content_text, v_content_key,
         v_content_hash, v_size_bytes, v_mime_type, v_status, v_actor, v_created_at,
         v_integrity_status, v_content_ownership
    FROM {rev_from} r
    LEFT JOIN {meta_from} m ON m.{m_revision} = r.{r_id}
    WHERE {r_id} = p_revision;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'revision not found: ' || COALESCE(p_revision::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    RETURN {schema_q}."_revision_json"(v_id, v_node_id, v_base_revision_id, v_storage, v_content_text, v_content_key, v_content_hash, v_size_bytes, v_mime_type, v_status, v_actor, v_created_at, v_integrity_status, v_content_ownership);
END;
$holtfs$;
"#
    );

    ctx.push("_revision_by_id", r#""_revision_by_id"(uuid)"#, false, sql)?;
    Ok(())
}

fn emit_create_node(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let wrong_kind = ErrorCode::WrongKind.pg_sqlstate();
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let idem_conflict = ErrorCode::IdempotencyConflict.pg_sqlstate();
    let quota = ErrorCode::QuotaExceeded.pg_sqlstate();
    let already = ErrorCode::AlreadyExists.pg_sqlstate();
    let unsupported = ErrorCode::Unsupported.pg_sqlstate();

    let nodes = ctx.refs.nodes();
    let nodes_from = nodes.qualified().to_string();
    let n_id = nodes.col("id")?;
    let n_ws = nodes.col("workspace_id")?;
    let parent_kind = nodes.col("kind")?;
    let parent_ws = nodes.col("workspace_id")?;
    let parent_deleted = nodes.col("deleted_at")?;
    let node_insert_cols = nodes.insert_columns(
        ctx.usage,
        &["id", "workspace_id", "parent_id", "name", "kind"],
    )?;
    let co_insert_cols = if ctx.refs.profile() == RevisionChain::CurrentOnly {
        nodes.insert_columns(
            ctx.usage,
            &[
                "id",
                "workspace_id",
                "parent_id",
                "name",
                "kind",
                "content_text",
                "content_key",
                "content_hash",
                "size_bytes",
                "mime_type",
                "actor",
                "integrity_status",
                "content_ownership",
            ],
        )?
    } else {
        String::new()
    };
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

    if ctx.refs.profile() == RevisionChain::Full {
        nodes.record(
            ctx.usage,
            holtfs_core::contract::UseContext::Update,
            &["current_revision_id"],
        )?;
    }
    let revision_block = if ctx.refs.profile() == RevisionChain::Full {
        let revisions = ctx
            .refs
            .revisions()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revisions"))?;
        let metadata = ctx
            .refs
            .revision_metadata()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revision_metadata"))?;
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
        let node_cur = nodes.col("current_revision_id")?;
        let node_id_col = nodes.col("id")?;
        let rev_from = revisions.qualified().to_string();
        let meta_from = metadata.qualified().to_string();
        format!(
            r"        IF p_rev IS NOT NULL THEN
            v_rid := pg_catalog.gen_random_uuid();
            v_storage := p_rev#>>'{{content,storage}}';
            IF v_storage = 'inline' THEN
                v_content_text := p_rev#>>'{{content,text}}';
                v_content_key := NULL;
            ELSE
                v_content_text := NULL;
                v_content_key := p_rev#>>'{{content,content_key}}';
            END IF;
            INSERT INTO {rev_from} ({rev_insert_cols}) VALUES (
                v_rid, v_node_id, (p_rev->>'base_revision_id')::uuid, v_storage,
                v_content_text, v_content_key, p_rev->>'content_hash',
                (p_rev->>'size_bytes')::bigint, p_rev->>'mime_type',
                p_rev->>'status', v_actor
            );
            INSERT INTO {meta_from} ({meta_insert_cols}) VALUES (
                v_rid, p_rev->>'integrity_status', p_rev->>'content_ownership'
            );
            UPDATE {nodes_from} SET {node_cur} = v_rid WHERE {node_id_col} = v_node_id;
        END IF;"
        )
    } else {
        format!(
            r#"        IF p_rev IS NOT NULL THEN
            IF (p_rev->>'base_revision_id') IS NOT NULL THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{unsupported}', 'unsupported',
                    'create with base_revision_id is not available: this workspace has no revision chain',
                    'omit base_revision_id on current_only layouts',
                    NULL, 'revision_base', false
                );
            END IF;
            IF (p_rev->>'operation') IS DISTINCT FROM 'write' THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{unsupported}', 'unsupported',
                    'undo writes are not available: this workspace has no revision chain',
                    'use current-content operations on current_only layouts',
                    NULL, 'revision_operation', false
                );
            END IF;
            v_storage := p_rev#>>'{{content,storage}}';
            IF v_storage = 'inline' THEN
                v_content_text := p_rev#>>'{{content,text}}';
                v_content_key := NULL;
            ELSE
                v_content_text := NULL;
                v_content_key := p_rev#>>'{{content,content_key}}';
            END IF;
        END IF;"#
        )
    };

    let insert_block = if ctx.refs.profile() == RevisionChain::Full {
        format!(
            r#"        BEGIN
            INSERT INTO {nodes_from} ({node_insert_cols}) VALUES (
                v_node_id, p_ws, p_parent, p_name, p_kind
            );
        EXCEPTION WHEN unique_violation THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{already}', 'already_exists',
                'a sibling with the same name already exists',
                'choose a different name, or remove/restore the existing entry first',
                NULL, 'nodes_sibling_unique_idx', false
            );
        END;
{revision_block}"#
        )
    } else {
        format!(
            r#"{revision_block}        BEGIN
            INSERT INTO {nodes_from} ({co_insert_cols}) VALUES (
                v_node_id, p_ws, p_parent, p_name, p_kind,
                v_content_text, v_content_key,
                CASE WHEN p_rev IS NULL THEN NULL ELSE p_rev->>'content_hash' END,
                CASE WHEN p_rev IS NULL THEN NULL ELSE (p_rev->>'size_bytes')::bigint END,
                CASE WHEN p_rev IS NULL THEN NULL ELSE p_rev->>'mime_type' END,
                CASE WHEN p_rev IS NULL THEN NULL ELSE v_actor END,
                CASE WHEN p_rev IS NULL THEN NULL ELSE p_rev->>'integrity_status' END,
                CASE WHEN p_rev IS NULL THEN NULL ELSE p_rev->>'content_ownership' END
            );
        EXCEPTION WHEN unique_violation THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{already}', 'already_exists',
                'a sibling with the same name already exists',
                'choose a different name, or remove/restore the existing entry first',
                NULL, 'nodes_sibling_unique_idx', false
            );
        END;"#
        )
    };

    let receipt = if ctx.refs.profile() == RevisionChain::Full {
        r"        v_detail := pg_catalog.jsonb_build_object(
            'name', p_name,
            'kind', p_kind,
            'request_fingerprint', v_fp,
            'result_node', v_node
        );"
        .to_string()
    } else {
        r"        IF p_kind = 'file' THEN
            v_detail := pg_catalog.jsonb_build_object(
                'name', p_name,
                'kind', p_kind,
                'request_fingerprint', v_fp,
                'current_only_result', pg_catalog.jsonb_build_object(
                    'version', 1, 'node', v_node
                )
            );
        ELSE
            v_detail := pg_catalog.jsonb_build_object(
                'name', p_name,
                'kind', p_kind,
                'request_fingerprint', v_fp,
                'result_node', v_node
            );
        END IF;"
            .to_string()
    };

    let replay_block = if ctx.refs.profile() == RevisionChain::Full {
        r"            v_node := v_detail->'result_node';
            IF v_node IS NOT NULL THEN
                RETURN v_node;
            END IF;
"
        .to_string()
    } else {
        format!(
            r#"            IF p_kind = 'file' THEN
                v_node := v_detail->'current_only_result'->'node';
                IF v_node IS NULL
                    OR COALESCE(v_detail->'current_only_result'->>'version', '') <> '1' THEN
                    PERFORM {schema_q}."_raise_fs_error"(
                        'P0120', 'internal',
                        'current_only create replay is missing or has an unknown result receipt',
                        'the op_log idempotency record is corrupted',
                        NULL, 'op_log_detail', false
                    );
                END IF;
                RETURN v_node;
            END IF;
            v_node := v_detail->'result_node';
            IF v_node IS NOT NULL THEN
                RETURN v_node;
            END IF;
"#
        )
    };

    let declare_content =
        "    v_content_text text;\n    v_content_key text;\n    v_storage text;\n";

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_create_node"(
    p_ws uuid,
    p_parent uuid,
    p_name text,
    p_kind text,
    p_rev jsonb,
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
    v_key text := COALESCE(p_ctx, '{{}}'::jsonb)->>'idempotency_key';
    v_rev_fp text;
    v_fp text;
    v_node_id uuid;
    v_rid uuid;
    v_detail jsonb;
    v_node jsonb;
    v_count bigint;
    v_parent_ws uuid;
    v_parent_kind text;
{declare_content}BEGIN
    PERFORM {schema_q}."_validate_name"(p_name);
    IF p_kind IS NULL OR p_kind NOT IN ('file', 'directory') THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'node kind must be file or directory',
            'pass kind file or directory', NULL, 'node_kind', false
        );
    END IF;
    IF p_rev IS NOT NULL THEN
        PERFORM {schema_q}."_validate_revision"(p_rev);
        IF p_kind = 'directory' THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{invalid}', 'invalid_input', 'directories cannot carry content',
                'create directories with a NULL revision', NULL, 'node_kind', false
            );
        END IF;
    END IF;

    v_rev_fp := {schema_q}."_revision_fingerprint"(p_rev);
    v_fp := COALESCE(
        v_ctx->>'semantic_fingerprint',
        {schema_q}."_canonical_fp"(
            ARRAY['kind', 'name', 'op', 'parent', 'revision', 'ws'],
            ARRAY[p_kind, p_name, 'create', COALESCE(p_parent::text, ''), v_rev_fp, p_ws::text]
        )
    );

    PERFORM {schema_q}."_lock_tree"(p_ws);
    PERFORM {schema_q}."_lock_idem"(p_ws, v_key);

    IF v_key IS NOT NULL THEN
        SELECT o.node_id, o.detail INTO v_node_id, v_detail
        FROM {op_log_from} o
        WHERE o.workspace_id = p_ws AND o.idempotency_key = v_key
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
{replay_block}            IF v_node_id IS NOT NULL THEN
                RETURN {schema_q}."op_get_node"(p_ws, v_node_id, true);
            END IF;
            PERFORM {schema_q}."_raise_fs_error"(
                'P0120', 'internal',
                'create replay record is missing its node snapshot',
                'the op_log idempotency record is corrupted',
                NULL, 'op_log_detail', false
            );
        END IF;
    END IF;

    IF p_parent IS NOT NULL THEN
        SELECT n.{parent_ws}, n.{parent_kind}
        INTO v_parent_ws, v_parent_kind
        FROM {nodes_from} n
        WHERE n.{n_id} = p_parent AND n.{parent_deleted} IS NULL
        FOR UPDATE;
        IF NOT FOUND THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{not_found}', 'not_found',
                'parent node not found: ' || COALESCE(p_parent::text, ''),
                'create the parent directory first',
                NULL, NULL, false
            );
        END IF;
        IF v_parent_ws <> p_ws THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{invalid}', 'invalid_input', 'parent node belongs to another workspace',
                'pass a parent node from the same workspace',
                NULL, 'parent_workspace', false
            );
        END IF;
        IF v_parent_kind <> 'directory' THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{wrong_kind}', 'wrong_kind',
                'parent node is not a directory',
                'create entries inside a directory parent',
                NULL, 'parent_kind', false
            );
        END IF;
    END IF;

    IF p_max_nodes IS NOT NULL THEN
        SELECT count(*) INTO v_count FROM {nodes_from} n WHERE n.{n_ws} = p_ws;
        IF v_count >= p_max_nodes THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{quota}', 'quota_exceeded',
                'workspace node count reached the configured limit',
                'raise max_nodes_per_workspace or remove entries first',
                NULL, 'max_nodes_per_workspace', false
            );
        END IF;
    END IF;

    v_node_id := pg_catalog.gen_random_uuid();
{insert_block}

    v_node := {schema_q}."op_get_node"(p_ws, v_node_id, true);
{receipt}
    INSERT INTO {op_log_from} ({log_insert_cols}) VALUES (
        {schema_q}."_uuid_v7"(), p_ws, v_node_id,
        CASE WHEN p_kind = 'directory' THEN 'mkdir' ELSE 'create' END,
        v_actor, v_key, NULL, v_rid, v_detail, now()
    );
    RETURN v_node;
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_create_node",
        r#""op_create_node"(uuid, uuid, text, text, jsonb, jsonb, bigint)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_write_content(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let wrong_kind = ErrorCode::WrongKind.pg_sqlstate();
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let conflict = ErrorCode::Conflict.pg_sqlstate();
    let idem_conflict = ErrorCode::IdempotencyConflict.pg_sqlstate();
    let unsupported = ErrorCode::Unsupported.pg_sqlstate();

    let nodes = ctx.refs.nodes();
    let nodes_from = nodes.qualified().to_string();
    let n_ws = nodes.col("workspace_id")?;
    let n_kind = nodes.col("kind")?;
    let n_cur = nodes.col("current_revision_id")?;
    let n_deleted = nodes.col("deleted_at")?;
    let n_id = nodes.col("id")?;
    let set_current = nodes.col("current_revision_id")?;
    let n_modified = nodes.col("modified_at")?;
    let [
        co_text,
        co_key,
        co_hash,
        co_size,
        co_mime,
        co_actor,
        co_integrity,
        co_ownership,
    ] = current_only_columns(nodes, ctx.refs.profile())?;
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

    if ctx.refs.profile() == RevisionChain::Full {
        nodes.record(
            ctx.usage,
            holtfs_core::contract::UseContext::Update,
            &["current_revision_id"],
        )?;
    } else {
        nodes.record(
            ctx.usage,
            holtfs_core::contract::UseContext::Update,
            &[
                "content_text",
                "content_key",
                "content_hash",
                "size_bytes",
                "mime_type",
                "actor",
                "integrity_status",
                "content_ownership",
                "modified_at",
            ],
        )?;
    }
    let body = if ctx.refs.profile() == RevisionChain::Full {
        let revisions = ctx
            .refs
            .revisions()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revisions"))?;
        let metadata = ctx
            .refs
            .revision_metadata()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revision_metadata"))?;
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
        let rev_from = revisions.qualified().to_string();
        let meta_from = metadata.qualified().to_string();
        format!(
            r#"    PERFORM {schema_q}."_lock_idem"(v_ws, v_key);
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
            IF v_replay_rev IS NULL THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    'P0120', 'internal', 'write replay is missing revision_id',
                    'the op_log idempotency record is corrupted', NULL, 'op_log_detail', false
                );
            END IF;
            RETURN {schema_q}."_revision_by_id"(v_replay_rev)
                || pg_catalog.jsonb_build_object('versioning', 'versioned');
        END IF;
    END IF;

    IF (p_rev->>'base_revision_id') IS NOT NULL
        AND v_cur IS DISTINCT FROM (p_rev->>'base_revision_id')::uuid THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'version conflict on node ' || p_node::text,
            're-read the current revision and retry with the fresh base_revision_id',
            NULL, 'current_revision_id', false
        );
    END IF;

    v_rid := pg_catalog.gen_random_uuid();
    v_storage := p_rev#>>'{{content,storage}}';
    IF v_storage = 'inline' THEN
        v_content_text := p_rev#>>'{{content,text}}';
        v_content_key := NULL;
    ELSE
        v_content_text := NULL;
        v_content_key := p_rev#>>'{{content,content_key}}';
    END IF;
    INSERT INTO {rev_from} ({rev_insert_cols}) VALUES (
        v_rid, p_node, (p_rev->>'base_revision_id')::uuid, v_storage,
        v_content_text, v_content_key, p_rev->>'content_hash',
        (p_rev->>'size_bytes')::bigint, p_rev->>'mime_type',
        p_rev->>'status', v_actor
    );
    INSERT INTO {meta_from} ({meta_insert_cols}) VALUES (
        v_rid, p_rev->>'integrity_status', p_rev->>'content_ownership'
    );
    IF (p_rev->>'base_revision_id') IS NOT NULL THEN
        UPDATE {nodes_from} SET {set_current} = v_rid
        WHERE {n_id} = p_node AND {n_cur} = (p_rev->>'base_revision_id')::uuid;
    ELSE
        UPDATE {nodes_from} SET {set_current} = v_rid WHERE {n_id} = p_node;
    END IF;
    GET DIAGNOSTICS v_rows = ROW_COUNT;
    IF v_rows <> 1 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'current revision changed during CAS write',
            're-read the current revision and retry', NULL, 'current_revision_id', false
        );
    END IF;
    INSERT INTO {op_log_from} ({log_insert_cols}) VALUES (
        {schema_q}."_uuid_v7"(), v_ws, p_node, p_rev->>'operation',
        v_actor, v_key, v_cur, v_rid,
        pg_catalog.jsonb_build_object('request_fingerprint', v_fp), now()
    );
    RETURN {schema_q}."_revision_by_id"(v_rid)
        || pg_catalog.jsonb_build_object('versioning', 'versioned');"#
        )
    } else {
        format!(
            r#"    IF (p_rev->>'base_revision_id') IS NOT NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{unsupported}', 'unsupported',
            'write with base_revision_id is not available: this workspace has no revision chain',
            'omit base_revision_id on current_only layouts',
            NULL, 'revision_base', false
        );
    END IF;
    IF (p_rev->>'operation') IS DISTINCT FROM 'write' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{unsupported}', 'unsupported',
            'undo writes are not available: this workspace has no revision chain',
            'use current-content operations on current_only layouts',
            NULL, 'revision_operation', false
        );
    END IF;
    PERFORM {schema_q}."_lock_idem"(v_ws, v_key);
    IF v_key IS NOT NULL THEN
        SELECT o.detail INTO v_detail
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
            v_node := v_detail->'current_only_result'->'node';
            IF v_node IS NULL
                OR COALESCE(v_detail->'current_only_result'->>'version', '') <> '1' THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    'P0120', 'internal',
                    'current_only write replay is missing or has an unknown result receipt',
                    'the op_log idempotency record is corrupted', NULL, 'op_log_detail', false
                );
            END IF;
            RETURN v_node || pg_catalog.jsonb_build_object('versioning', 'unversioned');
        END IF;
    END IF;

    v_storage := p_rev#>>'{{content,storage}}';
    IF v_storage = 'inline' THEN
        v_content_text := p_rev#>>'{{content,text}}';
        v_content_key := NULL;
    ELSE
        v_content_text := NULL;
        v_content_key := p_rev#>>'{{content,content_key}}';
    END IF;
    UPDATE {nodes_from} SET
        {co_text} = v_content_text,
        {co_key} = v_content_key,
        {co_hash} = p_rev->>'content_hash',
        {co_size} = (p_rev->>'size_bytes')::bigint,
        {co_mime} = p_rev->>'mime_type',
        {co_actor} = v_actor,
        {co_integrity} = p_rev->>'integrity_status',
        {co_ownership} = p_rev->>'content_ownership',
        {n_modified} = now()
    WHERE {n_id} = p_node AND {n_deleted} IS NULL;
    GET DIAGNOSTICS v_rows = ROW_COUNT;
    IF v_rows <> 1 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'node not found: ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    v_node := {schema_q}."op_get_node"(v_ws, p_node, true);
    INSERT INTO {op_log_from} ({log_insert_cols}) VALUES (
        {schema_q}."_uuid_v7"(), v_ws, p_node, 'write',
        v_actor, v_key, NULL, NULL,
        pg_catalog.jsonb_build_object(
            'request_fingerprint', v_fp,
            'current_only_result', pg_catalog.jsonb_build_object(
                'version', 1, 'node', v_node
            )
        ), now()
    );
    RETURN v_node || pg_catalog.jsonb_build_object('versioning', 'unversioned');"#
        )
    };

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_write_content"(
    p_node uuid,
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
    v_ws uuid;
    v_kind text;
    v_cur uuid;
    v_rev_fp text;
    v_fp text;
    v_rid uuid;
    v_replay_rev uuid;
    v_detail jsonb;
    v_node jsonb;
    v_rows bigint;
    v_storage text;
    v_content_text text;
    v_content_key text;
BEGIN
    IF p_rev IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'revision payload is required',
            'pass a committed revision object', NULL, 'revision', false
        );
    END IF;
    PERFORM {schema_q}."_validate_revision"(p_rev);

    SELECT n.{n_ws}, n.{n_kind}, n.{n_cur}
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
            '{wrong_kind}', 'wrong_kind',
            'node is not a file: ' || COALESCE(p_node::text, ''),
            'write content only to files', NULL, 'node_kind', false
        );
    END IF;

    v_rev_fp := {schema_q}."_revision_fingerprint"(p_rev);
    v_fp := COALESCE(
        v_ctx->>'semantic_fingerprint',
        {schema_q}."_canonical_fp"(
            ARRAY['node', 'op', 'revision'],
            ARRAY[p_node::text, p_rev->>'operation', v_rev_fp]
        )
    );

{body}
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_write_content",
        r#""op_write_content"(uuid, jsonb, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_edit_text(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let wrong_kind = ErrorCode::WrongKind.pg_sqlstate();
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let conflict = ErrorCode::Conflict.pg_sqlstate();
    let idem_conflict = ErrorCode::IdempotencyConflict.pg_sqlstate();
    let quota = ErrorCode::QuotaExceeded.pg_sqlstate();
    let unsupported = ErrorCode::Unsupported.pg_sqlstate();
    let internal = ErrorCode::Internal.pg_sqlstate();

    let nodes = ctx.refs.nodes();
    let nodes_from = nodes.qualified().to_string();
    let n_id = nodes.col("id")?;
    let n_ws = nodes.col("workspace_id")?;
    let n_kind = nodes.col("kind")?;
    let n_cur = nodes.col("current_revision_id")?;
    let n_deleted = nodes.col("deleted_at")?;
    let [
        co_text,
        co_key,
        co_hash,
        co_size,
        co_mime,
        co_actor,
        co_integrity,
        co_ownership,
    ] = current_only_columns(nodes, ctx.refs.profile())?;
    let n_modified = nodes.col("modified_at")?;
    if ctx.refs.profile() == RevisionChain::Full {
        nodes.record(
            ctx.usage,
            holtfs_core::contract::UseContext::Update,
            &["current_revision_id"],
        )?;
    } else {
        nodes.record(
            ctx.usage,
            holtfs_core::contract::UseContext::Update,
            &[
                "content_text",
                "content_key",
                "content_hash",
                "size_bytes",
                "mime_type",
                "actor",
                "integrity_status",
                "content_ownership",
                "modified_at",
            ],
        )?;
    }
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

    let read_block = if ctx.refs.profile() == RevisionChain::Full {
        let revisions = ctx
            .refs
            .revisions()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revisions"))?;
        let rev_from = revisions.qualified().to_string();
        let r_id = revisions.col("id")?;
        let r_status = revisions.col("status")?;
        let r_text = revisions.col("content_text")?;
        let r_storage = revisions.col("storage")?;
        let r_mime = revisions.col("mime_type")?;
        format!(
            r#"    SELECT n.{n_ws}, n.{n_kind}, n.{n_cur}
    INTO v_ws, v_kind, v_cur
    FROM {nodes_from} n
    WHERE n.{n_id} = p_node AND n.{n_deleted} IS NULL;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'node not found: ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    IF v_kind <> 'file' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{wrong_kind}', 'wrong_kind', 'node is not a file',
            'edit only files', NULL, 'node_kind', false
        );
    END IF;
    IF v_cur IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{internal}', 'internal',
            'file has no committed revision',
            'the workspace tree is inconsistent; run `holtfs doctor`',
            NULL, 'current_revision_id', false
        );
    END IF;
    SELECT r.{r_text}, r.{r_storage}, r.{r_mime}
    INTO v_text, v_storage, v_mime
    FROM {rev_from} r
    WHERE r.{r_id} = v_cur AND r.{r_status} = 'committed';
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'current revision not found for node ' || COALESCE(p_node::text, ''),
            're-read the file and retry', NULL, NULL, false
        );
    END IF;
    IF v_storage <> 'inline' OR v_text IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{unsupported}', 'unsupported',
            'edit requires inline text content',
            'this file stores its bytes in object storage; use write_content with a fresh revision',
            NULL, 'content_storage', false
        );
    END IF;"#
        )
    } else {
        format!(
            r#"    SELECT n.{n_ws}, n.{n_kind}, n.{co_text}, n.{co_key}, n.{co_mime}
    INTO v_ws, v_kind, v_text, v_content_key, v_mime
    FROM {nodes_from} n
    WHERE n.{n_id} = p_node AND n.{n_deleted} IS NULL;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'node not found: ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    IF v_kind <> 'file' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{wrong_kind}', 'wrong_kind', 'node is not a file',
            'edit only files', NULL, 'node_kind', false
        );
    END IF;
    IF v_content_key IS NOT NULL OR v_text IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{unsupported}', 'unsupported',
            'edit requires inline text content',
            'this file stores its bytes in object storage; use write_content instead',
            NULL, 'content_storage', false
        );
    END IF;"#
        )
    };

    let write_block = if ctx.refs.profile() == RevisionChain::Full {
        let revisions = ctx
            .refs
            .revisions()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revisions"))?;
        let metadata = ctx
            .refs
            .revision_metadata()
            .ok_or_else(|| FsError::new(ErrorCode::Internal, "missing revision_metadata"))?;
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
        let rev_from = revisions.qualified().to_string();
        let meta_from = metadata.qualified().to_string();
        let set_current = nodes.col("current_revision_id")?;
        format!(
            r#"    IF p_base_rev IS NOT NULL AND p_base_rev <> v_cur THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'requested edit base_revision_id is not the observed current revision',
            're-read the file and retry with the fresh base_revision_id',
            NULL, 'current_revision_id', false
        );
    END IF;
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

    v_rid := pg_catalog.gen_random_uuid();
    INSERT INTO {rev_from} ({rev_insert_cols}) VALUES (
        v_rid, p_node, v_cur, 'inline', v_new_text, NULL, v_hash,
        v_size, v_mime, 'committed', v_actor
    );
    INSERT INTO {meta_from} ({meta_insert_cols}) VALUES (v_rid, 'verified', 'managed');
    UPDATE {nodes_from} SET {set_current} = v_rid
    WHERE {n_id} = p_node AND {n_cur} = v_cur;
    GET DIAGNOSTICS v_rows = ROW_COUNT;
    IF v_rows <> 1 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict', 'current revision changed during edit',
            're-read the file and retry', NULL, 'current_revision_id', false
        );
    END IF;
    INSERT INTO {op_log_from} ({log_insert_cols}) VALUES (
        {schema_q}."_uuid_v7"(), v_ws, p_node, 'write', v_actor, v_key, v_cur, v_rid,
        pg_catalog.jsonb_build_object('request_fingerprint', v_fp), now()
    );
    RETURN {schema_q}."_revision_by_id"(v_rid)
        || pg_catalog.jsonb_build_object('versioning', 'versioned');"#
        )
    } else {
        format!(
            r#"    IF p_base_rev IS NOT NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{unsupported}', 'unsupported',
            'edit with base_revision_id is not available: this workspace has no revision chain',
            'omit base_revision_id on current_only layouts',
            NULL, 'revision_base', false
        );
    END IF;
    PERFORM {schema_q}."_lock_idem"(v_ws, v_key);
    IF v_key IS NOT NULL THEN
        SELECT o.detail INTO v_detail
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
            v_node := v_detail->'current_only_result'->'node';
            IF v_node IS NULL
                OR COALESCE(v_detail->'current_only_result'->>'version', '') <> '1' THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    'P0120', 'internal',
                    'current_only edit replay is missing or has an unknown result receipt',
                    'the op_log idempotency record is corrupted', NULL, 'op_log_detail', false
                );
            END IF;
            RETURN v_node || pg_catalog.jsonb_build_object('versioning', 'unversioned');
        END IF;
    END IF;
    UPDATE {nodes_from} SET
        {co_text} = v_new_text,
        {co_key} = NULL,
        {co_hash} = v_hash,
        {co_size} = v_size,
        {co_mime} = v_mime,
        {co_actor} = v_actor,
        {co_integrity} = 'verified',
        {co_ownership} = 'managed',
        {n_modified} = now()
    WHERE {n_id} = p_node AND {n_deleted} IS NULL;
    GET DIAGNOSTICS v_rows = ROW_COUNT;
    IF v_rows <> 1 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'node not found: ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    v_node := {schema_q}."op_get_node"(v_ws, p_node, true);
    INSERT INTO {op_log_from} ({log_insert_cols}) VALUES (
        {schema_q}."_uuid_v7"(), v_ws, p_node, 'write', v_actor, v_key, NULL, NULL,
        pg_catalog.jsonb_build_object(
            'request_fingerprint', v_fp,
            'current_only_result', pg_catalog.jsonb_build_object('version', 1, 'node', v_node)
        ), now()
    );
    RETURN v_node || pg_catalog.jsonb_build_object('versioning', 'unversioned');"#
        )
    };

    let fp_base = if ctx.refs.profile() == RevisionChain::Full {
        "v_cur"
    } else {
        "NULL::uuid"
    };
    let fp_block = format!(
        r#"    v_fp := COALESCE(
        v_ctx->>'semantic_fingerprint',
        {schema_q}."_canonical_fp"(
            ARRAY['node', 'op', 'revision'],
            ARRAY[p_node::text, 'write', {schema_q}."_revision_fingerprint"(
                pg_catalog.jsonb_build_object(
                    'base_revision_id', {fp_base},
                    'content', pg_catalog.jsonb_build_object('storage', 'inline', 'text', v_new_text),
                    'content_hash', v_hash,
                    'size_bytes', v_size,
                    'mime_type', v_mime,
                    'integrity_status', 'verified',
                    'content_ownership', 'managed',
                    'status', 'committed',
                    'operation', 'write'
                )
            )]
        )
    );"#
    );

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_edit_text"(
    p_node uuid,
    p_old_text text,
    p_new_text text,
    p_base_rev uuid,
    p_ctx jsonb,
    p_max_file_size bigint DEFAULT NULL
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
    v_text text;
    v_storage text;
    v_mime text;
    v_content_key text;
    v_matches bigint;
    v_new_text text;
    v_hash text;
    v_size bigint;
    v_rev_fp text;
    v_fp text;
    v_rid uuid;
    v_replay_rev uuid;
    v_detail jsonb;
    v_node jsonb;
    v_rows bigint;
BEGIN
    IF p_old_text IS NULL OR p_old_text = '' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'edit pattern must not be empty',
            'pass a non-empty literal fragment to replace',
            NULL, 'edit_pattern', false
        );
    END IF;
    IF p_new_text IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}', 'invalid_input', 'replacement text is required',
            'pass a (possibly empty) replacement string', NULL, 'edit_replacement', false
        );
    END IF;

{read_block}

    v_matches := (
        pg_catalog.length(v_text)
        - pg_catalog.length(pg_catalog.replace(v_text, p_old_text, ''))
    ) / pg_catalog.length(p_old_text);
    IF v_matches = 0 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'pattern not found in node ' || COALESCE(p_node::text, ''),
            're-read the file to see current content',
            NULL, 'edit_pattern', false
        );
    END IF;
    IF v_matches > 1 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{conflict}', 'conflict',
            'pattern is not unique in node ' || COALESCE(p_node::text, '') || ' (' || v_matches || ' matches)',
            'include more surrounding context to disambiguate',
            NULL, 'edit_pattern', false
        );
    END IF;
    v_new_text := pg_catalog.replace(v_text, p_old_text, p_new_text);
    v_size := pg_catalog.octet_length(v_new_text);
    IF p_max_file_size IS NOT NULL AND v_size > p_max_file_size THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{quota}', 'quota_exceeded',
            'edited file exceeds the configured max file size',
            'raise max_file_size or edit a smaller file',
            NULL, 'max_file_size', false
        );
    END IF;
    v_hash := pg_catalog.encode(
        pg_catalog.sha256(pg_catalog.convert_to(v_new_text, 'UTF8')), 'hex'
    );
{fp_block}

{write_block}
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_edit_text",
        r#""op_edit_text"(uuid, text, text, uuid, jsonb, bigint)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_move_node(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let wrong_kind = ErrorCode::WrongKind.pg_sqlstate();
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let idem_conflict = ErrorCode::IdempotencyConflict.pg_sqlstate();
    let already = ErrorCode::AlreadyExists.pg_sqlstate();

    let nodes = ctx.refs.nodes();
    let nodes_from = nodes.qualified().to_string();
    let n_id = nodes.col("id")?;
    let n_ws = nodes.col("workspace_id")?;
    let n_parent = nodes.col("parent_id")?;
    let n_name = nodes.col("name")?;
    let n_kind = nodes.col("kind")?;
    let n_deleted = nodes.col("deleted_at")?;
    let n_modified = nodes.col("modified_at")?;
    nodes.record(
        ctx.usage,
        holtfs_core::contract::UseContext::Update,
        &["parent_id", "name", "modified_at"],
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

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_move_node"(
    p_node uuid,
    p_new_parent uuid,
    p_new_name text,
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
    v_fp text;
    v_detail jsonb;
    v_node jsonb;
    v_replay_node uuid;
    v_parent_ws uuid;
    v_parent_kind text;
    v_is_descendant boolean;
    v_from_parent uuid;
    v_from_name text;
    v_rows bigint;
BEGIN
    PERFORM {schema_q}."_validate_name"(p_new_name);
    v_fp := {schema_q}."_canonical_fp"(
        ARRAY['new_name', 'new_parent', 'node', 'op'],
        ARRAY[p_new_name, COALESCE(p_new_parent::text, ''), p_node::text, 'move']
    );

    SELECT n.{n_ws} INTO v_ws FROM {nodes_from} n WHERE n.{n_id} = p_node;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'node not found: ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    PERFORM {schema_q}."_lock_tree"(v_ws);
    PERFORM {schema_q}."_lock_idem"(v_ws, v_key);

    IF v_key IS NOT NULL THEN
        SELECT o.node_id, o.detail INTO v_replay_node, v_detail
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
            v_node := v_detail->'result_node';
            IF v_node IS NOT NULL THEN
                RETURN v_node;
            END IF;
            RETURN {schema_q}."op_get_node"(v_ws, v_replay_node, true);
        END IF;
    END IF;

    IF p_new_parent IS NOT NULL THEN
        SELECT n.{n_ws}, n.{n_kind} INTO v_parent_ws, v_parent_kind
        FROM {nodes_from} n
        WHERE n.{n_id} = p_new_parent AND n.{n_deleted} IS NULL
        FOR UPDATE;
        IF NOT FOUND THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{not_found}', 'not_found',
                'move target parent not found: ' || COALESCE(p_new_parent::text, ''),
                'create the destination directory first', NULL, NULL, false
            );
        END IF;
        IF v_parent_ws <> v_ws THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{invalid}', 'invalid_input', 'move target parent belongs to another workspace',
                'pass a destination parent from the same workspace',
                NULL, 'parent_workspace', false
            );
        END IF;
        IF v_parent_kind <> 'directory' THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{wrong_kind}', 'wrong_kind', 'move target parent is not a directory',
                'move entries inside a directory parent', NULL, 'parent_kind', false
            );
        END IF;
        WITH RECURSIVE subtree AS (
            SELECT n2.{n_id} FROM {nodes_from} n2 WHERE n2.{n_id} = p_node
            UNION ALL
            SELECT c.{n_id} FROM {nodes_from} c
            JOIN subtree s ON c.{n_parent} = s.{n_id}
            WHERE c.{n_ws} = v_ws
        ) CYCLE id SET is_cycle USING path_ids
        SELECT EXISTS(SELECT 1 FROM subtree WHERE id = p_new_parent) INTO v_is_descendant;
        IF COALESCE(v_is_descendant, false) THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{invalid}', 'invalid_input',
                'cannot move a directory into itself or its descendant',
                'choose a destination outside the moved subtree',
                NULL, 'move_cycle', false
            );
        END IF;
    END IF;

    SELECT n.{n_parent}, n.{n_name} INTO v_from_parent, v_from_name
    FROM {nodes_from} n
    WHERE n.{n_id} = p_node AND n.{n_ws} = v_ws;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'node not found: ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;

    BEGIN
        UPDATE {nodes_from} SET
            {n_parent} = p_new_parent,
            {n_name} = p_new_name,
            {n_modified} = now()
        WHERE {n_id} = p_node AND {n_deleted} IS NULL;
        GET DIAGNOSTICS v_rows = ROW_COUNT;
    EXCEPTION WHEN unique_violation THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{already}', 'already_exists',
            'a sibling with the new name already exists',
            'choose a different name, or remove/restore the existing entry first',
            NULL, 'nodes_sibling_unique_idx', false
        );
    END;
    IF v_rows <> 1 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'live node not found: ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;

    v_node := {schema_q}."op_get_node"(v_ws, p_node, true);
    INSERT INTO {op_log_from} ({log_insert_cols}) VALUES (
        {schema_q}."_uuid_v7"(), v_ws, p_node, 'move', v_actor, v_key, NULL, NULL,
        pg_catalog.jsonb_build_object(
            'from_parent', v_from_parent,
            'from_name', v_from_name,
            'new_name', p_new_name,
            'new_parent', p_new_parent,
            'request_fingerprint', v_fp,
            'result_node', v_node
        ), now()
    );
    RETURN v_node;
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_move_node",
        r#""op_move_node"(uuid, uuid, text, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_soft_delete(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let not_empty = ErrorCode::NotEmpty.pg_sqlstate();
    let idem_conflict = ErrorCode::IdempotencyConflict.pg_sqlstate();

    let nodes = ctx.refs.nodes();
    let nodes_from = nodes.qualified().to_string();
    let n_id = nodes.col("id")?;
    let n_ws = nodes.col("workspace_id")?;
    let n_parent = nodes.col("parent_id")?;
    let n_kind = nodes.col("kind")?;
    let n_deleted = nodes.col("deleted_at")?;
    nodes.record(
        ctx.usage,
        holtfs_core::contract::UseContext::Update,
        &["deleted_at"],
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

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_soft_delete"(
    p_node uuid,
    p_recursive boolean,
    p_ctx jsonb
)
RETURNS bigint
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
    v_fp text;
    v_detail jsonb;
    v_affected bigint;
    v_children bigint;
BEGIN
    v_fp := {schema_q}."_canonical_fp"(
        ARRAY['node', 'op', 'recursive'],
        ARRAY[p_node::text, 'delete', CASE WHEN p_recursive THEN 'true' ELSE 'false' END]
    );
    SELECT n.{n_ws} INTO v_ws FROM {nodes_from} n WHERE n.{n_id} = p_node;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'node not found: ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    PERFORM {schema_q}."_lock_tree"(v_ws);
    PERFORM {schema_q}."_lock_idem"(v_ws, v_key);

    IF v_key IS NOT NULL THEN
        SELECT o.detail INTO v_detail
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
            RETURN COALESCE((v_detail->>'affected')::bigint, 0);
        END IF;
    END IF;

    IF COALESCE(p_recursive, false) THEN
        WITH RECURSIVE subtree AS (
            SELECT n2.{n_id} FROM {nodes_from} n2
            WHERE n2.{n_id} = p_node AND n2.{n_deleted} IS NULL
            UNION ALL
            SELECT c.{n_id} FROM {nodes_from} c
            JOIN subtree s ON c.{n_parent} = s.{n_id}
            WHERE c.{n_deleted} IS NULL
        )
        UPDATE {nodes_from} SET {n_deleted} = statement_timestamp()
        WHERE {n_id} IN (SELECT id FROM subtree);
        GET DIAGNOSTICS v_affected = ROW_COUNT;
    ELSE
        SELECT n.{n_kind} INTO v_kind
        FROM {nodes_from} n
        WHERE n.{n_id} = p_node AND n.{n_deleted} IS NULL;
        IF NOT FOUND THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{not_found}', 'not_found',
                'live node not found: ' || COALESCE(p_node::text, ''),
                NULL, NULL, NULL, false
            );
        END IF;
        IF v_kind = 'directory' THEN
            SELECT count(*) INTO v_children
            FROM {nodes_from} n
            WHERE n.{n_parent} = p_node AND n.{n_deleted} IS NULL;
            IF v_children > 0 THEN
                PERFORM {schema_q}."_raise_fs_error"(
                    '{not_empty}', 'not_empty',
                    'directory not empty: ' || COALESCE(p_node::text, ''),
                    'pass recursive=true to delete the subtree',
                    NULL, 'directory_not_empty', false
                );
            END IF;
        END IF;
        UPDATE {nodes_from} SET {n_deleted} = statement_timestamp()
        WHERE {n_id} = p_node AND {n_deleted} IS NULL;
        GET DIAGNOSTICS v_affected = ROW_COUNT;
    END IF;

    IF v_affected = 0 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'live node not found: ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;

    INSERT INTO {op_log_from} ({log_insert_cols}) VALUES (
        {schema_q}."_uuid_v7"(), v_ws, p_node, 'delete', v_actor, v_key, NULL, NULL,
        pg_catalog.jsonb_build_object(
            'recursive', COALESCE(p_recursive, false),
            'affected', v_affected,
            'request_fingerprint', v_fp
        ), now()
    );
    RETURN v_affected;
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_soft_delete",
        r#""op_soft_delete"(uuid, boolean, jsonb)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_restore(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let idem_conflict = ErrorCode::IdempotencyConflict.pg_sqlstate();
    let already = ErrorCode::AlreadyExists.pg_sqlstate();

    let nodes = ctx.refs.nodes();
    let nodes_from = nodes.qualified().to_string();
    let n_id = nodes.col("id")?;
    let n_ws = nodes.col("workspace_id")?;
    let n_parent = nodes.col("parent_id")?;
    let n_deleted = nodes.col("deleted_at")?;
    nodes.record(
        ctx.usage,
        holtfs_core::contract::UseContext::Update,
        &["deleted_at"],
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

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_restore"(
    p_node uuid,
    p_ctx jsonb
)
RETURNS void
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
    v_fp text;
    v_detail jsonb;
    v_affected bigint;
BEGIN
    v_fp := {schema_q}."_canonical_fp"(
        ARRAY['node', 'op'], ARRAY[p_node::text, 'restore']
    );
    SELECT n.{n_ws} INTO v_ws FROM {nodes_from} n WHERE n.{n_id} = p_node;
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'node not found: ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;
    PERFORM {schema_q}."_lock_tree"(v_ws);
    PERFORM {schema_q}."_lock_idem"(v_ws, v_key);

    IF v_key IS NOT NULL THEN
        SELECT o.detail INTO v_detail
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
            RETURN;
        END IF;
    END IF;

    BEGIN
        WITH RECURSIVE subtree AS (
            SELECT n2.{n_id}, n2.{n_deleted} AS marker FROM {nodes_from} n2
            WHERE n2.{n_id} = p_node AND n2.{n_deleted} IS NOT NULL
            UNION ALL
            SELECT c.{n_id}, s.marker FROM {nodes_from} c
            JOIN subtree s ON c.{n_parent} = s.{n_id}
            WHERE c.{n_deleted} = s.marker
        )
        UPDATE {nodes_from} SET {n_deleted} = NULL
        WHERE {n_id} IN (SELECT id FROM subtree);
        GET DIAGNOSTICS v_affected = ROW_COUNT;
    EXCEPTION WHEN unique_violation THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{already}', 'already_exists',
            'restore would collide with an existing sibling name',
            'rename or remove the live sibling before restoring',
            NULL, 'nodes_sibling_unique_idx', false
        );
    END;
    IF v_affected = 0 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}', 'not_found',
            'deleted node not found: ' || COALESCE(p_node::text, ''),
            NULL, NULL, NULL, false
        );
    END IF;

    INSERT INTO {op_log_from} ({log_insert_cols}) VALUES (
        {schema_q}."_uuid_v7"(), v_ws, p_node, 'restore', v_actor, v_key, NULL, NULL,
        pg_catalog.jsonb_build_object(
            'affected', v_affected,
            'request_fingerprint', v_fp
        ), now()
    );
    RETURN;
END;
$holtfs$;
"#
    );

    ctx.push("op_restore", r#""op_restore"(uuid, jsonb)"#, true, sql)?;
    Ok(())
}

/// 仅在 `current_only` 档解析内容列物理名；`full` 档返回空串（对应分支不会渲染）。
fn current_only_columns(
    nodes: &super::TableRef,
    profile: RevisionChain,
) -> Result<[String; 8], FsError> {
    if profile == RevisionChain::CurrentOnly {
        Ok([
            nodes.col("content_text")?,
            nodes.col("content_key")?,
            nodes.col("content_hash")?,
            nodes.col("size_bytes")?,
            nodes.col("mime_type")?,
            nodes.col("actor")?,
            nodes.col("integrity_status")?,
            nodes.col("content_ownership")?,
        ])
    } else {
        Ok(std::array::from_fn(|_| String::new()))
    }
}
