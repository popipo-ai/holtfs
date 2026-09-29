//! compiled SQL plan —— open 期一次性物化全部 SQL 文本（`specs/feat/0018` Phase 3）。
//!
//! 规则：
//! - managed 渲染与历史字符串逐字节一致（`{schema}.{table}`、canonical 列名）； bound 渲染为 quote
//!   后的物理标识符（`"schema"."table"`、`"phys" AS canonical`）；
//! - 消灭全部 `SELECT *` / `RETURNING *`：显式 canonical 投影，row decoder 只按 canonical label
//!   读取，零改动；
//! - 每条语句登记其触达的 `(table, columns, privilege)`，聚合成 privilege manifest
//!   （[`PgSqlPlan::column_usage`]，测试与 descriptor 机械核对，ADR-0011 §Decision 4）；
//! - 热路径只取预编译字符串 + bind，不解释配置、不查 catalog。

use std::{collections::BTreeMap, fmt::Write as _};

use holtfs_core::{
    ErrorCode, FsError,
    capabilities::RevisionChain,
    contract::{ColumnUse, LogicalTable, UseContext, table_for as contract_table_for},
    layout::{ValidatedFileGraph, ValidatedLayout, quote_pg_ident},
};

/// 每张逻辑表的 SQL 渲染面。
#[derive(Clone, Debug)]
enum TableSql {
    /// managed：canonical 限定名与列名（与历史字符串一致）。
    Managed {
        qualified: String,
        def: &'static LogicalTable,
    },
    /// bound：quote 后物理标识符；`phys` = logical label → quoted physical。
    Bound {
        qualified: String,
        def: &'static LogicalTable,
        phys: BTreeMap<&'static str, String>,
    },
}

impl TableSql {
    fn managed(schema: &str, def: &'static LogicalTable) -> Self {
        Self::Managed {
            qualified: format!("{schema}.{}", def.name),
            def,
        }
    }

    fn bound<C>(
        def: &'static LogicalTable,
        table: &holtfs_core::layout::ValidatedTable<C>,
        entries: Vec<(&'static str, &str)>,
    ) -> Self {
        let phys = entries
            .into_iter()
            .map(|(label, physical)| (label, quote_pg_ident(physical)))
            .collect();
        Self::Bound {
            qualified: table.qualified_ref(),
            def,
            phys,
        }
    }

    fn def(&self) -> &'static LogicalTable {
        match self {
            Self::Managed { def, .. } | Self::Bound { def, .. } => def,
        }
    }

    /// qualified 表引用（FROM/JOIN/UPDATE/INSERT INTO 用）。
    fn from(&self) -> &str {
        match self {
            Self::Managed { qualified, .. } | Self::Bound { qualified, .. } => qualified,
        }
    }

    /// 物理列名（WHERE/SET/JOIN 用；bound 已 quote，不带 AS）。
    ///
    /// D-007（0022 D-impl-4）：查列 fail-fast——先验证逻辑名属于本表的 descriptor
    /// 列集（managed/bound 同规），bound 再要求实际映射存在；未知列或缺映射返回
    /// 结构化 `internal`。不存在 canonical 名静默回退：回退会让生成的 SQL 引用
    /// 宿主表上不存在的列，把配置缺陷推迟成运行期事故。
    fn col(&self, logical: &str) -> Result<String, FsError> {
        if self.def().column(logical).is_none() {
            return Err(FsError::new(
                ErrorCode::Internal,
                format!(
                    "logical column `{logical}` is not in the contract descriptor for table `{}`",
                    self.def().name
                ),
            ));
        }
        match self {
            Self::Managed { .. } => Ok(logical.to_string()),
            Self::Bound { phys, .. } => phys.get(logical).cloned().ok_or_else(|| {
                FsError::new(
                    ErrorCode::Internal,
                    format!(
                        "bound table `{}` has no mapping for logical column `{logical}`",
                        self.def().name
                    ),
                )
            }),
        }
    }

    /// 带表别名的物理列名（`n."phys"` / `n.col`）。
    fn pcol(&self, prefix: &str, logical: &str) -> Result<String, FsError> {
        Ok(format!("{}.{}", prefix, self.col(logical)?))
    }

    fn record(
        &self,
        usage: &mut Usage,
        context: UseContext,
        logicals: &[&'static str],
    ) -> Result<(), FsError> {
        // usage 注册同样走 descriptor 成员校验（D-impl-4）：登记的列名若漂出
        // descriptor，manifest 会统计到幽灵列，必须在编译期暴露。
        for logical in logicals {
            if self.def().column(logical).is_none() {
                return Err(FsError::new(
                    ErrorCode::Internal,
                    format!(
                        "usage registration references unknown logical column `{}`.{logical}",
                        self.def().name
                    ),
                ));
            }
        }
        usage.mark(self.def().name, context, logicals);
        Ok(())
    }

    /// 全列 canonical 投影（`id, …` / `n.id, …` / `"phys" AS id, …` / `n."phys" AS id, …`）。
    fn projection(&self, usage: &mut Usage, prefix: Option<&str>) -> Result<String, FsError> {
        let mut out = String::new();
        for (i, column) in self.def().columns.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let name = column.name;
            let physical = self.col(name)?;
            match (self, prefix) {
                (Self::Managed { .. }, None) => out.push_str(&physical),
                (Self::Managed { .. }, Some(p)) => {
                    let _ = write!(out, "{p}.{physical}");
                }
                (Self::Bound { .. }, None) => {
                    let _ = write!(out, "{physical} AS {name}");
                }
                (Self::Bound { .. }, Some(p)) => {
                    let _ = write!(out, "{p}.{physical} AS {name}");
                }
            }
        }
        self.record(usage, UseContext::Select, &self.def().column_names())?;
        Ok(out)
    }

    /// 部分列 canonical 投影（带别名；如 `r.content_text`）。
    fn partial_projection(
        &self,
        usage: &mut Usage,
        prefix: Option<&str>,
        logicals: &[&'static str],
    ) -> Result<String, FsError> {
        let mut out = String::new();
        for (i, name) in logicals.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let physical = self.col(name)?;
            match (self, prefix) {
                (Self::Managed { .. }, None) => out.push_str(&physical),
                (Self::Managed { .. }, Some(p)) => {
                    let _ = write!(out, "{p}.{physical}");
                }
                (Self::Bound { .. }, None) => {
                    let _ = write!(out, "{physical} AS {name}");
                }
                (Self::Bound { .. }, Some(p)) => {
                    let _ = write!(out, "{p}.{physical} AS {name}");
                }
            }
        }
        self.record(usage, UseContext::Select, logicals)?;
        Ok(out)
    }

