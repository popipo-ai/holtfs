//! `#[doc(hidden)]` bound fixture 发射器 —— **契约测试与 examples 专用，非生产 API**。
//!
//! 生产 bound DDL 归宿主（ADR-0011 §Decision 6）；本模块的**列形状由 contract descriptor
//! 派生**（名/类型/nullability/默认值），约束/CHECK/索引为契约文档语义的 inline 复刻
//! （尚未建模进 descriptor）——同一文件内的 rename 映射同时产出 `DbLayout` 与 manifest
//! GRANT SQL，三者同源、永不分叉（D-impl-4 / 0017 F2/F5）。行为套件在 bound fixture
//! 上逐断言复跑，是发射器正确性的独立证明。
//!
//! fixture 形态（固定 rename 映射）：
//! - 表：`workspace_files` / `workspace_revisions` / `workspace_revision_provenance`；
//! - 列：renamed（`basename`/`parent_file_id`/`file_id`/`content`/`object_key`/`size`/`mime`/
//!   `commit_status`/`updated_at`）；
//! - 额外业务列：`asset_name TEXT`（nullable）、`tenant_slug TEXT NOT NULL DEFAULT 'contract'` ——
//!   覆盖 extra-column insertability 的合法形态（nullable 与 NOT NULL DEFAULT）。

use holtfs_core::{
    ErrorCode, FsError,
    capabilities::RevisionChain,
    contract::{self, LogicalTable, UseContext},
    layout::{
        DbLayout, FileGraphBinding, MetadataColumns, NodeColumns, RevisionColumns, TableBinding,
        quote_pg_ident,
    },
};

/// 发射产物：renamed DDL（按序执行）+ 匹配的 layout。
#[derive(Clone, Debug)]
pub struct BoundFixture {
    /// 按序可执行的 DDL 语句（schema → 表 → 索引 → FK）。
    pub ddl: Vec<String>,
    /// 与 DDL 严格对应的 bound layout。
    pub layout: DbLayout,
    /// 宿主 schema（fixture 表所在）。
    pub host_schema: String,
}

impl BoundFixture {
    /// 由 descriptor manifest 机械生成的 per-column GRANT（F5；角色名按 PG 标识符 quote）。
    #[must_use]
    pub fn grant_sql(&self, role: &str) -> Vec<String> {
        let Some(graph) = self.layout.file_graph.as_ref() else {
            return Vec::new();
        };
        let FileGraphBinding::Full {
            nodes,
            revisions,
            revision_metadata,
        } = graph
        else {
            // 过渡态约定（0022 Phase 1）：current_only 的 fixture 发射器在 Phase 5 才接入
            //（emit_current_only_fixture + 收窄 manifest），在此之前收到 CurrentOnly
            // 绑定返回空 Vec——这是「尚未实现」的显式标记，不是 fail-open：Phase 5 必须
            // 把它替换为真实的收窄 manifest，届时本分支删除。
            return Vec::new();
        };
        let tables: [(Option<&'static LogicalTable>, &dyn BindingColumns, &str); 3] = [
            (
                contract::table_for("nodes", RevisionChain::Full),
                nodes,
                &nodes.table,
            ),
            (
                contract::table_for("revisions", RevisionChain::Full),
                revisions,
                &revisions.table,
            ),
            (
                contract::table_for("revision_metadata", RevisionChain::Full),
                revision_metadata,
                &revision_metadata.table,
            ),
        ];
        let mut out = Vec::new();
        for (logical, binding, qualified) in tables {
            let Some(logical) = logical else {
                continue;
            };
            let columns: std::collections::BTreeMap<&str, &str> =
                binding.column_entries().into_iter().collect();
            for context in [UseContext::Select, UseContext::Insert, UseContext::Update] {
                let cols: Vec<String> = logical
                    .columns_used(context)
                    .filter_map(|c| columns.get(c.name).map(|physical| quote_pg_ident(physical)))
                    .collect();
                if cols.is_empty() {
                    continue;
                }
                out.push(format!(
                    "GRANT {context} ({}) ON {} TO {}",
                    cols.join(", "),
                    qualified_name(qualified),
                    quote_pg_ident(role)
                ));
            }
        }
        out
    }
}

/// 为三类 binding 提供统一的列入口。
trait BindingColumns {
    fn column_entries(&self) -> Vec<(&'static str, &str)>;
}
impl BindingColumns for TableBinding<NodeColumns> {
    fn column_entries(&self) -> Vec<(&'static str, &str)> {
        self.columns.entries().to_vec()
    }
}
impl BindingColumns for TableBinding<RevisionColumns> {
    fn column_entries(&self) -> Vec<(&'static str, &str)> {
        self.columns.entries().to_vec()
    }
}
impl BindingColumns for TableBinding<MetadataColumns> {
    fn column_entries(&self) -> Vec<(&'static str, &str)> {
        self.columns.entries().to_vec()
    }
}

fn qualified_name(qualified: &str) -> String {
    let mut parts = qualified.split('.');
    let (Some(schema), Some(table)) = (parts.next(), parts.next()) else {
        return qualified.to_string();
    };
    format!("{}.{}", quote_pg_ident(schema), quote_pg_ident(table))
}

/// descriptor → fixture DDL 类型 token。
fn ddl_type(logical: &contract::LogicalColumn) -> &'static str {
    match logical.pg_types.first() {
        Some(&"uuid") => "UUID",
        Some(&"bigint") => "BIGINT",
        Some(&"timestamp with time zone") => "TIMESTAMPTZ",
        Some(&"jsonb") => "JSONB",
        _ => "TEXT",
    }
}

/// canonical DDL 语义中的列默认值（契约文档 §3 的承载；未建模进 descriptor v1）。
fn canonical_default(table: &str, column: &str) -> Option<&'static str> {
    match (table, column) {
        ("nodes" | "revisions", "id") => Some("gen_random_uuid()"),
        ("revisions", "status") => Some("'committed'"),
        (_, "created_at" | "modified_at") => Some("now()"),
        _ => None,
    }
}

