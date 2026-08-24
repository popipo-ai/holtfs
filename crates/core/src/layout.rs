//! `DbLayout` —— 逻辑契约到物理标识符的绑定配置（`specs/feat/0014-db-layout-design.md` §3）。
//!
//! 规则要点：
//! - v1 唯一可绑单元是 `file_graph` 关系闭包（`nodes`/`revisions`/`revision_metadata`， ADR-0011
//!   §Decision 1）；缺省即 canonical managed，行为与既有部署逐比特一致；
//! - identifier-only binding：所有物理标识符在 open 前校验（[`DbLayout::validate`]）， 进入 adapter
//!   的值必已合法（AGENTS.md「Validate at the boundary」）；
//! - fingerprint 是规范化表示的 sha256（schema/0004 §3）：键排序、无空白 JSON，
//!   字段重排与缺省显式化不改变其值。

use std::{collections::BTreeSet, fmt};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use typed_builder::TypedBuilder;

use crate::{Dialect, ErrorCode, FsError, contract::LAYOUT_CONTRACT_VERSION};

/// 布局模式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutMode {
    /// HoltFS 规范表（默认，现状）。
    #[default]
    Managed,
    /// 绑定宿主既有合约兼容表（仅 PostgreSQL）。
    Bound,
}

impl LayoutMode {
    /// 稳定字符串（日志/fingerprint 用）。
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::Bound => "bound",
        }
    }
}

impl fmt::Display for LayoutMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

const fn default_contract_version() -> u32 {
    LAYOUT_CONTRACT_VERSION
}

/// 顶层 layout 配置。
#[derive(Clone, Debug, Serialize, Deserialize, TypedBuilder)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DbLayout {
    /// 模式（默认 `managed`）。
    #[builder(default)]
    #[serde(default)]
    pub mode: LayoutMode,
    /// layout 契约版本（独立于 `SCHEMA_VERSION`）。
    #[builder(default = LAYOUT_CONTRACT_VERSION)]
    #[serde(default = "default_contract_version")]
    pub contract_version: u32,
    /// `file_graph` 闭包绑定；`None` = 三表整体 managed。
    #[builder(default, setter(strip_option))]
    #[serde(default)]
    pub file_graph: Option<FileGraphBinding>,
}

impl Default for DbLayout {
    fn default() -> Self {
        Self {
            mode: LayoutMode::Managed,
            contract_version: LAYOUT_CONTRACT_VERSION,
            file_graph: None,
        }
    }
}

/// `file_graph` 闭包：三表整体给出（ADR-0011 §Decision 1；任一缺省即 `layout_invalid`）。
#[derive(Clone, Debug, Serialize, Deserialize, TypedBuilder)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct FileGraphBinding {
    /// `nodes` 绑定。
    pub nodes: TableBinding<NodeColumns>,
    /// `revisions` 绑定。
    pub revisions: TableBinding<RevisionColumns>,
    /// `revision_metadata` 绑定。
    pub revision_metadata: TableBinding<MetadataColumns>,
}

/// 单表绑定：qualified `schema.table` + 全量逻辑列映射。
#[derive(Clone, Debug, Serialize, Deserialize, TypedBuilder)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TableBinding<C> {
    /// qualified 物理表名（`schema.table`，恰好一段）。
    #[builder(setter(into))]
    pub table: String,
    /// 逻辑列 → 物理列映射（字段全必填 = 反序列化期完备性强制）。
    pub columns: C,
}

/// `nodes` 列映射。
#[derive(Clone, Debug, Serialize, Deserialize, TypedBuilder)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct NodeColumns {
    /// 逻辑 `id`。
    #[builder(setter(into))]
    pub id: String,
    /// 逻辑 `workspace_id`。
    #[builder(setter(into))]
    pub workspace_id: String,
    /// 逻辑 `parent_id`。
    #[builder(setter(into))]
    pub parent_id: String,
    /// 逻辑 `name`。
    #[builder(setter(into))]
    pub name: String,
    /// 逻辑 `kind`。
    #[builder(setter(into))]
    pub kind: String,
    /// 逻辑 `current_revision_id`。
    #[builder(setter(into))]
    pub current_revision_id: String,
    /// 逻辑 `deleted_at`。
    #[builder(setter(into))]
    pub deleted_at: String,
    /// 逻辑 `created_at`。
    #[builder(setter(into))]
    pub created_at: String,
    /// 逻辑 `modified_at`。
    #[builder(setter(into))]
    pub modified_at: String,
}

