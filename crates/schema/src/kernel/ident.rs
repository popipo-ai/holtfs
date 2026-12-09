//! 逻辑契约表与物理标识符解析（0024 §2.3 / D-impl-3）。
//!
//! 复用 `holtfs_core::contract` 与 `ValidatedLayout`，沿用 9000 D-007 纪律：
//! - 未知逻辑列或缺失 bound 映射立即返回结构化 `internal`，绝不静默回退 canonical 名；
//! - 所有表名、列名恒经 `quote_pg_ident` 双引号转义，与 `SET search_path = ''` 配合消除
//!   标识符注入与 search_path 劫持面；
//! - 每次投影/写入访问同步登记进 [`ColumnUsageMap`]，与 descriptor manifest 机械核对。

use std::{collections::BTreeMap, fmt::Write as _};

use holtfs_core::{
    ErrorCode, FsError,
    capabilities::RevisionChain,
    contract::{self, ColumnUse, LogicalTable, UseContext},
    layout::{ValidatedFileGraph, ValidatedLayout, ValidatedTable, quote_pg_ident},
};

/// 编译期机械聚合的列使用清单：`logical_table -> logical_column -> ColumnUse`。
pub type ColumnUsageMap = BTreeMap<&'static str, BTreeMap<&'static str, ColumnUse>>;

/// 单张逻辑表的物理标识符渲染面。
#[derive(Clone, Debug)]
pub struct TableRef {
    qualified: String,
    def: &'static LogicalTable,
    phys: Option<BTreeMap<&'static str, String>>,
}

impl TableRef {
    fn managed(schema_q: &str, def: &'static LogicalTable) -> Self {
        Self {
            qualified: format!("{schema_q}.{}", quote_pg_ident(def.name)),
            def,
            phys: None,
        }
    }

    fn bound<C>(
        def: &'static LogicalTable,
        table: &ValidatedTable<C>,
        entries: Vec<(&'static str, &str)>,
    ) -> Self {
        let phys = entries
            .into_iter()
            .map(|(logical, physical)| (logical, quote_pg_ident(physical)))
            .collect();
        Self {
            qualified: table.qualified_ref(),
            def,
            phys: Some(phys),
        }
    }

    /// 逻辑表定义。
    #[must_use]
    pub fn def(&self) -> &'static LogicalTable {
        self.def
    }

    /// 全限定表引用（已 quote，例如 `"holtfs"."nodes"` 或 `"host"."workspace_files"`）。
    #[must_use]
    pub fn qualified(&self) -> &str {
        &self.qualified
    }

    /// 解析单个逻辑列到已 quote 的物理列名（D-007 fail-fast）。
    pub fn col(&self, logical: &str) -> Result<String, FsError> {
        if self.def.column(logical).is_none() {
            return Err(FsError::new(
                ErrorCode::Internal,
                format!(
                    "logical column `{logical}` is not in contract descriptor for table `{}`",
                    self.def.name
                ),
            ));
        }
        match &self.phys {
            None => Ok(quote_pg_ident(logical)),
            Some(map) => map.get(logical).cloned().ok_or_else(|| {
                FsError::new(
                    ErrorCode::Internal,
                    format!(
                        "bound table `{}` has no physical mapping for logical column `{logical}`",
                        self.def.name
                    ),
                )
            }),
        }
    }

    /// 带表别名的物理列引用（例如 `n."basename"`）。
    pub fn pcol(&self, alias: &str, logical: &str) -> Result<String, FsError> {
        Ok(format!("{alias}.{}", self.col(logical)?))
    }

    /// 全列 canonical 投影并自动登记 SELECT usage（`"phys" AS canonical`）。
    pub fn projection(
        &self,
        usage: &mut ColumnUsageMap,
        alias: Option<&str>,
    ) -> Result<String, FsError> {
        let mut out = String::new();
        let mut logicals = Vec::with_capacity(self.def.columns.len());
        for (idx, col) in self.def.columns.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            let phys = self.col(col.name)?;
            match alias {
                Some(prefix) => {
                    let _ = write!(out, "{prefix}.{phys} AS {}", quote_pg_ident(col.name));
                }
                None => {
                    let _ = write!(out, "{phys} AS {}", quote_pg_ident(col.name));
                }
            }
            logicals.push(col.name);
        }
        self.record(usage, UseContext::Select, &logicals)?;
        Ok(out)
    }

    /// 局部列 canonical 投影并自动登记 SELECT usage。
    pub fn partial_projection(
        &self,
        usage: &mut ColumnUsageMap,
        alias: Option<&str>,
        logicals: &[&'static str],
    ) -> Result<String, FsError> {
        let mut out = String::new();
        for (idx, logical) in logicals.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            let phys = self.col(logical)?;
            match alias {
                Some(prefix) => {
                    let _ = write!(out, "{prefix}.{phys} AS {}", quote_pg_ident(logical));
                }
                None => {
                    let _ = write!(out, "{phys} AS {}", quote_pg_ident(logical));
                }
            }
        }
        self.record(usage, UseContext::Select, logicals)?;
        Ok(out)
    }

    /// INSERT 列清单（已 quote）并登记 INSERT usage。
    pub fn insert_columns(
        &self,
        usage: &mut ColumnUsageMap,
        logicals: &[&'static str],
    ) -> Result<String, FsError> {
        let mut out = String::new();
        for (idx, logical) in logicals.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            out.push_str(&self.col(logical)?);
        }
        self.record(usage, UseContext::Insert, logicals)?;
        Ok(out)
    }

    /// 登记指定语境下的列使用，防止未映射列逃逸 manifest 审计。
    pub fn record(
        &self,
        usage: &mut ColumnUsageMap,
        context: UseContext,
        logicals: &[&'static str],
    ) -> Result<(), FsError> {
        let table_entry = usage.entry(self.def.name).or_default();
        for logical in logicals {
            if self.def.column(logical).is_none() {
                return Err(FsError::new(
                    ErrorCode::Internal,
                    format!(
                        "usage registration references unknown logical column `{}`.{logical}",
                        self.def.name
                    ),
                ));
            }
            let entry = table_entry
                .entry(logical)
                .or_insert_with(|| ColumnUse::new(false, false, false));
            match context {
                UseContext::Select => entry.select = true,
                UseContext::Insert => entry.insert = true,
                UseContext::Update => entry.update = true,
            }
        }
        Ok(())
    }
}

