//! 逻辑契约 descriptor —— HoltFS 逻辑 schema 的代码侧唯一事实源。
//!
//! 依据 `specs/feat/0014-db-layout-design.md` §5 与 0017 复审 F2：逻辑字段知识不得
//! 再在 spec 文本、SQL builder、doctor、FFI DTO 与 SDK 中各自手工复制。本模块驱动：
//! canonical managed 列定义、bound layout 必需字段集、canonical SELECT 投影/alias、
//! row decoder label、catalog/type/nullability doctor 期望、per-column privilege
//! manifest。与 `crates/schema/migrations/**` 的文本一致性由 holtfs-schema 的
//! 一致性测试钉死；与 `specs/schema/` 契约文档的同步由红线 4 的评审义务承担。
//!
//! 语义（为什么某列不可 UPDATE、某表 append-only）见契约文档；本模块只承载形状。

use std::fmt;

/// layout 契约版本（独立于 `SCHEMA_VERSION`；逻辑字段 additive 变更时升版）。
pub const LAYOUT_CONTRACT_VERSION: u32 = 1;

/// `file_graph` 关系闭包（ADR-0011 §Decision 1）：三表整体 bound 或整体 managed。
pub const FILE_GRAPH_TABLES: [&str; 3] = ["nodes", "revisions", "revision_metadata"];

/// 列在语句语境中的使用方式，驱动 per-column privilege manifest（0017 F5）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ColumnUse {
    /// 出现在 SELECT 投影/读取语境。
    pub select: bool,
    /// 出现在 INSERT 列清单语境。
    pub insert: bool,
    /// 出现在 UPDATE SET 语境。
    pub update: bool,
}

impl ColumnUse {
    /// 按语境显式构造。
    #[must_use]
    pub const fn new(select: bool, insert: bool, update: bool) -> Self {
        Self {
            select,
            insert,
            update,
        }
    }
    /// 只读（如 DB default 填充的时间戳）。
    pub const SELECT_ONLY: Self = Self::new(true, false, false);
    /// 读 + 插入（immutable / append-only 列）。
    pub const SELECT_INSERT: Self = Self::new(true, true, false);
    /// 读 + 插入 + 更新。
    pub const ALL: Self = Self::new(true, true, true);
}

/// 逻辑列（canonical label 即 row decoder / 投影使用的标签）。
#[derive(Debug)]
pub struct LogicalColumn {
    /// canonical label（如 `parent_id`）。
    pub name: &'static str,
    /// 兼容的 PostgreSQL `information_schema.columns.data_type` 取值（小写）。
    pub pg_types: &'static [&'static str],
    /// SQLite 方言类型（契约双方言映射）。
    pub sqlite_type: &'static str,
    /// 逻辑契约要求的 nullability（`false` = 必须 NOT NULL）。
    pub nullable: bool,
    /// 语句语境使用方式（privilege manifest 来源）。
    pub usage: ColumnUse,
}

/// 表的可绑定性（ADR-0011 §Decision 1）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bindability {
    /// `file_graph` 闭包成员：整体可 bound（仅 PostgreSQL）。
    FileGraph,
    /// v1 恒 managed（协调表、op_log、workspaces、control）。
    ManagedOnly,
}

/// 逻辑表。
#[derive(Debug)]
pub struct LogicalTable {
    /// canonical 表名（如 `nodes`；SQLite 物理名为 `holtfs_{name}`）。
    pub name: &'static str,
    /// 可绑定性。
    pub bindability: Bindability,
    /// 逻辑列集（顺序即契约列顺序）。
    pub columns: &'static [LogicalColumn],
}

impl LogicalTable {
    /// 按 canonical label 取列。
    #[must_use]
    pub fn column(&self, name: &str) -> Option<&'static LogicalColumn> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// 指定语境下使用的列（manifest 的生成基础）。
    pub fn columns_used(
        &self,
        context: UseContext,
    ) -> impl Iterator<Item = &'static LogicalColumn> {
        self.columns.iter().filter(move |c| match context {
            UseContext::Select => c.usage.select,
            UseContext::Insert => c.usage.insert,
            UseContext::Update => c.usage.update,
        })
    }
}

