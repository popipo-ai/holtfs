//! 树与检索函数发射器：`op_resolve_path` / `op_get_node` / `op_list_children` /
//! `op_find` / `op_grep`（0024 §3.1、§4.6；0025 §3 Phase 2）。
//!
//! 所有 SQL 均为静态文本：路径解析、子树遍历、glob 翻译与 grep 行展开全部在
//! PL/pgSQL 内完成，零 `EXECUTE` / `format()`。子树遍历统一携带 PG 14+ `CYCLE`
//! 子句，损坏父子环 fail-closed 为 `P0120`（internal）。

// SQL 模板天然是长函数；raw string 的 `#` 数量由插值内容决定，统一保留可读形式。
#![allow(clippy::too_many_lines, clippy::unnecessary_wraps)]

use holtfs_core::{ErrorCode, FsError, capabilities::RevisionChain, layout::quote_pg_ident};

use super::{CURRENT_ONLY_NODE_COLUMNS, EmitCtx, NODE_TREE_COLUMNS};

/// 发射全部树/检索公开函数。
pub(crate) fn emit(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    emit_resolve_path(ctx)?;
    emit_get_node(ctx)?;
    emit_list_children(ctx)?;
    emit_find(ctx)?;
    emit_grep(ctx)?;
    Ok(())
}