    /// INSERT 物理列清单（不带 AS；`,` 无空格，与历史字符串一致）。
    fn insert_columns(
        &self,
        usage: &mut Usage,
        logicals: &[&'static str],
    ) -> Result<String, FsError> {
        self.record(usage, UseContext::Insert, logicals)?;
        let mut names = Vec::with_capacity(logicals.len());
        for name in logicals {
            names.push(self.col(name)?);
        }
        Ok(names.join(","))
    }
}

/// 语句触达登记（manifest 机械核对的输入）。
#[derive(Clone, Debug, Default)]
pub(crate) struct Usage(BTreeMap<(&'static str, &'static str), ColumnUse>);

impl Usage {
    fn mark(&mut self, table: &'static str, context: UseContext, logicals: &[&'static str]) {
        for logical in logicals {
            let entry = self
                .0
                .entry((table, logical))
                .or_insert_with(|| ColumnUse::new(false, false, false));
            match context {
                UseContext::Select => entry.select = true,
                UseContext::Insert => entry.insert = true,
                UseContext::Update => entry.update = true,
            }
        }
    }
}

impl Usage {
    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = ((&'static str, &'static str), ColumnUse)> + '_ {
        self.0.iter().map(|(k, v)| (*k, *v))
    }
}

trait ColumnNames {
    fn column_names(&self) -> Vec<&'static str>;
}
impl ColumnNames for LogicalTable {
    fn column_names(&self) -> Vec<&'static str> {
        self.columns.iter().map(|c| c.name).collect()
    }
}

/// open 期编译完成的全部 SQL 文本。
#[derive(Clone, Debug)]
pub(crate) struct PgSqlPlan {
    /// 语句触达登记（F5 manifest）。lib profile 下暂无消费方——测试经
    /// `column_usage` 与 descriptor 机械核对，P4 的 open 权限门禁将消费它。
    #[allow(dead_code)]
    usage: Usage,
    // ---- nodes（file_graph，可 bound） ----
    pub nodes_get: String,
    pub nodes_get_any: String,
    pub nodes_list_root: String,
    pub nodes_list_parent: String,
    pub nodes_readback: String,
    pub nodes_insert: String,
    pub nodes_set_current: String,
    pub nodes_set_current_cas: String,
    pub nodes_cas_read: String,
    pub nodes_move: String,
    pub nodes_kind_ws: String,
    pub nodes_count_children: String,
    pub nodes_soft_delete_one: String,
    pub nodes_path_step: String,
    pub nodes_resolve_root_live: String,
    pub nodes_resolve_child_live: String,
    pub nodes_resolve_root_any: String,
    pub nodes_resolve_child_any: String,
    pub nodes_find_root: String,
    pub nodes_find_under: String,
    pub nodes_ws_of: String,
    pub nodes_parent_for_update: String,
    pub nodes_count_ws: String,
    pub nodes_move_cycle_exists: String,
    pub nodes_soft_delete_recursive: String,
    pub nodes_restore_subtree: String,
    // ---- revisions + revision_metadata（file_graph，可 bound） ----
    pub rev_read_current: String,
    pub rev_read: String,
    pub rev_insert: String,
    pub meta_insert: String,
    pub grep_root_literal: String,
    pub grep_root_lower: String,
    pub grep_under_literal: String,
    pub grep_under_lower: String,
    // ---- op_log（managed） ----
    pub idem_check: String,
    pub op_insert: String,
    pub ops_query_prefix: String,
    // ---- staging（managed） ----
    pub staging_idem_for_update: String,
    pub staging_insert: String,
    pub staging_get: String,
    pub staging_get_for_update: String,
    pub staged_op_get: String,
    pub staged_op_insert: String,
    pub staged_op_next_ordinal: String,
    pub staged_ops_of_session: String,
    pub staging_mark_committed: String,
    pub staging_abort: String,
    pub staging_expire: String,
    // ---- upload（managed） ----
    pub upload_idem_for_update: String,
    pub upload_get: String,
    pub upload_get_for_update: String,
    pub upload_insert: String,
    pub upload_mark_committed: String,
    pub upload_abort: String,
    pub upload_expire: String,
    // ---- object_leases（managed） ----
    pub lease_get: String,
    pub lease_insert: String,
    pub lease_delete: String,
    // ---- referenced_object_keys 三段（穿插 bind） ----
    pub referenced_seg1: String,
    pub referenced_seg2: String,
    pub referenced_seg3: String,
}

impl PgSqlPlan {
    /// 编译入口。`schema` 为 managed 命名空间（已校验）；layout 已边界校验。
    ///
    /// # Errors
    /// `internal`：descriptor 静态常量缺表，或语句引用的逻辑列不在 descriptor /
    /// bound 映射内（D-007：查列 fail-fast，任何 SQL 成形之前）。
    // 单趟物化 ~55 条语句：每条语句的文本与其 usage 登记必须同处可视，拆函数反而
    // 割裂这条不变量（同 adapter.rs 既有 too_many_lines 论证）。
    #[allow(clippy::too_many_lines)]
    pub(crate) fn compile(layout: &ValidatedLayout, schema: &str) -> Result<Self, FsError> {
        let mut usage = Usage::default();
        let def = |name: &str| -> Result<&'static LogicalTable, FsError> {
            contract_table_for(name, RevisionChain::Full).ok_or_else(|| {
                FsError::new(
                    ErrorCode::Internal,
                    format!("contract descriptor is missing logical table {name}"),
                )
            })
        };

        // current_only 的 SQL 分形在 0022 Phase 3 落地；本阶段不编译该档位的计划。
        // 到达这里的 layout 已通过边界校验，拒绝不是配置错误而是未实现的能力面。
        let full_graph = match layout.file_graph() {
            Some(ValidatedFileGraph::Full(closure)) => Some(closure),
            Some(ValidatedFileGraph::CurrentOnly(_)) => {
                return Err(FsError::new(
                    ErrorCode::Unsupported,
                    "current_only bound layouts are not compiled by this runtime build",
                )
                .with_hint(
                    "use revision_chain full, or upgrade to a runtime that implements the \
                     current_only plan split",
                ));
            }
            None => None,
        };

        let nodes = match full_graph {
            Some(graph) => TableSql::bound(
                def("nodes")?,
                graph.nodes(),
                graph.nodes().columns().entries().to_vec(),
            ),
            None => TableSql::managed(schema, def("nodes")?),
        };
        let revisions = match full_graph {
            Some(graph) => TableSql::bound(
                def("revisions")?,
                graph.revisions(),
                graph.revisions().columns().entries().to_vec(),
            ),
            None => TableSql::managed(schema, def("revisions")?),
        };
        let metadata = match full_graph {
            Some(graph) => TableSql::bound(
                def("revision_metadata")?,
                graph.revision_metadata(),
                graph.revision_metadata().columns().entries().to_vec(),
            ),
            None => TableSql::managed(schema, def("revision_metadata")?),
        };
        let op_log = TableSql::managed(schema, def("op_log")?);
        let sessions = TableSql::managed(schema, def("staging_sessions")?);
        let staged_ops = TableSql::managed(schema, def("staged_ops")?);
        let uploads = TableSql::managed(schema, def("upload_requests")?);
        let leases = TableSql::managed(schema, def("object_leases")?);

