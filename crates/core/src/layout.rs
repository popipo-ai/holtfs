//! `DbLayout` —— 逻辑契约到物理标识符的绑定配置（`specs/feat/0014-db-layout-design.md` §3）。
//!
//! 规则要点：
//! - 可绑单元是 `file_graph` 关系闭包（ADR-0011 §Decision 1），按 `revision_chain` 档位
//!   分两种形状（0019 §2 / schema/0005 §1）：`full` = `nodes`/`revisions`/`revision_metadata`
//!   三表闭包；`current_only` = 仅 `nodes`（追加 8 个内容列）。缺省即 canonical managed，
//!   行为与既有部署逐比特一致；
//! - identifier-only binding：所有物理标识符在 open 前校验（[`DbLayout::validate`]）， 进入 adapter
//!   的值必已合法（AGENTS.md「Validate at the boundary」）；
//! - fingerprint 是规范化表示的 sha256（schema/0004 §3 + schema/0005 §5）：键排序、无空白 JSON，
//!   字段重排与缺省显式化不改变其值；full/v1 的 canonical 字节不含 `revision_chain` 键
//!   （D-impl-11：既有 claim 升级后直配，不要求 re-claim）。
//!
//! 反序列化是 raw shadow + `TryFrom` 两阶段（0022 D-impl-2）：`file_graph` 的合法形状由
//! 兄弟字段 `revision_chain` 决定，serde 无法按兄弟字段切枚举——先解析为保留
//! `deny_unknown_fields` 语义的影子结构，再按档位落到类型层两态，非法组合在解析期
//! 以带字段路径的错误拒绝，类型层不可表示。

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use typed_builder::TypedBuilder;

use crate::{
    Dialect, ErrorCode, FsError,
    capabilities::RevisionChain,
    contract::{
        CURRENT_ONLY_LAYOUT_CONTRACT_VERSION, LAYOUT_CONTRACT_VERSION,
        SUPPORTED_LAYOUT_CONTRACT_VERSIONS,
    },
};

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

/// 支持集合的稳定文本（错误消息用；与默认值分开表达，D-impl-11）。
fn supported_versions_list() -> String {
    SUPPORTED_LAYOUT_CONTRACT_VERSIONS
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// 顶层 layout 配置。
///
/// 序列化形状注意（schema/0005 §5）：full 档位的 `revision_chain` 不写出（缺省与显式
/// `full` 等价）；`file_graph` 仅在存在绑定时写出（managed 缺省省略，不写 `null`）。
/// fingerprint 由校验后的值计算（不经过本序列化），这些省略不影响其稳定性。
#[derive(Clone, Debug, TypedBuilder)]
#[non_exhaustive]
pub struct DbLayout {
    /// 模式（默认 `managed`）。
    #[builder(default)]
    pub mode: LayoutMode,
    /// layout 契约版本（独立于 `SCHEMA_VERSION`；默认恒 1，支持集合见
    /// [`crate::contract::SUPPORTED_LAYOUT_CONTRACT_VERSIONS`]）。
    #[builder(default = LAYOUT_CONTRACT_VERSION)]
    pub contract_version: u32,
    /// revision 链档位（默认 `full`；`current_only` 必须显式声明 contract v2）。
    #[builder(default)]
    pub revision_chain: RevisionChain,
    /// `file_graph` 闭包绑定；`None` = file_graph 整体 managed。
    #[builder(default, setter(strip_option))]
    pub file_graph: Option<FileGraphBinding>,
}

impl Default for DbLayout {
    fn default() -> Self {
        Self {
            mode: LayoutMode::Managed,
            contract_version: LAYOUT_CONTRACT_VERSION,
            revision_chain: RevisionChain::Full,
            file_graph: None,
        }
    }
}

impl Serialize for DbLayout {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // full 档不写出 revision_chain（D-impl-11：既有 full 配置与 fingerprint 语义不变）。
        #[derive(Serialize)]
        struct LayoutRef<'a> {
            mode: LayoutMode,
            contract_version: u32,
            #[serde(skip_serializing_if = "RevisionChain::is_full")]
            revision_chain: RevisionChain,
            #[serde(skip_serializing_if = "Option::is_none")]
            file_graph: Option<&'a FileGraphBinding>,
        }
        LayoutRef {
            mode: self.mode,
            contract_version: self.contract_version,
            revision_chain: self.revision_chain,
            file_graph: self.file_graph.as_ref(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for DbLayout {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawDbLayout::deserialize(deserializer)?;
        Self::try_from(raw).map_err(serde::de::Error::custom)
    }
}

/// `DbLayout` 的 raw 影子（0022 D-impl-2）：`file_graph` 的列形状由兄弟字段
/// `revision_chain` 决定，先按档位无关的骨架解析，再由 `TryFrom` 落到两态。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDbLayout {
    #[serde(default)]
    mode: LayoutMode,
    #[serde(default = "default_contract_version")]
    contract_version: u32,
    #[serde(default)]
    revision_chain: RevisionChain,
    #[serde(default)]
    file_graph: Option<RawFileGraphBinding>,
}

/// `file_graph` 的 raw 影子：`nodes` 列集按档位有两种形状（先按映射收集），
/// `revisions`/`revision_metadata` 只在 `full` 档存在。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFileGraphBinding {
    nodes: RawTableBinding,
    #[serde(default)]
    revisions: Option<TableBinding<RevisionColumns>>,
    #[serde(default)]
    revision_metadata: Option<TableBinding<MetadataColumns>>,
}

