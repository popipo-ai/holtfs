//! `holtfs adopt scan` 的 catalog 探测（0021 §2.2/§2.3）。
//!
//! 硬纪律（R5）：只读 catalog，永不 SELECT 业务行；输出白名单只有标识符、类型族、
//! 布尔事实、列关系、已知规则编号与三态判定——DEFAULT/CHECK/index/trigger/rule 的
//! 原始定义与字面量、enum 标签永不进入报告、日志或错误；约束/索引表达式只进内部
//! 判定器做确定性比较（conforms/violates/unknown），不执行、不回显。探测全部走
//! pg_catalog（information_schema 会按角色权限过滤，不能当成完整 catalog）；
//! schema 不存在或 USAGE 不可见即结构化失败，不静默省略。
//!
//! 探测（SQL）与判定（纯函数）分离：信号/规则判定直接单测，集成测试覆盖真实 PG。

use std::collections::BTreeMap;

use holtfs_core::{ErrorCode, FsError, validate_schema_name};
use serde::Serialize;
use sqlx::{AnyConnection, Row as _};

use crate::backend_err;

/// scan 输出契约版本（字段增删必须升版并同步 `skills/holtfs-adoption/`）。
pub const SCAN_CONTRACT_VERSION: u32 = 1;

/// 一次 scan 的请求（已校验输入；0021 §2.2）。
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScanRequest {
    /// 目标宿主 schema（至少一个；pg_catalog/information_schema/managed schema 不可扫）。
    pub schemas: Vec<String>,
    /// HoltFS managed 命名空间（防误扫；默认 `holtfs`）。
    pub managed_schema: String,
}

impl ScanRequest {
    /// 边界校验：标识符文法 + 保留/管理命名空间拒绝。
    ///
    /// # Errors
    /// `invalid_input`：`constraint` 指明出错字段。
    pub fn new(schemas: &[String], managed_schema: String) -> Result<Self, FsError> {
        if schemas.is_empty() {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "at least one --schema is required; scanning the whole cluster is not supported",
            )
            .with_constraint("schema"));
        }
        validate_schema_name(&managed_schema).map_err(|error| {
            FsError::new(error.code, error.message).with_constraint("managed_schema")
        })?;
        let mut unique: Vec<String> = Vec::with_capacity(schemas.len());
        for schema in schemas {
            validate_schema_name(schema).map_err(|error| {
                FsError::new(error.code, error.message).with_constraint("schema")
            })?;
            if schema == "pg_catalog" || schema == "information_schema" {
                return Err(FsError::new(
                    ErrorCode::InvalidInput,
                    format!("{schema} is the database's own catalog, not a candidate"),
                )
                .with_constraint("schema"));
            }
            if *schema == managed_schema {
                return Err(FsError::new(
                    ErrorCode::InvalidInput,
                    format!(
                        "{schema} is the HoltFS managed schema; scan targets host-owned tables \
                         only"
                    ),
                )
                .with_constraint("schema"));
            }
            if !unique.contains(schema) {
                unique.push(schema.clone());
            }
        }
        Ok(Self {
            schemas: unique,
            managed_schema,
        })
    }
}

/// 三态信号（0021 §2.3）：`present`/`absent` 只在 catalog 证据足以判定时输出；
/// 无法判定即 `unknown`——LLM 不得把 unknown 读作 absent。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    /// 证据充分，特征存在。
    Present,
    /// 证据充分，特征不存在。
    Absent,
    /// catalog 证据不足以判定（如未支持的表达式形态）。
    Unknown,
}

/// 规则判定结论（内部判定器的输出；0021 §2.3）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// 与已知契约规则匹配。
    Conforms,
    /// 可证明偏离已知契约规则（目前仅 enum 值域可证）。
    Violates,
    /// 无法证明——不是「不符合」，也不是「没有该特征」。
    Unknown,
}

/// 一条 CHECK 对已知契约规则的判定（`rule` 是固定编号，不来自 catalog 文本）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RuleVerdict {
    /// 已知规则编号（见 `skills/holtfs-adoption` 的规则表）。
    pub rule: &'static str,
    /// 判定结论。
    pub result: Verdict,
}

/// 一个物理列的白名单事实。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ColumnReport {
    /// 物理列名（标识符）。
    pub name: String,
    /// 类型族（固定词汇表：uuid/text/bigint/integer/timestamptz/timestamp/jsonb/boolean/other）。
    pub type_family: &'static str,
    /// 物理 nullable。
    pub nullable: bool,
    /// 是否有 DEFAULT/默认表达式（不输出表达式本身）。
    pub has_default: bool,
    /// 是否生成列（不输出表达式本身）。
    pub generated: bool,
}

/// FK 引用关系（列级标识符 + 动作枚举）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ForeignKeyRef {
    /// 被引用表（qualified 标识符）。
    pub table: String,
    /// 被引用列。
    pub columns: Vec<String>,
    /// 删除动作（`no_action`/`restrict`/`cascade`/`set_null`/`set_default`）。
    pub on_delete: &'static str,
}

/// 一条表级约束的白名单事实（原始定义永不携带）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ConstraintReport {
    /// 约束种类：`primary_key`/`foreign_key`/`unique`/`check`。
    pub kind: &'static str,
    /// 本表侧引用列（可能为空，如无列 CHECK）。
    pub columns: Vec<String>,
    /// FK 的被引用端（仅 `foreign_key`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub references: Option<ForeignKeyRef>,
    /// CHECK 对已知契约规则的判定（无匹配规则时为空）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<RuleVerdict>,
}

/// 一条索引的白名单事实（索引定义原文永不携带）。
// 四个布尔是相互独立的 catalog 事实（白名单结构事实即布尔密集；合并会丢失语义）。
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct IndexReport {
    /// 是否唯一索引。
    pub unique: bool,
    /// 直接引用的列（`has_expressions` 为 true 时此清单不含表达式项，不得解读为完整键）。
    pub key_columns: Vec<String>,
    /// 是否含表达式项。
    pub has_expressions: bool,
    /// 是否带谓词（部分索引）。
    pub has_predicate: bool,
    /// NULLS NOT DISTINCT 语义。
    pub nulls_not_distinct: bool,
}

/// 一张表的白名单扫描结果。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
pub struct TableReport {
    /// qualified 表名（`schema.table`）。
    pub name: String,
    /// pg_class relkind（`r`/`p`/`v`/`m`/`f`）。
    pub relkind: String,
    /// 行数估计（`pg_class.reltuples`；永不 `COUNT(*)`）。
    pub estimated_rows: i64,
    /// RLS 启用或强制。
    pub rls: bool,
    /// 用户 trigger 数（internal trigger 不计）。
    pub triggers: i64,
    /// 非 `_RETURN` rule 数。
    pub rules: i64,
    /// 是否参与继承（任一方向）。
    pub has_inheritance: bool,
    /// 列白名单事实。
    pub columns: Vec<ColumnReport>,
    /// 约束白名单事实。
    pub constraints: Vec<ConstraintReport>,
    /// 索引白名单事实。
    pub indexes: Vec<IndexReport>,
    /// 确定性信号（键固定；值三态）。
    pub signals: BTreeMap<&'static str, Signal>,
}

/// scan 报告（JSON 是唯一机器契约；human 渲染从其派生）。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
pub struct ScanReport {
    /// 输出契约版本。
    pub scan_contract_version: u32,
    /// 实际扫描的 schema（请求去重后）。
    pub schemas: Vec<String>,
    /// 逐表结果（按 qualified 名排序）。
    pub tables: Vec<TableReport>,
}