impl NodeColumns {
    /// `(logical label, physical name)` 全集（顺序与 descriptor 列序一致）。
    #[must_use]
    pub fn entries(&self) -> [(&'static str, &str); 9] {
        [
            ("id", &self.id),
            ("workspace_id", &self.workspace_id),
            ("parent_id", &self.parent_id),
            ("name", &self.name),
            ("kind", &self.kind),
            ("current_revision_id", &self.current_revision_id),
            ("deleted_at", &self.deleted_at),
            ("created_at", &self.created_at),
            ("modified_at", &self.modified_at),
        ]
    }
}

/// `revisions` 列映射。
#[derive(Clone, Debug, Serialize, Deserialize, TypedBuilder)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct RevisionColumns {
    /// 逻辑 `id`。
    #[builder(setter(into))]
    pub id: String,
    /// 逻辑 `node_id`。
    #[builder(setter(into))]
    pub node_id: String,
    /// 逻辑 `base_revision_id`。
    #[builder(setter(into))]
    pub base_revision_id: String,
    /// 逻辑 `storage`。
    #[builder(setter(into))]
    pub storage: String,
    /// 逻辑 `content_text`。
    #[builder(setter(into))]
    pub content_text: String,
    /// 逻辑 `content_key`。
    #[builder(setter(into))]
    pub content_key: String,
    /// 逻辑 `content_hash`。
    #[builder(setter(into))]
    pub content_hash: String,
    /// 逻辑 `size_bytes`。
    #[builder(setter(into))]
    pub size_bytes: String,
    /// 逻辑 `mime_type`。
    #[builder(setter(into))]
    pub mime_type: String,
    /// 逻辑 `status`。
    #[builder(setter(into))]
    pub status: String,
    /// 逻辑 `actor`。
    #[builder(setter(into))]
    pub actor: String,
    /// 逻辑 `created_at`。
    #[builder(setter(into))]
    pub created_at: String,
}

impl RevisionColumns {
    /// `(logical label, physical name)` 全集。
    #[must_use]
    pub fn entries(&self) -> [(&'static str, &str); 12] {
        [
            ("id", &self.id),
            ("node_id", &self.node_id),
            ("base_revision_id", &self.base_revision_id),
            ("storage", &self.storage),
            ("content_text", &self.content_text),
            ("content_key", &self.content_key),
            ("content_hash", &self.content_hash),
            ("size_bytes", &self.size_bytes),
            ("mime_type", &self.mime_type),
            ("status", &self.status),
            ("actor", &self.actor),
            ("created_at", &self.created_at),
        ]
    }
}

/// `revision_metadata` 列映射。
#[derive(Clone, Debug, Serialize, Deserialize, TypedBuilder)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct MetadataColumns {
    /// 逻辑 `revision_id`。
    #[builder(setter(into))]
    pub revision_id: String,
    /// 逻辑 `integrity_status`。
    #[builder(setter(into))]
    pub integrity_status: String,
    /// 逻辑 `content_ownership`。
    #[builder(setter(into))]
    pub content_ownership: String,
    /// 逻辑 `created_at`。
    #[builder(setter(into))]
    pub created_at: String,
}

