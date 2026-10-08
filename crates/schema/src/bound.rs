//! bound layout 的 open 门禁（`specs/feat/0014-db-layout-design.md` §7.1，ADR-0011 §Decision
//! 2/3/5）。
//!
//! 只读 catalog 探测（红线 4：本 crate 是唯一允许 DDL 的地方，但这里**不执行任何 DDL**）：
//! fingerprint（`holtfs.control`）、catalog（表/列/类型/nullability/relkind/RLS/trigger/rule/
//! 约束 allowlist/extra-column insertability）、privilege（superuser/owner/表级授权/
//! 未映射列权限/manifest 缺口）。任一不过即 `layout_contract_violation`——fail-closed，
//! 不存在 warning 灰色带。
//!
//! 探测（SQL）与判定（纯函数）分离：判定函数直接单测，集成测试覆盖真实 PG 探测路径。

use holtfs_core::{
    ErrorCode, FsError,
    capabilities::RevisionChain,
    contract::{self, LogicalTable, UseContext},
    layout::{
        CurrentOnlyNodeColumns, ValidatedFileGraph, ValidatedLayout, ValidatedTable, quote_pg_ident,
    },
    validate_schema_name,
};
use sqlx::{AnyConnection, Row as _};

use crate::backend_err;

/// `holtfs.control` 中 layout fingerprint 的键（schema/0004 §3）。
pub const LAYOUT_FINGERPRINT_KEY: &str = "layout_fingerprint";

/// bound open 的三门硬校验。`managed_schema` 为 HoltFS managed 命名空间（control 表所在）。
///
/// # Errors
/// `layout_contract_violation`：任一门禁不过，message 精确到 table/column/privilege。
pub async fn check_bound_open_gates(
    conn: &mut AnyConnection,
    layout: &ValidatedLayout,
    managed_schema: &str,
) -> Result<(), FsError> {
    if layout.file_graph().is_none() {
        return Ok(());
    }
    check_fingerprint(conn, managed_schema, layout.fingerprint()).await?;
    let Some(tables) = BoundTables::bind(layout)? else {
        return Ok(());
    };
    tables.check_catalog(conn).await?;
    let role = current_role(conn).await?;
    tables.check_privileges(conn, &role).await
}

/// 连接当前角色名（runtime 自己的最小权限角色）。
/// `current_user` 是 NAME 类型——Any 驱动不解码 NAME，显式转 text。
async fn current_role(conn: &mut AnyConnection) -> Result<String, FsError> {
    sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| backend_err("probe current role", e))
}

/// 按档位展开的 bound 表集（0022 Phase 5 / schema/0005 §1、0019 §7、ADR-0012 §Decision 3）。
///
/// `full` 验三表闭包；`current_only` 只验 `nodes` 绑定（含内容列）——revision 系表在
/// 该档位不存在、不要求。收窄只收窄「验证哪些逻辑表」：单表之上的全部安全规则
///（fingerprint 裁决、relkind/RLS/trigger/rule、约束 allowlist、列形状、列级最小
/// 授权）无档位豁免，fingerprint 的 canonical 序列化按契约版本选择（v1 字节不变、
/// v2 含档位键）由 `DbLayout::validate` 承载，match/mismatch 裁决两档同一套。
enum BoundTables<'a> {
    /// `full` 档：三表闭包。
    Full {
        nodes: BoundTable<'a, holtfs_core::layout::NodeColumns>,
        revisions: BoundTable<'a, holtfs_core::layout::RevisionColumns>,
        metadata: BoundTable<'a, holtfs_core::layout::MetadataColumns>,
    },
    /// `current_only` 档：仅 nodes（9 树列 + 8 内容列）。
    CurrentOnly {
        nodes: BoundTable<'a, CurrentOnlyNodeColumns>,
    },
}

impl<'a> BoundTables<'a> {
    /// 从已校验 layout 展开表集；managed（无绑定）返回 `None`。
    fn bind(layout: &'a ValidatedLayout) -> Result<Option<Self>, FsError> {
        let Some(graph) = layout.file_graph() else {
            return Ok(None);
        };
        Ok(Some(match graph {
            ValidatedFileGraph::Full(full) => Self::Full {
                nodes: BoundTable::try_new("nodes", RevisionChain::Full, full.nodes())?,
                revisions: BoundTable::try_new("revisions", RevisionChain::Full, full.revisions())?,
                metadata: BoundTable::try_new(
                    "revision_metadata",
                    RevisionChain::Full,
                    full.revision_metadata(),
                )?,
            },
            ValidatedFileGraph::CurrentOnly(current) => Self::CurrentOnly {
                nodes: BoundTable::try_new("nodes", RevisionChain::CurrentOnly, current.nodes())?,
            },
        }))
    }

    /// catalog 门全集（relkind/RLS/trigger/rule/约束 allowlist/列形状 + current_only
    /// 的条件内容约束定义）。
    async fn check_catalog(&self, conn: &mut AnyConnection) -> Result<(), FsError> {
        match self {
            Self::Full {
                nodes,
                revisions,
                metadata,
            } => {
                check_table_catalog(conn, nodes).await?;
                check_table_catalog(conn, revisions).await?;
                check_table_catalog(conn, metadata).await
            }
            Self::CurrentOnly { nodes } => {
                check_table_catalog(conn, nodes).await?;
                check_current_only_constraints(conn, nodes).await
            }
        }
    }

    /// privilege 门全集（superuser/owner/表级授权/未映射列权限/档位 manifest 缺口）。
    /// 所有探测针对 `role`（has_table/has_column_privilege 的 role 实参），不混用
    /// 连接自身的 current_user（0021 §2.4 角色参数化）。
    async fn check_privileges(&self, conn: &mut AnyConnection, role: &str) -> Result<(), FsError> {
        match self {
            Self::Full {
                nodes,
                revisions,
                metadata,
            } => {
                check_table_privileges(conn, nodes, role).await?;
                check_table_privileges(conn, revisions, role).await?;
                check_table_privileges(conn, metadata, role).await
            }
            Self::CurrentOnly { nodes } => check_table_privileges(conn, nodes, role).await,
        }
    }
}