// ---------- 探测层（SQL → 行结构；判定层不接触 sqlx） ----------

/// schema 过滤的 IN 占位符（`AnyConnection` 不做 `?`→`$n` 重写——那是 PgConnection
/// 驱动侧行为；这里直接生成 `$1..$n` 并逐值绑定，标识符永不拼接进 SQL）。
fn schema_placeholders(schemas: &[String]) -> String {
    (1..=schemas.len())
        .map(|index| format!("${index}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// 逐值绑定 schema 列表（与 [`schema_placeholders`] 配套）。
fn bind_schemas<'q>(
    mut query: sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments<'q>>,
    schemas: &'q [String],
) -> sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments<'q>> {
    for schema in schemas {
        query = query.bind(schema);
    }
    query
}

struct TableRow {
    schema: String,
    name: String,
    relkind: String,
    estimated_rows: i64,
    rls: bool,
    triggers: i64,
    rules: i64,
    has_inheritance: bool,
}

struct ColumnRow {
    table: String,
    attnum: i16,
    name: String,
    data_type: String,
    nullable: bool,
    has_default: bool,
    generated: bool,
}

struct ConstraintRow {
    table: String,
    contype: String,
    /// conkey 的原始文本（空格分隔 attnum；attnum 0 = 表达式项）——assemble 阶段解析。
    raw_columns: Option<String>,
    ref_table: Option<String>,
    /// confkey 的原始文本，同上。
    raw_ref_columns: Option<String>,
    on_delete: String,
    /// 规范化定义——**只进内部判定器，输出永不携带**。
    def: String,
}

// 同 IndexReport：四个布尔是相互独立的 catalog 事实（探测行与报告同形）。
#[allow(clippy::struct_excessive_bools)]
struct IndexRow {
    table: String,
    unique: bool,
    nulls_not_distinct: bool,
    has_expressions: bool,
    has_predicate: bool,
    /// indkey 的原始文本（空格分隔 attnum；attnum 0 = 表达式项）——assemble 阶段解析。
    raw_key: Option<String>,
    /// 规范化定义——**只进内部判定器，输出永不携带**。
    def: String,
}

/// 执行 catalog 扫描（0021 §2.2）。只读；任何业务表行都不会被读取。
///
/// # Errors
/// `invalid_input`：schema 不存在或对 operator 不可见（USAGE）；`backend`：连接/探测失败。
pub async fn scan_catalog(
    conn: &mut AnyConnection,
    request: &ScanRequest,
) -> Result<ScanReport, FsError> {
    // 可见性门禁（在探测前）：不存在或 USAGE 不可见都结构化失败——被权限过滤的
    // 残缺 catalog 不得静默当成完整结果。
    for schema in &request.schemas {
        let row = sqlx::query(
            "SELECT has_schema_privilege(oid, 'USAGE') AS visible FROM pg_namespace WHERE nspname \
             = $1",
        )
        .bind(schema)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| backend_err("probe schema visibility", e))?;
        let Some(row) = row else {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                format!("schema {schema} does not exist"),
            )
            .with_constraint("schema"));
        };
        let visible: bool = row
            .try_get("visible")
            .map_err(|e| backend_err("decode schema visibility", e))?;
        if !visible {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                format!(
                    "schema {schema} is not visible to the operator role (USAGE required); an \
                     incomplete catalog must not be scanned as if complete"
                ),
            )
            .with_constraint("schema"));
        }
    }

    let tables = probe_tables(conn, &request.schemas).await?;
    let columns = probe_columns(conn, &request.schemas).await?;
    let constraints = probe_constraints(conn, &request.schemas).await?;
    let indexes = probe_indexes(conn, &request.schemas).await?;
    Ok(assemble(request, &tables, &columns, &constraints, &indexes))
}

async fn probe_tables(
    conn: &mut AnyConnection,
    schemas: &[String],
) -> Result<Vec<TableRow>, FsError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, c.relname::text AS name, c.relkind::text AS relkind,
                c.reltuples::bigint AS estimated_rows,
                (c.relrowsecurity OR c.relforcerowsecurity) AS rls,
                (SELECT count(*) FROM pg_trigger t WHERE t.tgrelid = c.oid AND NOT t.tgisinternal)
                    AS triggers,
                (SELECT count(*) FROM pg_rewrite r WHERE r.ev_class = c.oid
                    AND r.rulename <> '_RETURN') AS rules,
                EXISTS(SELECT 1 FROM pg_inherits i WHERE i.inhrelid = c.oid OR i.inhparent = c.oid)
                    AS has_inheritance
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname IN ({}) AND c.relkind IN ('r','p','v','m','f')
         ORDER BY n.nspname, c.relname",
        schema_placeholders(schemas)
    );
    let rows = bind_schemas(sqlx::query(&sql), schemas)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| backend_err("probe tables", e))?;
    rows.iter()
        .map(|row| {
            Ok(TableRow {
                schema: row
                    .try_get("schema")
                    .map_err(|e| backend_err("read schema", e))?,
                name: row
                    .try_get("name")
                    .map_err(|e| backend_err("read table", e))?,
                relkind: row
                    .try_get("relkind")
                    .map_err(|e| backend_err("read relkind", e))?,
                estimated_rows: row
                    .try_get("estimated_rows")
                    .map_err(|e| backend_err("read reltuples", e))?,
                rls: row.try_get("rls").map_err(|e| backend_err("read rls", e))?,
                triggers: row
                    .try_get("triggers")
                    .map_err(|e| backend_err("read triggers", e))?,
                rules: row
                    .try_get("rules")
                    .map_err(|e| backend_err("read rules", e))?,
                has_inheritance: row
                    .try_get("has_inheritance")
                    .map_err(|e| backend_err("read inheritance", e))?,
            })
        })
        .collect()
}

async fn probe_columns(
    conn: &mut AnyConnection,
    schemas: &[String],
) -> Result<Vec<ColumnRow>, FsError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, c.relname::text AS table_name, a.attnum,
                a.attname::text AS name, format_type(a.atttypid, a.atttypmod)::text AS data_type,
                NOT a.attnotnull AS nullable, (d.adbin IS NOT NULL) AS has_default,
                (a.attgenerated <> '') AS generated
         FROM pg_attribute a
         JOIN pg_class c ON c.oid = a.attrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
         WHERE n.nspname IN ({}) AND c.relkind IN ('r','p','v','m','f') AND a.attnum > 0
           AND NOT a.attisdropped
         ORDER BY n.nspname, c.relname, a.attnum",
        schema_placeholders(schemas)
    );
    let rows = bind_schemas(sqlx::query(&sql), schemas)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| backend_err("probe columns", e))?;
    rows.iter()
        .map(|row| {
            let schema: String = row
                .try_get("schema")
                .map_err(|e| backend_err("read schema", e))?;
            let table_name: String = row
                .try_get("table_name")
                .map_err(|e| backend_err("read table", e))?;
            Ok(ColumnRow {
                table: format!("{schema}.{table_name}"),
                attnum: row
                    .try_get("attnum")
                    .map_err(|e| backend_err("read attnum", e))?,
                name: row
                    .try_get("name")
                    .map_err(|e| backend_err("read column", e))?,
                data_type: row
                    .try_get("data_type")
                    .map_err(|e| backend_err("read type", e))?,
                nullable: row
                    .try_get("nullable")
                    .map_err(|e| backend_err("read nullable", e))?,
                has_default: row
                    .try_get("has_default")
                    .map_err(|e| backend_err("read default", e))?,
                generated: row
                    .try_get("generated")
                    .map_err(|e| backend_err("read generated", e))?,
            })
        })
        .collect()
}