/// 由 descriptor + binding 生成一列的 DDL 行（名/类型/nullability/默认值）。
fn column_ddl_line(
    table: &'static str,
    logical: &contract::LogicalColumn,
    physical: &str,
) -> String {
    let mut line = format!("{} {}", quote_pg_ident(physical), ddl_type(logical));
    if !logical.nullable {
        line.push_str(" NOT NULL");
    }
    if let Some(default) = canonical_default(table, logical.name) {
        line.push_str(" DEFAULT ");
        line.push_str(default);
    }
    line
}

/// 固定 fixture rename 映射（tests 与 examples 共用；改这里 = 改全部 bound fixture）。
#[must_use]
pub fn fixture_layout(host_schema: &str) -> DbLayout {
    DbLayout::builder()
        .mode(holtfs_core::layout::LayoutMode::Bound)
        .file_graph(FileGraphBinding::full(
            TableBinding::builder()
                .table(format!("{host_schema}.workspace_files"))
                .columns(
                    NodeColumns::builder()
                        .id("id")
                        .workspace_id("workspace_id")
                        .parent_id("parent_file_id")
                        .name("basename")
                        .kind("node_kind")
                        .current_revision_id("current_revision_id")
                        .deleted_at("deleted_at")
                        .created_at("created_at")
                        .modified_at("updated_at")
                        .build(),
                )
                .build(),
            TableBinding::builder()
                .table(format!("{host_schema}.workspace_revisions"))
                .columns(
                    RevisionColumns::builder()
                        .id("id")
                        .node_id("file_id")
                        .base_revision_id("base_revision_id")
                        .storage("storage")
                        .content_text("content")
                        .content_key("object_key")
                        .content_hash("content_hash")
                        .size_bytes("size")
                        .mime_type("mime")
                        .status("commit_status")
                        .actor("actor")
                        .created_at("created_at")
                        .build(),
                )
                .build(),
            TableBinding::builder()
                .table(format!("{host_schema}.workspace_revision_provenance"))
                .columns(
                    MetadataColumns::builder()
                        .revision_id("revision_id")
                        .integrity_status("integrity_status")
                        .content_ownership("content_ownership")
                        .created_at("created_at")
                        .build(),
                )
                .build(),
        ))
        .build()
}