/// 单张 bound 表的校验输入（descriptor 逻辑定义 + 宿主物理绑定 + 所属档位）。
struct BoundTable<'a, C> {
    logical: &'static LogicalTable,
    physical: &'a ValidatedTable<C>,
    mapped: Vec<(&'static str, &'a str)>,
    profile: RevisionChain,
}

impl<'a, C> BoundTable<'a, C> {
    fn try_new(
        logical_name: &'static str,
        profile: RevisionChain,
        physical: &'a ValidatedTable<C>,
    ) -> Result<Self, FsError>
    where
        C: BoundEntries,
    {
        // descriptor 静态常量必含该表（一致性测试钉死）；缺失即编译期违约，报 internal 而非 panic。
        let logical = contract::table_for(logical_name, profile).ok_or_else(|| {
            FsError::new(
                ErrorCode::Internal,
                format!("contract descriptor is missing logical table {logical_name}"),
            )
        })?;
        Ok(Self {
            logical,
            physical,
            mapped: physical.columns().bound_entries(),
            profile,
        })
    }
}

/// 绑定列结构的通用视图（避免泛型参数进入判定函数）。
trait BoundEntries {
    fn bound_entries(&self) -> Vec<(&'static str, &str)>;
}
impl BoundEntries for holtfs_core::layout::NodeColumns {
    fn bound_entries(&self) -> Vec<(&'static str, &str)> {
        self.entries().to_vec()
    }
}
impl BoundEntries for holtfs_core::layout::CurrentOnlyNodeColumns {
    fn bound_entries(&self) -> Vec<(&'static str, &str)> {
        self.entries().to_vec()
    }
}
impl BoundEntries for holtfs_core::layout::RevisionColumns {
    fn bound_entries(&self) -> Vec<(&'static str, &str)> {
        self.entries().to_vec()
    }
}
impl BoundEntries for holtfs_core::layout::MetadataColumns {
    fn bound_entries(&self) -> Vec<(&'static str, &str)> {
        self.entries().to_vec()
    }
}

fn violation(message: impl Into<String>) -> FsError {
    FsError::new(ErrorCode::LayoutContractViolation, message.into())
}

/// privilege 类失败的教学 hint（D-impl-6：role owner 也会触发表级拒绝，必须教会 GRANT 形态）。
fn privilege_violation(message: impl Into<String>) -> FsError {
    violation(message).with_hint(
        "bound tables require per-column grants and nothing more: GRANT SELECT (cols…), INSERT \
         (cols…), UPDATE (cols…) ON <table> TO <role>. Table-level privileges, ownership and \
         superuser are rejected by design (ADR-0011); see docs/sdk.md",
    )
}

// ---------- fingerprint 门 ----------

/// fingerprint 门（doctor 复用为 `layout_fingerprint` 检查）。
///
/// # Errors
/// `layout_contract_violation`：控制行缺失或 fingerprint 不一致。
pub async fn check_fingerprint(
    conn: &mut AnyConnection,
    managed_schema: &str,
    expected: &str,
) -> Result<(), FsError> {
    // schema 名进 SQL 无法参数化绑定，公开入口自校验（与 `crate::ensure_schema`、
    // `PostgresAdapter::connect` 同做法）——纵深防御不因「调用方已校验」而省略。
    validate_schema_name(managed_schema)?;
    let query = format!("SELECT value->>'sha256' AS fp FROM {managed_schema}.control WHERE key=$1");
    let row = sqlx::query(query.as_str())
        .bind(LAYOUT_FINGERPRINT_KEY)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| backend_err("read layout fingerprint", e))?;
    let Some(row) = row else {
        return Err(
            violation("layout fingerprint is not claimed for this database").with_hint(
                "run `holtfs migrate up` with the intended bound layout config to claim it",
            ),
        );
    };
    let actual: Option<String> = row
        .try_get("fp")
        .map_err(|e| backend_err("decode layout fingerprint", e))?;
    let Some(actual) = actual else {
        return Err(violation("layout fingerprint control row is malformed"));
    };
    if actual != expected {
        let shorten = |fp: &str| fp.chars().take(12).collect::<String>();
        return Err(violation(format!(
            "layout fingerprint mismatch: open config {}… vs claimed {}…",
            shorten(expected),
            shorten(&actual)
        ))
        .with_hint(
            "another layout claimed this database; if the layout change is intended, re-claim \
             with `holtfs migrate up`, otherwise restore the previous layout config",
        ));
    }
    Ok(())
}

// ---------- catalog 门 ----------

/// information_schema 的一行物理列（探测层与判定层的边界）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct PhysicalColumn {
    name: String,
    data_type: String,
    nullable: bool,
    has_default: bool,
    generated: bool,
}

/// pg_class 的表级事实。
#[derive(Clone, Debug, PartialEq, Eq)]
struct TableFacts {
    relkind: String,
    rls_enabled: bool,
    rls_forced: bool,
    trigger_count: i64,
    rule_count: i64,
    constraint_types: Vec<String>,
}

/// catalog 门全集（doctor 复用为 `layout_catalog` 检查）。
///
/// # Errors
/// `layout_contract_violation`：relkind/RLS/trigger/rule/约束/列形状任一不符；
/// current_only 档位还要求 §2 的条件内容约束定义齐全。
pub async fn bound_catalog_status(
    conn: &mut AnyConnection,
    layout: &ValidatedLayout,
) -> Result<(), FsError> {
    let Some(tables) = BoundTables::bind(layout)? else {
        return Ok(());
    };
    tables.check_catalog(conn).await
}

/// privilege 门全集（doctor 复用为 `layout_privileges` 检查）。
///
/// # Errors
/// `layout_contract_violation`：superuser/owner/表级授权/未映射列权限/manifest 缺口。
pub async fn bound_privileges_status(
    conn: &mut AnyConnection,
    layout: &ValidatedLayout,
) -> Result<(), FsError> {
    let role = current_role(conn).await?;
    bound_privileges_status_for_role(conn, layout, &role).await
}