async fn probe_constraints(
    conn: &mut AnyConnection,
    schemas: &[String],
) -> Result<Vec<ConstraintRow>, FsError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, c.relname::text AS table_name,
                con.contype::text AS contype, con.conkey::text AS conkey,
                fn.nspname::text AS ref_schema, fc.relname::text AS ref_table,
                con.confkey::text AS confkey, con.confdeltype::text AS on_delete,
                pg_get_constraintdef(con.oid)::text AS def
         FROM pg_constraint con
         JOIN pg_class c ON c.oid = con.conrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         LEFT JOIN pg_class fc ON fc.oid = con.confrelid
         LEFT JOIN pg_namespace fn ON fn.oid = fc.relnamespace
         WHERE n.nspname IN ({}) AND con.conrelid <> 0
         ORDER BY n.nspname, c.relname, con.conname",
        schema_placeholders(schemas)
    );
    let rows = bind_schemas(sqlx::query(&sql), schemas)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| backend_err("probe constraints", e))?;
    rows.iter()
        .map(|row| {
            let schema: String = row
                .try_get("schema")
                .map_err(|e| backend_err("read schema", e))?;
            let table_name: String = row
                .try_get("table_name")
                .map_err(|e| backend_err("read table", e))?;
            let ref_table = match (
                row.try_get::<Option<String>, _>("ref_schema")
                    .map_err(|e| backend_err("read ref schema", e))?,
                row.try_get::<Option<String>, _>("ref_table")
                    .map_err(|e| backend_err("read ref table", e))?,
            ) {
                (Some(ref_schema), Some(ref_table)) => Some(format!("{ref_schema}.{ref_table}")),
                _ => None,
            };
            Ok(ConstraintRow {
                table: format!("{schema}.{table_name}"),
                contype: row
                    .try_get("contype")
                    .map_err(|e| backend_err("read contype", e))?,
                raw_columns: row
                    .try_get("conkey")
                    .map_err(|e| backend_err("read conkey", e))?,
                ref_table,
                raw_ref_columns: row
                    .try_get("confkey")
                    .map_err(|e| backend_err("read confkey", e))?,
                on_delete: row
                    .try_get("on_delete")
                    .map_err(|e| backend_err("read delete action", e))?,
                def: row
                    .try_get("def")
                    .map_err(|e| backend_err("read constraint def", e))?,
            })
        })
        .collect()
}

async fn probe_indexes(
    conn: &mut AnyConnection,
    schemas: &[String],
) -> Result<Vec<IndexRow>, FsError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, c.relname::text AS table_name,
                i.indisunique AS is_unique, i.indnullsnotdistinct AS nulls_not_distinct,
                (i.indexprs IS NOT NULL) AS has_expressions,
                (i.indpred IS NOT NULL) AS has_predicate, i.indkey::text AS indkey,
                pg_get_indexdef(i.indexrelid)::text AS def
         FROM pg_index i
         JOIN pg_class c ON c.oid = i.indrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname IN ({}) AND c.relkind IN ('r','p','m')
         ORDER BY n.nspname, c.relname, i.indexrelid",
        schema_placeholders(schemas)
    );
    let rows = bind_schemas(sqlx::query(&sql), schemas)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| backend_err("probe indexes", e))?;
    rows.iter()
        .map(|row| {
            let schema: String = row
                .try_get("schema")
                .map_err(|e| backend_err("read schema", e))?;
            let table_name: String = row
                .try_get("table_name")
                .map_err(|e| backend_err("read table", e))?;
            Ok(IndexRow {
                table: format!("{schema}.{table_name}"),
                unique: row
                    .try_get("is_unique")
                    .map_err(|e| backend_err("read unique", e))?,
                nulls_not_distinct: row
                    .try_get("nulls_not_distinct")
                    .map_err(|e| backend_err("read nulls", e))?,
                has_expressions: row
                    .try_get("has_expressions")
                    .map_err(|e| backend_err("read expressions", e))?,
                has_predicate: row
                    .try_get("has_predicate")
                    .map_err(|e| backend_err("read predicate", e))?,
                raw_key: row
                    .try_get("indkey")
                    .map_err(|e| backend_err("read indkey", e))?,
                def: row
                    .try_get("def")
                    .map_err(|e| backend_err("read index def", e))?,
            })
        })
        .collect()
}

// ---------- 组装层（行结构 → 白名单报告；def 只进内部判定器，不出本层） ----------

/// descriptor 兼容类型族（固定词汇表；0021 §2.3 的信号只按族判定）。
/// `format_type` 的渲染带 typmod（如 `character varying(255)`），按基名归类。
fn type_family(data_type: &str) -> &'static str {
    let base = data_type.split('(').next().unwrap_or(data_type).trim();
    match base {
        "uuid" => "uuid",
        "text" | "character varying" | "character" | "varchar" | "name" => "text",
        "bigint" => "bigint",
        "integer" | "smallint" => "integer",
        "timestamp with time zone" => "timestamptz",
        "timestamp without time zone" | "timestamp" => "timestamp",
        "jsonb" | "json" => "jsonb",
        "boolean" => "boolean",
        _ => "other",
    }
}