impl MetadataColumns {
    /// `(logical label, physical name)` 全集。
    #[must_use]
    pub fn entries(&self) -> [(&'static str, &str); 4] {
        [
            ("revision_id", &self.revision_id),
            ("integrity_status", &self.integrity_status),
            ("content_ownership", &self.content_ownership),
            ("created_at", &self.created_at),
        ]
    }
}

/// 经边界校验的 layout：进入 adapter/门禁的唯一形态。
#[derive(Clone, Debug)]
pub struct ValidatedLayout {
    mode: LayoutMode,
    contract_version: u32,
    file_graph: Option<ValidatedFileGraph>,
    fingerprint: String,
}

impl ValidatedLayout {
    /// 布局模式。
    #[must_use]
    pub fn mode(&self) -> LayoutMode {
        self.mode
    }
    /// layout 契约版本。
    #[must_use]
    pub fn contract_version(&self) -> u32 {
        self.contract_version
    }
    /// 是否含 bound 绑定。
    #[must_use]
    pub fn is_bound(&self) -> bool {
        self.file_graph.is_some()
    }
    /// bound 闭包（managed 时为 `None`）。
    #[must_use]
    pub fn file_graph(&self) -> Option<&ValidatedFileGraph> {
        self.file_graph.as_ref()
    }
    /// 规范化 fingerprint（sha256 hex；schema/0004 §3）。
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

/// 经校验的 `file_graph` 绑定。
#[derive(Clone, Debug)]
pub struct ValidatedFileGraph {
    nodes: ValidatedTable<NodeColumns>,
    revisions: ValidatedTable<RevisionColumns>,
    revision_metadata: ValidatedTable<MetadataColumns>,
}

impl ValidatedFileGraph {
    /// `nodes` 绑定。
    #[must_use]
    pub fn nodes(&self) -> &ValidatedTable<NodeColumns> {
        &self.nodes
    }
    /// `revisions` 绑定。
    #[must_use]
    pub fn revisions(&self) -> &ValidatedTable<RevisionColumns> {
        &self.revisions
    }
    /// `revision_metadata` 绑定。
    #[must_use]
    pub fn revision_metadata(&self) -> &ValidatedTable<MetadataColumns> {
        &self.revision_metadata
    }
}

/// 经校验的单表绑定（schema/table 已拆分、标识符合法、列映射完备）。
#[derive(Clone, Debug)]
pub struct ValidatedTable<C> {
    schema: String,
    table: String,
    columns: C,
}

impl<C> ValidatedTable<C> {
    /// 物理 schema。
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }
    /// 物理表名（不含 schema）。
    #[must_use]
    pub fn table(&self) -> &str {
        &self.table
    }
    /// 列映射。
    #[must_use]
    pub fn columns(&self) -> &C {
        &self.columns
    }
    /// qualified、已 quote 的物理表引用（`"schema"."table"`）。
    #[must_use]
    pub fn qualified_ref(&self) -> String {
        format!(
            "{}.{}",
            quote_pg_ident(&self.schema),
            quote_pg_ident(&self.table)
        )
    }
}

/// PostgreSQL 保留字（curated 子集；绑定输出恒 quote，此处按 0014 §4 额外拒绝）。
const PG_RESERVED: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "both",
    "case",
    "cast",
    "check",
    "collate",
    "column",
    "constraint",
    "create",
    "current_catalog",
    "current_date",
    "current_role",
    "current_time",
    "current_timestamp",
    "current_user",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "false",
    "fetch",
    "for",
    "foreign",
    "from",
    "grant",
    "group",
    "having",
    "in",
    "initially",
    "intersect",
    "into",
    "lateral",
    "leading",
    "limit",
    "localtime",
    "localtimestamp",
    "not",
    "null",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "out",
    "overlaps",
    "placing",
    "primary",
    "references",
    "returning",
    "select",
    "session_user",
    "some",
    "symmetric",
    "table",
    "then",
    "to",
    "trailing",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "variadic",
    "when",
    "where",
    "window",
    "with",
];

/// PostgreSQL 标识符最大字节数（`NAMEDATALEN - 1`）。
const PG_IDENT_MAX_BYTES: usize = 63;

fn layout_err(constraint: &'static str, message: impl Into<String>) -> FsError {
    FsError::new(ErrorCode::LayoutInvalid, message.into()).with_constraint(constraint)
}