/// 角色参数化的 privilege 门（0021 §2.4，`adopt verify` 用）：superuser/表级授权/
/// 未映射列权限/manifest 缺口的全部探测针对显式 `role`，operator 的连接权限不影响结论。
///
/// # Errors
/// `invalid_input`：role 不是合法标识符或不存在；`layout_contract_violation`：门禁不过。
pub async fn bound_privileges_status_for_role(
    conn: &mut AnyConnection,
    layout: &ValidatedLayout,
    role: &str,
) -> Result<(), FsError> {
    validate_role(role)?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_roles WHERE rolname=$1)")
        .bind(role)
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| backend_err("probe runtime role", e))?;
    if !exists {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("runtime role {role} does not exist in the target database"),
        )
        .with_constraint("runtime_role"));
    }
    let Some(tables) = BoundTables::bind(layout)? else {
        return Ok(());
    };
    tables.check_privileges(conn, role).await
}

/// runtime role 标识符校验（绑定前；constraint 指到 CLI 的 `--runtime-role`）。
fn validate_role(role: &str) -> Result<(), FsError> {
    validate_schema_name(role)
        .map_err(|error| FsError::new(error.code, error.message).with_constraint("runtime_role"))
}

async fn check_table_privileges<C>(
    conn: &mut AnyConnection,
    bound: &BoundTable<'_, C>,
    role: &str,
) -> Result<(), FsError> {
    let columns = probe_bound_columns(conn, bound).await?;
    check_privileges(conn, bound, &columns, role).await
}

async fn check_table_catalog<C>(
    conn: &mut AnyConnection,
    bound: &BoundTable<'_, C>,
) -> Result<(), FsError> {
    let qualified = bound.physical.qualified_ref();
    let facts_sql = "SELECT c.relkind::text AS relkind, c.relrowsecurity, c.relforcerowsecurity,
        (SELECT count(*) FROM pg_trigger t WHERE t.tgrelid = $1::regclass AND NOT t.tgisinternal) \
                     AS triggers,
        (SELECT count(*) FROM pg_rewrite r WHERE r.ev_class = $1::regclass AND r.rulename <> \
                     '_RETURN') AS rules
     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
     WHERE n.nspname = $2 AND c.relname = $3";
    let row = sqlx::query(facts_sql)
        .bind(qualified.clone())
        .bind(bound.physical.schema().to_string())
        .bind(bound.physical.table().to_string())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| backend_err("probe bound table facts", e))?;
    let Some(row) = row else {
        return Err(violation(format!(
            "bound table {qualified} does not exist (logical `{}`)",
            bound.logical.name
        )));
    };
    let facts = TableFacts {
        relkind: row
            .try_get("relkind")
            .map_err(|e| backend_err("decode relkind", e))?,
        rls_enabled: row
            .try_get("relrowsecurity")
            .map_err(|e| backend_err("decode rls", e))?,
        rls_forced: row
            .try_get("relforcerowsecurity")
            .map_err(|e| backend_err("decode forced rls", e))?,
        trigger_count: row
            .try_get("triggers")
            .map_err(|e| backend_err("count triggers", e))?,
        rule_count: row
            .try_get("rules")
            .map_err(|e| backend_err("count rules", e))?,
        constraint_types: {
            let rows = sqlx::query(
                "SELECT DISTINCT contype::text AS contype FROM pg_constraint WHERE conrelid = \
                 $1::regclass",
            )
            .bind(qualified.clone())
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| backend_err("probe bound constraints", e))?;
            let mut types = Vec::with_capacity(rows.len());
            for row in &rows {
                types.push(
                    row.try_get("contype")
                        .map_err(|e| backend_err("decode contype", e))?,
                );
            }
            types
        },
    };
    let columns = probe_bound_columns(conn, bound).await?;
    evaluate_table_facts(bound, &facts)?;
    evaluate_columns(bound, &columns)
}

/// catalog 列探测（pg_catalog 不受角色权限过滤——最小授权角色在 information_schema
/// 中「看不见」未授权列，catalog 门必须看到全部物理列）。
async fn probe_bound_columns<C>(
    conn: &mut AnyConnection,
    bound: &BoundTable<'_, C>,
) -> Result<Vec<PhysicalColumn>, FsError> {
    let rows = sqlx::query(
        "SELECT a.attname::text AS name,
                format_type(a.atttypid, a.atttypmod)::text AS data_type,
                NOT a.attnotnull AS nullable,
                (d.adbin IS NOT NULL) AS has_default,
                (a.attgenerated <> '') AS generated
         FROM pg_attribute a
         JOIN pg_class c ON c.oid = a.attrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
         WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped",
    )
    .bind(bound.physical.schema().to_string())
    .bind(bound.physical.table().to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| backend_err("probe bound columns", e))?;
    let mut columns = Vec::with_capacity(rows.len());
    for row in &rows {
        columns.push(PhysicalColumn {
            name: row
                .try_get("name")
                .map_err(|e| backend_err("decode column name", e))?,
            data_type: row
                .try_get("data_type")
                .map_err(|e| backend_err("decode column type", e))?,
            nullable: row
                .try_get("nullable")
                .map_err(|e| backend_err("decode nullable", e))?,
            has_default: row
                .try_get("has_default")
                .map_err(|e| backend_err("decode has_default", e))?,
            generated: row
                .try_get("generated")
                .map_err(|e| backend_err("decode generated", e))?,
        });
    }
    Ok(columns)
}

