//! `#[doc(hidden)]` bound fixture 发射器 —— **契约测试与 examples 专用，非生产 API**。
//!
//! 生产 bound DDL 归宿主（ADR-0011 §Decision 6）；本模块的**列形状由 contract descriptor
//! 派生**（名/类型/nullability/默认值），约束/CHECK/索引为契约文档语义的 inline 复刻
//! （尚未建模进 descriptor）——同一文件内的 rename 映射同时产出 `DbLayout` 与 manifest
//! GRANT SQL，三者同源、永不分叉（D-impl-4 / 0017 F2/F5）。行为套件在 bound fixture
//! 上逐断言复跑，是发射器正确性的独立证明。
//!
//! fixture 形态（固定 rename 映射）：
//! - `full` 档（[`emit_file_graph_fixture`]）：`workspace_files` / `workspace_revisions` /
//!   `workspace_revision_provenance` 三表闭包；
//! - `current_only` 档（[`emit_current_only_fixture`]）：仅 `workspace_files` 单表
//!  （9 树列 + 8 内容列，schema/0005 §2 的条件 CHECK 复刻）；
//! - 列：renamed（`basename`/`parent_file_id`/`file_id`/`content`/`object_key`/`size`/`mime`/
//!   `commit_status`/`updated_at`；current_only 的 current 指针列为 `current_version_id`）；
//! - 额外业务列：`asset_name TEXT`（nullable）、`tenant_slug TEXT NOT NULL DEFAULT 'contract'` ——
//!   覆盖 extra-column insertability 的合法形态（nullable 与 NOT NULL DEFAULT）。