/// raw 单表绑定：列映射先按 `(logical, physical)` 收集，字段完备性/typo 拒绝
/// 由 `TryFrom` 按档位重放（保留 `deny_unknown_fields` 语义与字段路径）。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTableBinding {
    table: String,
    columns: BTreeMap<String, String>,
}

impl TryFrom<RawDbLayout> for DbLayout {
    type Error = String;

    fn try_from(raw: RawDbLayout) -> Result<Self, Self::Error> {
        let file_graph = raw
            .file_graph
            .map(|graph| graph.into_typed(raw.revision_chain))
            .transpose()?;
        Ok(Self {
            mode: raw.mode,
            contract_version: raw.contract_version,
            revision_chain: raw.revision_chain,
            file_graph,
        })
    }
}

impl RawFileGraphBinding {
    fn into_typed(self, revision_chain: RevisionChain) -> Result<FileGraphBinding, String> {
        const GRAPH_PATH: &str = "database.layout.file_graph";
        match revision_chain {
            RevisionChain::Full => {
                let Some(revisions) = self.revisions else {
                    return Err(format!("{GRAPH_PATH}: missing field `revisions`"));
                };
                let Some(revision_metadata) = self.revision_metadata else {
                    return Err(format!("{GRAPH_PATH}: missing field `revision_metadata`"));
                };
                Ok(FileGraphBinding::full(
                    TableBinding {
                        table: self.nodes.table,
                        columns: node_columns_from_map(self.nodes.columns)?,
                    },
                    revisions,
                    revision_metadata,
                ))
            }
            RevisionChain::CurrentOnly => {
                if self.revisions.is_some() {
                    return Err(format!(
                        "{GRAPH_PATH}.revisions: revision bindings require revision_chain `full`"
                    ));
                }
                if self.revision_metadata.is_some() {
                    return Err(format!(
                        "{GRAPH_PATH}.revision_metadata: revision bindings require revision_chain \
                         `full`"
                    ));
                }
                Ok(FileGraphBinding::current_only(TableBinding {
                    table: self.nodes.table,
                    columns: current_only_node_columns_from_map(self.nodes.columns)?,
                }))
            }
        }
    }
}

/// 从 raw 映射取一个已知列；缺列即「missing field」（与 derive 的错误措辞一致）。
fn take_column(
    path: &str,
    columns: &mut BTreeMap<String, String>,
    field: &'static str,
) -> Result<String, String> {
    columns
        .remove(field)
        .ok_or_else(|| format!("{path}.columns: missing field `{field}`"))
}

/// 取完已知列后剩余键即 typo/越形列——「unknown field」拒绝（deny_unknown_fields 语义）。
fn reject_unknown_columns(path: &str, columns: &BTreeMap<String, String>) -> Result<(), String> {
    if let Some(unknown) = columns.keys().next() {
        return Err(format!("{path}.columns: unknown field `{unknown}`"));
    }
    Ok(())
}

/// `full` 档 nodes 列映射：恰为 9 个树列（内容列在本档是 unknown field）。
fn node_columns_from_map(columns: BTreeMap<String, String>) -> Result<NodeColumns, String> {
    const PATH: &str = "database.layout.file_graph.nodes";
    let mut columns = columns;
    let mapped = NodeColumns {
        id: take_column(PATH, &mut columns, "id")?,
        workspace_id: take_column(PATH, &mut columns, "workspace_id")?,
        parent_id: take_column(PATH, &mut columns, "parent_id")?,
        name: take_column(PATH, &mut columns, "name")?,
        kind: take_column(PATH, &mut columns, "kind")?,
        current_revision_id: take_column(PATH, &mut columns, "current_revision_id")?,
        deleted_at: take_column(PATH, &mut columns, "deleted_at")?,
        created_at: take_column(PATH, &mut columns, "created_at")?,
        modified_at: take_column(PATH, &mut columns, "modified_at")?,
    };
    reject_unknown_columns(PATH, &columns)?;
    Ok(mapped)
}

/// `current_only` 档 nodes 列映射：9 树列 + 8 内容列全必填（schema/0005 §1/§2）。
fn current_only_node_columns_from_map(
    columns: BTreeMap<String, String>,
) -> Result<CurrentOnlyNodeColumns, String> {
    const PATH: &str = "database.layout.file_graph.nodes";
    let mut columns = columns;
    let mapped = CurrentOnlyNodeColumns {
        id: take_column(PATH, &mut columns, "id")?,
        workspace_id: take_column(PATH, &mut columns, "workspace_id")?,
        parent_id: take_column(PATH, &mut columns, "parent_id")?,
        name: take_column(PATH, &mut columns, "name")?,
        kind: take_column(PATH, &mut columns, "kind")?,
        current_revision_id: take_column(PATH, &mut columns, "current_revision_id")?,
        deleted_at: take_column(PATH, &mut columns, "deleted_at")?,
        created_at: take_column(PATH, &mut columns, "created_at")?,
        modified_at: take_column(PATH, &mut columns, "modified_at")?,
        content_text: take_column(PATH, &mut columns, "content_text")?,
        content_key: take_column(PATH, &mut columns, "content_key")?,
        content_hash: take_column(PATH, &mut columns, "content_hash")?,
        size_bytes: take_column(PATH, &mut columns, "size_bytes")?,
        mime_type: take_column(PATH, &mut columns, "mime_type")?,
        actor: take_column(PATH, &mut columns, "actor")?,
        integrity_status: take_column(PATH, &mut columns, "integrity_status")?,
        content_ownership: take_column(PATH, &mut columns, "content_ownership")?,
    };
    reject_unknown_columns(PATH, &columns)?;
    Ok(mapped)
}