fn evaluate_table_facts<C>(bound: &BoundTable<'_, C>, facts: &TableFacts) -> Result<(), FsError> {
    let qualified = bound.physical.qualified_ref();
    if facts.relkind != "r" {
        return Err(violation(format!(
            "bound table {qualified} is not an ordinary table (relkind={})",
            facts.relkind
        )));
    }
    if facts.rls_enabled || facts.rls_forced {
        return Err(violation(format!(
            "bound table {qualified} has row-level security enabled; RLS silently breaks \
             sibling-uniqueness and count semantics (ADR-0011)"
        )));
    }
    if facts.trigger_count > 0 {
        return Err(violation(format!(
            "bound table {qualified} has {} user-defined trigger(s); bound v1 rejects any \
             non-internal trigger or rule (ADR-0011)",
            facts.trigger_count
        )));
    }
    if facts.rule_count > 0 {
        return Err(violation(format!(
            "bound table {qualified} has {} rewrite rule(s); bound v1 rejects any non-internal \
             trigger or rule (ADR-0011)",
            facts.rule_count
        )));
    }
    for contype in &facts.constraint_types {
        if !matches!(contype.as_str(), "p" | "u" | "f" | "c") {
            return Err(violation(format!(
                "bound table {qualified} carries constraint type '{contype}' outside the \
                 allowlist (primary key/unique/foreign key/check); e.g. EXCLUDE fails closed \
                 (ADR-0011)"
            )));
        }
    }
    Ok(())
}

fn evaluate_columns<C>(
    bound: &BoundTable<'_, C>,
    physical_columns: &[PhysicalColumn],
) -> Result<(), FsError> {
    let qualified = bound.physical.qualified_ref();
    let find = |name: &str| physical_columns.iter().find(|c| c.name == name);

    // 映射列：存在、类型兼容、nullability 与契约一致。
    for (logical, physical_name) in &bound.mapped {
        let Some(logical_column) = bound.logical.column(logical) else {
            // 逻辑标签是 descriptor 常量，binding 与 descriptor 由一致性测试钉死；
            // 真走到这里是编译期违约，报 internal 而非 panic（AGENTS.md 禁 unreachable!）。
            return Err(FsError::new(
                ErrorCode::Internal,
                format!("layout binding maps unknown logical column `{logical}`"),
            ));
        };
        let Some(physical) = find(physical_name) else {
            return Err(violation(format!(
                "bound table {qualified} is missing mapped column {physical_name} (logical \
                 `{logical}`)"
            )));
        };
        if !logical_column
            .pg_types
            .contains(&physical.data_type.as_str())
        {
            return Err(violation(format!(
                "bound table {qualified}.{physical_name} has type {} outside the compatible \
                 family {:?} (logical `{logical}`)",
                physical.data_type, logical_column.pg_types
            )));
        }
        if physical.nullable != logical_column.nullable {
            return Err(violation(format!(
                "bound table {qualified}.{physical_name} nullability mismatch: physical \
                 nullable={} vs contract nullable={} (logical `{logical}`)",
                physical.nullable, logical_column.nullable
            )));
        }
        // 映射的 NOT NULL 无 default 列必须可由 HoltFS 填充（在 INSERT 集内）。
        if !physical.nullable && !physical.has_default && !physical.generated {
            let in_insert_set = bound
                .logical
                .columns_used(UseContext::Insert)
                .any(|c| c.name == *logical);
            if !in_insert_set {
                return Err(violation(format!(
                    "bound table {qualified}.{physical_name} is NOT NULL without \
                     default/generated, but logical `{logical}` is never inserted by HoltFS \
                     statements"
                )));
            }
        }
    }

    // 未映射列（extra columns）：必须 nullable 或有 default/generated（F6）。
    let mapped_names: std::collections::BTreeSet<&str> =
        bound.mapped.iter().map(|(_, p)| *p).collect();
    for extra in physical_columns {
        if mapped_names.contains(extra.name.as_str()) {
            continue;
        }
        if !extra.nullable && !extra.has_default && !extra.generated {
            return Err(violation(format!(
                "bound table {qualified} has unmapped column {} that is NOT NULL without \
                 default/generated; HoltFS INSERT would fail at runtime — make it nullable or \
                 give it a default (ADR-0011)",
                extra.name
            )));
        }
    }
    Ok(())
}

// ---------- current_only 条件内容约束（schema/0005 §2，0019 §7「均必需」） ----------

/// current_only 的 `nodes` 绑定除列形状外还必须携带的条件约束：目录 8 内容列全 NULL、
/// file 必填事实/XOR/值域枚举、`current_revision_id IS NULL`；parent 自引用 FK、
/// sibling 唯一索引、name/kind CHECK 不降级。revision 系 FK/CHECK 在本档位不存在、
/// 不要求（schema/0005 §2）。
///
/// 核对按定义 token（`pg_get_constraintdef` / `pg_indexes` / `pg_constraint` 的规范化
/// 渲染），不按约束名——宿主保留命名自由。token 由 layout 映射的物理列名构造（与
/// doctor 的 full 约束核对同源手法）；任一缺失即 fail-closed。
async fn check_current_only_constraints(
    conn: &mut AnyConnection,
    bound: &BoundTable<'_, CurrentOnlyNodeColumns>,
) -> Result<(), FsError> {
    let qualified = bound.physical.qualified_ref();
    let columns = bound.physical.columns();

    // parent 自引用 FK（列对核对，不按约束名）。
    if !fk_exists(
        conn,
        &qualified,
        &columns.parent_id,
        &qualified,
        &columns.id,
    )
    .await?
    {
        return Err(violation(format!(
            "bound table {qualified} is missing the parent self-referencing foreign key {} -> \
             {qualified}({})",
            columns.parent_id, columns.id
        )));
    }

    // sibling 唯一索引（列集 + NULLS NOT DISTINCT + 软删除谓词，不按索引名）。
    if !sibling_unique_index_present(conn, bound).await? {
        return Err(violation(format!(
            "bound table {qualified} is missing the sibling-uniqueness index on ({}, {}, {}) with \
             NULLS NOT DISTINCT and the soft-delete predicate",
            columns.workspace_id, columns.parent_id, columns.name
        )));
    }

    // 条件内容 CHECK + name/kind CHECK + 空 current 指针（定义 token 核对）。
    let missing =
        missing_check_tokens(conn, &qualified, &current_only_check_tokens(columns)).await?;
    if !missing.is_empty() {
        return Err(violation(format!(
            "bound table {qualified} is missing required current_only constraint definition \
             token(s): {} (schema/0005 §2: directories carry all-NULL content columns, files \
             carry the required facts with the text/key XOR and value domains, and \
             current_revision_id stays NULL)",
            missing.join(", ")
        )));
    }
    Ok(())
}