/// 解析 attnum 清单为列名；attnum 0（表达式项）与不可解析项跳过。
/// PG 的渲染有两种形态：conkey/confkey 经 `::text` 是数组字面量（`{2,3}`），
/// indkey 是 int2vector 自身输出（`2 3`）——统一按逗号/空白切分。
fn resolve_attnums(raw: Option<&str>, attnames: &BTreeMap<i16, String>) -> Vec<String> {
    raw.into_iter()
        .flat_map(|raw| {
            raw.trim_matches(['{', '}'])
                .split([',', ' '])
                .filter(|token| !token.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .filter_map(|token| token.parse::<i16>().ok())
        .filter(|attnum| *attnum > 0)
        .filter_map(|attnum| attnames.get(&attnum).cloned())
        .collect()
}

/// `confdeltype` 代码 → 固定词汇。
fn on_delete_label(code: &str) -> &'static str {
    match code {
        "a" => "no_action",
        "r" => "restrict",
        "c" => "cascade",
        "n" => "set_null",
        "d" => "set_default",
        _ => "other",
    }
}

/// 已知契约值域（规则编号 → 字面量集合）。字面量只用于内部集合比较，永不进输出。
const ENUM_DOMAINS: &[(&str, &[&str])] = &[
    ("kind_values", &["directory", "file"]),
    ("status_values", &["abandoned", "committed", "staging"]),
    ("integrity_status_values", &["declared", "verified"]),
    ("content_ownership_values", &["borrowed", "managed"]),
    ("storage_values", &["external", "inline"]),
];

/// storage/content 严格二选一的强 token（全中才 conforms）。
const XOR_STRONG: &[&str] = &["'inline'", "'external'", "IS NOT NULL", " IS NULL", " OR "];

/// 提取 def 中全部 `= ANY (ARRAY[...])` 的字面量集合。任一集合含非字面量项
/// （表达式、子查询等未支持形态）即整体 `None` → `enum_domain: unknown`。
fn parse_any_array_literals(def: &str) -> Option<Vec<std::collections::BTreeSet<String>>> {
    let mut sets = Vec::new();
    let mut rest = def;
    while let Some(start) = rest.find("= ANY (ARRAY[") {
        rest = &rest[start + "= ANY (ARRAY[".len()..];
        // 扫描到未引用态的 `]` 为止（字面量内可含 `]`/`,`）。
        let mut body_end = None;
        let mut in_quote = false;
        for (position, ch) in rest.char_indices() {
            match ch {
                '\'' if in_quote => in_quote = false,
                '\'' => in_quote = true,
                ']' if !in_quote => {
                    body_end = Some(position);
                    break;
                }
                _ => {}
            }
        }
        let body = body_end.map(|end| &rest[..end])?;
        rest = &rest[body_end.map_or(rest.len(), |end| end + 1)..];
        let mut literals = std::collections::BTreeSet::new();
        for item in split_array_body(body) {
            literals.insert(parse_pg_literal(item.trim())?);
        }
        sets.push(literals);
    }
    Some(sets)
}

/// 按顶层逗号切分 ARRAY 体（跳过引号内的逗号与 `''` 转义）。
fn split_array_body(body: &str) -> Vec<&str> {
    let bytes = body.as_bytes();
    let mut items = Vec::new();
    let mut start = 0;
    let mut in_quote = false;
    let mut i = 0;
    while let Some(&byte) = bytes.get(i) {
        match byte {
            b'\'' if in_quote && bytes.get(i + 1) == Some(&b'\'') => i += 1,
            b'\'' => in_quote = !in_quote,
            b',' if !in_quote => {
                items.push(&body[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    items.push(&body[start..]);
    items
}

/// 解析 `'...'[::cast]` 字面量（处理 `''` 转义）；非字面量项返回 `None`。
fn parse_pg_literal(item: &str) -> Option<String> {
    let body = item.strip_prefix('\'')?;
    let mut value = String::new();
    let mut chars = body.chars().peekable();
    loop {
        match chars.next() {
            None => return None,
            Some('\'') => {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    value.push('\'');
                } else {
                    break;
                }
            }
            Some(ch) => value.push(ch),
        }
    }
    let rest: String = chars.collect();
    let rest = rest.trim();
    if rest.is_empty() || rest.starts_with("::") {
        Some(value)
    } else {
        None
    }
}

/// 整约束即 `<ident> IS NULL`（current_only 的 current 指针钉 NULL 形态）。
fn is_plain_is_null(def: &str) -> bool {
    let Some(inner) = def
        .strip_prefix("CHECK (")
        .and_then(|d| d.strip_suffix(')'))
    else {
        return false;
    };
    let Some(ident) = inner.trim().strip_suffix(" IS NULL") else {
        return false;
    };
    !ident.is_empty() && ident.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// token 形态规则：强 token 全中 → `conforms`；弱信号在但不全 → `unknown`；否则不出判定。
fn token_verdict(
    verdicts: &mut Vec<RuleVerdict>,
    rule: &'static str,
    def: &str,
    strong: &[&str],
    weak: &[&str],
) {
    if strong.iter().all(|token| def.contains(token)) {
        verdicts.push(RuleVerdict {
            rule,
            result: Verdict::Conforms,
        });
    } else if weak.iter().any(|token| def.contains(token)) {
        verdicts.push(RuleVerdict {
            rule,
            result: Verdict::Unknown,
        });
    }
}

/// CHECK 定义的内部三态判定（0021 §2.2/§2.3）：只输出固定规则编号与判定结论；
/// def 及其字面量永不离开本函数。`violates` 只在 enum 值域可完整比较时给出
/// （集合相交但不相等）；未支持形态一律 `unknown`，不得读作「不符合」。
fn check_verdicts(def: &str) -> Vec<RuleVerdict> {
    // 与 bound.rs 的 token 核对同手法：去双引号，与 PG 对需 quote 标识符的渲染同形。
    let def = def.replace('"', "");
    let mut verdicts = Vec::new();
    if def.contains("= ANY (") {
        match parse_any_array_literals(&def) {
            Some(sets) if !sets.is_empty() => {
                for set in &sets {
                    for (rule, domain) in ENUM_DOMAINS {
                        let equal =
                            set.len() == domain.len() && domain.iter().all(|v| set.contains(*v));
                        if equal {
                            verdicts.push(RuleVerdict {
                                rule,
                                result: Verdict::Conforms,
                            });
                        } else if domain.iter().any(|v| set.contains(*v)) {
                            verdicts.push(RuleVerdict {
                                rule,
                                result: Verdict::Violates,
                            });
                        }
                    }
                }
            }
            // `= ANY (` 但非可解析的 ARRAY 字面量形态（子查询/表达式/参数）。
            _ => verdicts.push(RuleVerdict {
                rule: "enum_domain",
                result: Verdict::Unknown,
            }),
        }
    }
    token_verdict(
        &mut verdicts,
        "name_rules",
        &def,
        &["length(", "!~~", "'%/%'", "<> '.'", "<> '..'"],
        &["length(", "!~~"],
    );
    token_verdict(
        &mut verdicts,
        "name_no_control_chars",
        &def,
        &["!~ '", "x01-", "x1F"],
        &["!~ '"],
    );
    if def.contains(">= 0") {
        verdicts.push(RuleVerdict {
            rule: "size_non_negative",
            result: Verdict::Conforms,
        });
    }
    if is_plain_is_null(&def) {
        verdicts.push(RuleVerdict {
            rule: "current_revision_null",
            result: Verdict::Conforms,
        });
    }
    // storage/content 严格二选一：强 token 全中 → conforms；弱信号（值域字面量 + 至少
    // 一个 NULL 断言同在）→ unknown。纯值域枚举 CHECK 无 NULL 断言，不是 XOR 候选。
    let xor_weak = (def.contains("'inline'") || def.contains("'external'"))
        && (def.contains("IS NOT NULL") || def.contains(" IS NULL"));
    if XOR_STRONG.iter().all(|token| def.contains(token)) {
        verdicts.push(RuleVerdict {
            rule: "storage_content_xor",
            result: Verdict::Conforms,
        });
    } else if xor_weak {
        verdicts.push(RuleVerdict {
            rule: "storage_content_xor",
            result: Verdict::Unknown,
        });
    }
    token_verdict(
        &mut verdicts,
        "content_shape",
        &def,
        &[
            "= 'directory'",
            "= 'file'",
            " <> ",
            ">= 0",
            " IS NULL",
            "IS NOT NULL",
        ],
        &["= 'directory'", "= 'file'"],
    );
    verdicts
}

fn tri(value: bool) -> Signal {
    if value {
        Signal::Present
    } else {
        Signal::Absent
    }
}

/// §2.3 信号表：键固定、值三态、只由 catalog 事实推导。出域 FK 目标不扩扫（unknown）。
fn compute_signals(
    qualified: &str,
    columns: &[ColumnReport],
    constraints: &[ConstraintReport],
    indexes: &[(&IndexReport, &str)],
    scope_shapes: &BTreeMap<String, (bool, bool)>,
) -> BTreeMap<&'static str, Signal> {
    let by_name = |name: &str| columns.iter().find(|c| c.name == name);
    let has_text = columns.iter().any(|c| c.type_family == "text");
    let has_nullable_text = columns
        .iter()
        .any(|c| c.type_family == "text" && c.nullable);
    let has_bigint = columns.iter().any(|c| c.type_family == "bigint");
    let has_uuid = columns.iter().any(|c| c.type_family == "uuid");
    let has_nullable_ts = columns
        .iter()
        .any(|c| c.type_family == "timestamptz" && c.nullable);

    let mut signals = BTreeMap::new();
    signals.insert("has_name_like", tri(has_text));
    signals.insert(
        "has_parent_link",
        tri(constraints.iter().any(|c| {
            c.kind == "foreign_key" && c.references.as_ref().is_some_and(|r| r.table == qualified)
        })),
    );
    let mut kind = Signal::Absent;
    for verdict in constraints
        .iter()
        .filter(|c| c.kind == "check")
        .flat_map(|c| &c.checks)
    {
        match (verdict.rule, verdict.result) {
            ("kind_values", Verdict::Conforms) => kind = Signal::Present,
            ("enum_domain", Verdict::Unknown) if kind != Signal::Present => {
                kind = Signal::Unknown;
            }
            _ => {}
        }
    }
    signals.insert("has_kind_like", kind);
    signals.insert("has_soft_delete", tri(has_nullable_ts));
    let indexed_uuid = has_uuid
        && indexes.iter().any(|(index, _)| {
            index
                .key_columns
                .iter()
                .any(|key| by_name(key).is_some_and(|c| c.type_family == "uuid"))
        });
    signals.insert("has_workspace_scope", tri(indexed_uuid));
    signals.insert("has_inline_content", tri(has_nullable_text));
    signals.insert("has_external_key", tri(has_nullable_text));
    signals.insert("has_hash", tri(has_text));
    signals.insert("has_size", tri(has_bigint));

    let mut chain = Signal::Absent;
    for constraint in constraints.iter().filter(|c| c.kind == "foreign_key") {
        let Some(target) = &constraint.references else {
            continue;
        };
        // 自引用 FK 归 has_parent_link；版本链只认指向另一张表的引用。
        if target.table == qualified {
            continue;
        }
        match scope_shapes.get(&target.table) {
            Some((text, bigint)) if *text && *bigint => {
                chain = Signal::Present;
                break;
            }
            // 范围内但无 hash/size 兼容形状——不是版本链证据，继续看其余 FK。
            Some(_) => {}
            // 目标在扫描范围外：形状不可见，不得当 absent。
            None => chain = Signal::Unknown,
        }
    }
    signals.insert("version_chain_like", chain);

    let mut sibling = Signal::Absent;
    for (index, def) in indexes {
        if !index.unique {
            continue;
        }
        let shape = index
            .key_columns
            .iter()
            .any(|k| by_name(k).is_some_and(|c| c.type_family == "uuid"))
            && index
                .key_columns
                .iter()
                .any(|k| by_name(k).is_some_and(|c| c.type_family == "uuid" && c.nullable))
            && index
                .key_columns
                .iter()
                .any(|k| by_name(k).is_some_and(|c| c.type_family == "text"));
        if !shape {
            continue;
        }
        // 形状在：NULL 语义与软删除谓词都可证才 present，否则 unknown。
        if index.nulls_not_distinct && index.has_predicate && soft_delete_predicate(def, columns) {
            sibling = Signal::Present;
            break;
        }
        sibling = Signal::Unknown;
    }
    signals.insert("sibling_unique_like", sibling);
    signals
}

/// 索引谓词（internal def，不外发）是否引用本表某个 nullable timestamptz 列的 `IS NULL`。
fn soft_delete_predicate(def: &str, columns: &[ColumnReport]) -> bool {
    let normalized = def.replace('"', "");
    columns
        .iter()
        .filter(|c| c.type_family == "timestamptz" && c.nullable)
        .any(|c| normalized.contains(&format!("{} IS NULL", c.name)))
}

fn assemble(
    request: &ScanRequest,
    tables: &[TableRow],
    columns: &[ColumnRow],
    constraints: &[ConstraintRow],
    indexes: &[IndexRow],
) -> ScanReport {
    let mut attnames: BTreeMap<String, BTreeMap<i16, String>> = BTreeMap::new();
    let mut columns_by_table: BTreeMap<String, Vec<&ColumnRow>> = BTreeMap::new();
    for column in columns {
        attnames
            .entry(column.table.clone())
            .or_default()
            .insert(column.attnum, column.name.clone());
        columns_by_table
            .entry(column.table.clone())
            .or_default()
            .push(column);
    }
    let mut constraints_by_table: BTreeMap<String, Vec<&ConstraintRow>> = BTreeMap::new();
    for constraint in constraints {
        constraints_by_table
            .entry(constraint.table.clone())
            .or_default()
            .push(constraint);
    }
    let mut indexes_by_table: BTreeMap<String, Vec<&IndexRow>> = BTreeMap::new();
    for index in indexes {
        indexes_by_table
            .entry(index.table.clone())
            .or_default()
            .push(index);
    }
    // 范围内表的 hash/size 兼容形状（version_chain_like 的引用目标判定；范围外目标不查）。
    let scope_shapes: BTreeMap<String, (bool, bool)> = columns_by_table
        .iter()
        .map(|(table, cols)| {
            (
                table.clone(),
                (
                    cols.iter().any(|c| type_family(&c.data_type) == "text"),
                    cols.iter().any(|c| type_family(&c.data_type) == "bigint"),
                ),
            )
        })
        .collect();

    let mut reports = Vec::with_capacity(tables.len());
    for table in tables {
        reports.push(assemble_table(
            table,
            &columns_by_table,
            &attnames,
            &constraints_by_table,
            &indexes_by_table,
            &scope_shapes,
        ));
    }
    ScanReport {
        scan_contract_version: SCAN_CONTRACT_VERSION,
        schemas: request.schemas.clone(),
        tables: reports,
    }
}

/// 单表组装：列/约束/索引报告 + 信号（`def` 只经 check_verdicts/soft_delete_predicate 内部消化）。
fn assemble_table(
    table: &TableRow,
    columns_by_table: &BTreeMap<String, Vec<&ColumnRow>>,
    attnames: &BTreeMap<String, BTreeMap<i16, String>>,
    constraints_by_table: &BTreeMap<String, Vec<&ConstraintRow>>,
    indexes_by_table: &BTreeMap<String, Vec<&IndexRow>>,
    scope_shapes: &BTreeMap<String, (bool, bool)>,
) -> TableReport {
    let qualified = format!("{}.{}", table.schema, table.name);
    let table_columns: Vec<ColumnReport> = columns_by_table
        .get(&qualified)
        .into_iter()
        .flatten()
        .map(|c| ColumnReport {
            name: c.name.clone(),
            type_family: type_family(&c.data_type),
            nullable: c.nullable,
            has_default: c.has_default,
            generated: c.generated,
        })
        .collect();
    let empty_attnames = BTreeMap::new();
    let own_attnames = attnames.get(&qualified).unwrap_or(&empty_attnames);

    let mut constraint_reports = Vec::new();
    for con in constraints_by_table.get(&qualified).into_iter().flatten() {
        let kind = match con.contype.as_str() {
            "p" => "primary_key",
            "u" => "unique",
            "f" => "foreign_key",
            "c" => "check",
            _ => "other",
        };
        let references = con.ref_table.as_ref().map(|target| {
            let target_attnames = attnames.get(target).unwrap_or(&empty_attnames);
            ForeignKeyRef {
                table: target.clone(),
                // 目标在扫描范围外时不可解析（不越界扩扫）——空清单。
                columns: resolve_attnums(con.raw_ref_columns.as_deref(), target_attnames),
                on_delete: on_delete_label(&con.on_delete),
            }
        });
        constraint_reports.push(ConstraintReport {
            kind,
            columns: resolve_attnums(con.raw_columns.as_deref(), own_attnames),
            references,
            checks: if kind == "check" {
                check_verdicts(&con.def)
            } else {
                Vec::new()
            },
        });
    }

    let raw_indexes = indexes_by_table.get(&qualified);
    let index_reports: Vec<IndexReport> = raw_indexes
        .into_iter()
        .flatten()
        .map(|index| IndexReport {
            unique: index.unique,
            key_columns: resolve_attnums(index.raw_key.as_deref(), own_attnames),
            has_expressions: index.has_expressions,
            has_predicate: index.has_predicate,
            nulls_not_distinct: index.nulls_not_distinct,
        })
        .collect();
    let index_pairs: Vec<(&IndexReport, &str)> = index_reports
        .iter()
        .zip(indexes_by_table.get(&qualified).into_iter().flatten())
        .map(|(report, raw)| (report, raw.def.as_str()))
        .collect();

    TableReport {
        name: qualified.clone(),
        relkind: table.relkind.clone(),
        estimated_rows: table.estimated_rows,
        rls: table.rls,
        triggers: table.triggers,
        rules: table.rules,
        has_inheritance: table.has_inheritance,
        signals: compute_signals(
            &qualified,
            &table_columns,
            &constraint_reports,
            &index_pairs,
            scope_shapes,
        ),
        columns: table_columns,
        constraints: constraint_reports,
        indexes: index_reports,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, family_type: &str, nullable: bool) -> ColumnReport {
        ColumnReport {
            name: name.to_string(),
            type_family: type_family(family_type),
            nullable,
            has_default: false,
            generated: false,
        }
    }

    #[test]
    fn type_family_maps_format_type_renderings() {
        for (rendered, family) in [
            ("uuid", "uuid"),
            ("text", "text"),
            ("character varying(255)", "text"),
            ("character(8)", "text"),
            ("name", "text"),
            ("bigint", "bigint"),
            ("integer", "integer"),
            ("smallint", "integer"),
            ("timestamp with time zone", "timestamptz"),
            ("timestamp without time zone", "timestamp"),
            ("jsonb", "jsonb"),
            ("json", "jsonb"),
            ("boolean", "boolean"),
            ("numeric(10,2)", "other"),
            ("bytea", "other"),
            ("USER-DEFINED", "other"),
        ] {
            assert_eq!(type_family(rendered), family, "{rendered}");
        }
    }

    #[test]
    fn scan_request_rejects_out_of_scope_and_dedups() {
        for (schemas, managed, constraint) in [
            (vec![], "holtfs", "schema"),
            (vec!["x; DROP SCHEMA x".to_string()], "holtfs", "schema"),
            (vec!["pg_catalog".to_string()], "holtfs", "schema"),
            (vec!["information_schema".to_string()], "holtfs", "schema"),
            (vec!["holtfs".to_string()], "holtfs", "schema"),
            (vec!["legacy".to_string()], "legacy", "schema"),
            (vec!["legacy".to_string()], "bad name", "managed_schema"),
        ] {
            let error = ScanRequest::new(&schemas, managed.to_string())
                .expect_err("out-of-scope scan must be rejected");
            assert_eq!(error.code, ErrorCode::InvalidInput);
            assert_eq!(
                error.constraint.as_deref(),
                Some(constraint),
                "{:?}",
                error.message
            );
        }
        let request = ScanRequest::new(
            &["b".to_string(), "a".to_string(), "b".to_string()],
            "holtfs".to_string(),
        )
        .expect("valid request");
        assert_eq!(request.schemas, vec!["b".to_string(), "a".to_string()]);
    }

    #[test]
    fn enum_domains_are_three_state() {
        let conforms =
            check_verdicts("CHECK (node_kind = ANY (ARRAY['file'::text, 'directory'::text]))");
        assert_eq!(
            conforms,
            vec![RuleVerdict {
                rule: "kind_values",
                result: Verdict::Conforms
            }]
        );
        // 可证明偏离：超集/子集与已知值域相交但不相等。
        for def in [
            "CHECK (node_kind = ANY (ARRAY['file'::text, 'directory'::text, 'folder'::text]))",
            "CHECK (node_kind = ANY (ARRAY['file'::text]))",
        ] {
            let verdicts = check_verdicts(def);
            assert!(
                verdicts.contains(&RuleVerdict {
                    rule: "kind_values",
                    result: Verdict::Violates
                }),
                "{def}: {verdicts:?}"
            );
        }
        // 不相交：不是 kind 规则的事，不出判定。
        assert!(
            check_verdicts("CHECK (media = ANY (ARRAY['image'::text, 'video'::text]))").is_empty()
        );
        // 未支持形态（表达式项/子查询）→ enum_domain unknown，不得读作 violates。
        for def in [
            "CHECK (kind = ANY (ARRAY[lower(kind)]))",
            "CHECK (kind = ANY (SELECT vals FROM allowed))",
        ] {
            assert_eq!(
                check_verdicts(def),
                vec![RuleVerdict {
                    rule: "enum_domain",
                    result: Verdict::Unknown
                }],
                "{def}"
            );
        }
        // 一个 def 多个值域（current_only 条件内容约束）。
        let verdicts = check_verdicts(
            "CHECK (integrity = ANY (ARRAY['declared'::text, 'verified'::text]) AND ownership = \
             ANY (ARRAY['managed'::text, 'borrowed'::text]))",
        );
        assert!(
            verdicts.contains(&RuleVerdict {
                rule: "integrity_status_values",
                result: Verdict::Conforms
            }) && verdicts.contains(&RuleVerdict {
                rule: "content_ownership_values",
                result: Verdict::Conforms
            }),
            "{verdicts:?}"
        );
    }

    #[test]
    fn name_token_rules_are_conforms_or_unknown_never_violates() {
        let name = check_verdicts(
            "CHECK (length(basename) > 0 AND length(basename) <= 255 AND basename !~~ '%/%'::text \
             AND basename <> '.'::text AND basename <> '..'::text)",
        );
        assert!(
            name.contains(&RuleVerdict {
                rule: "name_rules",
                result: Verdict::Conforms
            }),
            "{name:?}"
        );
        let partial = check_verdicts("CHECK (length(title) > 0)");
        assert!(
            partial.contains(&RuleVerdict {
                rule: "name_rules",
                result: Verdict::Unknown
            }),
            "{partial:?}"
        );
        let control = check_verdicts("CHECK (basename !~ '[\\x01-\\x1F\\x7F]'::text)");
        assert!(
            control.contains(&RuleVerdict {
                rule: "name_no_control_chars",
                result: Verdict::Conforms
            }),
            "{control:?}"
        );
        // LIKE 不得误判为正则形态。
        let like_only = check_verdicts("CHECK (basename !~~ '%x%')");
        assert!(
            !like_only.iter().any(|v| v.rule == "name_no_control_chars"),
            "{like_only:?}"
        );
        let current = check_verdicts("CHECK (current_version_id IS NULL)");
        assert!(
            current.contains(&RuleVerdict {
                rule: "current_revision_null",
                result: Verdict::Conforms
            }),
            "{current:?}"
        );
    }

    #[test]
    fn xor_and_content_shape_rules_are_three_state() {
        let xor = check_verdicts(
            "CHECK (storage = 'inline'::text AND content_text IS NOT NULL AND content_key IS NULL \
             OR storage = 'external'::text AND content_key IS NOT NULL)",
        );
        assert!(
            xor.contains(&RuleVerdict {
                rule: "storage_content_xor",
                result: Verdict::Conforms
            }),
            "{xor:?}"
        );
        let xor_partial = check_verdicts("CHECK (storage = 'inline'::text AND c IS NOT NULL)");
        assert!(
            xor_partial.contains(&RuleVerdict {
                rule: "storage_content_xor",
                result: Verdict::Unknown
            }),
            "{xor_partial:?}"
        );
        // 纯值域枚举 CHECK 不是 XOR 候选（无 NULL 断言）——不得出 unknown 噪音。
        let storage_enum =
            check_verdicts("CHECK (storage = ANY (ARRAY['inline'::text, 'external'::text]))");
        assert!(
            storage_enum.contains(&RuleVerdict {
                rule: "storage_values",
                result: Verdict::Conforms
            }) && !storage_enum.iter().any(|v| v.rule == "storage_content_xor"),
            "{storage_enum:?}"
        );
        let shape = check_verdicts(
            "CHECK ((node_kind = 'directory'::text AND content IS NULL AND object_key IS NULL AND \
             content_hash IS NULL AND size IS NULL AND mime IS NULL AND actor IS NULL AND \
             integrity_status IS NULL AND content_ownership IS NULL) OR (node_kind = 'file'::text \
             AND content_hash IS NOT NULL AND size IS NOT NULL AND mime IS NOT NULL AND \
             integrity_status IS NOT NULL AND content_ownership IS NOT NULL AND (content IS NOT \
             NULL) <> (object_key IS NOT NULL) AND size >= 0 AND integrity_status = ANY \
             (ARRAY['declared'::text, 'verified'::text]) AND content_ownership = ANY \
             (ARRAY['managed'::text, 'borrowed'::text])))",
        );
        for (rule, result) in [
            ("content_shape", Verdict::Conforms),
            ("size_non_negative", Verdict::Conforms),
            ("integrity_status_values", Verdict::Conforms),
            ("content_ownership_values", Verdict::Conforms),
        ] {
            assert!(
                shape.contains(&RuleVerdict { rule, result }),
                "{rule}: {shape:?}"
            );
        }
        // 条件内容形状不得误判为 storage XOR。
        assert!(
            !shape.iter().any(|v| v.rule == "storage_content_xor"),
            "{shape:?}"
        );
        // 部分条件形状 → unknown。
        let shape_partial = check_verdicts("CHECK (k = 'file'::text AND content IS NOT NULL)");
        assert!(
            shape_partial.contains(&RuleVerdict {
                rule: "content_shape",
                result: Verdict::Unknown
            }),
            "{shape_partial:?}"
        );
    }

    fn signal_fixture_columns() -> Vec<ColumnReport> {
        vec![
            column("id", "uuid", false),
            column("workspace_id", "uuid", false),
            column("parent_id", "uuid", true),
            column("name", "text", false),
            column("kind", "text", false),
            column("deleted_at", "timestamp with time zone", true),
            column("content", "text", true),
            column("size", "bigint", true),
        ]
    }

    fn self_fk() -> ConstraintReport {
        ConstraintReport {
            kind: "foreign_key",
            columns: vec!["parent_id".to_string()],
            references: Some(ForeignKeyRef {
                table: "legacy.files".to_string(),
                columns: vec!["id".to_string()],
                on_delete: "restrict",
            }),
            checks: Vec::new(),
        }
    }

    fn fk_to(table: &str, on_delete: &'static str) -> ConstraintReport {
        ConstraintReport {
            kind: "foreign_key",
            columns: vec!["parent_id".to_string()],
            references: Some(ForeignKeyRef {
                table: table.to_string(),
                columns: vec!["id".to_string()],
                on_delete,
            }),
            checks: Vec::new(),
        }
    }

    fn sibling_index() -> IndexReport {
        IndexReport {
            unique: true,
            key_columns: vec![
                "workspace_id".to_string(),
                "parent_id".to_string(),
                "name".to_string(),
            ],
            has_expressions: false,
            has_predicate: true,
            nulls_not_distinct: true,
        }
    }

    #[test]
    fn signals_are_deterministic_facts() {
        let columns = signal_fixture_columns();
        let constraints = vec![
            self_fk(),
            ConstraintReport {
                kind: "check",
                columns: vec!["kind".to_string()],
                references: None,
                checks: vec![RuleVerdict {
                    rule: "kind_values",
                    result: Verdict::Conforms,
                }],
            },
        ];
        let unique_index = sibling_index();
        let indexes: Vec<(&IndexReport, &str)> = vec![(
            &unique_index,
            "CREATE UNIQUE INDEX files_uniq ON legacy.files (workspace_id, parent_id, name) NULLS \
             NOT DISTINCT WHERE deleted_at IS NULL",
        )];
        let signals = compute_signals(
            "legacy.files",
            &columns,
            &constraints,
            &indexes,
            &BTreeMap::new(),
        );
        assert_eq!(signals["has_name_like"], Signal::Present);
        assert_eq!(signals["has_parent_link"], Signal::Present);
        assert_eq!(signals["has_kind_like"], Signal::Present);
        assert_eq!(signals["has_soft_delete"], Signal::Present);
        assert_eq!(signals["has_workspace_scope"], Signal::Present);
        assert_eq!(signals["has_inline_content"], Signal::Present);
        assert_eq!(signals["has_external_key"], Signal::Present);
        assert_eq!(signals["has_hash"], Signal::Present);
        assert_eq!(signals["has_size"], Signal::Present);
        assert_eq!(signals["version_chain_like"], Signal::Absent);
        assert_eq!(signals["sibling_unique_like"], Signal::Present);

        // sibling 形状在但 NULL/谓词不可证 → unknown。
        let weak_index = IndexReport {
            nulls_not_distinct: false,
            ..sibling_index()
        };
        let weak: Vec<(&IndexReport, &str)> = vec![(&weak_index, "CREATE UNIQUE INDEX x ON t (a)")];
        let signals = compute_signals(
            "legacy.files",
            &columns,
            &constraints,
            &weak,
            &BTreeMap::new(),
        );
        assert_eq!(signals["sibling_unique_like"], Signal::Unknown);
    }

    #[test]
    fn version_chain_signal_is_three_state() {
        let columns = signal_fixture_columns();
        let index = sibling_index();
        let indexes: Vec<(&IndexReport, &str)> = vec![(&index, "CREATE UNIQUE INDEX x ON t (a)")];

        // 出域 FK：目标形状不可见 → unknown，不得当 absent；自引用判断也不受干扰。
        let signals = compute_signals(
            "legacy.files",
            &columns,
            &[fk_to("other_schema.revisions", "no_action")],
            &indexes,
            &BTreeMap::new(),
        );
        assert_eq!(signals["version_chain_like"], Signal::Unknown);
        assert_eq!(signals["has_parent_link"], Signal::Absent);

        // 范围内指向 hash/size 兼容表 → present。
        let mut scope = BTreeMap::new();
        scope.insert("legacy.revisions".to_string(), (true, true));
        let signals = compute_signals(
            "legacy.nodes",
            &columns,
            &[fk_to("legacy.revisions", "cascade")],
            &indexes,
            &scope,
        );
        assert_eq!(signals["version_chain_like"], Signal::Present);
        // 范围内但无 hash/size 形状 → absent（可证）。
        scope.insert("legacy.revisions".to_string(), (false, false));
        let signals = compute_signals(
            "legacy.nodes",
            &columns,
            &[fk_to("legacy.revisions", "cascade")],
            &indexes,
            &scope,
        );
        assert_eq!(signals["version_chain_like"], Signal::Absent);
    }

    #[test]
    fn scan_contract_top_level_and_signals_are_version_pinned() {
        // 0021 §2.2/§2.3：scan 输出是 LLM 的输入面，字段增删必须升版并同步 skill——
        // 本测试让「改字段不改版本」直接红。
        assert_eq!(SCAN_CONTRACT_VERSION, 1);
        let empty = ScanReport {
            scan_contract_version: SCAN_CONTRACT_VERSION,
            schemas: Vec::new(),
            tables: Vec::new(),
        };
        let value = serde_json::to_value(&empty).expect("serialize empty report");
        let keys: std::collections::BTreeSet<&str> = value
            .as_object()
            .expect("report is an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from(["scan_contract_version", "schemas", "tables"])
        );

        // 信号键集固定（11 项，§2.3 表）。
        let signals = compute_signals("s.t", &[], &[], &[], &BTreeMap::new());
        let signal_keys: Vec<&str> = signals.keys().copied().collect();
        assert_eq!(
            signal_keys,
            [
                "has_external_key",
                "has_hash",
                "has_inline_content",
                "has_kind_like",
                "has_name_like",
                "has_parent_link",
                "has_size",
                "has_soft_delete",
                "has_workspace_scope",
                "sibling_unique_like",
                "version_chain_like",
            ]
        );
    }

    /// JSON 对象的键集（版本钉死测试的紧凑断言助手）。
    fn json_keys(value: &serde_json::Value) -> std::collections::BTreeSet<String> {
        value
            .as_object()
            .expect("value is an object")
            .keys()
            .cloned()
            .collect()
    }

    #[test]
    fn scan_contract_row_shapes_are_version_pinned() {
        // 行级字段集（TableReport/ColumnReport/ConstraintReport/IndexReport 等）。
        let table = TableReport {
            name: "s.t".to_string(),
            relkind: "r".to_string(),
            estimated_rows: 0,
            rls: false,
            triggers: 0,
            rules: 0,
            has_inheritance: false,
            columns: vec![column("id", "uuid", false)],
            constraints: vec![ConstraintReport {
                kind: "foreign_key",
                columns: vec!["id".to_string()],
                references: Some(ForeignKeyRef {
                    table: "s.t".to_string(),
                    columns: vec!["id".to_string()],
                    on_delete: "restrict",
                }),
                checks: vec![RuleVerdict {
                    rule: "kind_values",
                    result: Verdict::Conforms,
                }],
            }],
            indexes: vec![IndexReport {
                unique: true,
                key_columns: vec!["id".to_string()],
                has_expressions: false,
                has_predicate: false,
                nulls_not_distinct: false,
            }],
            signals: compute_signals("s.t", &[], &[], &[], &BTreeMap::new()),
        };
        let table_value = serde_json::to_value(&table).expect("serialize table");
        let string_set = |keys: &[&str]| {
            keys.iter()
                .map(|key| (*key).to_string())
                .collect::<std::collections::BTreeSet<String>>()
        };
        assert_eq!(
            json_keys(&table_value),
            string_set(&[
                "columns",
                "constraints",
                "estimated_rows",
                "has_inheritance",
                "indexes",
                "name",
                "relkind",
                "rls",
                "rules",
                "signals",
                "triggers",
            ])
        );
        assert_eq!(
            json_keys(&table_value["columns"][0]),
            string_set(&[
                "generated",
                "has_default",
                "name",
                "nullable",
                "type_family"
            ])
        );
        assert_eq!(
            json_keys(&table_value["constraints"][0]),
            string_set(&["checks", "columns", "kind", "references"])
        );
        assert_eq!(
            json_keys(&table_value["constraints"][0]["references"]),
            string_set(&["columns", "on_delete", "table"])
        );
        assert_eq!(
            json_keys(&table_value["indexes"][0]),
            string_set(&[
                "has_expressions",
                "has_predicate",
                "key_columns",
                "nulls_not_distinct",
                "unique",
            ])
        );
    }

    #[test]
    fn assemble_serializes_inside_the_whitelist() {
        const CANARY: &str = "s3cr3t-canary-literal";
        let request =
            ScanRequest::new(&["legacy".to_string()], "holtfs".to_string()).expect("request");
        let tables = vec![TableRow {
            schema: "legacy".to_string(),
            name: "files".to_string(),
            relkind: "r".to_string(),
            estimated_rows: 42,
            rls: false,
            triggers: 0,
            rules: 0,
            has_inheritance: false,
        }];
        let columns = vec![
            ColumnRow {
                table: "legacy.files".to_string(),
                attnum: 1,
                name: "id".to_string(),
                data_type: "uuid".to_string(),
                nullable: false,
                has_default: true,
                generated: false,
            },
            ColumnRow {
                table: "legacy.files".to_string(),
                attnum: 2,
                name: "kind".to_string(),
                data_type: "text".to_string(),
                nullable: false,
                has_default: false,
                generated: false,
            },
        ];
        let constraints = vec![
            ConstraintRow {
                table: "legacy.files".to_string(),
                contype: "p".to_string(),
                raw_columns: Some("{1}".to_string()),
                ref_table: None,
                raw_ref_columns: None,
                on_delete: "a".to_string(),
                def: format!("PRIMARY KEY (id) -- {CANARY}"),
            },
            ConstraintRow {
                table: "legacy.files".to_string(),
                contype: "c".to_string(),
                raw_columns: Some("{2}".to_string()),
                ref_table: None,
                raw_ref_columns: None,
                on_delete: "a".to_string(),
                def: format!(
                    "CHECK (kind = ANY (ARRAY['file'::text, 'directory'::text, '{CANARY}'::text]))"
                ),
            },
            ConstraintRow {
                table: "legacy.files".to_string(),
                contype: "f".to_string(),
                raw_columns: Some("{2}".to_string()),
                ref_table: Some("legacy.files".to_string()),
                raw_ref_columns: Some("{1}".to_string()),
                on_delete: "r".to_string(),
                def: format!("FOREIGN KEY (kind) REFERENCES legacy.files(id) /* {CANARY} */"),
            },
        ];
        let indexes = vec![IndexRow {
            table: "legacy.files".to_string(),
            unique: true,
            nulls_not_distinct: false,
            has_expressions: false,
            has_predicate: true,
            raw_key: Some("1".to_string()),
            def: format!("CREATE UNIQUE INDEX files_pkey ON legacy.files (id) /* {CANARY} */"),
        }];
        let report = assemble(&request, &tables, &columns, &constraints, &indexes);
        assert_eq!(report.scan_contract_version, SCAN_CONTRACT_VERSION);
        let json = serde_json::to_string_pretty(&report).expect("serialize");
        // R5：canary 字面量（定义/谓词/枚举标签）不得出现在任何输出通道。
        assert!(!json.contains(CANARY), "canary leaked into JSON: {json}");
        assert!(
            !json.contains("\"def\":"),
            "raw definition key leaked: {json}"
        );
        // 结构事实仍在：规则编号、三态、列关系、类型族。
        assert!(json.contains("\"kind_values\""));
        // 混入未知值的枚举集合可证偏离（violates），kind 信号不得报 present。
        assert!(json.contains("\"violates\""), "{json}");
        assert!(json.contains("\"has_kind_like\": \"absent\""), "{json}");
        assert!(json.contains("\"scan_contract_version\": 1"));
        assert!(json.contains("\"on_delete\": \"restrict\""));
    }
}