/// 发射 file_graph bound fixture（renamed 表/列 + 契约约束按定义复刻 + 额外业务列）。
///
/// # Errors
/// `internal`：descriptor 或 fixture 绑定自身不完整（编译期违约，外部输入不可达）。
// 三表的发射体：列生成 + 约束 inline，拆函数会割裂「DDL 与 layout 同源」的可视性。
#[allow(clippy::too_many_lines)]
pub fn emit_file_graph_fixture(host_schema: &str) -> Result<BoundFixture, FsError> {
    let layout = fixture_layout(host_schema);
    let graph = layout.file_graph.as_ref().ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "fixture_layout must always carry a file_graph binding",
        )
    })?;
    let FileGraphBinding::Full {
        nodes,
        revisions,
        revision_metadata,
    } = graph
    else {
        return Err(FsError::new(
            ErrorCode::Internal,
            "emit_file_graph_fixture only emits the full three-table closure",
        ));
    };
    let files = format!("{}.workspace_files", quote_pg_ident(host_schema));
    let revisions_table = format!("{}.workspace_revisions", quote_pg_ident(host_schema));
    let provenance = format!(
        "{}.workspace_revision_provenance",
        quote_pg_ident(host_schema)
    );

    let nodes_def = expect_logical("nodes")?;
    let revisions_def = expect_logical("revisions")?;
    let metadata_def = expect_logical("revision_metadata")?;

    let nodes_columns: std::collections::BTreeMap<&str, &str> =
        nodes.columns.entries().into_iter().collect();
    let revisions_columns: std::collections::BTreeMap<&str, &str> =
        revisions.columns.entries().into_iter().collect();
    let metadata_columns: std::collections::BTreeMap<&str, &str> =
        revision_metadata.columns.entries().into_iter().collect();

    let mut ddl = vec![format!(
        "CREATE SCHEMA IF NOT EXISTS {}",
        quote_pg_ident(host_schema)
    )];

    // ---- workspace_files（nodes）：列由 descriptor 派生；约束为契约语义 inline 复刻 ----
    let mut files_body = Vec::new();
    let nodes_id = nodes_columns.get("id").ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "fixture nodes binding is missing logical column id",
        )
    })?;
    files_body.push(format!(
        "{} UUID PRIMARY KEY DEFAULT gen_random_uuid()",
        quote_pg_ident(nodes_id)
    ));
    for column in nodes_def.columns.iter().filter(|c| c.name != "id") {
        let physical = nodes_columns.get(column.name).ok_or_else(|| {
            FsError::new(
                ErrorCode::Internal,
                format!(
                    "fixture nodes binding is missing logical column {}",
                    column.name
                ),
            )
        })?;
        files_body.push(column_ddl_line("nodes", column, physical));
    }
    files_body.push(
        "CHECK (length(basename) > 0 AND length(basename) <= 255
                AND basename NOT LIKE '%/%' AND basename <> '.' AND basename <> '..')"
            .to_string(),
    );
    files_body.push("CHECK (node_kind IN ('file','directory'))".to_string());
    files_body.push(format!(
        "FOREIGN KEY ({}) REFERENCES {files}(id) ON DELETE RESTRICT",
        quote_pg_ident("parent_file_id")
    ));
    files_body.push("asset_name TEXT".to_string());
    files_body.push("tenant_slug TEXT NOT NULL DEFAULT 'contract'".to_string());
    ddl.push(format!(
        "CREATE TABLE IF NOT EXISTS {files} (\n    {}\n)",
        files_body.join(",\n    ")
    ));
    // 契约 v3（PG CHECK；specs/schema/0003）。
    ddl.push(format!(
        "ALTER TABLE {files} ADD CONSTRAINT workspace_files_name_no_control_chars
            CHECK (basename !~ '[\\x01-\\x1F\\x7F]')"
    ));
    // 契约 D1：sibling 唯一（NULLS NOT DISTINCT 覆盖根级；软删除行不占位）。
    ddl.push(format!(
        "CREATE UNIQUE INDEX IF NOT EXISTS workspace_files_uniq_idx ON {files} (workspace_id, \
         parent_file_id, basename) NULLS NOT DISTINCT WHERE deleted_at IS NULL"
    ));
    ddl.push(format!(
        "CREATE INDEX IF NOT EXISTS workspace_files_children_idx ON {files} (workspace_id, \
         parent_file_id) WHERE deleted_at IS NULL"
    ));
    ddl.push(format!(
        "CREATE INDEX IF NOT EXISTS workspace_files_ws_idx ON {files} (workspace_id) WHERE \
         deleted_at IS NULL"
    ));

    // ---- workspace_revisions（revisions） ----
    let mut revisions_body = Vec::new();
    revisions_body.push(format!(
        "{} UUID PRIMARY KEY DEFAULT gen_random_uuid()",
        quote_pg_ident("id")
    ));
    for column in revisions_def.columns.iter().filter(|c| c.name != "id") {
        let physical = revisions_columns.get(column.name).ok_or_else(|| {
            FsError::new(
                ErrorCode::Internal,
                format!(
                    "fixture revisions binding is missing logical column {}",
                    column.name
                ),
            )
        })?;
        revisions_body.push(column_ddl_line("revisions", column, physical));
    }
    revisions_body.push(format!(
        "FOREIGN KEY ({}) REFERENCES {files}(id)",
        quote_pg_ident("file_id")
    ));
    revisions_body.push("CHECK (storage IN ('inline','external'))".to_string());
    revisions_body.push("CHECK (size >= 0)".to_string());
    revisions_body.push("CHECK (commit_status IN ('committed','staging','abandoned'))".to_string());
    revisions_body.push(
        "CHECK (storage = 'inline'   AND content IS NOT NULL AND object_key IS NULL
              OR storage = 'external' AND object_key IS NOT NULL)"
            .to_string(),
    );
    ddl.push(format!(
        "CREATE TABLE IF NOT EXISTS {revisions_table} (\n    {}\n)",
        revisions_body.join(",\n    ")
    ));
    ddl.push(format!(
        "CREATE INDEX IF NOT EXISTS workspace_revisions_file_idx ON {revisions_table} (file_id, \
         created_at DESC)"
    ));
    // 循环依赖 FK 后置（同 canonical 0001）。
    ddl.push(format!(
        "ALTER TABLE {files} ADD CONSTRAINT workspace_files_current_revision_fk
            FOREIGN KEY (current_revision_id) REFERENCES {revisions_table}(id)"
    ));

    // ---- workspace_revision_provenance（revision_metadata） ----
    let mut provenance_body = Vec::new();
    let provenance_id = metadata_columns.get("revision_id").ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "fixture revision_metadata binding is missing logical column revision_id",
        )
    })?;
    provenance_body.push(format!(
        "{} UUID PRIMARY KEY REFERENCES {revisions_table}(id) ON DELETE RESTRICT",
        quote_pg_ident(provenance_id)
    ));
    for column in metadata_def
        .columns
        .iter()
        .filter(|c| c.name != "revision_id")
    {
        let physical = metadata_columns.get(column.name).ok_or_else(|| {
            FsError::new(
                ErrorCode::Internal,
                format!(
                    "fixture revision_metadata binding is missing logical column {}",
                    column.name
                ),
            )
        })?;
        provenance_body.push(column_ddl_line("revision_metadata", column, physical));
    }
    provenance_body.push("CHECK (integrity_status IN ('verified','declared'))".to_string());
    provenance_body.push("CHECK (content_ownership IN ('managed','borrowed'))".to_string());
    ddl.push(format!(
        "CREATE TABLE IF NOT EXISTS {provenance} (\n    {}\n)",
        provenance_body.join(",\n    ")
    ));
    ddl.push(format!(
        "CREATE INDEX IF NOT EXISTS workspace_provenance_integrity_idx ON {provenance} \
         (integrity_status)"
    ));
    ddl.push(format!(
        "CREATE INDEX IF NOT EXISTS workspace_provenance_ownership_idx ON {provenance} \
         (content_ownership)"
    ));

    Ok(BoundFixture {
        ddl,
        layout,
        host_schema: host_schema.to_string(),
    })
}

fn expect_logical(name: &str) -> Result<&'static LogicalTable, FsError> {
    contract::table_for(name, RevisionChain::Full).ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            format!("contract descriptor is missing logical table {name}"),
        )
    })
}