fn emit_resolve_path(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidPath.pg_sqlstate();
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_resolve_path"(
    p_ws uuid,
    p_path text,
    p_include_deleted boolean DEFAULT false
)
RETURNS jsonb
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_node jsonb;
BEGIN
    IF p_path = '/' THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}',
            'invalid_path',
            'root has no node; use list_children(NULL)',
            'resolve an absolute path below the workspace root, or list the root children',
            p_path,
            'workspace_path',
            false
        );
    END IF;
    v_node := {schema_q}."_try_resolve_path"(p_ws, p_path, COALESCE(p_include_deleted, false));
    IF v_node IS NULL THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}',
            'not_found',
            'path not found: ' || COALESCE(p_path, ''),
            NULL,
            p_path,
            NULL,
            false
        );
    END IF;
    RETURN v_node;
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_resolve_path",
        r#""op_resolve_path"(uuid, text, boolean)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_get_node(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let not_found = ErrorCode::NotFound.pg_sqlstate();
    let nodes = ctx.refs.nodes();
    let nodes_from = nodes.qualified().to_string();

    let (projection, into_vars) = if ctx.refs.profile() == RevisionChain::CurrentOnly {
        let projection =
            nodes.partial_projection(ctx.usage, Some("n"), &CURRENT_ONLY_NODE_COLUMNS)?;
        (
            projection,
            "v_id, v_workspace_id, v_parent_id, v_name, v_kind, v_current_revision_id,
             v_deleted_at, v_created_at, v_modified_at, v_content_text, v_content_key,
             v_content_hash, v_size_bytes, v_mime_type, v_actor, v_integrity_status,
             v_content_ownership",
        )
    } else {
        let projection = nodes.partial_projection(ctx.usage, Some("n"), &NODE_TREE_COLUMNS)?;
        (
            projection,
            "v_id, v_workspace_id, v_parent_id, v_name, v_kind, v_current_revision_id,
             v_deleted_at, v_created_at, v_modified_at",
        )
    };

    let content_decls = if ctx.refs.profile() == RevisionChain::CurrentOnly {
        r"    v_content_text text;
    v_content_key text;
    v_content_hash text;
    v_size_bytes bigint;
    v_mime_type text;
    v_actor text;
    v_integrity_status text;
    v_content_ownership text;
"
    } else {
        ""
    };

    let ws = nodes.col("workspace_id")?;
    let id = nodes.col("id")?;
    let deleted = nodes.col("deleted_at")?;

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_get_node"(
    p_ws uuid,
    p_node uuid,
    p_include_deleted boolean DEFAULT false
)
RETURNS jsonb
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_id uuid;
    v_workspace_id uuid;
    v_parent_id uuid;
    v_name text;
    v_kind text;
    v_current_revision_id uuid;
    v_deleted_at timestamptz;
    v_created_at timestamptz;
    v_modified_at timestamptz;
{content_decls}BEGIN
    SELECT {projection}
    INTO {into_vars}
    FROM {nodes_from} n
    WHERE {ws} = p_ws
      AND {id} = p_node
      AND (COALESCE(p_include_deleted, false) OR {deleted} IS NULL);
    IF NOT FOUND THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{not_found}',
            'not_found',
            'node not found: ' || COALESCE(p_node::text, ''),
            NULL,
            NULL,
            NULL,
            false
        );
    END IF;
    RETURN {schema_q}."_node_json"(
        v_id, v_workspace_id, v_parent_id, v_name, v_kind,
        v_current_revision_id, v_deleted_at, v_created_at, v_modified_at
    );
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_get_node",
        r#""op_get_node"(uuid, uuid, boolean)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_list_children(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let nodes = ctx.refs.nodes();
    let nodes_from = nodes.qualified().to_string();
    let projection = nodes.partial_projection(ctx.usage, Some("n"), &NODE_TREE_COLUMNS)?;
    let n_ws = nodes.col("workspace_id")?;
    let n_parent = nodes.col("parent_id")?;
    let n_deleted = nodes.col("deleted_at")?;
    let m_id = quote_pg_ident("id");
    let m_name = quote_pg_ident("name");

    let node_json_args = node_json_args("m");

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_list_children"(p_ws uuid, p_parent uuid)
RETURNS jsonb
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_result jsonb;
BEGIN
    SELECT pg_catalog.jsonb_agg(
        pg_catalog.jsonb_build_object(
            'node', {schema_q}."_node_json"({node_json_args}),
            'path', {schema_q}."_path_of"(p_ws, m.{m_id})
        ) ORDER BY m.{m_name}
    )
    INTO v_result
    FROM (
        SELECT {projection}
        FROM {nodes_from} n
        WHERE {n_ws} = p_ws
          AND {n_deleted} IS NULL
          AND (
              (p_parent IS NULL AND {n_parent} IS NULL)
              OR {n_parent} = p_parent
          )
    ) m;
    RETURN COALESCE(v_result, '[]'::jsonb);
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_list_children",
        r#""op_list_children"(uuid, uuid)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_find(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let quota = ErrorCode::QuotaExceeded.pg_sqlstate();
    let nodes = ctx.refs.nodes();
    let nodes_from = nodes.qualified().to_string();
    let projection = nodes.partial_projection(ctx.usage, Some("n"), &NODE_TREE_COLUMNS)?;
    let n_id = nodes.col("id")?;
    let n_ws = nodes.col("workspace_id")?;
    let n_parent = nodes.col("parent_id")?;
    let n_name = nodes.col("name")?;
    let n_deleted = nodes.col("deleted_at")?;
    let m_id = quote_pg_ident("id");
    let m_name = quote_pg_ident("name");
    let node_json_args = node_json_args("m");

    let cte = format!(
        r"WITH RECURSIVE subtree AS (
            SELECT n2.{n_id} FROM {nodes_from} n2
            WHERE n2.{n_id} = p_under AND n2.{n_ws} = p_ws
            UNION ALL
            SELECT c.{n_id} FROM {nodes_from} c
            JOIN subtree s ON c.{n_parent} = s.{n_id}
            WHERE c.{n_ws} = p_ws
        ) CYCLE id SET is_cycle USING path_ids,
        matches AS (
            SELECT {projection}
            FROM {nodes_from} n
            WHERE {n_ws} = p_ws
              AND {n_deleted} IS NULL
              AND {n_name} LIKE v_like ESCAPE E'\\'
              AND (p_under IS NULL OR {n_id} IN (SELECT id FROM subtree))
            ORDER BY {n_name}, {n_id}
            LIMIT p_limit + 1
        )"
    );

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_find"(
    p_ws uuid,
    p_under uuid,
    p_glob text,
    p_limit bigint
)
RETURNS jsonb
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_like text;
    v_count bigint;
    v_result jsonb;
BEGIN
    IF p_glob IS NULL OR p_glob = ''
        OR pg_catalog.strpos(p_glob, '/') > 0
        OR pg_catalog.regexp_like(p_glob, E'[\\x01-\\x1F\\x7F\\u0080-\\u009F]') THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}',
            'invalid_input',
            'invalid basename glob',
            'use a non-empty find -name pattern without / or control characters',
            NULL,
            'name_glob',
            false
        );
    END IF;
    IF p_limit IS NULL OR p_limit <= 0 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}',
            'invalid_input',
            'find limit must be a positive integer',
            'pass a positive result limit',
            NULL,
            'max_find_results',
            false
        );
    END IF;
    v_like := pg_catalog.replace(p_glob, E'\\', E'\\\\');
    v_like := pg_catalog.replace(v_like, '%', E'\\%');
    v_like := pg_catalog.replace(v_like, '_', E'\\_');
    v_like := pg_catalog.replace(v_like, '*', '%');
    v_like := pg_catalog.replace(v_like, '?', '_');

    {cte}
    SELECT count(*) INTO v_count FROM matches;
    IF v_count > p_limit THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{quota}',
            'quota_exceeded',
            'find matched more entries than the configured limit',
            'narrow the glob or raise the find limit',
            NULL,
            'max_find_results',
            false
        );
    END IF;

    {cte}
    SELECT pg_catalog.jsonb_agg(
        pg_catalog.jsonb_build_object(
            'node', {schema_q}."_node_json"({node_json_args}),
            'path', {schema_q}."_path_of"(p_ws, m.{m_id})
        ) ORDER BY m.{m_name}, m.{m_id}
    )
    INTO v_result
    FROM matches m;
    RETURN COALESCE(v_result, '[]'::jsonb);
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_find",
        r#""op_find"(uuid, uuid, text, bigint)"#,
        true,
        sql,
    )?;
    Ok(())
}

