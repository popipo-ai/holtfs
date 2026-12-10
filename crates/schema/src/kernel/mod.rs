//! PostgreSQL 静态函数内核编译器（[ADR-0013] / [spec 0024]）。
//!
//! 将 `ContractDescriptor` 与 `ValidatedLayout` 确定性编译为安装在可配 managed schema
//! （默认 `holtfs`）内的静态 PL/pgSQL 函数集：
//! - 零动态 SQL（无 `EXECUTE`、无 `format()`、无 `SELECT *`/`RETURNING *`）；
//! - 全部函数强制 `SECURITY INVOKER` + `SET search_path = ''`；
//! - 所有表名、列名、schema 名与角色名在编译期经 `quote_pg_ident` 全限定；
//! - 编译期机械登记列使用量（[`ColumnUsageMap`]），与 descriptor manifest 交叉校验。
//!
//! [ADR-0013]: ../../../docs/adr/0013-pg-static-function-kernel.md
//! [spec 0024]: ../../../specs/feat/0024-pg-kernel-emitter-design.md

pub mod helpers;
pub mod ident;
pub mod install;
pub mod meta;
pub mod ops_coord;
pub mod ops_history;
pub mod ops_tree;
pub mod ops_write;
pub mod packaging;

#[cfg(test)]
mod tests;

use std::fmt::Write as _;

use holtfs_core::{
    Dialect, ErrorCode, FsError,
    layout::{DbLayout, ValidatedLayout, quote_pg_ident},
    validate_schema_name,
};
pub use ident::{ColumnUsageMap, TableRef, TableRefs};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::SCHEMA_VERSION;

/// PostgreSQL 函数内核的契约版本号（0024 §7：`holtfs.control['pg_kernel']`）。
pub const KERNEL_CONTRACT_VERSION: u32 = 1;

/// `holtfs.control` 中记录已安装内核元信息的键（0024 §7）。
pub const PG_KERNEL_CONTROL_KEY: &str = "pg_kernel";

/// 默认随当前 crate 版本发布的内核版本串。
pub const DEFAULT_KERNEL_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 节点树字段（canonical `Node` JSON 的字段顺序，与 `holtfs_core::Node` 一致）。
pub(crate) const NODE_TREE_COLUMNS: [&str; 9] = [
    "id",
    "workspace_id",
    "parent_id",
    "name",
    "kind",
    "current_revision_id",
    "deleted_at",
    "created_at",
    "modified_at",
];

/// `current_only` 档 nodes 的全部 17 列（9 树字段 + 8 内容字段）。
pub(crate) const CURRENT_ONLY_NODE_COLUMNS: [&str; 17] = [
    "id",
    "workspace_id",
    "parent_id",
    "name",
    "kind",
    "current_revision_id",
    "deleted_at",
    "created_at",
    "modified_at",
    "content_text",
    "content_key",
    "content_hash",
    "size_bytes",
    "mime_type",
    "actor",
    "integrity_status",
    "content_ownership",
];

/// `PgKernelEmitter` 的输入配置。
///
/// 所有标识符在编译期强制校验并经 `quote_pg_ident` 转义，避免任何拼接注入面。
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct KernelEmitConfig {
    /// 协调表与全部内核函数所在的 managed schema（默认 `"holtfs"`）。
    pub managed_schema: String,
    /// 已通过 PostgreSQL 边界校验的布局。
    pub layout: ValidatedLayout,
    /// 可选的最小权限运行时角色名；提供时输出 `grants_sql`。
    pub runtime_role: Option<String>,
    /// 写入 `capabilities()` 与 `holtfs.control['pg_kernel']` 的内核版本串。
    pub kernel_version: String,
}

impl KernelEmitConfig {
    /// 从原始 [`DbLayout`] 校验并构造发射配置（仅支持 PostgreSQL）。
    pub fn from_layout(
        managed_schema: impl Into<String>,
        layout: &DbLayout,
    ) -> Result<Self, FsError> {
        let managed_schema = managed_schema.into();
        validate_schema_name(&managed_schema)?;
        let validated = layout.validate(Dialect::Postgres)?;
        Ok(Self {
            managed_schema,
            layout: validated,
            runtime_role: None,
            kernel_version: DEFAULT_KERNEL_VERSION.to_string(),
        })
    }