use holtfs_core::{
    ErrorCode, FsError,
    capabilities::RevisionChain,
    contract::{self, LogicalTable, UseContext},
    layout::{
        CurrentOnlyNodeColumns, DbLayout, FileGraphBinding, MetadataColumns, NodeColumns,
        RevisionColumns, TableBinding, quote_pg_ident,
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
    ///
    /// 档位收窄（0022 Phase 5 / D-impl-9）：`full` 覆盖三表闭包；`current_only` 只给
    /// `nodes` 单表（含内容列）的收窄 manifest——revision 系表在该档位不存在，永不
    /// 产生授权。
    #[must_use]
    pub fn grant_sql(&self, role: &str) -> Vec<String> {
        let Some(graph) = self.layout.file_graph.as_ref() else {
            return Vec::new();
        };
        let profile = self.layout.revision_chain;
        let tables: Vec<(Option<&'static LogicalTable>, &dyn BindingColumns, &str)> = match graph {
            FileGraphBinding::Full {
                nodes,
                revisions,
                revision_metadata,
            } => vec![
                (contract::table_for("nodes", profile), nodes, &nodes.table),
                (
                    contract::table_for("revisions", profile),
                    revisions,
                    &revisions.table,
                ),
                (
                    contract::table_for("revision_metadata", profile),
                    revision_metadata,
                    &revision_metadata.table,
                ),
            ],
            FileGraphBinding::CurrentOnly { nodes } => {
                vec![(contract::table_for("nodes", profile), nodes, &nodes.table)]
            }
            // non_exhaustive：未来新增绑定形态的 fixture 授权缺失 → open 权限门报
            // manifest 缺口（fail-closed），不是静默放行。
            #[allow(unreachable_patterns)]
            _ => return Vec::new(),
        };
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

/// 为四类 binding 提供统一的列入口。
trait BindingColumns {
    fn column_entries(&self) -> Vec<(&'static str, &str)>;
}
impl BindingColumns for TableBinding<NodeColumns> {
    fn column_entries(&self) -> Vec<(&'static str, &str)> {
        self.columns.entries().to_vec()
    }
}
impl BindingColumns for TableBinding<CurrentOnlyNodeColumns> {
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

// ---------- current_only 档（schema/0005 §1/§2；0022 Phase 5） ----------

/// 固定 current_only fixture 的 rename 映射（与 full fixture 同词汇表：内容列沿用
/// revisions 的 `content`/`object_key`/`size`/`mime` rename；恒 NULL 的 current 指针
/// 列为 `current_version_id`）。
#[must_use]
pub fn current_only_fixture_layout(host_schema: &str) -> DbLayout {
    DbLayout::builder()
        .mode(holtfs_core::layout::LayoutMode::Bound)
        .contract_version(contract::CURRENT_ONLY_LAYOUT_CONTRACT_VERSION)
        .revision_chain(RevisionChain::CurrentOnly)
        .file_graph(FileGraphBinding::current_only(
            TableBinding::builder()
                .table(format!("{host_schema}.workspace_files"))
                .columns(
                    CurrentOnlyNodeColumns::builder()
                        .id("id")
                        .workspace_id("workspace_id")
                        .parent_id("parent_file_id")
                        .name("basename")
                        .kind("node_kind")
                        .current_revision_id("current_version_id")
                        .deleted_at("deleted_at")
                        .created_at("created_at")
                        .modified_at("updated_at")
                        .content_text("content")
                        .content_key("object_key")
                        .content_hash("content_hash")
                        .size_bytes("size")
                        .mime_type("mime")
                        .actor("actor")
                        .integrity_status("integrity_status")
                        .content_ownership("content_ownership")
                        .build(),
                )
                .build(),
        ))
        .build()
}

/// 发射 current_only bound fixture（renamed 单表 + 17 列 + schema/0005 §2 的条件约束
/// 复刻 + 额外业务列）。与 [`emit_file_graph_fixture`] 并列；后者签名与既有调用点不变。
///
/// # Errors
/// `internal`：descriptor 或 fixture 绑定自身不完整（编译期违约，外部输入不可达）。
// 列生成 + 条件约束复刻同处：拆开割裂「DDL 与 layout 同源」的可视性（同
// emit_file_graph_fixture 的论证）。
#[allow(clippy::too_many_lines)]
pub fn emit_current_only_fixture(host_schema: &str) -> Result<BoundFixture, FsError> {
    let layout = current_only_fixture_layout(host_schema);
    let graph = layout.file_graph.as_ref().ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "current_only fixture layout must carry a file_graph binding",
        )
    })?;
    let FileGraphBinding::CurrentOnly { nodes } = graph else {
        return Err(FsError::new(
            ErrorCode::Internal,
            "emit_current_only_fixture only emits the single-table binding",
        ));
    };
    let files = format!("{}.workspace_files", quote_pg_ident(host_schema));
    let nodes_def = contract::table_for("nodes", RevisionChain::CurrentOnly).ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "contract descriptor is missing current_only nodes",
        )
    })?;
    let columns: std::collections::BTreeMap<&str, &str> =
        nodes.columns.entries().into_iter().collect();
    let physical = |logical: &str| -> Result<&str, FsError> {
        columns.get(logical).copied().ok_or_else(|| {
            FsError::new(
                ErrorCode::Internal,
                format!("fixture current_only nodes binding is missing logical column {logical}"),
            )
        })
    };
    let (name, kind, parent, current, deleted) = (
        physical("name")?,
        physical("kind")?,
        physical("parent_id")?,
        physical("current_revision_id")?,
        physical("deleted_at")?,
    );
    let (ct, ck, hash, size, mime, actor, integrity, ownership) = (
        physical("content_text")?,
        physical("content_key")?,
        physical("content_hash")?,
        physical("size_bytes")?,
        physical("mime_type")?,
        physical("actor")?,
        physical("integrity_status")?,
        physical("content_ownership")?,
    );

    let mut ddl = vec![format!(
        "CREATE SCHEMA IF NOT EXISTS {}",
        quote_pg_ident(host_schema)
    )];

    // ---- workspace_files（current_only nodes）：列由 descriptor 派生；约束为
    // schema/0005 §2 的 inline 复刻 ----
    let mut body = Vec::new();
    body.push(format!(
        "{} UUID PRIMARY KEY DEFAULT gen_random_uuid()",
        quote_pg_ident(physical("id")?)
    ));
    for column in nodes_def
        .columns
        .iter()
        .filter(|column| column.name != "id")
    {
        body.push(column_ddl_line("nodes", column, physical(column.name)?));
    }
    // name/kind CHECK 与 parent FK 不降级（契约 v1/v3 同语义）。
    body.push(format!(
        "CHECK (length({name}) > 0 AND length({name}) <= 255
                AND {name} NOT LIKE '%/%' AND {name} <> '.' AND {name} <> '..')"
    ));
    body.push(format!("CHECK ({kind} IN ('file','directory'))"));
    body.push(format!(
        "FOREIGN KEY ({parent}) REFERENCES {files}(id) ON DELETE RESTRICT"
    ));
    // schema/0005 §2：current 指针恒 NULL。
    body.push(format!(
        "CONSTRAINT workspace_files_no_current_revision CHECK ({current} IS NULL)"
    ));
    // schema/0005 §2：按 kind 分支的条件内容约束——目录 8 内容列全 NULL；file 显式
    // 必填 IS NOT NULL + text/key XOR + 非负 size + provenance 枚举（NULL 不得被
    // SQL UNKNOWN 放过：每个必填条件都是显式 IS NOT NULL）。
    body.push(format!(
        "CONSTRAINT workspace_files_content_shape CHECK (
            ({kind} = 'directory'
                AND {ct} IS NULL AND {ck} IS NULL AND {hash} IS NULL AND {size} IS NULL
                AND {mime} IS NULL AND {actor} IS NULL AND {integrity} IS NULL
                AND {ownership} IS NULL)
            OR ({kind} = 'file'
                AND {hash} IS NOT NULL AND {size} IS NOT NULL AND {mime} IS NOT NULL
                AND {integrity} IS NOT NULL AND {ownership} IS NOT NULL
                AND ({ct} IS NOT NULL) <> ({ck} IS NOT NULL)
                AND {size} >= 0
                AND {integrity} IN ('declared','verified')
                AND {ownership} IN ('managed','borrowed')))"
    ));
    body.push("asset_name TEXT".to_string());
    body.push("tenant_slug TEXT NOT NULL DEFAULT 'contract'".to_string());
    ddl.push(format!(
        "CREATE TABLE IF NOT EXISTS {files} (\n    {}\n)",
        body.join(",\n    ")
    ));
    // 契约 v3（PG CHECK；specs/schema/0003）。
    ddl.push(format!(
        "ALTER TABLE {files} ADD CONSTRAINT workspace_files_name_no_control_chars
            CHECK ({name} !~ '[\\x01-\\x1F\\x7F]')"
    ));
    // 契约 D1：sibling 唯一（NULLS NOT DISTINCT 覆盖根级；软删除行不占位）。
    ddl.push(format!(
        "CREATE UNIQUE INDEX IF NOT EXISTS workspace_files_uniq_idx ON {files} (workspace_id, \
         {parent}, {name}) NULLS NOT DISTINCT WHERE {deleted} IS NULL"
    ));
    ddl.push(format!(
        "CREATE INDEX IF NOT EXISTS workspace_files_children_idx ON {files} (workspace_id, \
         {parent}) WHERE {deleted} IS NULL"
    ));
    ddl.push(format!(
        "CREATE INDEX IF NOT EXISTS workspace_files_ws_idx ON {files} (workspace_id) WHERE \
         {deleted} IS NULL"
    ));

    Ok(BoundFixture {
        ddl,
        layout,
        host_schema: host_schema.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_only_fixture_is_self_consistent() {
        let fixture = emit_current_only_fixture("host_co").expect("emit current_only fixture");
        assert!(!fixture.ddl.is_empty());
        let validated = fixture
            .layout
            .validate(holtfs_core::Dialect::Postgres)
            .expect("current_only fixture layout validates");
        assert_eq!(validated.contract_version(), 2);
        assert_eq!(
            validated.revision_chain(),
            holtfs_core::capabilities::RevisionChain::CurrentOnly
        );
        // 与同 host schema 的 full fixture 必异（v2 含档位键；D-impl-11）。
        let full = emit_file_graph_fixture("host_co").expect("emit full fixture");
        let full_validated = full
            .layout
            .validate(holtfs_core::Dialect::Postgres)
            .expect("full fixture layout validates");
        assert_eq!(full_validated.contract_version(), 1);
        assert_ne!(validated.fingerprint(), full_validated.fingerprint());
    }

    #[test]
    fn current_only_fixture_replicates_the_conditional_checks() {
        let fixture = emit_current_only_fixture("host_co").expect("emit current_only fixture");
        let ddl = fixture.ddl.join("\n");
        for expected in [
            "CHECK (node_kind IN ('file','directory'))",
            "CONSTRAINT workspace_files_no_current_revision CHECK (current_version_id IS NULL)",
            "node_kind = 'directory'",
            "node_kind = 'file'",
            "content IS NULL AND object_key IS NULL",
            "content_hash IS NOT NULL",
            "(content IS NOT NULL) <> (object_key IS NOT NULL)",
            "size >= 0",
            "integrity_status IN ('declared','verified')",
            "content_ownership IN ('managed','borrowed')",
            "FOREIGN KEY (parent_file_id)",
            "NULLS NOT DISTINCT",
            "!~ '[\\x01-\\x1F\\x7F]'",
            "asset_name TEXT",
        ] {
            assert!(ddl.contains(expected), "fixture DDL is missing {expected}");
        }
        // current_only 只有一张表（无 revision 系对象）。
        assert!(!ddl.contains("workspace_revisions"));
        assert!(!ddl.contains("revision_provenance"));
    }

    #[test]
    fn current_only_grant_manifest_is_narrowed_to_nodes() {
        let fixture = emit_current_only_fixture("host_co").expect("emit current_only fixture");
        let grants = fixture.grant_sql("runtime_role");
        assert!(
            !grants.is_empty(),
            "current_only manifest must not be empty"
        );
        let joined = grants.join("\n");
        // 只授权 nodes 单表；revision 系表零授权。
        assert!(joined.contains("ON \"host_co\".\"workspace_files\""));
        assert!(!joined.contains("workspace_revisions"));
        assert!(!joined.contains("revision_provenance"));
        // 内容列可读写覆写（单次 INSERT 写齐 + 整体 UPDATE）。
        let update_grants: Vec<&str> = grants
            .iter()
            .filter(|statement| statement.starts_with("GRANT UPDATE"))
            .map(String::as_str)
            .collect();
        assert!(
            update_grants
                .iter()
                .any(|statement| statement.contains("\"content\"")
                    && statement.contains("\"content_hash\"")),
            "content columns must be updatable: {joined}"
        );
        // 恒 NULL 的 current 指针与 DB default 时间列不可写（只读）。
        assert!(
            update_grants
                .iter()
                .all(|statement| !statement.contains("current_version_id")),
            "current pointer must stay read-only: {joined}"
        );
        let insert_grants: Vec<&str> = grants
            .iter()
            .filter(|statement| statement.starts_with("GRANT INSERT"))
            .map(String::as_str)
            .collect();
        assert!(
            insert_grants
                .iter()
                .all(|statement| !statement.contains("current_version_id")
                    && !statement.contains("created_at")
                    && !statement.contains("updated_at")),
            "default-filled and pinned columns must not be insertable: {joined}"
        );
        // 未映射的业务列永不进入 manifest。
        assert!(!joined.contains("asset_name"));
        assert!(!joined.contains("tenant_slug"));
    }

    #[test]
    fn full_fixture_grants_are_byte_stable() {
        // D-impl-11 的并列保证：full fixture 的 manifest 不因两态化漂移——逐字节 pin
        // 完整 GRANT 清单（表序、语境序、列序全部由 descriptor 机械聚合）。
        let fixture = emit_file_graph_fixture("host_full").expect("emit full fixture");
        let grants = fixture.grant_sql("runtime_role");
        let expected = [
            r#"GRANT SELECT ("id", "workspace_id", "parent_file_id", "basename", "node_kind", "current_revision_id", "deleted_at", "created_at", "updated_at") ON "host_full"."workspace_files" TO "runtime_role""#,
            r#"GRANT INSERT ("id", "workspace_id", "parent_file_id", "basename", "node_kind") ON "host_full"."workspace_files" TO "runtime_role""#,
            r#"GRANT UPDATE ("parent_file_id", "basename", "current_revision_id", "deleted_at", "updated_at") ON "host_full"."workspace_files" TO "runtime_role""#,
            r#"GRANT SELECT ("id", "file_id", "base_revision_id", "storage", "content", "object_key", "content_hash", "size", "mime", "commit_status", "actor", "created_at") ON "host_full"."workspace_revisions" TO "runtime_role""#,
            r#"GRANT INSERT ("id", "file_id", "base_revision_id", "storage", "content", "object_key", "content_hash", "size", "mime", "commit_status", "actor") ON "host_full"."workspace_revisions" TO "runtime_role""#,
            r#"GRANT SELECT ("revision_id", "integrity_status", "content_ownership") ON "host_full"."workspace_revision_provenance" TO "runtime_role""#,
            r#"GRANT INSERT ("revision_id", "integrity_status", "content_ownership") ON "host_full"."workspace_revision_provenance" TO "runtime_role""#,
        ];
        assert_eq!(grants, expected);
    }
}