/// current_only 条件约束的定义 token（物理列名由 layout 映射给出）。
///
/// PG 的 `pg_get_constraintdef` 规范化渲染保真这些片段：`NOT LIKE` → `!~~`、
/// `IN (...)` → `= ANY (ARRAY[...])`、`IS [NOT] NULL` 原样；枚举字面量以
/// `'value'::text` 形态出现（token 只取 `'value'` 前缀部分）。
///
/// open 门禁与 doctor 的「约束按定义核对」共用本函数（0019 §7：同一条件形状，
/// 不按约束名）。
#[must_use]
pub fn current_only_check_tokens(columns: &CurrentOnlyNodeColumns) -> Vec<String> {
    let mut tokens = vec![
        // name/kind CHECK 不降级（契约 v1/v3 语义）。
        format!("length({})", columns.name),
        "!~~".to_string(),
        "x01-".to_string(),
        format!("{} = ANY", columns.kind),
        "'file'".to_string(),
        "'directory'".to_string(),
        // current 指针恒 NULL（D19-4）。
        format!("{} IS NULL", columns.current_revision_id),
    ];
    // 目录分支：8 内容列全 NULL。
    for column in [
        &columns.content_text,
        &columns.content_key,
        &columns.content_hash,
        &columns.size_bytes,
        &columns.mime_type,
        &columns.actor,
        &columns.integrity_status,
        &columns.content_ownership,
    ] {
        tokens.push(format!("{column} IS NULL"));
    }
    // file 分支：必填事实 IS NOT NULL；text/key 的 IS NOT NULL 同时是 XOR（`<>`）
    // 表达式的两臂。
    for column in [
        &columns.content_text,
        &columns.content_key,
        &columns.content_hash,
        &columns.size_bytes,
        &columns.mime_type,
        &columns.integrity_status,
        &columns.content_ownership,
    ] {
        tokens.push(format!("{column} IS NOT NULL"));
    }
    // 值域与 provenance 枚举（规范化渲染为 `= ANY (ARRAY[...])`）。
    tokens.push(format!("{} >= 0", columns.size_bytes));
    tokens.push(format!("{} = ANY", columns.integrity_status));
    tokens.push(format!("{} = ANY", columns.content_ownership));
    for literal in ["'declared'", "'verified'", "'managed'", "'borrowed'"] {
        tokens.push(literal.to_string());
    }
    tokens
}

/// parent 自引用 FK 的列对探测（attnum → attname 解析；不按约束名）。
async fn fk_exists(
    conn: &mut AnyConnection,
    from_table: &str,
    from_col: &str,
    to_table: &str,
    to_col: &str,
) -> Result<bool, FsError> {
    sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM pg_constraint con
             JOIN pg_attribute fa ON fa.attrelid = con.conrelid AND fa.attnum = ANY(con.conkey)
             JOIN pg_attribute ta ON ta.attrelid = con.confrelid AND ta.attnum = ANY(con.confkey)
             WHERE con.conrelid = $1::regclass AND con.contype = 'f'
               AND fa.attname = $2 AND con.confrelid = $3::regclass AND ta.attname = $4
         )",
    )
    .bind(from_table)
    .bind(from_col)
    .bind(to_table)
    .bind(to_col)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| backend_err("probe bound foreign key", e))
}

/// sibling 唯一索引探测（列集 + `NULLS NOT DISTINCT` + 软删除谓词；不按索引名）。
async fn sibling_unique_index_present(
    conn: &mut AnyConnection,
    bound: &BoundTable<'_, CurrentOnlyNodeColumns>,
) -> Result<bool, FsError> {
    let columns = bound.physical.columns();
    let rows = sqlx::query(
        "SELECT indexdef::text AS def FROM pg_indexes WHERE schemaname = $1 AND tablename = $2",
    )
    .bind(bound.physical.schema().to_string())
    .bind(bound.physical.table().to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| backend_err("probe bound indexes", e))?;
    Ok(rows.iter().any(|row| {
        let def: String = row.try_get("def").unwrap_or_default();
        def.contains("UNIQUE INDEX")
            && def.contains(&columns.workspace_id)
            && def.contains(&columns.parent_id)
            && def.contains(&columns.name)
            && def.contains("NULLS NOT DISTINCT")
            && def.contains(&columns.deleted_at)
    }))
}

/// CHECK 定义 token 探测：`pg_get_constraintdef` 的规范化渲染中逐一查找，返回缺失
/// token（空 = 全齐）。比对前去掉定义中的双引号，与 PG 对需 quote 标识符的渲染
/// 同形（同 doctor 的 full 约束核对）。
async fn missing_check_tokens(
    conn: &mut AnyConnection,
    qualified: &str,
    tokens: &[String],
) -> Result<Vec<String>, FsError> {
    let rows = sqlx::query(
        "SELECT pg_get_constraintdef(oid)::text AS def FROM pg_constraint
         WHERE conrelid = $1::regclass AND contype = 'c'",
    )
    .bind(qualified)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| backend_err("probe bound check constraints", e))?;
    let defs: Vec<String> = rows
        .iter()
        .filter_map(|row| row.try_get::<String, _>("def").ok())
        .map(|def| def.replace('"', ""))
        .collect();
    Ok(tokens
        .iter()
        .filter(|token| !defs.iter().any(|def| def.contains(token.as_str())))
        .cloned()
        .collect())
}

// ---------- privilege 门 ----------