    /// 从已校验的 [`ValidatedLayout`] 构造发射配置。
    pub fn new(
        managed_schema: impl Into<String>,
        layout: ValidatedLayout,
    ) -> Result<Self, FsError> {
        let managed_schema = managed_schema.into();
        validate_schema_name(&managed_schema)?;
        Ok(Self {
            managed_schema,
            layout,
            runtime_role: None,
            kernel_version: DEFAULT_KERNEL_VERSION.to_string(),
        })
    }

    /// 绑定用于生成 `grants_sql` 的运行时角色名。
    pub fn with_runtime_role(mut self, role: impl Into<String>) -> Result<Self, FsError> {
        let role = role.into();
        validate_schema_name(&role)?;
        self.runtime_role = Some(role);
        Ok(self)
    }

    /// 覆盖内核版本串（非空且不得包含控制字符或单引号）。
    pub fn with_kernel_version(mut self, version: impl Into<String>) -> Result<Self, FsError> {
        let version = version.into();
        if version.is_empty()
            || version.len() > 64
            || version.chars().any(|ch| ch.is_control() || ch == '\'')
        {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "kernel_version must be 1..=64 printable characters without single quotes",
            )
            .with_constraint("kernel_version"));
        }
        self.kernel_version = version;
        Ok(self)
    }
}

/// 单个已发射函数的元信息（供 `grants_sql`、`doctor` 与测试消费）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct EmittedFunction {
    /// 不带 schema 的函数名（例如 `"capabilities"`、`"_canonical_fp"`）。
    pub name: String,
    /// 用于 `GRANT EXECUTE ON FUNCTION <schema>.<signature>` 的规范参数签名。
    pub signature: String,
    /// 是否属于公开内核 API（`_` 前缀辅助函数为 `false`）。
    pub is_public: bool,
    /// `$holtfs$ ... $holtfs$` 之间函数体规范化后的 SHA-256 hex。
    ///
    /// 与 `pg_proc.prosrc` 的规范化结果逐字节对应，供 `doctor` 检测函数体漂移。
    pub body_sha256: String,
    /// 单条 `CREATE OR REPLACE FUNCTION ...;` SQL（逐条原子安装与单函数校验用）。
    pub sql: String,
}

impl EmittedFunction {
    /// 该函数是否属于公开 `op_*` / `capabilities` 面。
    #[must_use]
    pub fn is_public(&self) -> bool {
        self.is_public
    }
}

/// `PgKernelEmitter` 的确定性编译产物。
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct EmittedKernelBundle {
    /// 完整函数定义 SQL（纯 `CREATE OR REPLACE FUNCTION`，无表 DDL）。
    pub kernel_sql: String,
    /// `kernel_sql` 规范化字节（LF 换行、无尾随空格）的 SHA-256 hex。
    pub kernel_sql_sha256: String,
    /// 面向 `runtime_role` 的最小权限授权 SQL（未传 `runtime_role` 时为空）。
    pub grants_sql: Vec<String>,
    /// 编译期机械聚合的 `(table, column, ColumnUse)` 使用清单。
    pub column_usage: ColumnUsageMap,
    /// 已发射函数列表（按发射顺序）。
    pub functions: Vec<EmittedFunction>,
}

impl EmittedKernelBundle {
    /// 公开函数（`op_*` 与 `capabilities`）数量。
    #[must_use]
    pub fn public_function_count(&self) -> usize {
        self.functions.iter().filter(|f| f.is_public).count()
    }
}

/// 单次发射的可变上下文（标识符解析、列 usage 登记、SQL 与函数清单输出）。
pub(crate) struct EmitCtx<'a> {
    /// 已 quote 的 managed schema。
    pub(crate) schema_q: &'a str,
    /// 三臂表/列解析器。
    pub(crate) refs: &'a TableRefs,
    /// 列使用量登记表。
    pub(crate) usage: &'a mut ColumnUsageMap,
    /// SQL 累积缓冲。
    pub(crate) out: &'a mut String,
    /// 已发射函数清单。
    pub(crate) functions: &'a mut Vec<EmittedFunction>,
}