/// 全部逻辑表的解析容器（按 `revision_chain` 分形）。
#[derive(Clone, Debug)]
pub struct TableRefs {
    profile: RevisionChain,
    nodes: TableRef,
    revisions: Option<TableRef>,
    revision_metadata: Option<TableRef>,
    op_log: TableRef,
    staging_sessions: TableRef,
    staged_ops: TableRef,
    upload_requests: TableRef,
    object_leases: TableRef,
    control: TableRef,
    usage: ColumnUsageMap,
}

impl TableRefs {
    /// 从已校验的 `managed_schema` 与 [`ValidatedLayout`] 构造三臂表解析器。
    pub fn compile(managed_schema: &str, layout: &ValidatedLayout) -> Result<Self, FsError> {
        let schema_q = quote_pg_ident(managed_schema);
        let profile = layout.revision_chain();

        let (nodes, revisions, revision_metadata) = match layout.file_graph() {
            None => {
                let nodes = TableRef::managed(&schema_q, require_table("nodes", profile)?);
                let revisions = TableRef::managed(&schema_q, require_table("revisions", profile)?);
                let metadata =
                    TableRef::managed(&schema_q, require_table("revision_metadata", profile)?);
                (nodes, Some(revisions), Some(metadata))
            }
            Some(ValidatedFileGraph::Full(graph)) => {
                let nodes = TableRef::bound(
                    require_table("nodes", profile)?,
                    graph.nodes(),
                    graph.nodes().columns().entries().to_vec(),
                );
                let revisions = TableRef::bound(
                    require_table("revisions", profile)?,
                    graph.revisions(),
                    graph.revisions().columns().entries().to_vec(),
                );
                let metadata = TableRef::bound(
                    require_table("revision_metadata", profile)?,
                    graph.revision_metadata(),
                    graph.revision_metadata().columns().entries().to_vec(),
                );
                (nodes, Some(revisions), Some(metadata))
            }
            Some(ValidatedFileGraph::CurrentOnly(graph)) => {
                let nodes = TableRef::bound(
                    require_table("nodes", profile)?,
                    graph.nodes(),
                    graph.nodes().columns().entries().to_vec(),
                );
                (nodes, None, None)
            }
        };

        Ok(Self {
            profile,
            nodes,
            revisions,
            revision_metadata,
            op_log: TableRef::managed(&schema_q, require_table("op_log", profile)?),
            staging_sessions: TableRef::managed(
                &schema_q,
                require_table("staging_sessions", profile)?,
            ),
            staged_ops: TableRef::managed(&schema_q, require_table("staged_ops", profile)?),
            upload_requests: TableRef::managed(
                &schema_q,
                require_table("upload_requests", profile)?,
            ),
            object_leases: TableRef::managed(&schema_q, require_table("object_leases", profile)?),
            control: TableRef::managed(&schema_q, require_table("control", profile)?),
            usage: ColumnUsageMap::new(),
        })
    }

    /// 本布局的 revision 链档位。
    #[must_use]
    pub fn profile(&self) -> RevisionChain {
        self.profile
    }

    /// `nodes` 表引用。
    #[must_use]
    pub fn nodes(&self) -> &TableRef {
        &self.nodes
    }

    /// `revisions` 表引用（`current_only` 档为 `None`）。
    #[must_use]
    pub fn revisions(&self) -> Option<&TableRef> {
        self.revisions.as_ref()
    }

    /// `revision_metadata` 表引用（`current_only` 档为 `None`）。
    #[must_use]
    pub fn revision_metadata(&self) -> Option<&TableRef> {
        self.revision_metadata.as_ref()
    }

    /// `op_log` 表引用。
    #[must_use]
    pub fn op_log(&self) -> &TableRef {
        &self.op_log
    }

    /// `staging_sessions` 表引用。
    #[must_use]
    pub fn staging_sessions(&self) -> &TableRef {
        &self.staging_sessions
    }

    /// `staged_ops` 表引用。
    #[must_use]
    pub fn staged_ops(&self) -> &TableRef {
        &self.staged_ops
    }

    /// `upload_requests` 表引用。
    #[must_use]
    pub fn upload_requests(&self) -> &TableRef {
        &self.upload_requests
    }

    /// `object_leases` 表引用。
    #[must_use]
    pub fn object_leases(&self) -> &TableRef {
        &self.object_leases
    }

    /// `control` 表引用。
    #[must_use]
    pub fn control(&self) -> &TableRef {
        &self.control
    }

    /// 可变借用列使用量登记表。
    pub fn usage_mut(&mut self) -> &mut ColumnUsageMap {
        &mut self.usage
    }

    /// 取出聚合完成的列使用量表。
    #[must_use]
    pub fn into_usage(self) -> ColumnUsageMap {
        self.usage
    }
}

fn require_table(
    name: &'static str,
    profile: RevisionChain,
) -> Result<&'static LogicalTable, FsError> {
    contract::table_for(name, profile).ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            format!("contract descriptor is missing logical table `{name}`"),
        )
    })
}