fn emit_grep(ctx: &mut EmitCtx<'_>) -> Result<(), FsError> {
    let schema_q = ctx.schema_q;
    let invalid = ErrorCode::InvalidInput.pg_sqlstate();
    let quota = ErrorCode::QuotaExceeded.pg_sqlstate();
    let internal = ErrorCode::Internal.pg_sqlstate();
    let nodes = ctx.refs.nodes();
    let nodes_from = nodes.qualified().to_string();
    let projection = nodes.partial_projection(ctx.usage, Some("n"), &NODE_TREE_COLUMNS)?;
    let n_id = nodes.col("id")?;
    let n_ws = nodes.col("workspace_id")?;
    let n_parent = nodes.col("parent_id")?;
    let n_deleted = nodes.col("deleted_at")?;
    let n_kind = nodes.col("kind")?;
    let node_json_args = node_json_args("b");

    // 档位分形：full 走 revisions 的 inline 正文；current_only 直读 nodes 内容列。
    let (from_clause, where_clause, content_expr) = match ctx.refs.profile() {
        RevisionChain::Full => {
            let revisions = ctx.refs.revisions().ok_or_else(|| {
                FsError::new(ErrorCode::Internal, "full profile missing revisions table")
            })?;
            let rev_from = revisions.qualified().to_string();
            let r_id = revisions.col("id")?;
            let r_status = revisions.col("status")?;
            let r_storage = revisions.col("storage")?;
            let r_content = revisions.col("content_text")?;
            let n_cur = nodes.col("current_revision_id")?;
            let where_clause = format!(
                "{n_ws} = p_ws AND {n_deleted} IS NULL AND {r_status} = 'committed' AND \
                 {r_storage} = 'inline' AND {r_content} IS NOT NULL"
            );
            (
                format!("{rev_from} r JOIN {nodes_from} n ON n.{n_cur} = r.{r_id}"),
                where_clause,
                format!("r.{r_content}"),
            )
        }
        RevisionChain::CurrentOnly => {
            let content = nodes.col("content_text")?;
            let where_clause = format!(
                "{n_ws} = p_ws AND {n_deleted} IS NULL AND {n_kind} = 'file' AND {content} IS NOT \
                 NULL"
            );
            (
                format!("{nodes_from} n"),
                where_clause,
                format!("n.{content}"),
            )
        }
    };

    let cycle_cte = format!(
        r"WITH RECURSIVE subtree AS (
            SELECT n2.{n_id} FROM {nodes_from} n2
            WHERE n2.{n_id} = p_under AND n2.{n_ws} = p_ws
            UNION ALL
            SELECT c.{n_id} FROM {nodes_from} c
            JOIN subtree s ON c.{n_parent} = s.{n_id}
            WHERE c.{n_ws} = p_ws
        ) CYCLE id SET is_cycle USING path_ids
        SELECT EXISTS(SELECT 1 FROM subtree WHERE is_cycle) INTO v_cycle;"
    );

    let grep_cte = format!(
        r#"WITH RECURSIVE subtree AS (
            SELECT n2.{n_id} FROM {nodes_from} n2
            WHERE n2.{n_id} = p_under AND n2.{n_ws} = p_ws
            UNION ALL
            SELECT c.{n_id} FROM {nodes_from} c
            JOIN subtree s ON c.{n_parent} = s.{n_id}
            WHERE c.{n_ws} = p_ws
        ) CYCLE id SET is_cycle USING path_ids,
        files AS (
            SELECT {projection}, {content_expr} AS "grep_text"
            FROM {from_clause}
            WHERE {where_clause}
              AND (p_under IS NULL OR n.{n_id} IN (SELECT id FROM subtree))
        ),
        lines AS (
            SELECT f.*,
                   l.line_no AS "line_no",
                   pg_catalog.rtrim(l.line, E'\r') AS "line"
            FROM files f
            CROSS JOIN LATERAL pg_catalog.unnest(
                pg_catalog.string_to_array(f."grep_text", E'\n')
            ) WITH ORDINALITY AS l(line, line_no)
            WHERE CASE WHEN COALESCE(p_ignore_case, false)
                THEN pg_catalog.strpos(
                    pg_catalog.lower(l.line), pg_catalog.lower(p_pattern)
                ) > 0
                ELSE pg_catalog.strpos(l.line, p_pattern) > 0
            END
            ORDER BY f."id", l.line_no
            LIMIT p_limit + 1
        ),
        budget AS (
            SELECT l.*,
                   pg_catalog.sum(
                       pg_catalog.octet_length(l."line")
                       + pg_catalog.octet_length(
                           {schema_q}."_path_of"(p_ws, l."id")
                       )
                   ) OVER (ORDER BY l."id", l."line_no") AS "cumulative"
            FROM lines l
        )"#
    );

    let sql = format!(
        r#"CREATE OR REPLACE FUNCTION {schema_q}."op_grep"(
    p_ws uuid,
    p_under uuid,
    p_pattern text,
    p_ignore_case boolean,
    p_limit bigint,
    p_max_output_bytes bigint DEFAULT NULL
)
RETURNS jsonb
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = ''
AS $holtfs$
DECLARE
    v_cycle boolean;
    v_hits bigint;
    v_bytes bigint;
    v_result jsonb;