impl EmitCtx<'_> {
    /// 追加一个完整函数定义并登记其元信息。
    ///
    /// 函数体的规范化 checksum 在这里一次性物化，确保安装（`install.rs`）与离线导出
    /// （`holtfs kernel emit`）使用同一份 `body_sha256`。
    #[allow(clippy::needless_pass_by_value)] // 调用方以拥有所有权的 String 构造 SQL，接口统一
    pub(crate) fn push(
        &mut self,
        name: &str,
        signature: &str,
        is_public: bool,
        sql: String,
    ) -> Result<(), FsError> {
        let sql = canonicalize_sql(&sql);
        let body = function_body(&sql)?;
        let body_sha256 = sha256_hex(canonicalize_sql(body).as_bytes());
        self.out.push_str(&sql);
        self.functions.push(EmittedFunction {
            name: name.to_string(),
            signature: signature.to_string(),
            is_public,
            body_sha256,
            sql,
        });
        Ok(())
    }
}

/// 提取 `$holtfs$ ... $holtfs$` 之间的函数体。
///
/// 每个内核函数都以同一美元引号定界；缺失定界符即发射器缺陷，立即 fail-fast，
/// 绝不回退为整段 SQL 的 checksum（那会让漂移检测静默失效）。
fn function_body(sql: &str) -> Result<&str, FsError> {
    const DELIMITER: &str = "$holtfs$";
    let open = sql.find(DELIMITER).ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "emitted function is missing its $holtfs$ body delimiter",
        )
    })?;
    let body_start = open + DELIMITER.len();
    let rest = sql.get(body_start..).ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "emitted function body starts outside the SQL string",
        )
    })?;
    let close = rest.find(DELIMITER).ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "emitted function is missing its closing $holtfs$ delimiter",
        )
    })?;
    sql.get(body_start..body_start + close).ok_or_else(|| {
        FsError::new(
            ErrorCode::Internal,
            "emitted function body is not a valid UTF-8 slice",
        )
    })
}

/// PostgreSQL 静态函数内核编译器。
#[derive(Debug)]
pub struct PgKernelEmitter;

impl PgKernelEmitter {
    /// 为给定配置编译静态函数内核产物。
    pub fn emit(config: &KernelEmitConfig) -> Result<EmittedKernelBundle, FsError> {
        validate_schema_name(&config.managed_schema)?;
        if let Some(role) = &config.runtime_role {
            validate_schema_name(role)?;
        }

        let refs = TableRefs::compile(&config.managed_schema, &config.layout)?;
        let schema_q = quote_pg_ident(&config.managed_schema);

        let mut sql = String::new();
        let mut functions = Vec::new();
        let mut usage = ColumnUsageMap::new();

        {
            let mut ctx = EmitCtx {
                schema_q: &schema_q,
                refs: &refs,
                usage: &mut usage,
                out: &mut sql,
                functions: &mut functions,
            };

            let _ = writeln!(
                ctx.out,
                "-- HoltFS PostgreSQL static function kernel (contract \
                 v{KERNEL_CONTRACT_VERSION}, schema v{SCHEMA_VERSION}, mode={}, profile={})",
                config.layout.mode().as_str(),
                config.layout.revision_chain().as_str(),
            );
            ctx.out.push('\n');

            helpers::emit_helpers(&mut ctx)?;
            meta::emit_capabilities(&mut ctx, config)?;
            ops_tree::emit(&mut ctx)?;
            ops_write::emit(&mut ctx)?;
            ops_history::emit(&mut ctx)?;
            ops_coord::emit(&mut ctx)?;
        }

        let kernel_sql = canonicalize_sql(&sql);
        let kernel_sql_sha256 = sha256_hex(kernel_sql.as_bytes());
        let grants_sql = match &config.runtime_role {
            Some(role) => meta::emit_grants(&schema_q, role, &functions),
            None => Vec::new(),
        };

        Ok(EmittedKernelBundle {
            kernel_sql,
            kernel_sql_sha256,
            grants_sql,
            column_usage: usage,
            functions,
        })
    }
}

/// 规范化 SQL 文本（统一 LF 换行并裁去行尾空白），保证跨平台 checksum 确定性。
#[must_use]
pub fn canonicalize_sql(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for line in input.lines() {
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// 将字符串转义为 SQL 单引号字面量（仅用于编译期常量，不用于标识符）。
#[must_use]
pub(crate) fn sql_string_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push('\'');
        }
        out.push(ch);
    }
    out.push('\'');
    out
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}