async fn check_privileges<C>(
    conn: &mut AnyConnection,
    bound: &BoundTable<'_, C>,
    physical_columns: &[PhysicalColumn],
    role: &str,
) -> Result<(), FsError> {
    let qualified = bound.physical.qualified_ref();

    let rolsuper: Option<bool> =
        sqlx::query_scalar("SELECT rolsuper FROM pg_roles WHERE rolname = $1")
            .bind(role)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| backend_err("probe role", e))?;
    let Some(rolsuper) = rolsuper else {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("runtime role {role} does not exist in the target database"),
        )
        .with_constraint("runtime_role"));
    };
    if rolsuper {
        return Err(privilege_violation(format!(
            "role {role} is a superuser; bound tables require a least-privilege role (ADR-0011)"
        )));
    }

    // 表级权限（owner/直接授权/角色继承/PUBLIC 全部经 has_table_privilege 有效评估；
    // role 绑定为函数首参——不拼接、不混用 current_user）。
    for privilege in ["SELECT", "INSERT", "UPDATE", "DELETE"] {
        let has: bool = sqlx::query_scalar("SELECT has_table_privilege($1, $2::regclass, $3)")
            .bind(role)
            .bind(qualified.clone())
            .bind(privilege)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| backend_err("probe table privilege", e))?;
        if has {
            return Err(privilege_violation(format!(
                "role {role} holds table-level {privilege} on {qualified} (via ownership, direct \
                 grant, role inheritance or PUBLIC)"
            )));
        }
    }

    // 映射列：必须满足本档位的 manifest（descriptor 按档位生成；D-impl-9）。
    for (logical, physical_name) in &bound.mapped {
        for (_, privilege) in contract::grant_manifest(bound.logical, bound.profile)
            .into_iter()
            .filter(|(c, _)| *c == *logical)
        {
            let has: bool =
                has_column_privilege(conn, &qualified, physical_name, privilege, role).await?;
            if !has {
                return Err(privilege_violation(format!(
                    "role {role} lacks {privilege} on {qualified}.{physical_name} (logical \
                     `{logical}`, required by the privilege manifest)"
                )));
            }
        }
    }

    // 未映射列：四类权限必须全零。
    let mapped_names: std::collections::BTreeSet<&str> =
        bound.mapped.iter().map(|(_, p)| *p).collect();
    for extra in physical_columns {
        if mapped_names.contains(extra.name.as_str()) {
            continue;
        }
        for privilege in ["SELECT", "INSERT", "UPDATE", "REFERENCES"] {
            if has_column_privilege(conn, &qualified, &extra.name, privilege, role).await? {
                return Err(privilege_violation(format!(
                    "role {role} holds {privilege} on unmapped column {qualified}.{} (business \
                     columns must be unreachable, ADR-0011)",
                    extra.name
                )));
            }
        }
    }
    Ok(())
}

async fn has_column_privilege(
    conn: &mut AnyConnection,
    qualified: &str,
    column: &str,
    privilege: &str,
    role: &str,
) -> Result<bool, FsError> {
    sqlx::query_scalar("SELECT has_column_privilege($1, $2::regclass, $3, $4)")
        .bind(role)
        .bind(qualified)
        .bind(column)
        .bind(privilege)
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| backend_err("probe column privilege", e))
}

// ---------- manifest GRANT 渲染（verify 附赠产物；0021 §2.4、0014 §9） ----------

/// 按提议 layout 机械渲染 bound manifest GRANT 草案（`adopt verify` 的输出之一）。
///
/// 与 `crate::fixture::BoundFixture::grant_sql` 同源：descriptor manifest 按档位聚合，
/// 逻辑→物理列映射，schema/table/column/role 全部 quote。文本只由已验证标识符与
/// 契约权限枚举生成，不夹带 catalog 原文。managed（无绑定）返回空清单。
///
/// # Errors
/// `invalid_input`：role 不是合法标识符（constraint `runtime_role`）；
/// `internal`：descriptor 绑定违约。
pub fn grant_statements(layout: &ValidatedLayout, role: &str) -> Result<Vec<String>, FsError> {
    validate_role(role)?;
    let Some(tables) = BoundTables::bind(layout)? else {
        return Ok(Vec::new());
    };
    let mut statements = Vec::new();
    match &tables {
        BoundTables::Full {
            nodes,
            revisions,
            metadata,
        } => {
            render_table_grants(nodes, role, &mut statements);
            render_table_grants(revisions, role, &mut statements);
            render_table_grants(metadata, role, &mut statements);
        }
        BoundTables::CurrentOnly { nodes } => render_table_grants(nodes, role, &mut statements),
    }
    Ok(statements)
}

/// 单表的 manifest GRANT（SELECT/INSERT/UPDATE 语境序，列序取 descriptor 序——
/// 与 fixture 渲染逐字节同形）。
fn render_table_grants<C>(bound: &BoundTable<'_, C>, role: &str, out: &mut Vec<String>) {
    let manifest = contract::grant_manifest(bound.logical, bound.profile);
    let physical = |logical: &str| {
        bound
            .mapped
            .iter()
            .find(|(mapped, _)| *mapped == logical)
            .map(|(_, physical)| *physical)
    };
    for privilege in ["SELECT", "INSERT", "UPDATE"] {
        let columns: Vec<String> = manifest
            .iter()
            .filter(|(_, granted)| *granted == privilege)
            .filter_map(|(logical, _)| physical(logical))
            .map(quote_pg_ident)
            .collect();
        if columns.is_empty() {
            continue;
        }
        out.push(format!(
            "GRANT {privilege} ({}) ON {} TO {}",
            columns.join(", "),
            bound.physical.qualified_ref(),
            quote_pg_ident(role)
        ));
    }
}

// ---------- fingerprint claim（schema/0004 §3：claim 归 migrate，open/doctor 只读） ----------