        let acc = &mut usage;
        let node_sql = &nodes;
        let nodes_from = node_sql.from();
        let nodes_proj = node_sql.projection(acc, None)?;
        let (id, ws, parent, name, _kind, cur_rev, deleted, created, modified) = cols9(node_sql)?;
        let _ = created;

        // ---- nodes ----
        let nodes_get = format!(
            "SELECT {nodes_proj} FROM {nodes_from} WHERE {ws}=$1 AND {id}=$2 AND {deleted} IS NULL"
        );
        node_sql.record(
            acc,
            UseContext::Select,
            &["workspace_id", "id", "deleted_at"],
        )?;
        // 含软删除的点位读（0013 undo_to 的 delete/restore 冲突检测）。
        let nodes_get_any =
            format!("SELECT {nodes_proj} FROM {nodes_from} WHERE {ws}=$1 AND {id}=$2");
        let nodes_list_root = format!(
            "SELECT {nodes_proj} FROM {nodes_from} WHERE {ws}=$1 AND {parent} IS NULL AND \
             {deleted} IS NULL ORDER BY {name}"
        );
        node_sql.record(
            acc,
            UseContext::Select,
            &["workspace_id", "parent_id", "deleted_at", "name"],
        )?;
        let nodes_list_parent = format!(
            "SELECT {nodes_proj} FROM {nodes_from} WHERE {ws}=$1 AND {parent}=$2 AND {deleted} IS \
             NULL ORDER BY {name}"
        );
        node_sql.record(
            acc,
            UseContext::Select,
            &["workspace_id", "parent_id", "deleted_at", "name"],
        )?;
        let nodes_readback = format!("SELECT {nodes_proj} FROM {nodes_from} WHERE {id}=$1");
        node_sql.record(acc, UseContext::Select, &["id"])?;
        let nodes_insert_cols =
            node_sql.insert_columns(acc, &["id", "workspace_id", "parent_id", "name", "kind"])?;
        let nodes_insert =
            format!("INSERT INTO {nodes_from} ({nodes_insert_cols}) VALUES ($1,$2,$3,$4,$5)");
        let nodes_set_current = format!("UPDATE {nodes_from} SET {cur_rev}=$1 WHERE {id}=$2");
        node_sql.record(acc, UseContext::Update, &["current_revision_id"])?;
        node_sql.record(acc, UseContext::Select, &["id"])?;
        let nodes_set_current_cas =
            format!("UPDATE {nodes_from} SET {cur_rev}=$1 WHERE {id}=$2 AND {cur_rev}=$3");
        let nodes_move = format!(
            "UPDATE {nodes_from} SET {parent}=$1, {name}=$2, {modified}=now() WHERE {id}=$3 AND \
             {deleted} IS NULL"
        );
        node_sql.record(
            acc,
            UseContext::Update,
            &["parent_id", "name", "modified_at"],
        )?;
        node_sql.record(acc, UseContext::Select, &["id", "deleted_at"])?;
        let cas_projection = node_sql.partial_projection(
            acc,
            None,
            &["current_revision_id", "workspace_id", "kind"],
        )?;
        let nodes_cas_read = format!(
            "SELECT {cas_projection} FROM {nodes_from} WHERE {id}=$1 AND {deleted} IS NULL FOR \
             UPDATE"
        );
        node_sql.record(acc, UseContext::Select, &["id", "deleted_at"])?;
        let kind_ws_projection =
            node_sql.partial_projection(acc, None, &["kind", "workspace_id"])?;
        let nodes_kind_ws = format!(
            "SELECT {kind_ws_projection} FROM {nodes_from} WHERE {id}=$1 AND {deleted} IS NULL"
        );
        let nodes_count_children = format!(
            "SELECT count(*) AS c FROM {nodes_from} WHERE {parent}=$1 AND {deleted} IS NULL"
        );
        node_sql.record(acc, UseContext::Select, &["parent_id", "deleted_at"])?;
        let nodes_soft_delete_one = format!(
            "UPDATE {nodes_from} SET {deleted}=statement_timestamp() WHERE {id}=$1 AND {deleted} \
             IS NULL"
        );
        node_sql.record(acc, UseContext::Update, &["deleted_at"])?;
        node_sql.record(acc, UseContext::Select, &["id"])?;
        let path_projection = node_sql.partial_projection(acc, None, &["name", "parent_id"])?;
        let nodes_path_step =
            format!("SELECT {path_projection} FROM {nodes_from} WHERE {id}=$1 AND {ws}=$2");
        node_sql.record(acc, UseContext::Select, &["id", "workspace_id"])?;
        let nodes_resolve_root_live = format!(
            "SELECT {nodes_proj} FROM {nodes_from} WHERE {ws}=$1 AND {parent} IS NULL AND \
             {name}=$2 AND {deleted} IS NULL"
        );
        node_sql.record(
            acc,
            UseContext::Select,
            &["workspace_id", "parent_id", "name", "deleted_at"],
        )?;
        let nodes_resolve_child_live = format!(
            "SELECT {nodes_proj} FROM {nodes_from} WHERE {ws}=$1 AND {parent}=$2 AND {name}=$3 \
             AND {deleted} IS NULL"
        );
        let nodes_resolve_root_any = format!(
            "SELECT {nodes_proj} FROM {nodes_from} WHERE {ws}=$1 AND {parent} IS NULL AND \
             {name}=$2  ORDER BY {deleted} NULLS FIRST, {modified} DESC LIMIT 1"
        );
        node_sql.record(
            acc,
            UseContext::Select,
            &[
                "workspace_id",
                "parent_id",
                "name",
                "deleted_at",
                "modified_at",
            ],
        )?;
        let nodes_resolve_child_any = format!(
            "SELECT {nodes_proj} FROM {nodes_from} WHERE {ws}=$1 AND {parent}=$2 AND {name}=$3  \
             ORDER BY {deleted} NULLS FIRST, {modified} DESC LIMIT 1"
        );
        let nodes_find_root = format!(
            "SELECT {nodes_proj} FROM {nodes_from} WHERE {ws}=$1 AND {deleted} IS NULL AND {name} \
             LIKE $2 ESCAPE '\\' ORDER BY {name},{id} LIMIT $3"
        );
        node_sql.record(
            acc,
            UseContext::Select,
            &["workspace_id", "deleted_at", "name", "id"],
        )?;
        let nodes_find_under = format!(
            "WITH RECURSIVE sub AS (
               SELECT {id} FROM {nodes_from} WHERE {id}=$1 AND {ws}=$2
               UNION ALL
               SELECT n.{id} FROM {nodes_from} n JOIN sub s ON n.{parent}=s.{id}
             )
             SELECT {nodes_proj} FROM {nodes_from} WHERE {ws}=$3 AND {deleted} IS NULL
               AND {name} LIKE $4 ESCAPE '\\' AND {id} IN (SELECT {id} FROM sub)
               ORDER BY {name},{id} LIMIT $5"
        );
        let ws_projection = node_sql.partial_projection(acc, None, &["workspace_id"])?;
        let nodes_ws_of = format!("SELECT {ws_projection} FROM {nodes_from} WHERE {id}=$1");
        node_sql.record(acc, UseContext::Select, &["id"])?;
        let parent_projection =
            node_sql.partial_projection(acc, None, &["workspace_id", "kind"])?;
        let nodes_parent_for_update = format!(
            "SELECT {parent_projection} FROM {nodes_from}
              WHERE {id}=$1 AND {deleted} IS NULL FOR UPDATE"
        );
        node_sql.record(acc, UseContext::Select, &["id", "deleted_at"])?;
        let nodes_count_ws = format!("SELECT COUNT(*) FROM {nodes_from} WHERE {ws}=$1");
        node_sql.record(acc, UseContext::Select, &["workspace_id"])?;
        let nodes_move_cycle_exists = format!(
            "WITH RECURSIVE sub AS (
                 SELECT {id} FROM {nodes_from} WHERE {id}=$1
                 UNION ALL
                 SELECT child.{id} FROM {nodes_from} child JOIN sub ON child.{parent}=sub.{id}
             ) SELECT EXISTS(SELECT 1 FROM sub WHERE {id}=$2)"
        );
        node_sql.record(acc, UseContext::Select, &["id", "parent_id"])?;
        let nodes_soft_delete_recursive = format!(
            "WITH RECURSIVE sub AS (
               SELECT {id} FROM {nodes_from} WHERE {id}=$1 AND {deleted} IS NULL
               UNION ALL
               SELECT n.{id} FROM {nodes_from} n JOIN sub s ON n.{parent}=s.{id}
                WHERE n.{deleted} IS NULL
             ) UPDATE {nodes_from} SET {deleted}=statement_timestamp()
                WHERE {id} IN (SELECT {id} FROM sub)"
        );
        node_sql.record(acc, UseContext::Update, &["deleted_at"])?;
        node_sql.record(acc, UseContext::Select, &["id", "parent_id"])?;
        let nodes_restore_subtree = format!(
            "WITH RECURSIVE sub AS (
               SELECT {id}, {deleted} AS marker FROM {nodes_from}
                WHERE {id}=$1 AND {deleted} IS NOT NULL
               UNION ALL
               SELECT n.{id}, s.marker FROM {nodes_from} n JOIN sub s ON n.{parent}=s.{id}
                WHERE n.{deleted}=s.marker
             ) UPDATE {nodes_from} SET {deleted}=NULL
               WHERE {id} IN (SELECT {id} FROM sub)"
        );

        // ---- revisions + metadata ----
        let rev_sql = &revisions;
        let meta_sql = &metadata;
        let rev_from = rev_sql.from();
        let meta_from = meta_sql.from();
        let rproj = rev_sql.projection(acc, Some("r"))?;
        let mproj = meta_sql.partial_projection(
            acc,
            Some("m"),
            &["integrity_status", "content_ownership"],
        )?;
        // JOIN 条件使用 m.revision_id——SELECT 权限必须覆盖（PG 对 JOIN 列同样要求）。
        meta_sql.record(acc, UseContext::Select, &["revision_id"])?;
        let (rid, rnode, rbase, rstorage, rct, rck, rhash, rsize, rmime, rstatus, ractor, rcreated) =
            cols12(rev_sql)?;
        let mrid = meta_sql.col("revision_id")?;
        let rev_read_current = format!(
            "SELECT {rproj}, {mproj} FROM {rev_from} r
             JOIN {nodes_from} n ON n.{cur_rev} = r.{rid}
             LEFT JOIN {meta_from} m ON m.{mrid} = r.{rid}
             WHERE n.{id}=$1 AND r.{rnode}=n.{id} AND n.{deleted} IS NULL AND \
             r.{rstatus}='committed'"
        );
        rev_sql.record(acc, UseContext::Select, &["id", "node_id", "status"])?;
        let rev_read = format!(
            "SELECT {rproj}, {mproj} FROM {rev_from} r
             LEFT JOIN {meta_from} m ON m.{mrid} = r.{rid} WHERE r.{rid}=$1"
        );
        let rev_insert_cols = rev_sql.insert_columns(
            acc,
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
        let rev_insert = format!(
            "INSERT INTO {rev_from} ({rev_insert_cols}) VALUES \
             ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)"
        );
        let meta_insert_cols = meta_sql.insert_columns(
            acc,
            &["revision_id", "integrity_status", "content_ownership"],
        )?;
        let meta_insert = format!("INSERT INTO {meta_from} ({meta_insert_cols}) VALUES ($1,$2,$3)");
        let grep_content_text = rev_sql.col("content_text")?;
        let grep_nodes_proj = node_sql.projection(acc, Some("n"))?;
        let grep_select = format!("r.{grep_content_text} AS content_text, {grep_nodes_proj}");
        rev_sql.record(acc, UseContext::Select, &["content_text"])?;
        let grep_from = format!(
            "{rev_from} r
             JOIN {nodes_from} n ON n.{cur_rev} = r.{rid}"
        );
        let grep_where_common = format!(
            "n.{ws}=$1 AND n.{deleted} IS NULL AND r.{rstatus}='committed'
               AND r.{rstorage}='inline' AND r.{rct} IS NOT NULL"
        );
        let grep_ct = rev_sql.pcol("r", "content_text")?;
        let grep_root_literal = format!(
            "SELECT {grep_select} FROM {grep_from}
             WHERE {grep_where_common} AND position($2 in {grep_ct}) > 0 ORDER BY n.{id} LIMIT $3"
        );
        let grep_root_lower = format!(
            "SELECT {grep_select} FROM {grep_from}
             WHERE {grep_where_common} AND position(LOWER($2) in LOWER({grep_ct})) > 0 ORDER BY \
             n.{id} LIMIT $3"
        );
        let grep_under_cte = format!(
            " AND n.{id} IN (WITH RECURSIVE sub AS (SELECT {id} FROM {nodes_from} WHERE {id}=$3 \
             UNION ALL SELECT n.{id} FROM {nodes_from} n JOIN sub s ON n.{parent}=s.{id}) SELECT \
             {id} FROM sub)"
        );
        let grep_under_literal = format!(
            "SELECT {grep_select} FROM {grep_from}
             WHERE {grep_where_common} AND position($2 in {grep_ct}) > 0{grep_under_cte} ORDER BY \
             n.{id} LIMIT $4"
        );
        let grep_under_lower = format!(
            "SELECT {grep_select} FROM {grep_from}
             WHERE {grep_where_common} AND position(LOWER($2) in LOWER({grep_ct})) > \
             0{grep_under_cte} ORDER BY n.{id} LIMIT $4"
        );
        let _ = (rbase, rck, rhash, rsize, rmime, ractor, rcreated);

        // ---- op_log（managed） ----
        let oplog_sql = &op_log;
        let oproj = oplog_sql.projection(acc, None)?;
        let idem_check = format!(
            "SELECT node_id, to_revision_id, detail FROM {}
         WHERE workspace_id=$1 AND idempotency_key=$2 ORDER BY created_at DESC, log_id DESC LIMIT 1",
            oplog_sql.from()
        );
        oplog_sql.record(
            acc,
            UseContext::Select,
            &[
                "node_id",
                "to_revision_id",
                "detail",
                "workspace_id",
                "idempotency_key",
                "created_at",
                "log_id",
            ],
        )?;
        let op_insert_cols = oplog_sql.insert_columns(
            acc,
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
        let op_insert = format!(
            "INSERT INTO {} ({op_insert_cols}) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,now())",
            oplog_sql.from()
        );
        let ops_query_prefix = format!(
            "SELECT {oproj} FROM {} WHERE workspace_id=$1",
            oplog_sql.from()
        );
        oplog_sql.record(acc, UseContext::Select, &["workspace_id"])?;

        // ---- staging（managed） ----
        let sess = &sessions;
        let sproj = sess.projection(acc, None)?;
        let staging_idem_for_update = format!(
            "SELECT {sproj} FROM {} WHERE workspace_id=$1 AND idempotency_key=$2 FOR UPDATE",
            sess.from()
        );
        sess.record(
            acc,
            UseContext::Select,
            &["workspace_id", "idempotency_key"],
        )?;
        let staging_insert_cols = sess.insert_columns(
            acc,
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
        let staging_insert = format!(
            "INSERT INTO {} ({staging_insert_cols}) VALUES ($1,$2,$3,$4,$5,$6,$7,$8) RETURNING \
             {sproj}",
            sess.from()
        );
        let staging_get = format!("SELECT {sproj} FROM {} WHERE id=$1", sess.from());
        sess.record(acc, UseContext::Select, &["id"])?;
        let staging_get_for_update =
            format!("SELECT {sproj} FROM {} WHERE id=$1 FOR UPDATE", sess.from());
        let staged_op_get = {
            let p = staged_ops.projection(acc, None)?;
            format!("SELECT {p} FROM {} WHERE op_id=$1", staged_ops.from())
        };
        staged_ops.record(acc, UseContext::Select, &["op_id"])?;
        let staged_op_insert = {
            let p = staged_ops.projection(acc, None)?;
            let insert_cols = staged_ops.insert_columns(
                acc,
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
            format!(
                "INSERT INTO {} ({insert_cols}) VALUES ($1,$2,$3,$4,$5,$6,$7) RETURNING {p}",
                staged_ops.from()
            )
        };
        let staged_op_next_ordinal = format!(
            "SELECT COALESCE(MAX(ordinal), -1) + 1 FROM {} WHERE session_id=$1",
            staged_ops.from()
        );
        staged_ops.record(acc, UseContext::Select, &["ordinal", "session_id"])?;
        let staged_ops_of_session = {
            let p = staged_ops.projection(acc, None)?;
            format!(
                "SELECT {p} FROM {} WHERE session_id=$1 ORDER BY ordinal, op_id",
                staged_ops.from()
            )
        };
        staged_ops.record(acc, UseContext::Select, &["session_id", "ordinal", "op_id"])?;
        let staging_mark_committed = format!(
            "UPDATE {}
             SET status='committed', result=$1, finalized_at=$2
             WHERE id=$3 AND status='open'",
            sess.from()
        );
        sess.record(
            acc,
            UseContext::Update,
            &["status", "result", "finalized_at"],
        )?;
        sess.record(acc, UseContext::Select, &["id", "status"])?;
        let staging_abort = format!(
            "UPDATE {} SET status='aborted', finalized_at=now()
                 WHERE id=$1 AND status='open'",
            sess.from()
        );
        let staging_expire = format!(
            "UPDATE {} SET status='aborted', finalized_at=$1
                 WHERE id=$2 AND status='open'",
            sess.from()
        );

        // ---- upload（managed） ----
        let upl = &uploads;
        let uproj = upl.projection(acc, None)?;
        let upload_idem_for_update = format!(
            "SELECT {uproj} FROM {} WHERE workspace_id=$1 AND idempotency_key=$2 FOR UPDATE",
            upl.from()
        );
        upl.record(
            acc,
            UseContext::Select,
            &["workspace_id", "idempotency_key"],
        )?;
        let upload_get = format!("SELECT {uproj} FROM {} WHERE id=$1", upl.from());
        upl.record(acc, UseContext::Select, &["id"])?;
        let upload_get_for_update =
            format!("SELECT {uproj} FROM {} WHERE id=$1 FOR UPDATE", upl.from());
        let upload_insert_cols = upl.insert_columns(
            acc,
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
        let upload_insert = format!(
            "INSERT INTO {} ({upload_insert_cols}) VALUES \
             ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) RETURNING {uproj}",
            upl.from()
        );
        let upload_mark_committed = format!(
            "UPDATE {} SET status='committed', result=$1, finalized_at=$2
             WHERE id=$3 AND status='pending'",
            upl.from()
        );
        upl.record(
            acc,
            UseContext::Update,
            &["status", "result", "finalized_at"],
        )?;
        upl.record(acc, UseContext::Select, &["id", "status"])?;
        let upload_abort = format!(
            "UPDATE {} SET status='aborted', finalized_at=now()
                 WHERE id=$1 AND status='pending'",
            upl.from()
        );
        let upload_expire = format!(
            "UPDATE {} SET status='aborted', finalized_at=$1
                 WHERE id=$2 AND status='pending'",
            upl.from()
        );

        // ---- object_leases（managed） ----
        let lease_sql = &leases;
        let lproj = lease_sql.projection(acc, None)?;
        let lease_get = format!("SELECT {lproj} FROM {} WHERE id=$1", lease_sql.from());
        lease_sql.record(acc, UseContext::Select, &["id"])?;
        let lease_insert_cols = lease_sql.insert_columns(
            acc,
            &[
                "id",
                "workspace_id",
                "content_key",
                "expires_at",
                "created_at",
            ],
        )?;
        let lease_insert = format!(
            "INSERT INTO {} ({lease_insert_cols}) VALUES ($1,$2,$3,$4,$5)",
            lease_sql.from()
        );
        let lease_delete = format!("DELETE FROM {} WHERE id=$1", lease_sql.from());
        lease_sql.record(acc, UseContext::Select, &["id"])?;

        // ---- referenced_object_keys 三段 ----
        let rev_status_col = rev_sql.col("status")?;
        let rev_content_key_col = rev_sql.col("content_key")?;
        let referenced_seg1 = format!(
            ") SELECT DISTINCT key FROM candidates c WHERE
             EXISTS (SELECT 1 FROM {} r
                     WHERE r.{rev_status_col}='committed' AND r.{rev_content_key_col}=c.key)
             OR EXISTS (SELECT 1 FROM {} o
                        JOIN {} s ON s.id=o.session_id
                        WHERE s.status='open' AND s.expires_at > ",
            rev_from,
            staged_ops.from(),
            sessions.from()
        );
        rev_sql.record(acc, UseContext::Select, &["status", "content_key"])?;
        staged_ops.record(acc, UseContext::Select, &["session_id", "content_key"])?;
        sessions.record(acc, UseContext::Select, &["id", "status", "expires_at"])?;
        let referenced_seg2 = format!(
            " AND o.content_key=c.key)
             OR EXISTS (SELECT 1 FROM {} u
                        WHERE u.status='pending' AND u.expires_at > ",
            uploads.from()
        );
        uploads.record(
            acc,
            UseContext::Select,
            &["status", "expires_at", "staging_key"],
        )?;
        let referenced_seg3 = format!(
            " AND u.staging_key=c.key)
             OR EXISTS (SELECT 1 FROM {} l
                        WHERE l.content_key=c.key AND l.expires_at > ",
            leases.from()
        );
        leases.record(acc, UseContext::Select, &["content_key", "expires_at"])?;

        Ok(Self {
            usage,
            nodes_get,
            nodes_get_any,
            nodes_list_root,
            nodes_list_parent,
            nodes_readback,
            nodes_insert,
            nodes_set_current,
            nodes_set_current_cas,
            nodes_cas_read,
            nodes_move,
            nodes_kind_ws,
            nodes_count_children,
            nodes_soft_delete_one,
            nodes_path_step,
            nodes_resolve_root_live,
            nodes_resolve_child_live,
            nodes_resolve_root_any,
            nodes_resolve_child_any,
            nodes_find_root,
            nodes_find_under,
            nodes_ws_of,
            nodes_parent_for_update,
            nodes_count_ws,
            nodes_move_cycle_exists,
            nodes_soft_delete_recursive,
            nodes_restore_subtree,
            rev_read_current,
            rev_read,
            rev_insert,
            meta_insert,
            grep_root_literal,
            grep_root_lower,
            grep_under_literal,
            grep_under_lower,
            idem_check,
            op_insert,
            ops_query_prefix,
            staging_idem_for_update,
            staging_insert,
            staging_get,
            staging_get_for_update,
            staged_op_get,
            staged_op_insert,
            staged_op_next_ordinal,
            staged_ops_of_session,
            staging_mark_committed,
            staging_abort,
            staging_expire,
            upload_idem_for_update,
            upload_get,
            upload_get_for_update,
            upload_insert,
            upload_mark_committed,
            upload_abort,
            upload_expire,
            lease_get,
            lease_insert,
            lease_delete,
            referenced_seg1,
            referenced_seg2,
            referenced_seg3,
        })
    }

    /// 语句触达的 `(table, column, usage)` 全集（manifest 机械核对用，ADR-0011 §Decision 4）。
    #[cfg(test)]
    pub(crate) fn column_usage(&self) -> &Usage {
        &self.usage
    }
}

/// nodes 物理列名速记（绑定当前 TableSql 的物理渲染）。
#[allow(clippy::type_complexity)]
fn cols9(
    t: &TableSql,
) -> Result<
    (
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
    ),
    FsError,
> {
    Ok((
        t.col("id")?,
        t.col("workspace_id")?,
        t.col("parent_id")?,
        t.col("name")?,
        t.col("kind")?,
        t.col("current_revision_id")?,
        t.col("deleted_at")?,
        t.col("created_at")?,
        t.col("modified_at")?,
    ))
}

#[allow(clippy::type_complexity)]
fn cols12(
    t: &TableSql,
) -> Result<
    (
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
    ),
    FsError,
> {
    Ok((
        t.col("id")?,
        t.col("node_id")?,
        t.col("base_revision_id")?,
        t.col("storage")?,
        t.col("content_text")?,
        t.col("content_key")?,
        t.col("content_hash")?,
        t.col("size_bytes")?,
        t.col("mime_type")?,
        t.col("status")?,
        t.col("actor")?,
        t.col("created_at")?,
    ))
}

#[cfg(test)]
mod tests {
    use holtfs_core::layout::DbLayout;

    use super::*;

    fn managed_plan() -> PgSqlPlan {
        let layout = DbLayout::default()
            .validate(holtfs_core::Dialect::Postgres)
            .expect("managed layout validates");
        PgSqlPlan::compile(&layout, "holtfs").expect("managed plan compiles")
    }

    fn bound_plan() -> PgSqlPlan {
        let json = r#"{
          "mode": "bound",
          "file_graph": {
            "nodes": {
              "table": "public.workspace_files",
              "columns": {
                "id": "id", "workspace_id": "workspace_id",
                "parent_id": "parent_file_id", "name": "basename",
                "kind": "node_kind", "current_revision_id": "current_revision_id",
                "deleted_at": "deleted_at", "created_at": "created_at",
                "modified_at": "updated_at"
              }
            },
            "revisions": {
              "table": "public.workspace_revisions",
              "columns": {
                "id": "id", "node_id": "file_id",
                "base_revision_id": "base_revision_id", "storage": "storage",
                "content_text": "content", "content_key": "object_key",
                "content_hash": "content_hash", "size_bytes": "size",
                "mime_type": "mime", "status": "commit_status",
                "actor": "actor", "created_at": "created_at"
              }
            },
            "revision_metadata": {
              "table": "public.workspace_revision_provenance",
              "columns": {
                "revision_id": "revision_id",
                "integrity_status": "integrity_status",
                "content_ownership": "content_ownership",
                "created_at": "created_at"
              }
            }
          }
        }"#;
        let layout: DbLayout = serde_json::from_str(json).expect("bound json");
        let layout = layout
            .validate(holtfs_core::Dialect::Postgres)
            .expect("bound layout validates");
        PgSqlPlan::compile(&layout, "holtfs").expect("bound plan compiles")
    }

    fn all_sql(plan: &PgSqlPlan) -> Vec<&str> {
        [
            &plan.nodes_get,
            &plan.nodes_list_root,
            &plan.nodes_list_parent,
            &plan.nodes_readback,
            &plan.nodes_insert,
            &plan.nodes_set_current,
            &plan.nodes_set_current_cas,
            &plan.nodes_move,
            &plan.nodes_cas_read,
            &plan.nodes_kind_ws,
            &plan.nodes_count_children,
            &plan.nodes_soft_delete_one,
            &plan.nodes_path_step,
            &plan.nodes_resolve_root_live,
            &plan.nodes_resolve_child_live,
            &plan.nodes_resolve_root_any,
            &plan.nodes_resolve_child_any,
            &plan.nodes_find_root,
            &plan.nodes_find_under,
            &plan.nodes_ws_of,
            &plan.nodes_parent_for_update,
            &plan.nodes_count_ws,
            &plan.nodes_move_cycle_exists,
            &plan.nodes_soft_delete_recursive,
            &plan.nodes_restore_subtree,
            &plan.rev_read_current,
            &plan.rev_read,
            &plan.rev_insert,
            &plan.meta_insert,
            &plan.grep_root_literal,
            &plan.grep_root_lower,
            &plan.grep_under_literal,
            &plan.grep_under_lower,
            &plan.idem_check,
            &plan.op_insert,
            &plan.ops_query_prefix,
            &plan.staging_idem_for_update,
            &plan.staging_insert,
            &plan.staging_get,
            &plan.staging_get_for_update,
            &plan.staged_op_get,
            &plan.staged_op_insert,
            &plan.staged_op_next_ordinal,
            &plan.staged_ops_of_session,
            &plan.staging_mark_committed,
            &plan.staging_abort,
            &plan.staging_expire,
            &plan.upload_idem_for_update,
            &plan.upload_get,
            &plan.upload_get_for_update,
            &plan.upload_insert,
            &plan.upload_mark_committed,
            &plan.upload_abort,
            &plan.upload_expire,
            &plan.lease_get,
            &plan.lease_insert,
            &plan.lease_delete,
            &plan.referenced_seg1,
            &plan.referenced_seg2,
            &plan.referenced_seg3,
        ]
        .into_iter()
        .map(String::as_str)
        .collect()
    }

    #[test]
    fn no_statement_uses_select_star_or_returning_star() {
        for plan in [managed_plan(), bound_plan()] {
            for sql in all_sql(&plan) {
                assert!(!sql.contains("SELECT *"), "SELECT * leaked: {sql}");
                assert!(!sql.contains("RETURNING *"), "RETURNING * leaked: {sql}");
            }
        }
    }

    // ---- D-007（0022 Phase 2 / D-impl-4）：查列 fail-fast 负例 ----

    use holtfs_core::contract::table_for;

    /// 用真实 bound layout 构造 nodes 的 bound TableSql；`drop_logical` 模拟缺映射。
    fn bound_nodes_sql(drop_logical: Option<&'static str>) -> TableSql {
        let json = r#"{
          "mode": "bound",
          "file_graph": {
            "nodes": {
              "table": "public.workspace_files",
              "columns": {
                "id": "id", "workspace_id": "workspace_id",
                "parent_id": "parent_file_id", "name": "basename",
                "kind": "node_kind", "current_revision_id": "current_revision_id",
                "deleted_at": "deleted_at", "created_at": "created_at",
                "modified_at": "updated_at"
              }
            },
            "revisions": {
              "table": "public.workspace_revisions",
              "columns": {
                "id": "id", "node_id": "file_id",
                "base_revision_id": "base_revision_id", "storage": "storage",
                "content_text": "content", "content_key": "object_key",
                "content_hash": "content_hash", "size_bytes": "size",
                "mime_type": "mime", "status": "commit_status",
                "actor": "actor", "created_at": "created_at"
              }
            },
            "revision_metadata": {
              "table": "public.workspace_revision_provenance",
              "columns": {
                "revision_id": "revision_id",
                "integrity_status": "integrity_status",
                "content_ownership": "content_ownership",
                "created_at": "created_at"
              }
            }
          }
        }"#;
        let layout: DbLayout = serde_json::from_str(json).expect("bound json");
        let layout = layout
            .validate(holtfs_core::Dialect::Postgres)
            .expect("bound layout validates");
        let full = layout
            .file_graph()
            .and_then(|graph| graph.as_full())
            .expect("full closure");
        let mut entries = full.nodes().columns().entries().to_vec();
        if let Some(drop_logical) = drop_logical {
            entries.retain(|(label, _)| *label != drop_logical);
        }
        TableSql::bound(
            table_for("nodes", RevisionChain::Full).expect("nodes descriptor"),
            full.nodes(),
            entries,
        )
    }

    fn assert_internal(error: &FsError, needle: &str) {
        assert_eq!(
            error.code,
            ErrorCode::Internal,
            "must be internal: {error:?}"
        );
        assert!(
            error.message.contains(needle),
            "message must locate {needle}: {}",
            error.message
        );
    }

    #[test]
    fn column_lookup_fails_fast_on_missing_bound_mapping() {
        // (a) bound 缺映射：映射表缺 `name` 时，查 `name` 返回 internal（descriptor
        // 成员但无映射）；projection 同路径。
        let table = bound_nodes_sql(Some("name"));
        assert_internal(
            &table.col("name").expect_err("missing mapping must fail"),
            "name",
        );
        let err = table
            .projection(&mut Usage::default(), None)
            .expect_err("projection must fail on missing mapping");
        assert_internal(&err, "name");
    }

    #[test]
    fn column_lookup_fails_fast_on_unknown_logical_column() {
        // (b) 映射完整但请求 descriptor 之外的逻辑列：managed 与 bound 同规拒绝。
        for table in [
            bound_nodes_sql(None),
            TableSql::managed(
                "holtfs",
                table_for("nodes", RevisionChain::Full).expect("nodes descriptor"),
            ),
        ] {
            let err = table
                .col("unknown_column")
                .expect_err("unknown logical column must fail");
            assert_internal(&err, "unknown_column");
            // pcol / partial_projection / insert_columns / record 同路径传播。
            assert!(table.pcol("n", "unknown_column").is_err());
            assert!(
                table
                    .partial_projection(&mut Usage::default(), None, &["unknown_column"])
                    .is_err()
            );
            assert!(
                table
                    .insert_columns(&mut Usage::default(), &["unknown_column"])
                    .is_err()
            );
            assert!(
                table
                    .record(
                        &mut Usage::default(),
                        UseContext::Select,
                        &["unknown_column"]
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn current_only_nodes_reject_full_revision_column_names() {
        // (c) current_only 的 nodes descriptor 只含树列 + 内容列：`storage`/`status`
        // 这类只属于 full revisions 的逻辑名必须拒绝（防止档位串列）。
        let current_only_nodes = TableSql::managed(
            "holtfs",
            table_for("nodes", RevisionChain::CurrentOnly).expect("current_only nodes descriptor"),
        );
        for logical in ["storage", "status"] {
            let err = current_only_nodes
                .col(logical)
                .expect_err("full-revision logical name must fail on current_only nodes");
            assert_internal(&err, logical);
        }
        // 内容列是 current_only descriptor 的正式成员：查列成功。
        for logical in ["content_text", "content_hash", "integrity_status"] {
            assert_eq!(
                current_only_nodes.col(logical).as_deref(),
                Ok(logical),
                "{logical} must resolve on current_only nodes"
            );
        }
    }

    #[test]
    fn golden_managed_sql_matches_reviewed_literals() {
        let plan = managed_plan();
        let cases: &[(&str, &str)] = &[
            (
                plan.nodes_get.as_str(),
                "SELECT id, workspace_id, parent_id, name, kind, current_revision_id, deleted_at, \
                 created_at, modified_at FROM holtfs.nodes WHERE workspace_id=$1 AND id=$2 AND \
                 deleted_at IS NULL",
            ),
            (
                plan.nodes_insert.as_str(),
                "INSERT INTO holtfs.nodes (id,workspace_id,parent_id,name,kind) VALUES \
                 ($1,$2,$3,$4,$5)",
            ),
            (
                plan.nodes_move.as_str(),
                "UPDATE holtfs.nodes SET parent_id=$1, name=$2, modified_at=now() WHERE id=$3 AND \
                 deleted_at IS NULL",
            ),
            (
                plan.rev_read.as_str(),
                "SELECT r.id, r.node_id, r.base_revision_id, r.storage, r.content_text, \
                 r.content_key, r.content_hash, r.size_bytes, r.mime_type, r.status, r.actor, \
                 r.created_at, m.integrity_status, m.content_ownership FROM holtfs.revisions r
             LEFT JOIN holtfs.revision_metadata m ON m.revision_id = r.id WHERE r.id=$1",
            ),
            (
                plan.rev_insert.as_str(),
                "INSERT INTO holtfs.revisions \
                 (id,node_id,base_revision_id,storage,content_text,content_key,content_hash,\
                 size_bytes,mime_type,status,actor) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
            ),
            (
                plan.meta_insert.as_str(),
                "INSERT INTO holtfs.revision_metadata \
                 (revision_id,integrity_status,content_ownership) VALUES ($1,$2,$3)",
            ),
            (
                plan.op_insert.as_str(),
                "INSERT INTO holtfs.op_log \
                 (log_id,workspace_id,node_id,op,actor,idempotency_key,from_revision_id,\
                 to_revision_id,detail,created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,now())",
            ),
            (
                plan.idem_check.as_str(),
                "SELECT node_id, to_revision_id, detail FROM holtfs.op_log
         WHERE workspace_id=$1 AND idempotency_key=$2 ORDER BY created_at DESC, log_id DESC LIMIT 1",
            ),
            (
                plan.nodes_soft_delete_recursive.as_str(),
                "WITH RECURSIVE sub AS (
               SELECT id FROM holtfs.nodes WHERE id=$1 AND deleted_at IS NULL
               UNION ALL
               SELECT n.id FROM holtfs.nodes n JOIN sub s ON n.parent_id=s.id
                WHERE n.deleted_at IS NULL
             ) UPDATE holtfs.nodes SET deleted_at=statement_timestamp()
                WHERE id IN (SELECT id FROM sub)",
            ),
            (
                plan.nodes_find_under.as_str(),
                "WITH RECURSIVE sub AS (
               SELECT id FROM holtfs.nodes WHERE id=$1 AND workspace_id=$2
               UNION ALL
               SELECT n.id FROM holtfs.nodes n JOIN sub s ON n.parent_id=s.id
             )
             SELECT id, workspace_id, parent_id, name, kind, current_revision_id, deleted_at, \
                 created_at, modified_at FROM holtfs.nodes WHERE workspace_id=$3 AND deleted_at \
                 IS NULL
               AND name LIKE $4 ESCAPE '\\' AND id IN (SELECT id FROM sub)
               ORDER BY name,id LIMIT $5",
            ),
        ];
        for (actual, expected) in cases {
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn bound_rendering_quotes_and_aliases() {
        let plan = bound_plan();
        assert!(
            plan.nodes_get
                .contains("FROM \"public\".\"workspace_files\"")
        );
        assert!(plan.nodes_get.contains("\"basename\" AS name"));
        assert!(plan.nodes_insert.contains("\"parent_file_id\""));
        assert!(
            plan.rev_read_current
                .contains("n.\"current_revision_id\" = r.\"id\"")
        );
        assert!(plan.rev_read_current.contains("r.\"file_id\""));
        assert!(
            plan.meta_insert
                .contains("\"public\".\"workspace_revision_provenance\"")
        );
        // managed 部分在 bound 模式下仍是 canonical
        assert!(plan.op_insert.contains("holtfs.op_log"));
        assert!(
            plan.referenced_seg1
                .contains("r.\"commit_status\"='committed'")
        );
        assert!(plan.referenced_seg1.contains("r.\"object_key\"=c.key"));
    }

    #[test]
    fn statement_usage_matches_descriptor_manifest() {
        // F5：compiled plan 的语句触达必须与 descriptor 的 ColumnUse 逐表逐列一致——
        // 新增语句触达新列时本测试先红，经评审扩充 descriptor（即扩 manifest）。
        for plan in [managed_plan(), bound_plan()] {
            let usage: std::collections::BTreeMap<(&str, &str), ColumnUse> =
                plan.column_usage().iter().collect();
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
                let table =
                    contract_table_for(table_name, RevisionChain::Full).expect("descriptor table");
                for column in table.columns {
                    let rendered = usage
                        .get(&(table_name, column.name))
                        .copied()
                        .unwrap_or(ColumnUse::new(false, false, false));
                    assert_eq!(
                        rendered, column.usage,
                        "{table_name}.{} usage 不一致（plan={rendered:?} descriptor={:?}）",
                        column.name, column.usage
                    );
                }
            }
            // 反向：plan 不得触达 descriptor 之外的列。
            for (table, column) in usage.keys() {
                let descriptor =
                    contract_table_for(table, RevisionChain::Full).expect("usage 引用了未知表");
                assert!(
                    descriptor.column(column).is_some(),
                    "plan 触达了 descriptor 之外的列 {table}.{column}"
                );
            }
        }
    }
}