/// manifest 语境（与 GRANT 的 privilege 一一对应）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UseContext {
    /// SELECT 语境。
    Select,
    /// INSERT 语境。
    Insert,
    /// UPDATE 语境。
    Update,
}

impl fmt::Display for UseContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Select => "SELECT",
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
        };
        f.write_str(s)
    }
}

const UUID: &[&str] = &["uuid"];
const TEXT: &[&str] = &["text"];
const BIGINT: &[&str] = &["bigint"];
const TIMESTAMPTZ: &[&str] = &["timestamp with time zone"];
const JSONB: &[&str] = &["jsonb"];

macro_rules! col {
    ($name:literal, $pg:expr, $sqlite:literal, $nullable:literal, $usage:expr) => {
        LogicalColumn {
            name: $name,
            pg_types: $pg,
            sqlite_type: $sqlite,
            nullable: $nullable,
            usage: $usage,
        }
    };
}

const NODES_COLUMNS: &[LogicalColumn] = &[
    // 身份与租户：不可 UPDATE（创建事实不可改写，ADR-0011 §Decision 4）。
    col!("id", UUID, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!(
        "workspace_id",
        UUID,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!("parent_id", UUID, "TEXT", true, ColumnUse::ALL),
    col!("name", TEXT, "TEXT", false, ColumnUse::ALL),
    col!("kind", TEXT, "TEXT", false, ColumnUse::SELECT_INSERT),
    // current_revision_id 由 write/undo 的 CAS UPDATE 设置，INSERT 时为空。
    col!(
        "current_revision_id",
        UUID,
        "TEXT",
        true,
        ColumnUse::new(true, false, true)
    ),
    col!(
        "deleted_at",
        TIMESTAMPTZ,
        "TEXT",
        true,
        ColumnUse::new(true, false, true)
    ),
    // created_at 由 DB default 填充（INSERT 列清单不含它）。
    col!(
        "created_at",
        TIMESTAMPTZ,
        "TEXT",
        false,
        ColumnUse::SELECT_ONLY
    ),
    col!(
        "modified_at",
        TIMESTAMPTZ,
        "TEXT",
        false,
        ColumnUse::new(true, false, true)
    ),
];

const REVISIONS_COLUMNS: &[LogicalColumn] = &[
    col!("id", UUID, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!("node_id", UUID, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!(
        "base_revision_id",
        UUID,
        "TEXT",
        true,
        ColumnUse::SELECT_INSERT
    ),
    col!("storage", TEXT, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!("content_text", TEXT, "TEXT", true, ColumnUse::SELECT_INSERT),
    col!("content_key", TEXT, "TEXT", true, ColumnUse::SELECT_INSERT),
    col!(
        "content_hash",
        TEXT,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!(
        "size_bytes",
        BIGINT,
        "INTEGER",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!("mime_type", TEXT, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!("status", TEXT, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!("actor", TEXT, "TEXT", true, ColumnUse::SELECT_INSERT),
    // created_at 由 DB default 填充；immutable——任何列都无 UPDATE（契约 §3.3）。
    col!(
        "created_at",
        TIMESTAMPTZ,
        "TEXT",
        false,
        ColumnUse::SELECT_ONLY
    ),
];

const REVISION_METADATA_COLUMNS: &[LogicalColumn] = &[
    col!("revision_id", UUID, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!(
        "integrity_status",
        TEXT,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!(
        "content_ownership",
        TEXT,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    // append-only provenance；created_at 由 DB default 填充，任何语句不读不写。
    col!(
        "created_at",
        TIMESTAMPTZ,
        "TEXT",
        false,
        ColumnUse::new(false, false, false)
    ),
];

const OP_LOG_COLUMNS: &[LogicalColumn] = &[
    col!("log_id", UUID, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!(
        "workspace_id",
        UUID,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!("node_id", UUID, "TEXT", true, ColumnUse::SELECT_INSERT),
    col!("op", TEXT, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!("actor", TEXT, "TEXT", true, ColumnUse::SELECT_INSERT),
    col!(
        "idempotency_key",
        TEXT,
        "TEXT",
        true,
        ColumnUse::SELECT_INSERT
    ),
    col!(
        "from_revision_id",
        UUID,
        "TEXT",
        true,
        ColumnUse::SELECT_INSERT
    ),
    col!(
        "to_revision_id",
        UUID,
        "TEXT",
        true,
        ColumnUse::SELECT_INSERT
    ),
    col!("detail", JSONB, "TEXT", false, ColumnUse::SELECT_INSERT),
    // append-only（契约 §3.4）；created_at 在 INSERT 列清单中（VALUES now()）。
    col!(
        "created_at",
        TIMESTAMPTZ,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
];

const WORKSPACES_COLUMNS: &[LogicalColumn] = &[
    // 便利表：v1 无任何 runtime 语句触达（db crate 零查询）。
    col!(
        "id",
        UUID,
        "TEXT",
        false,
        ColumnUse::new(false, false, false)
    ),
    col!(
        "owner_id",
        TEXT,
        "TEXT",
        true,
        ColumnUse::new(false, false, false)
    ),
    col!(
        "name",
        TEXT,
        "TEXT",
        true,
        ColumnUse::new(false, false, false)
    ),
    col!(
        "metadata",
        JSONB,
        "TEXT",
        false,
        ColumnUse::new(false, false, false)
    ),
    col!(
        "created_at",
        TIMESTAMPTZ,
        "TEXT",
        false,
        ColumnUse::new(false, false, false)
    ),
];

const STAGING_SESSIONS_COLUMNS: &[LogicalColumn] = &[
    col!("id", UUID, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!(
        "workspace_id",
        UUID,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!("status", TEXT, "TEXT", false, ColumnUse::ALL),
    col!("actor", TEXT, "TEXT", true, ColumnUse::SELECT_INSERT),
    col!(
        "idempotency_key",
        TEXT,
        "TEXT",
        true,
        ColumnUse::SELECT_INSERT
    ),
    col!(
        "request_fingerprint",
        TEXT,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    // expires_at 只读（WHERE/SELECT）+ 插入；无 UPDATE SET。
    col!(
        "expires_at",
        TIMESTAMPTZ,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!(
        "result",
        JSONB,
        "TEXT",
        true,
        ColumnUse::new(true, false, true)
    ),
    col!(
        "created_at",
        TIMESTAMPTZ,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!(
        "finalized_at",
        TIMESTAMPTZ,
        "TEXT",
        true,
        ColumnUse::new(true, false, true)
    ),
];

const STAGED_OPS_COLUMNS: &[LogicalColumn] = &[
    col!("op_id", UUID, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!("session_id", UUID, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!(
        "ordinal",
        BIGINT,
        "INTEGER",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!("op", TEXT, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!("payload", JSONB, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!("content_key", TEXT, "TEXT", true, ColumnUse::SELECT_INSERT),
    col!(
        "request_fingerprint",
        TEXT,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!(
        "created_at",
        TIMESTAMPTZ,
        "TEXT",
        false,
        ColumnUse::SELECT_ONLY
    ),
];

const UPLOAD_REQUESTS_COLUMNS: &[LogicalColumn] = &[
    col!("id", UUID, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!(
        "workspace_id",
        UUID,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!("path", TEXT, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!("staging_key", TEXT, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!(
        "expected_hash",
        TEXT,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!(
        "expected_size",
        BIGINT,
        "INTEGER",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!("mime_type", TEXT, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!(
        "base_revision_id",
        UUID,
        "TEXT",
        true,
        ColumnUse::SELECT_INSERT
    ),
    col!("status", TEXT, "TEXT", false, ColumnUse::ALL),
    col!("actor", TEXT, "TEXT", true, ColumnUse::SELECT_INSERT),
    col!(
        "idempotency_key",
        TEXT,
        "TEXT",
        true,
        ColumnUse::SELECT_INSERT
    ),
    col!(
        "request_fingerprint",
        TEXT,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    // expires_at 只读 + 插入；created_at 由 DB default 填充（INSERT 清单不含它）。
    col!(
        "expires_at",
        TIMESTAMPTZ,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!(
        "result",
        JSONB,
        "TEXT",
        true,
        ColumnUse::new(true, false, true)
    ),
    col!(
        "created_at",
        TIMESTAMPTZ,
        "TEXT",
        false,
        ColumnUse::SELECT_ONLY
    ),
    col!(
        "finalized_at",
        TIMESTAMPTZ,
        "TEXT",
        true,
        ColumnUse::new(true, false, true)
    ),
];

const OBJECT_LEASES_COLUMNS: &[LogicalColumn] = &[
    col!("id", UUID, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!(
        "workspace_id",
        UUID,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    col!("content_key", TEXT, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!(
        "expires_at",
        TIMESTAMPTZ,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
    // created_at 在 INSERT 列清单中（由 adapter 显式绑定）。
    col!(
        "created_at",
        TIMESTAMPTZ,
        "TEXT",
        false,
        ColumnUse::SELECT_INSERT
    ),
];

const CONTROL_COLUMNS: &[LogicalColumn] = &[
    col!("key", TEXT, "TEXT", false, ColumnUse::SELECT_INSERT),
    col!("value", JSONB, "TEXT", false, ColumnUse::ALL),
    col!("updated_at", TIMESTAMPTZ, "TEXT", false, ColumnUse::ALL),
];

/// 全部逻辑表（顺序即契约文档的表顺序）。
pub const LOGICAL_TABLES: &[LogicalTable] = &[
    LogicalTable {
        name: "workspaces",
        bindability: Bindability::ManagedOnly,
        columns: WORKSPACES_COLUMNS,
    },
    LogicalTable {
        name: "nodes",
        bindability: Bindability::FileGraph,
        columns: NODES_COLUMNS,
    },
    LogicalTable {
        name: "revisions",
        bindability: Bindability::FileGraph,
        columns: REVISIONS_COLUMNS,
    },
    LogicalTable {
        name: "op_log",
        bindability: Bindability::ManagedOnly,
        columns: OP_LOG_COLUMNS,
    },
    LogicalTable {
        name: "staging_sessions",
        bindability: Bindability::ManagedOnly,
        columns: STAGING_SESSIONS_COLUMNS,
    },
    LogicalTable {
        name: "staged_ops",
        bindability: Bindability::ManagedOnly,
        columns: STAGED_OPS_COLUMNS,
    },
    LogicalTable {
        name: "upload_requests",
        bindability: Bindability::ManagedOnly,
        columns: UPLOAD_REQUESTS_COLUMNS,
    },
    LogicalTable {
        name: "object_leases",
        bindability: Bindability::ManagedOnly,
        columns: OBJECT_LEASES_COLUMNS,
    },
    LogicalTable {
        name: "revision_metadata",
        bindability: Bindability::FileGraph,
        columns: REVISION_METADATA_COLUMNS,
    },
    LogicalTable {
        name: "control",
        bindability: Bindability::ManagedOnly,
        columns: CONTROL_COLUMNS,
    },
];

/// 单元内 FK 登记（闭包断言的数据源；语义见契约文档）。
#[derive(Debug)]
pub struct LogicalFk {
    /// 引用方表名。
    pub table: &'static str,
    /// 引用方列名。
    pub column: &'static str,
    /// 被引用方表名。
    pub ref_table: &'static str,
    /// 被引用方列名。
    pub ref_column: &'static str,
}

/// 契约中的跨表 FK（`upload_requests.base_revision_id` 在契约中不是 FK，不列入）。
pub const LOGICAL_FKS: &[LogicalFk] = &[
    LogicalFk {
        table: "nodes",
        column: "parent_id",
        ref_table: "nodes",
        ref_column: "id",
    },
    LogicalFk {
        table: "nodes",
        column: "current_revision_id",
        ref_table: "revisions",
        ref_column: "id",
    },
    LogicalFk {
        table: "revisions",
        column: "node_id",
        ref_table: "nodes",
        ref_column: "id",
    },
    LogicalFk {
        table: "revision_metadata",
        column: "revision_id",
        ref_table: "revisions",
        ref_column: "id",
    },
    LogicalFk {
        table: "staged_ops",
        column: "session_id",
        ref_table: "staging_sessions",
        ref_column: "id",
    },
];

/// 按 canonical 表名取逻辑表。
#[must_use]
pub fn table(name: &str) -> Option<&'static LogicalTable> {
    LOGICAL_TABLES.iter().find(|t| t.name == name)
}

/// 单表的 privilege manifest：`(column, privilege)` 对，由 `ColumnUse` 机械聚合。
#[must_use]
pub fn grant_manifest(table: &LogicalTable) -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    for context in [UseContext::Select, UseContext::Insert, UseContext::Update] {
        for column in table.columns_used(context) {
            out.push((
                column.name,
                match context {
                    UseContext::Select => "SELECT",
                    UseContext::Insert => "INSERT",
                    UseContext::Update => "UPDATE",
                },
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_graph_closure_has_no_cross_unit_fk() {
        // ADR-0011 §Decision 1：FK 不得恰好一端落在 file_graph 内——
        // 否则「整体 bound 或整体 managed」无法自洽（0017 F1）。
        for fk in LOGICAL_FKS {
            let from = FILE_GRAPH_TABLES.contains(&fk.table);
            let to = FILE_GRAPH_TABLES.contains(&fk.ref_table);
            assert_eq!(
                from, to,
                "FK {}.{} -> {}.{} 跨越 file_graph 边界",
                fk.table, fk.column, fk.ref_table, fk.ref_column
            );
        }
    }

    #[test]
    fn file_graph_tables_match_descriptor_bindability() {
        for name in FILE_GRAPH_TABLES {
            let t = table(name);
            assert!(t.is_some(), "descriptor 缺 file_graph 表 {name}");
            assert!(
                matches!(t.map(|t| t.bindability), Some(Bindability::FileGraph)),
                "{name} 未标记 FileGraph"
            );
        }
        let count = LOGICAL_TABLES
            .iter()
            .filter(|t| matches!(t.bindability, Bindability::FileGraph))
            .count();
        assert_eq!(count, FILE_GRAPH_TABLES.len());
    }

    #[test]
    fn immutable_and_append_only_tables_have_no_update() {
        // 契约：revisions immutable；revision_metadata/op_log append-only——
        // manifest 不得给任何列 UPDATE（ADR-0011 §Decision 4）。
        for name in ["revisions", "revision_metadata", "op_log"] {
            let t = table(name);
            assert!(t.is_some(), "descriptor 缺表 {name}");
            if let Some(t) = t {
                assert!(
                    t.columns_used(UseContext::Update).next().is_none(),
                    "{name} 不应存在可 UPDATE 列"
                );
            }
        }
    }

    #[test]
    fn manifest_groups_by_privilege() {
        let nodes = table("nodes");
        assert!(nodes.is_some());
        if let Some(nodes) = nodes {
            let manifest = grant_manifest(nodes);
            assert!(manifest.contains(&("id", "SELECT")));
            assert!(manifest.contains(&("id", "INSERT")));
            assert!(!manifest.contains(&("id", "UPDATE")));
            assert!(manifest.contains(&("parent_id", "UPDATE")));
            assert!(!manifest.contains(&("workspace_id", "UPDATE")));
        }
    }

    #[test]
    fn every_column_has_types_and_labels() {
        for t in LOGICAL_TABLES {
            assert!(!t.columns.is_empty(), "{} 无列", t.name);
            for c in t.columns {
                assert!(!c.name.is_empty());
                assert!(!c.pg_types.is_empty(), "{}.{} 缺 pg_types", t.name, c.name);
                assert!(
                    !c.sqlite_type.is_empty(),
                    "{}.{} 缺 sqlite_type",
                    t.name,
                    c.name
                );
            }
        }
    }

    #[test]
    fn fk_endpoints_reference_declared_columns() {
        for fk in LOGICAL_FKS {
            let from = table(fk.table).and_then(|t| t.column(fk.column));
            let to = table(fk.ref_table).and_then(|t| t.column(fk.ref_column));
            assert!(from.is_some(), "{}.{} 不在 descriptor", fk.table, fk.column);
            assert!(
                to.is_some(),
                "{}.{} 不在 descriptor",
                fk.ref_table,
                fk.ref_column
            );
        }
    }
}