/// claim/轮换 layout fingerprint（仅 bound layout 调用；managed 返回 `Ok(false)`）。
/// 幂等 upsert：重复 claim 同一 fingerprint 是 no-op；不同 fingerprint 即轮换（显式动作）。
///
/// # Errors
/// `backend`：控制行写入失败。
pub async fn claim_layout_fingerprint(
    conn: &mut AnyConnection,
    dialect: holtfs_core::Dialect,
    managed_schema: &str,
    layout: &ValidatedLayout,
) -> Result<bool, FsError> {
    if !layout.is_bound() {
        return Ok(false);
    }
    validate_schema_name(managed_schema)?;
    let value = serde_json::json!({
        "sha256": layout.fingerprint(),
        "layout_contract_version": layout.contract_version(),
    });
    match dialect {
        holtfs_core::Dialect::Postgres => {
            let sql = format!(
                "INSERT INTO {managed_schema}.control (key, value, updated_at)
                 VALUES ($1, $2::jsonb, now())
                 ON CONFLICT (key) DO UPDATE SET value = $2::jsonb, updated_at = now()"
            );
            sqlx::query(&sql)
                .bind(LAYOUT_FINGERPRINT_KEY)
                .bind(value.to_string())
                .execute(&mut *conn)
                .await
                .map_err(|e| backend_err("claim layout fingerprint", e))?;
        }
        holtfs_core::Dialect::Sqlite => {
            // bound 仅 PostgreSQL（layout 校验已拒）；SQLite 路径防御性保留为 no-op。
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use holtfs_core::layout::{DbLayout, NodeColumns, ValidatedLayout};

    use super::*;

    fn validated() -> ValidatedLayout {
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
        layout
            .validate(holtfs_core::Dialect::Postgres)
            .expect("bound layout validates")
    }

    fn bound_nodes() -> BoundTable<'static, NodeColumns> {
        let layout = Box::leak(Box::new(validated()));
        let nodes = layout
            .file_graph()
            .expect("bound graph")
            .as_full()
            .expect("full closure")
            .nodes();
        BoundTable::try_new("nodes", RevisionChain::Full, nodes).expect("nodes bound table")
    }

    fn physical(name: &str, data_type: &str, nullable: bool) -> PhysicalColumn {
        PhysicalColumn {
            name: name.to_string(),
            data_type: data_type.to_string(),
            nullable,
            has_default: false,
            generated: false,
        }
    }

    fn canonical_timestamp(name: &str) -> PhysicalColumn {
        // canonical DDL：created_at/modified_at NOT NULL DEFAULT now()。
        PhysicalColumn {
            name: name.to_string(),
            data_type: "timestamp with time zone".to_string(),
            nullable: false,
            has_default: true,
            generated: false,
        }
    }

    #[test]
    fn accepts_a_conforming_column_set() {
        let bound = bound_nodes();
        let mut columns = vec![
            physical("id", "uuid", false),
            physical("workspace_id", "uuid", false),
            physical("parent_file_id", "uuid", true),
            physical("basename", "text", false),
            physical("node_kind", "text", false),
            physical("current_revision_id", "uuid", true),
            physical("deleted_at", "timestamp with time zone", true),
            canonical_timestamp("created_at"),
            canonical_timestamp("updated_at"),
        ];
        // extra nullable / defaulted / generated 业务列均可接受
        columns.push(physical("asset_name", "text", true));
        columns.push(PhysicalColumn {
            name: "tenant_slug".to_string(),
            data_type: "text".to_string(),
            nullable: false,
            has_default: true,
            generated: false,
        });
        evaluate_columns(&bound, &columns).expect("conforming set must pass");
    }

    #[test]
    fn rejects_missing_mapped_column() {
        let bound = bound_nodes();
        let mut columns = vec![
            physical("id", "uuid", false),
            physical("workspace_id", "uuid", false),
            physical("parent_file_id", "uuid", true),
            physical("node_kind", "text", false),
            physical("current_revision_id", "uuid", true),
            physical("deleted_at", "timestamp with time zone", true),
            physical("created_at", "timestamp with time zone", false),
            physical("updated_at", "timestamp with time zone", false),
        ];
        let err = evaluate_columns(&bound, &columns).expect_err("missing basename must fail");
        assert!(err.message.contains("basename"));
        columns.clear();
        let err = evaluate_columns(&bound, &columns).expect_err("empty must fail");
        assert!(err.message.contains("missing mapped column"));
    }

    #[test]
    fn rejects_wrong_type_and_nullability() {
        let bound = bound_nodes();
        let mut columns = vec![
            physical("id", "uuid", false),
            physical("workspace_id", "uuid", false),
            physical("parent_file_id", "uuid", true),
            physical("basename", "text", false),
            physical("node_kind", "text", false),
            physical("current_revision_id", "uuid", true),
            physical("deleted_at", "timestamp with time zone", true),
            physical("created_at", "timestamp with time zone", false),
            physical("updated_at", "timestamp with time zone", false),
        ];
        let mut wrong_type = columns.clone();
        for c in &mut wrong_type {
            if c.name == "basename" {
                c.data_type = "bytea".to_string();
            }
        }
        let err = evaluate_columns(&bound, &wrong_type).expect_err("wrong type must fail");
        assert!(err.message.contains("bytea"));

        for c in &mut columns {
            if c.name == "deleted_at" {
                c.nullable = false;
            }
        }
        let err = evaluate_columns(&bound, &columns).expect_err("stricter nullability must fail");
        assert!(err.message.contains("nullability mismatch"));
    }

    #[test]
    fn rejects_unfillable_extra_not_null_column() {
        let bound = bound_nodes();
        let mut columns = vec![
            physical("id", "uuid", false),
            physical("workspace_id", "uuid", false),
            physical("parent_file_id", "uuid", true),
            physical("basename", "text", false),
            physical("node_kind", "text", false),
            physical("current_revision_id", "uuid", true),
            physical("deleted_at", "timestamp with time zone", true),
            canonical_timestamp("created_at"),
            canonical_timestamp("updated_at"),
            physical("legacy_flag", "text", false),
        ];
        let err = evaluate_columns(&bound, &columns).expect_err("unfillable extra must fail");
        assert!(err.message.contains("legacy_flag"));
        // 给了 default 即放行
        let last = columns.len() - 1;
        columns[last].has_default = true;
        evaluate_columns(&bound, &columns).expect("defaulted extra must pass");
    }

    #[test]
    fn rejects_bad_table_facts() {
        let bound = bound_nodes();
        let base = TableFacts {
            relkind: "r".to_string(),
            rls_enabled: false,
            rls_forced: false,
            trigger_count: 0,
            rule_count: 0,
            constraint_types: vec!["p".to_string(), "u".to_string(), "f".to_string()],
        };
        evaluate_table_facts(&bound, &base).expect("clean facts must pass");
        for (i, mutant) in [
            TableFacts {
                relkind: "v".to_string(),
                ..base.clone()
            },
            TableFacts {
                rls_enabled: true,
                ..base.clone()
            },
            TableFacts {
                trigger_count: 1,
                ..base.clone()
            },
            TableFacts {
                rule_count: 2,
                ..base.clone()
            },
            TableFacts {
                constraint_types: vec!["x".to_string()],
                ..base.clone()
            },
        ]
        .iter()
        .enumerate()
        {
            assert!(
                evaluate_table_facts(&bound, mutant).is_err(),
                "mutant {i} must be rejected"
            );
        }
    }

    // ---- 0022 Phase 5：current_only 档位收窄 ----

    fn validated_current_only() -> ValidatedLayout {
        let json = r#"{
          "mode": "bound",
          "contract_version": 2,
          "revision_chain": "current_only",
          "file_graph": {
            "nodes": {
              "table": "legacy.files",
              "columns": {
                "id": "id", "workspace_id": "workspace_id",
                "parent_id": "parent_file_id", "name": "basename",
                "kind": "node_kind", "current_revision_id": "current_version_id",
                "deleted_at": "deleted_at", "created_at": "created_at",
                "modified_at": "updated_at",
                "content_text": "content", "content_key": "object_key",
                "content_hash": "content_hash", "size_bytes": "size",
                "mime_type": "mime", "actor": "actor",
                "integrity_status": "integrity_status",
                "content_ownership": "content_ownership"
              }
            }
          }
        }"#;
        let layout: DbLayout = serde_json::from_str(json).expect("current_only json");
        layout
            .validate(holtfs_core::Dialect::Postgres)
            .expect("current_only layout validates")
    }

    #[test]
    fn current_only_binds_only_the_nodes_table() {
        let layout = validated_current_only();
        let tables = BoundTables::bind(&layout)
            .expect("bind")
            .expect("bound graph");
        let BoundTables::CurrentOnly { nodes } = tables else {
            panic!("current_only layout binds only nodes");
        };
        assert_eq!(nodes.profile, RevisionChain::CurrentOnly);
        assert_eq!(nodes.logical.columns.len(), 17);
        // 档位 manifest：内容列可写；恒 NULL 的 current 指针只读。
        let manifest = contract::grant_manifest(nodes.logical, nodes.profile);
        assert!(manifest.contains(&("content_hash", "UPDATE")));
        assert!(manifest.contains(&("content_text", "INSERT")));
        assert!(manifest.contains(&("current_revision_id", "SELECT")));
        assert!(!manifest.contains(&("current_revision_id", "UPDATE")));
        assert!(!manifest.contains(&("current_revision_id", "INSERT")));
    }

    #[test]
    fn current_only_tokens_cover_the_conditional_shape() {
        let layout = validated_current_only();
        let graph = layout.file_graph().expect("graph");
        let current = graph.as_current_only().expect("current_only closure");
        let tokens = current_only_check_tokens(current.nodes().columns());
        let joined = tokens.join("\n");
        // 目录全 NULL、file 必填、XOR 两臂、值域与枚举、current 恒 NULL、name/kind。
        for expected in [
            "length(basename)",
            "node_kind = ANY",
            "current_version_id IS NULL",
            "content IS NULL",
            "object_key IS NULL",
            "content_hash IS NULL",
            "content IS NOT NULL",
            "object_key IS NOT NULL",
            "content_hash IS NOT NULL",
            "size IS NOT NULL",
            "mime IS NOT NULL",
            "integrity_status IS NOT NULL",
            "content_ownership IS NOT NULL",
            "size >= 0",
            "'declared'",
            "'verified'",
            "'managed'",
            "'borrowed'",
        ] {
            assert!(joined.contains(expected), "missing token {expected}");
        }
    }

    // ---- 0021 §2.4：verify 的 manifest GRANT 草案渲染器 ----

    #[test]
    fn grant_statements_match_the_full_fixture_renderer() {
        // 同一份 layout：verify 的渲染必须与 fixture（DDL/layout/GRANT 同源机制）逐字节一致。
        let fixture = crate::fixture::emit_file_graph_fixture("host_full").expect("fixture");
        let validated = fixture
            .layout
            .validate(holtfs_core::Dialect::Postgres)
            .expect("fixture layout validates");
        let statements = grant_statements(&validated, "runtime_role").expect("grants");
        assert_eq!(statements, fixture.grant_sql("runtime_role"));
        assert!(!statements.is_empty());
    }

    #[test]
    fn grant_statements_match_the_current_only_fixture_renderer() {
        let fixture = crate::fixture::emit_current_only_fixture("host_co").expect("fixture");
        let validated = fixture
            .layout
            .validate(holtfs_core::Dialect::Postgres)
            .expect("fixture layout validates");
        let statements = grant_statements(&validated, "runtime_role").expect("grants");
        assert_eq!(statements, fixture.grant_sql("runtime_role"));
        assert!(!statements.is_empty());
    }

    #[test]
    fn grant_statements_validate_role_and_skip_managed() {
        let layout = validated();
        let error = grant_statements(&layout, "bad;role").expect_err("invalid role must fail");
        assert_eq!(error.code, ErrorCode::InvalidInput);
        assert_eq!(error.constraint.as_deref(), Some("runtime_role"));

        let managed: DbLayout =
            serde_json::from_str(r#"{"mode": "managed"}"#).expect("managed json");
        let managed = managed
            .validate(holtfs_core::Dialect::Postgres)
            .expect("managed layout validates");
        assert!(
            grant_statements(&managed, "runtime_role")
                .expect("managed grants")
                .is_empty(),
            "managed layout carries no bound grants"
        );
    }
}