/// `file_graph` 闭包绑定（ADR-0011 §Decision 1；形状由 `revision_chain` 档位决定）。
///
/// 两态在类型层互斥（0022 D-impl-2）：`full` 是三表闭包；`current_only` 只绑
/// `nodes`（追加内容列）。序列化为 untagged（配置文档里没有档位标签——档位由
/// `DbLayout::revision_chain` 兄弟字段表达）。
// open 期配置值：每进程构造次数以个位数计，Box 变体只会把间接层撒进全部消费点，
// 不解决任何真实的体积/热路径问题（AGENTS.md：allow specific lints with justification）。
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum FileGraphBinding {
    /// `full` 档：三表整体给出（任一缺省即解析失败）。
    Full {
        /// `nodes` 绑定。
        nodes: TableBinding<NodeColumns>,
        /// `revisions` 绑定。
        revisions: TableBinding<RevisionColumns>,
        /// `revision_metadata` 绑定。
        revision_metadata: TableBinding<MetadataColumns>,
    },
    /// `current_only` 档：仅 `nodes` 单表（9 树列 + 8 内容列；schema/0005 §1/§2）。
    CurrentOnly {
        /// `nodes` 绑定（含内容列）。
        nodes: TableBinding<CurrentOnlyNodeColumns>,
    },
}

impl FileGraphBinding {
    /// `full` 档三表闭包绑定。
    #[must_use]
    pub fn full(
        nodes: TableBinding<NodeColumns>,
        revisions: TableBinding<RevisionColumns>,
        revision_metadata: TableBinding<MetadataColumns>,
    ) -> Self {
        Self::Full {
            nodes,
            revisions,
            revision_metadata,
        }
    }

    /// `current_only` 档单表绑定。
    #[must_use]
    pub fn current_only(nodes: TableBinding<CurrentOnlyNodeColumns>) -> Self {
        Self::CurrentOnly { nodes }
    }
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

/// `current_only` 档位的 `nodes` 列映射（schema/0005 §2）：9 树列 + 8 内容列。
/// 映射字段不允许省略（ typed struct 全必填语义由 raw shadow 的 `TryFrom` 重放）。
#[derive(Clone, Debug, Serialize, Deserialize, TypedBuilder)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CurrentOnlyNodeColumns {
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
    /// 逻辑 `current_revision_id`（current_only 下恒 NULL，见 schema/0005 §2）。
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
    /// 逻辑 `content_text`（inline 正文；file 行与 `content_key` 二选一）。
    #[builder(setter(into))]
    pub content_text: String,
    /// 逻辑 `content_key`（external 对象 key）。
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
    /// 逻辑 `actor`。
    #[builder(setter(into))]
    pub actor: String,
    /// 逻辑 `integrity_status`。
    #[builder(setter(into))]
    pub integrity_status: String,
    /// 逻辑 `content_ownership`。
    #[builder(setter(into))]
    pub content_ownership: String,
}