BEGIN
    IF p_pattern IS NULL OR p_pattern = ''
        OR pg_catalog.regexp_like(p_pattern, E'[\\x01-\\x1F\\x7F\\u0080-\\u009F]') THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}',
            'invalid_input',
            'grep pattern must be non-empty and free of control characters',
            'pass a literal substring without control characters',
            NULL,
            'grep_pattern',
            false
        );
    END IF;
    IF p_limit IS NULL OR p_limit <= 0 THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{invalid}',
            'invalid_input',
            'grep limit must be a positive integer',
            'pass a positive result limit',
            NULL,
            'max_grep_results',
            false
        );
    END IF;

    IF p_under IS NOT NULL THEN
        {cycle_cte}
        IF COALESCE(v_cycle, false) THEN
            PERFORM {schema_q}."_raise_fs_error"(
                '{internal}',
                'internal',
                'cycle detected in workspace node tree',
                'the workspace tree is corrupted; run `holtfs doctor`',
                NULL,
                'node_tree',
                false
            );
        END IF;
    END IF;

    {grep_cte}
    SELECT count(*), COALESCE(max(b."cumulative"), 0)
    INTO v_hits, v_bytes
    FROM budget b;
    IF v_hits > p_limit THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{quota}',
            'quota_exceeded',
            'grep matched more lines than the configured limit',
            'narrow the pattern or raise the grep limit',
            NULL,
            'max_grep_results',
            false
        );
    END IF;
    IF p_max_output_bytes IS NOT NULL AND v_bytes > p_max_output_bytes THEN
        PERFORM {schema_q}."_raise_fs_error"(
            '{quota}',
            'quota_exceeded',
            'grep output exceeded the configured byte budget',
            'narrow the pattern, scope the search, or raise the output byte budget',
            NULL,
            'max_output_bytes',
            false
        );
    END IF;

    {grep_cte}
    SELECT pg_catalog.jsonb_agg(
        pg_catalog.jsonb_build_object(
            'node', {schema_q}."_node_json"({node_json_args}),
            'path', {schema_q}."_path_of"(p_ws, b."id"),
            'line_number', b."line_no",
            'line', b."line"
        ) ORDER BY b."id", b."line_no"
    )
    INTO v_result
    FROM budget b;
    RETURN COALESCE(v_result, '[]'::jsonb);
END;
$holtfs$;
"#
    );

    ctx.push(
        "op_grep",
        r#""op_grep"(uuid, uuid, text, boolean, bigint, bigint)"#,
        true,
        sql,
    )?;
    Ok(())
}

/// 构造 `_node_json` 的实参列表。调用点总是派生表（已投影为 canonical 标签），
/// 因此这里引用 canonical 名而不是物理列名。
fn node_json_args(alias: &str) -> String {
    NODE_TREE_COLUMNS
        .iter()
        .map(|logical| format!("{alias}.{}", quote_pg_ident(logical)))
        .collect::<Vec<_>>()
        .join(", ")
}