/// 校验单个物理标识符（0014 §4 文法；调用方输入不清洗，非法即拒）。
fn validate_pg_ident(constraint: &'static str, ident: &str) -> Result<(), FsError> {
    let mut chars = ident.chars();
    let Some(first) = chars.next() else {
        return Err(layout_err(constraint, "identifier must not be empty"));
    };
    let valid_shape = (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if !valid_shape {
        return Err(layout_err(
            constraint,
            format!("invalid PostgreSQL identifier: {ident}"),
        ));
    }
    if ident.len() > PG_IDENT_MAX_BYTES {
        return Err(layout_err(
            constraint,
            format!("identifier exceeds {PG_IDENT_MAX_BYTES} bytes"),
        ));
    }
    if PG_RESERVED.contains(&ident.to_ascii_lowercase().as_str()) {
        return Err(layout_err(
            constraint,
            format!("identifier is a reserved word: {ident}"),
        ));
    }
    Ok(())
}

/// 双引号 quote（内嵌引号双写转义）；bound SQL 的标识符一律经此输出。
#[must_use]
pub fn quote_pg_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// 解析 `schema.table`（恰好一段）。
fn split_qualified(constraint: &'static str, qualified: &str) -> Result<(String, String), FsError> {
    let parts: Vec<&str> = qualified.split('.').collect();
    if parts.len() != 2 {
        return Err(layout_err(
            constraint,
            format!("table must be qualified as schema.table: {qualified}"),
        ));
    }
    let (Some(schema), Some(table)) = (parts.first(), parts.get(1)) else {
        return Err(layout_err(
            constraint,
            "table must be qualified as schema.table",
        ));
    };
    validate_pg_ident(constraint, schema)?;
    validate_pg_ident(constraint, table)?;
    Ok(((*schema).to_string(), (*table).to_string()))
}

/// 单表绑定校验：qualified 名、全部物理列文法、同表物理列不重复。
fn validate_binding<C, const N: usize>(
    constraint: &'static str,
    binding: &TableBinding<C>,
    entries: impl Fn(&C) -> [(&'static str, &str); N],
) -> Result<ValidatedTable<C>, FsError>
where
    C: Clone,
{
    let (schema, table) = split_qualified(constraint, &binding.table)?;
    let mut seen = BTreeSet::new();
    for (_, physical) in entries(&binding.columns) {
        validate_pg_ident(constraint, physical)?;
        if !seen.insert(physical) {
            return Err(layout_err(
                constraint,
                format!("duplicate physical column in one table: {physical}"),
            ));
        }
    }
    Ok(ValidatedTable {
        schema,
        table,
        columns: binding.columns.clone(),
    })
}

impl DbLayout {
    /// canonical managed（默认）。
    #[must_use]
    pub fn managed() -> Self {
        Self::default()
    }

    /// 边界校验：mode/闭包完备性/identifier 文法/重复物理列/方言限制。
    /// 通过后值即合法，fingerprint 一并物化。
    ///
    /// # Errors
    /// `layout_invalid`：`constraint` 指出出错配置路径。
    pub fn validate(&self, dialect: Dialect) -> Result<ValidatedLayout, FsError> {
        if self.contract_version != LAYOUT_CONTRACT_VERSION {
            return Err(layout_err(
                "database.layout.contract_version",
                format!(
                    "unsupported layout contract version {} (runtime supports \
                     {LAYOUT_CONTRACT_VERSION})",
                    self.contract_version
                ),
            ));
        }
        match (self.mode, dialect, &self.file_graph) {
            (LayoutMode::Managed, _, Some(_)) => {
                return Err(layout_err(
                    "database.layout.mode",
                    "managed mode must not declare file_graph bindings",
                ));
            }
            (LayoutMode::Bound, Dialect::Sqlite, _) => {
                return Err(layout_err(
                    "database.layout.mode",
                    "bound layout requires PostgreSQL (SQLite has no schema/role/column-grant \
                     model)",
                ));
            }
            (LayoutMode::Bound, Dialect::Postgres, None) => {
                return Err(layout_err(
                    "database.layout.file_graph",
                    "bound mode requires a complete file_graph binding (nodes, revisions, \
                     revision_metadata)",
                ));
            }
            _ => {}
        }

        let file_graph = match (&self.mode, &self.file_graph) {
            (LayoutMode::Bound, Some(binding)) => Some(validate_file_graph(binding)?),
            _ => None,
        };
        let fingerprint =
            compute_fingerprint(self.mode, self.contract_version, file_graph.as_ref());
        Ok(ValidatedLayout {
            mode: self.mode,
            contract_version: self.contract_version,
            file_graph,
            fingerprint,
        })
    }
}

fn validate_file_graph(binding: &FileGraphBinding) -> Result<ValidatedFileGraph, FsError> {
    let nodes = validate_binding(
        "database.layout.file_graph.nodes",
        &binding.nodes,
        NodeColumns::entries,
    )?;
    let revisions = validate_binding(
        "database.layout.file_graph.revisions",
        &binding.revisions,
        RevisionColumns::entries,
    )?;
    let revision_metadata = validate_binding(
        "database.layout.file_graph.revision_metadata",
        &binding.revision_metadata,
        MetadataColumns::entries,
    )?;
    // 三张物理表必须互不相同（行形状不同的逻辑表不可能共享一张物理表）。
    let qualified = [
        nodes.qualified_ref(),
        revisions.qualified_ref(),
        revision_metadata.qualified_ref(),
    ];
    let mut seen = BTreeSet::new();
    for q in &qualified {
        if !seen.insert(q.clone()) {
            return Err(layout_err(
                "database.layout.file_graph",
                format!("file_graph tables must be distinct: {q}"),
            ));
        }
    }
    Ok(ValidatedFileGraph {
        nodes,
        revisions,
        revision_metadata,
    })
}

/// fingerprint 的规范化表示（schema/0004 §3）：键排序、无空白 JSON → sha256 hex。
/// 输入是**校验后**的形态，缺省显式化与 YAML 字段重排等值。
/// `serde_json::Map` 默认 BTreeMap 实现（键排序），`to_string` 产出无空白 JSON。
fn compute_fingerprint(
    mode: LayoutMode,
    contract_version: u32,
    file_graph: Option<&ValidatedFileGraph>,
) -> String {
    use serde_json::{Map, Value};
    let mut root = Map::new();
    root.insert(
        "contract_version".to_string(),
        Value::from(contract_version),
    );
    root.insert("mode".to_string(), Value::from(mode.as_str()));
    if let Some(binding) = file_graph {
        let mut graph = Map::new();
        graph.insert(
            "nodes".to_string(),
            table_fingerprint(&binding.nodes, NodeColumns::entries),
        );
        graph.insert(
            "revisions".to_string(),
            table_fingerprint(&binding.revisions, RevisionColumns::entries),
        );
        graph.insert(
            "revision_metadata".to_string(),
            table_fingerprint(&binding.revision_metadata, MetadataColumns::entries),
        );
        root.insert("file_graph".to_string(), Value::Object(graph));
    }
    let json = Value::Object(root).to_string();
    let mut hasher = Sha256::new();
    hasher.update(json.as_bytes());
    hex_encode(&hasher.finalize())
}

fn table_fingerprint<C, const N: usize>(
    table: &ValidatedTable<C>,
    entries: impl Fn(&C) -> [(&'static str, &str); N],
) -> serde_json::Value {
    use serde_json::{Map, Value};
    let mut table_part = Map::new();
    table_part.insert("schema".to_string(), Value::from(table.schema.as_str()));
    table_part.insert("table".to_string(), Value::from(table.table.as_str()));
    let mut columns = Map::new();
    for (logical, physical) in entries(&table.columns) {
        columns.insert(logical.to_string(), Value::from(physical));
    }
    table_part.insert("columns".to_string(), Value::Object(columns));
    Value::Object(table_part)
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut acc, b| {
        let _ = write!(acc, "{b:02x}");
        acc
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract;

    fn valid_bound_json() -> String {
        r#"{
  "mode": "bound",
  "contract_version": 1,
  "file_graph": {
    "nodes": {
      "table": "public.workspace_files",
      "columns": {
        "id": "id",
        "workspace_id": "workspace_id",
        "parent_id": "parent_file_id",
        "name": "basename",
        "kind": "node_kind",
        "current_revision_id": "current_revision_id",
        "deleted_at": "deleted_at",
        "created_at": "created_at",
        "modified_at": "updated_at"
      }
    },
    "revisions": {
      "table": "public.workspace_revisions",
      "columns": {
        "id": "id",
        "node_id": "file_id",
        "base_revision_id": "base_revision_id",
        "storage": "storage",
        "content_text": "content",
        "content_key": "object_key",
        "content_hash": "content_hash",
        "size_bytes": "size",
        "mime_type": "mime",
        "status": "commit_status",
        "actor": "actor",
        "created_at": "created_at"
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
}"#
        .to_string()
    }

    fn bound_layout() -> DbLayout {
        serde_json::from_str(&valid_bound_json()).expect("valid bound json")
    }

    #[test]
    fn managed_default_validates_on_both_dialects() {
        let layout = DbLayout::default();
        assert!(layout.validate(Dialect::Postgres).is_ok());
        assert!(layout.validate(Dialect::Sqlite).is_ok());
    }

    #[test]
    fn managed_with_bindings_is_rejected() {
        let mut layout = bound_layout();
        layout.mode = LayoutMode::Managed;
        let err = layout.validate(Dialect::Postgres).expect_err("must reject");
        assert_eq!(err.code, ErrorCode::LayoutInvalid);
        assert_eq!(err.constraint.as_deref(), Some("database.layout.mode"));
    }

    #[test]
    fn bound_on_sqlite_is_rejected() {
        let err = bound_layout()
            .validate(Dialect::Sqlite)
            .expect_err("must reject");
        assert_eq!(err.code, ErrorCode::LayoutInvalid);
    }

    #[test]
    fn bound_without_file_graph_is_rejected() {
        let layout = DbLayout {
            mode: LayoutMode::Bound,
            ..DbLayout::default()
        };
        let err = layout.validate(Dialect::Postgres).expect_err("must reject");
        assert_eq!(
            err.constraint.as_deref(),
            Some("database.layout.file_graph")
        );
    }

    #[test]
    fn unsupported_contract_version_is_rejected() {
        let mut layout = bound_layout();
        layout.contract_version = 999;
        let err = layout.validate(Dialect::Postgres).expect_err("must reject");
        assert_eq!(
            err.constraint.as_deref(),
            Some("database.layout.contract_version")
        );
    }

    #[test]
    fn valid_bound_layout_validates_and_fingerprints() {
        let validated = bound_layout()
            .validate(Dialect::Postgres)
            .expect("must validate");
        assert!(validated.is_bound());
        assert_eq!(validated.fingerprint().len(), 64);
        let graph = validated.file_graph().expect("bound graph");
        assert_eq!(
            graph.nodes().qualified_ref(),
            "\"public\".\"workspace_files\""
        );
        assert_eq!(graph.revisions().columns().node_id, "file_id");
    }

    #[test]
    fn fingerprint_is_stable_across_yaml_key_reordering() {
        // 键重排 + 缩进差异不影响 fingerprint（同一份布局的等价序列化）。
        let reordered = valid_bound_json().replace(
            "\"id\": \"id\",\n        \"workspace_id\": \"workspace_id\",",
            "\"workspace_id\": \"workspace_id\",\n        \"id\": \"id\",",
        );
        let a = bound_layout().validate(Dialect::Postgres).expect("a");
        let b: DbLayout = serde_json::from_str(&reordered).expect("b json");
        let b = b.validate(Dialect::Postgres).expect("b");
        assert_eq!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn fingerprint_changes_with_any_mapping_difference() {
        let a = bound_layout().validate(Dialect::Postgres).expect("a");
        let changed = valid_bound_json().replace("basename", "display_name");
        let b: DbLayout = serde_json::from_str(&changed).expect("b json");
        let b = b.validate(Dialect::Postgres).expect("b");
        assert_ne!(a.fingerprint(), b.fingerprint());
        // managed 与 bound 的 fingerprint 也必须不同
        let managed = DbLayout::default().validate(Dialect::Postgres).expect("m");
        assert_ne!(managed.fingerprint(), a.fingerprint());
    }

    #[test]
    fn missing_column_field_fails_deserialization() {
        let json = valid_bound_json().replace("\"mime_type\": \"mime\",\n        ", "");
        let result: Result<DbLayout, _> = serde_json::from_str(&json);
        assert!(result.is_err(), "缺 mime_type 必须反序列化失败");
    }

    #[test]
    fn unknown_key_fails_deserialization() {
        let json = valid_bound_json().replace(
            "\"mode\": \"bound\",",
            "\"mode\": \"bound\", \"surprise\": 1,",
        );
        let result: Result<DbLayout, _> = serde_json::from_str(&json);
        assert!(result.is_err(), "未知键必须反序列化失败");
    }

    #[test]
    fn duplicate_physical_column_is_rejected() {
        let yaml = valid_bound_json().replace("node_kind", "basename");
        let layout: DbLayout = serde_json::from_str(&yaml).expect("json");
        let err = layout.validate(Dialect::Postgres).expect_err("must reject");
        assert!(err.message.contains("duplicate physical column"));
    }

    #[test]
    fn reserved_word_is_rejected() {
        let yaml = valid_bound_json().replace("basename", "select");
        let layout: DbLayout = serde_json::from_str(&yaml).expect("json");
        let err = layout.validate(Dialect::Postgres).expect_err("must reject");
        assert!(err.message.contains("reserved word"));
    }

    #[test]
    fn overlong_identifier_is_rejected() {
        let long = "a".repeat(64);
        let yaml = valid_bound_json().replace("basename", &long);
        let layout: DbLayout = serde_json::from_str(&yaml).expect("json");
        let err = layout.validate(Dialect::Postgres).expect_err("must reject");
        assert!(err.message.contains("exceeds"));
    }

    #[test]
    fn hostile_identifier_shapes_are_rejected() {
        for bad in ["has-dash", "has space", "1starts_digit", "has;semi"] {
            let yaml = valid_bound_json().replace("basename", bad);
            let layout: DbLayout = serde_json::from_str(&yaml).expect("json");
            assert!(
                layout.validate(Dialect::Postgres).is_err(),
                "identifier {bad} 必须被拒"
            );
        }
        // 引号无法经 JSON 文本替换注入（会先打破 JSON 语法），直接改反序列化后的值。
        let mut layout = bound_layout();
        if let Some(graph) = layout.file_graph.as_mut() {
            graph.nodes.columns.name = "has\"quote".to_string();
        }
        assert!(layout.validate(Dialect::Postgres).is_err());
    }

    #[test]
    fn unqualified_or_overqualified_table_is_rejected() {
        for bad_table in [
            "workspace_files",
            "a.b.workspace_files",
            ".workspace_files",
            "public.",
        ] {
            let yaml = valid_bound_json().replace("public.workspace_files", bad_table);
            let layout: DbLayout = serde_json::from_str(&yaml).expect("json");
            assert!(
                layout.validate(Dialect::Postgres).is_err(),
                "table {bad_table} 必须被拒"
            );
        }
    }

    #[test]
    fn same_physical_table_twice_is_rejected() {
        let yaml =
            valid_bound_json().replace("public.workspace_revisions", "public.workspace_files");
        let layout: DbLayout = serde_json::from_str(&yaml).expect("json");
        let err = layout.validate(Dialect::Postgres).expect_err("must reject");
        assert!(err.message.contains("distinct"));
    }

    #[test]
    fn quote_escapes_embedded_quotes() {
        assert_eq!(quote_pg_ident("plain"), "\"plain\"");
        assert_eq!(quote_pg_ident("we\"ird"), "\"we\"\"ird\"");
    }

    #[test]
    fn entries_labels_match_descriptor_columns() {
        // F2：绑定结构体的逻辑标签集必须与 descriptor 的列集逐表一致（防两份字段表漂移）。
        let layout = bound_layout();
        let graph = layout.file_graph.as_ref().expect("graph");
        let cases: [(&str, Vec<&str>); 3] = [
            (
                "nodes",
                graph
                    .nodes
                    .columns
                    .entries()
                    .iter()
                    .map(|(l, _)| *l)
                    .collect(),
            ),
            (
                "revisions",
                graph
                    .revisions
                    .columns
                    .entries()
                    .iter()
                    .map(|(l, _)| *l)
                    .collect(),
            ),
            (
                "revision_metadata",
                graph
                    .revision_metadata
                    .columns
                    .entries()
                    .iter()
                    .map(|(l, _)| *l)
                    .collect(),
            ),
        ];
        for (table_name, labels) in cases {
            let table = contract::table(table_name).expect("descriptor table");
            let descriptor_labels: Vec<&str> = table.columns.iter().map(|c| c.name).collect();
            assert_eq!(
                labels, descriptor_labels,
                "{table_name} 绑定标签与 descriptor 不一致"
            );
        }
    }
}