impl CurrentOnlyNodeColumns {
    /// `(logical label, physical name)` 全集（9 树列在前，与 `NodeColumns::entries` 同序；
    /// 8 内容列按 schema/0005 §2 表序殿后）。
    #[must_use]
    pub fn entries(&self) -> [(&'static str, &str); 17] {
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
            ("content_text", &self.content_text),
            ("content_key", &self.content_key),
            ("content_hash", &self.content_hash),
            ("size_bytes", &self.size_bytes),
            ("mime_type", &self.mime_type),
            ("actor", &self.actor),
            ("integrity_status", &self.integrity_status),
            ("content_ownership", &self.content_ownership),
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
    revision_chain: RevisionChain,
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
    /// revision 链档位（`current_only` 只在 bound + contract v2 下可达）。
    #[must_use]
    pub fn revision_chain(&self) -> RevisionChain {
        self.revision_chain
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
    /// 规范化 fingerprint（sha256 hex；schema/0004 §3 + schema/0005 §5）。
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

/// 经校验的 `file_graph` 绑定（两态互斥；封闭集合，同 [`RevisionChain`] 的论证——
/// 消费方必须穷尽匹配，编译器保证新增档位时全部消费点显式表态）。
// 同 FileGraphBinding：open 期每进程一次的值，不为变体体积引间接层。
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum ValidatedFileGraph {
    /// `full` 档三表闭包。
    Full(ValidatedFullFileGraph),
    /// `current_only` 档单表（含内容列）。
    CurrentOnly(ValidatedCurrentOnlyFileGraph),
}

impl ValidatedFileGraph {
    /// 绑定的档位。
    #[must_use]
    pub fn revision_chain(&self) -> RevisionChain {
        match self {
            Self::Full(_) => RevisionChain::Full,
            Self::CurrentOnly(_) => RevisionChain::CurrentOnly,
        }
    }

    /// `full` 档闭包（其他档位为 `None`）。
    #[must_use]
    pub fn as_full(&self) -> Option<&ValidatedFullFileGraph> {
        match self {
            Self::Full(closure) => Some(closure),
            Self::CurrentOnly(_) => None,
        }
    }

    /// `current_only` 档闭包（其他档位为 `None`）。
    #[must_use]
    pub fn as_current_only(&self) -> Option<&ValidatedCurrentOnlyFileGraph> {
        match self {
            Self::Full(_) => None,
            Self::CurrentOnly(closure) => Some(closure),
        }
    }
}

/// 经校验的 `full` 档 `file_graph` 闭包。
#[derive(Clone, Debug)]
pub struct ValidatedFullFileGraph {
    nodes: ValidatedTable<NodeColumns>,
    revisions: ValidatedTable<RevisionColumns>,
    revision_metadata: ValidatedTable<MetadataColumns>,
}

impl ValidatedFullFileGraph {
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

/// 经校验的 `current_only` 档 `file_graph` 绑定（仅 `nodes`，含内容列）。
#[derive(Clone, Debug)]
pub struct ValidatedCurrentOnlyFileGraph {
    nodes: ValidatedTable<CurrentOnlyNodeColumns>,
}

impl ValidatedCurrentOnlyFileGraph {
    /// `nodes` 绑定（含内容列）。
    #[must_use]
    pub fn nodes(&self) -> &ValidatedTable<CurrentOnlyNodeColumns> {
        &self.nodes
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

    /// mode × 档位 × 版本组合（schema/0005 §1）：合法组合只有 `managed + full + 1`、
    /// `bound + full + 1`、`bound + current_only + 2`（必须显式）。版本支持集合与
    /// 组合规则在本函数内分层：先拒未知版本，再拒档位/版本错配。
    fn check_version_combination(&self) -> Result<(), FsError> {
        if !SUPPORTED_LAYOUT_CONTRACT_VERSIONS.contains(&self.contract_version) {
            return Err(layout_err(
                "database.layout.contract_version",
                format!(
                    "unsupported layout contract version {} (runtime supports {})",
                    self.contract_version,
                    supported_versions_list()
                ),
            ));
        }
        match (self.mode, self.revision_chain) {
            (LayoutMode::Managed, RevisionChain::CurrentOnly) => {
                return Err(layout_err(
                    "database.layout.revision_chain",
                    "revision_chain current_only is only valid with mode bound (managed tables \
                     always carry the full revision chain)",
                ));
            }
            (_, RevisionChain::Full) if self.contract_version != LAYOUT_CONTRACT_VERSION => {
                return Err(layout_err(
                    "database.layout.contract_version",
                    format!(
                        "revision_chain full requires contract_version {LAYOUT_CONTRACT_VERSION} \
                         (got {})",
                        self.contract_version
                    ),
                ));
            }
            (LayoutMode::Bound, RevisionChain::CurrentOnly)
                if self.contract_version != CURRENT_ONLY_LAYOUT_CONTRACT_VERSION =>
            {
                return Err(layout_err(
                    "database.layout.contract_version",
                    format!(
                        "revision_chain current_only requires an explicit contract_version \
                         {CURRENT_ONLY_LAYOUT_CONTRACT_VERSION} (got {})",
                        self.contract_version
                    ),
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// 边界校验：mode/档位/版本组合、闭包完备性、identifier 文法、重复物理列、方言限制。
    /// 通过后值即合法，fingerprint 一并物化。
    ///
    /// 合法的 `(mode, revision_chain, contract_version)` 组合只有三种
    /// （schema/0005 §1）：`managed + full + 1`、`bound + full + 1`、
    /// `bound + current_only + 2`（必须显式）；其余组合在本层全部拒绝。
    ///
    /// # Errors
    /// `layout_invalid`：`constraint` 指出出错配置路径。
    pub fn validate(&self, dialect: Dialect) -> Result<ValidatedLayout, FsError> {
        self.check_version_combination()?;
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
                let expected = match self.revision_chain {
                    RevisionChain::Full => "nodes, revisions, revision_metadata",
                    RevisionChain::CurrentOnly => "nodes (with content columns)",
                };
                return Err(layout_err(
                    "database.layout.file_graph",
                    format!("bound mode requires a complete file_graph binding ({expected})"),
                ));
            }
            _ => {}
        }
        // 档位与绑定形状必须一致（builder 路径的纵深校验；serde 路径已由 raw shadow +
        // TryFrom 保证不可表示）。
        match (&self.file_graph, self.revision_chain) {
            (Some(FileGraphBinding::Full { .. }), RevisionChain::CurrentOnly) => {
                return Err(layout_err(
                    "database.layout.file_graph",
                    "revision_chain current_only binds only the nodes table (with content \
                     columns); revisions/revision_metadata bindings are invalid under this profile",
                ));
            }
            (Some(FileGraphBinding::CurrentOnly { .. }), RevisionChain::Full) => {
                return Err(layout_err(
                    "database.layout.file_graph",
                    "revision_chain full requires the three-table file_graph closure (nodes, \
                     revisions, revision_metadata)",
                ));
            }
            _ => {}
        }

        let file_graph = match (&self.mode, &self.file_graph) {
            (LayoutMode::Bound, Some(binding)) => Some(validate_file_graph(binding)?),
            _ => None,
        };
        let fingerprint = compute_fingerprint(
            self.mode,
            self.contract_version,
            self.revision_chain,
            file_graph.as_ref(),
        );
        Ok(ValidatedLayout {
            mode: self.mode,
            contract_version: self.contract_version,
            revision_chain: self.revision_chain,
            file_graph,
            fingerprint,
        })
    }
}

fn validate_file_graph(binding: &FileGraphBinding) -> Result<ValidatedFileGraph, FsError> {
    match binding {
        FileGraphBinding::Full {
            nodes,
            revisions,
            revision_metadata,
        } => {
            let nodes = validate_binding(
                "database.layout.file_graph.nodes",
                nodes,
                NodeColumns::entries,
            )?;
            let revisions = validate_binding(
                "database.layout.file_graph.revisions",
                revisions,
                RevisionColumns::entries,
            )?;
            let revision_metadata = validate_binding(
                "database.layout.file_graph.revision_metadata",
                revision_metadata,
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
            Ok(ValidatedFileGraph::Full(ValidatedFullFileGraph {
                nodes,
                revisions,
                revision_metadata,
            }))
        }
        FileGraphBinding::CurrentOnly { nodes } => {
            let nodes = validate_binding(
                "database.layout.file_graph.nodes",
                nodes,
                CurrentOnlyNodeColumns::entries,
            )?;
            Ok(ValidatedFileGraph::CurrentOnly(
                ValidatedCurrentOnlyFileGraph { nodes },
            ))
        }
    }
}

/// fingerprint 的规范化表示（schema/0004 §3 + schema/0005 §5）：键排序、无空白 JSON
/// → sha256 hex。输入是**校验后**的形态，缺省显式化与 YAML 字段重排等值。
/// `serde_json::Map` 默认 BTreeMap 实现（键排序），`to_string` 产出无空白 JSON。
///
/// 版本隔离（D-impl-11）：full/v1 的 canonical 字节**不含** `revision_chain` 键，
/// 与 0022 之前的序列化逐比特一致（升级既有部署不要求 re-claim）；current_only/v2
/// 才写入 `revision_chain: "current_only"` 与 `contract_version: 2`。
fn compute_fingerprint(
    mode: LayoutMode,
    contract_version: u32,
    revision_chain: RevisionChain,
    file_graph: Option<&ValidatedFileGraph>,
) -> String {
    use serde_json::{Map, Value};
    let mut root = Map::new();
    root.insert(
        "contract_version".to_string(),
        Value::from(contract_version),
    );
    root.insert("mode".to_string(), Value::from(mode.as_str()));
    if revision_chain == RevisionChain::CurrentOnly {
        root.insert(
            "revision_chain".to_string(),
            Value::from(revision_chain.as_str()),
        );
    }
    match file_graph {
        Some(ValidatedFileGraph::Full(closure)) => {
            let mut graph = Map::new();
            graph.insert(
                "nodes".to_string(),
                table_fingerprint(closure.nodes(), NodeColumns::entries),
            );
            graph.insert(
                "revisions".to_string(),
                table_fingerprint(closure.revisions(), RevisionColumns::entries),
            );
            graph.insert(
                "revision_metadata".to_string(),
                table_fingerprint(closure.revision_metadata(), MetadataColumns::entries),
            );
            root.insert("file_graph".to_string(), Value::Object(graph));
        }
        Some(ValidatedFileGraph::CurrentOnly(closure)) => {
            let mut graph = Map::new();
            graph.insert(
                "nodes".to_string(),
                table_fingerprint(closure.nodes(), CurrentOnlyNodeColumns::entries),
            );
            root.insert("file_graph".to_string(), Value::Object(graph));
        }
        None => {}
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
    use sha2::{Digest as _, Sha256};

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

    /// 合法 current_only 配置（0019 §2 的形态：单表 renamed + 内容列 + 显式 v2）。
    fn valid_current_only_json() -> String {
        r#"{
  "mode": "bound",
  "contract_version": 2,
  "revision_chain": "current_only",
  "file_graph": {
    "nodes": {
      "table": "legacy.files",
      "columns": {
        "id": "id",
        "workspace_id": "workspace_id",
        "parent_id": "parent_file_id",
        "name": "basename",
        "kind": "node_kind",
        "current_revision_id": "current_version_id",
        "deleted_at": "deleted_at",
        "created_at": "created_at",
        "modified_at": "updated_at",
        "content_text": "content",
        "content_key": "object_key",
        "content_hash": "content_hash",
        "size_bytes": "size",
        "mime_type": "mime",
        "actor": "actor",
        "integrity_status": "integrity_status",
        "content_ownership": "content_ownership"
      }
    }
  }
}"#
        .to_string()
    }

    fn current_only_layout() -> DbLayout {
        serde_json::from_str(&valid_current_only_json()).expect("valid current_only json")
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
        let full = graph.as_full().expect("full closure");
        assert_eq!(
            full.nodes().qualified_ref(),
            "\"public\".\"workspace_files\""
        );
        assert_eq!(full.revisions().columns().node_id, "file_id");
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
        if let Some(FileGraphBinding::Full { nodes, .. }) = layout.file_graph.as_mut() {
            nodes.columns.name = "has\"quote".to_string();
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
    fn current_only_layout_validates_and_fingerprints() {
        let validated = current_only_layout()
            .validate(Dialect::Postgres)
            .expect("must validate");
        assert_eq!(validated.revision_chain(), RevisionChain::CurrentOnly);
        assert_eq!(
            validated.contract_version(),
            CURRENT_ONLY_LAYOUT_CONTRACT_VERSION
        );
        let graph = validated.file_graph().expect("bound graph");
        assert_eq!(graph.revision_chain(), RevisionChain::CurrentOnly);
        let current_only = graph.as_current_only().expect("current_only closure");
        assert_eq!(current_only.nodes().qualified_ref(), "\"legacy\".\"files\"");
        assert_eq!(current_only.nodes().columns().content_key, "object_key");
        assert!(graph.as_full().is_none());

        // D-impl-11：current_only/v2 的 canonical JSON 必含档位键与版本 2；与 full
        // 的两个 golden 互异。canonical 字节由本测试手写固定（键排序、无空白）。
        let canonical = r#"{"contract_version":2,"file_graph":{"nodes":{"columns":{"actor":"actor","content_hash":"content_hash","content_key":"object_key","content_ownership":"content_ownership","content_text":"content","created_at":"created_at","current_revision_id":"current_version_id","deleted_at":"deleted_at","id":"id","integrity_status":"integrity_status","kind":"node_kind","mime_type":"mime","modified_at":"updated_at","name":"basename","parent_id":"parent_file_id","size_bytes":"size","workspace_id":"workspace_id"},"schema":"legacy","table":"files"}},"mode":"bound","revision_chain":"current_only"}"#;
        assert!(canonical.contains("\"revision_chain\":\"current_only\""));
        assert!(canonical.contains("\"contract_version\":2"));
        assert_eq!(
            validated.fingerprint(),
            hex_encode(&Sha256::digest(canonical.as_bytes())),
            "current_only canonical JSON 漂移"
        );
        let full_bound = bound_layout().validate(Dialect::Postgres).expect("full");
        assert_ne!(validated.fingerprint(), full_bound.fingerprint());
        let managed = DbLayout::default().validate(Dialect::Postgres).expect("m");
        assert_ne!(validated.fingerprint(), managed.fingerprint());
    }

    #[test]
    fn current_only_layout_serde_roundtrips() {
        let layout = current_only_layout();
        let serialized = serde_json::to_string(&layout).expect("serialize");
        assert!(serialized.contains("\"revision_chain\":\"current_only\""));
        let decoded: DbLayout = serde_json::from_str(&serialized).expect("deserialize");
        let a = layout.validate(Dialect::Postgres).expect("a");
        let b = decoded.validate(Dialect::Postgres).expect("b");
        assert_eq!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn explicit_and_default_full_share_the_same_fingerprint() {
        // schema/0005 §5：缺省 full 与显式 full 都不进入 revision_chain 键，等值。
        let explicit: DbLayout = serde_json::from_str(&valid_bound_json().replace(
            "\"mode\": \"bound\",",
            "\"mode\": \"bound\", \"revision_chain\": \"full\",",
        ))
        .expect("explicit full json");
        assert_eq!(explicit.revision_chain, RevisionChain::Full);
        let a = explicit.validate(Dialect::Postgres).expect("explicit full");
        let b = bound_layout()
            .validate(Dialect::Postgres)
            .expect("default full");
        assert_eq!(a.fingerprint(), b.fingerprint());
        // 序列化同样不携带档位键（既有 full 配置文档的往返字节不变）。
        let serialized = serde_json::to_string(&explicit).expect("serialize");
        assert!(
            !serialized.contains("revision_chain"),
            "full 序列化不得携带 revision_chain: {serialized}"
        );
    }

    #[test]
    fn current_only_requires_an_explicit_contract_v2() {
        // schema/0005 §1：缺省 version（=1）落在 current_only 上必须拒绝——
        // 默认值与支持集合分开表达，不因支持 v2 而改变缺省。
        let json = valid_current_only_json().replace("  \"contract_version\": 2,\n", "");
        let layout: DbLayout = serde_json::from_str(&json).expect("json parses");
        assert_eq!(layout.contract_version, LAYOUT_CONTRACT_VERSION);
        let err = layout.validate(Dialect::Postgres).expect_err("must reject");
        assert_eq!(err.code, ErrorCode::LayoutInvalid);
        assert_eq!(
            err.constraint.as_deref(),
            Some("database.layout.contract_version")
        );
    }

    #[test]
    fn full_profiles_reject_contract_v2() {
        // bound + full + v2 → 拒绝（schema/0005 §1 组合矩阵）。
        let json = valid_bound_json().replace("\"contract_version\": 1", "\"contract_version\": 2");
        let layout: DbLayout = serde_json::from_str(&json).expect("json");
        let err = layout.validate(Dialect::Postgres).expect_err("must reject");
        assert_eq!(
            err.constraint.as_deref(),
            Some("database.layout.contract_version")
        );
        // managed + full + v2 → 拒绝。
        let layout = DbLayout {
            contract_version: CURRENT_ONLY_LAYOUT_CONTRACT_VERSION,
            ..DbLayout::default()
        };
        let err = layout.validate(Dialect::Postgres).expect_err("must reject");
        assert_eq!(
            err.constraint.as_deref(),
            Some("database.layout.contract_version")
        );
    }

    #[test]
    fn managed_rejects_current_only() {
        let layout = DbLayout {
            mode: LayoutMode::Managed,
            revision_chain: RevisionChain::CurrentOnly,
            contract_version: CURRENT_ONLY_LAYOUT_CONTRACT_VERSION,
            file_graph: None,
        };
        let err = layout.validate(Dialect::Postgres).expect_err("must reject");
        assert_eq!(
            err.constraint.as_deref(),
            Some("database.layout.revision_chain")
        );
    }

    #[test]
    fn current_only_on_sqlite_is_rejected() {
        let err = current_only_layout()
            .validate(Dialect::Sqlite)
            .expect_err("must reject");
        assert_eq!(err.code, ErrorCode::LayoutInvalid);
        assert_eq!(err.constraint.as_deref(), Some("database.layout.mode"));
    }

    #[test]
    fn full_closure_missing_revision_tables_fails_deserialization() {
        // full 档缺 revisions / revision_metadata → 解析期拒绝（闭包完备性，
        // ADR-0011 §Decision 1 由 raw shadow 的 TryFrom 承载）。
        let value: serde_json::Value = serde_json::from_str(&valid_bound_json()).expect("json");
        for table in ["revisions", "revision_metadata"] {
            let mut missing = value.clone();
            missing
                .get_mut("file_graph")
                .and_then(serde_json::Value::as_object_mut)
                .expect("file_graph map")
                .remove(table);
            let err = serde_json::from_value::<DbLayout>(missing).expect_err("must reject");
            assert!(
                err.to_string()
                    .contains(&format!("missing field `{table}`")),
                "error must name the missing table: {err}"
            );
        }
    }

    #[test]
    fn current_only_with_revision_bindings_fails_deserialization() {
        // 档位与表集不匹配（0022 D-impl-2）：解析期拒绝，错误带字段路径。
        let mut value: serde_json::Value =
            serde_json::from_str(&valid_current_only_json()).expect("json");
        let revisions = serde_json::json!({
            "table": "legacy.revs",
            "columns": {
                "id": "id", "node_id": "file_id", "base_revision_id": "base_revision_id",
                "storage": "storage", "content_text": "content", "content_key": "object_key",
                "content_hash": "content_hash", "size_bytes": "size", "mime_type": "mime",
                "status": "commit_status", "actor": "actor", "created_at": "created_at"
            }
        });
        let graph = value
            .get_mut("file_graph")
            .and_then(serde_json::Value::as_object_mut)
            .expect("file_graph map");
        graph.insert("revisions".to_string(), revisions);
        let err = serde_json::from_value::<DbLayout>(value).expect_err("must reject");
        assert!(
            err.to_string()
                .contains("database.layout.file_graph.revisions"),
            "error must carry the field path: {err}"
        );
    }

    #[test]
    fn full_nodes_binding_rejects_content_columns() {
        // full 档 nodes 出现内容列 → 解析期 unknown field（列形状与档位不匹配）。
        let mut value: serde_json::Value = serde_json::from_str(&valid_bound_json()).expect("json");
        let columns = value
            .get_mut("file_graph")
            .and_then(|graph| graph.get_mut("nodes"))
            .and_then(|nodes| nodes.get_mut("columns"))
            .and_then(serde_json::Value::as_object_mut)
            .expect("nodes columns map");
        columns.insert("content_hash".to_string(), serde_json::json!("hash"));
        let err = serde_json::from_value::<DbLayout>(value).expect_err("must reject");
        assert!(
            err.to_string().contains("unknown field `content_hash`"),
            "error must name the offending column: {err}"
        );
    }

    #[test]
    fn current_only_nodes_binding_requires_every_content_column() {
        let mut value: serde_json::Value =
            serde_json::from_str(&valid_current_only_json()).expect("json");
        let columns = value
            .get_mut("file_graph")
            .and_then(|graph| graph.get_mut("nodes"))
            .and_then(|nodes| nodes.get_mut("columns"))
            .and_then(serde_json::Value::as_object_mut)
            .expect("nodes columns map");
        columns.remove("content_hash");
        let err = serde_json::from_value::<DbLayout>(value).expect_err("must reject");
        assert!(
            err.to_string().contains("missing field `content_hash`"),
            "error must name the missing column: {err}"
        );
    }

    #[test]
    fn unknown_revision_chain_fails_deserialization() {
        let json = valid_current_only_json().replace("current_only", "partial");
        assert!(serde_json::from_str::<DbLayout>(&json).is_err());
    }

    #[test]
    fn builder_side_profile_shape_mismatch_is_rejected_at_validation() {
        // builder 路径可以造出「full 绑定 + current_only 档位」的错位值——
        // validate 必须兜住（serde 路径已由 raw shadow 保证不可表示）。
        let layout = DbLayout {
            revision_chain: RevisionChain::CurrentOnly,
            contract_version: CURRENT_ONLY_LAYOUT_CONTRACT_VERSION,
            ..bound_layout()
        };
        let err = layout.validate(Dialect::Postgres).expect_err("must reject");
        assert_eq!(
            err.constraint.as_deref(),
            Some("database.layout.file_graph")
        );
        let layout = DbLayout {
            revision_chain: RevisionChain::Full,
            contract_version: LAYOUT_CONTRACT_VERSION,
            ..current_only_layout()
        };
        let err = layout.validate(Dialect::Postgres).expect_err("must reject");
        assert_eq!(
            err.constraint.as_deref(),
            Some("database.layout.file_graph")
        );
    }

    #[test]
    fn fingerprint_golden_full_v1_is_byte_stable() {
        // R4/D-impl-11 的升级安全锚：full/v1 的 canonical JSON 与 sha256 必须逐比特保持
        // 0022 两态化之前的行为（既有 bound-full claim 不要求 re-claim）。
        // 期望值取自 2026-09-29 未修改代码的实际输出 + 手写 canonical JSON 的独立 sha256 复核。
        let managed = DbLayout::default()
            .validate(Dialect::Postgres)
            .expect("managed validates");
        assert_eq!(
            managed.fingerprint(),
            "b9860425722fb86bba8ed9b3296208a5cce8b07199637dc876f9b001b076c8db"
        );
        let bound = bound_layout().validate(Dialect::Postgres).expect("bound");
        assert_eq!(
            bound.fingerprint(),
            "8adb0d023e5caa9abbedea00558c1e5a0d75ba12abc6e9dee6ce526c202603bc"
        );

        // 同值复核：canonical JSON 字节（键排序、无空白）经独立 sha256 必须落在同一 hash 上。
        let managed_json = r#"{"contract_version":1,"mode":"managed"}"#;
        let bound_json = r#"{"contract_version":1,"file_graph":{"nodes":{"columns":{"created_at":"created_at","current_revision_id":"current_revision_id","deleted_at":"deleted_at","id":"id","kind":"node_kind","modified_at":"updated_at","name":"basename","parent_id":"parent_file_id","workspace_id":"workspace_id"},"schema":"public","table":"workspace_files"},"revision_metadata":{"columns":{"content_ownership":"content_ownership","created_at":"created_at","integrity_status":"integrity_status","revision_id":"revision_id"},"schema":"public","table":"workspace_revision_provenance"},"revisions":{"columns":{"actor":"actor","base_revision_id":"base_revision_id","content_hash":"content_hash","content_key":"object_key","content_text":"content","created_at":"created_at","id":"id","mime_type":"mime","node_id":"file_id","size_bytes":"size","status":"commit_status","storage":"storage"},"schema":"public","table":"workspace_revisions"}},"mode":"bound"}"#;
        assert_eq!(
            managed.fingerprint(),
            hex_encode(&Sha256::digest(managed_json.as_bytes()))
        );
        assert_eq!(
            bound.fingerprint(),
            hex_encode(&Sha256::digest(bound_json.as_bytes()))
        );
    }

    #[test]
    fn entries_labels_match_descriptor_columns() {
        // F2：绑定结构体的逻辑标签集必须与 descriptor 的列集逐表一致（防两份字段表漂移）。
        let layout = bound_layout();
        let graph = layout.file_graph.as_ref().expect("graph");
        let FileGraphBinding::Full {
            nodes,
            revisions,
            revision_metadata,
        } = graph
        else {
            panic!("bound_layout is the full closure");
        };
        let cases: [(&str, Vec<&str>); 3] = [
            (
                "nodes",
                nodes.columns.entries().iter().map(|(l, _)| *l).collect(),
            ),
            (
                "revisions",
                revisions
                    .columns
                    .entries()
                    .iter()
                    .map(|(l, _)| *l)
                    .collect(),
            ),
            (
                "revision_metadata",
                revision_metadata
                    .columns
                    .entries()
                    .iter()
                    .map(|(l, _)| *l)
                    .collect(),
            ),
        ];
        for (table_name, labels) in cases {
            let table =
                contract::table_for(table_name, RevisionChain::Full).expect("descriptor table");
            let descriptor_labels: Vec<&str> = table.columns.iter().map(|c| c.name).collect();
            assert_eq!(
                labels, descriptor_labels,
                "{table_name} 绑定标签与 descriptor 不一致"
            );
        }

        // current_only：nodes 绑定（9 树列 + 8 内容列）与 descriptor 的档位形态一致，
        // 且 9 树列与 full 完全同序（0022 D-impl-3 / schema/0005 §2）。
        let current_only = current_only_layout();
        let graph = current_only.file_graph.as_ref().expect("graph");
        let FileGraphBinding::CurrentOnly { nodes } = graph else {
            panic!("current_only layout carries the single-table binding");
        };
        let labels: Vec<&str> = nodes.columns.entries().iter().map(|(l, _)| *l).collect();
        let table = contract::table_for("nodes", RevisionChain::CurrentOnly)
            .expect("current_only descriptor table");
        let descriptor_labels: Vec<&str> = table.columns.iter().map(|c| c.name).collect();
        assert_eq!(
            labels, descriptor_labels,
            "current_only nodes 绑定标签与 descriptor 不一致"
        );
        let full_labels: Vec<&str> = {
            let full = contract::table_for("nodes", RevisionChain::Full).expect("full nodes");
            full.columns.iter().map(|c| c.name).collect()
        };
        assert_eq!(
            &descriptor_labels[..full_labels.len()],
            full_labels.as_slice(),
            "current_only 的 9 树列必须与 full 同序同集"
        );
    }
}
