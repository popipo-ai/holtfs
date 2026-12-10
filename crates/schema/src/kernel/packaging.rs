//! 纯 SQL 扩展打包（0024 §8 / 0025 Phase 5）。
//!
//! 把 managed 布局的规范表 DDL、静态函数内核与 `holtfs.control['pg_kernel']` 控制行
//! 编译为两种可直接分发的纯 SQL 扩展形态：
//!
//! - **Supabase `database.dev`（`pg_tle`）**：`pgtle_extension.sql`，由
//!   `pgtle.install_extension(...)` 注册、`CREATE EXTENSION holtfs;` 安装；
//! - **Pigsty `pgext`**：标准 `holtfs.control` + `holtfs--<ver>.sql`，非 superuser 的 数据库 owner
//!   直接 `CREATE EXTENSION holtfs;`。
//!
//! 两种形态都附独立的 `post_install_grants.sql`：**安装扩展 ≠ 对业务角色放权**。
//! 全部函数保持 `SECURITY INVOKER`，最小权限授权只能由该脚本显式完成。
//!
//! 打包是纯离线、确定性的：同一配置两次发射逐字节一致，零数据库连接、零 DDL 副本
//! （表 DDL 直接复用 [`crate::plan`]，函数内核直接复用 [`PgKernelEmitter`]）。可选的
//! `pg_trgm` 扩展与 `gin_trgm_ops` 索引在打包时剔除（0024 D24-5：`pg_tle` 禁止嵌套
//! `CREATE EXTENSION`，grep 走内置 `strpos`）。

use std::fmt::Write as _;

use holtfs_core::{
    DbLayout, Dialect, ErrorCode, FsError, layout::quote_pg_ident, validate_schema_name,
};

use super::{
    DEFAULT_KERNEL_VERSION, EmittedKernelBundle, KernelEmitConfig, PgKernelEmitter,
    canonicalize_sql, install::render_control_upsert_sql, sql_string_literal,
};
use crate::{plan, split_statements};

/// `pg_tle` 注册脚本文件名。
pub const PGTLE_EXTENSION_FILE: &str = "pgtle_extension.sql";

/// 安装后最小权限授权脚本文件名（两种形态共用）。
pub const POST_INSTALL_GRANTS_FILE: &str = "post_install_grants.sql";

/// 传统纯 SQL 扩展控制文件名。
pub const PGEXT_CONTROL_FILE: &str = "holtfs.control";

/// `pgtle.install_extension(...)` 载荷的美元引号定界符。
///
/// 内层 SQL 出现同一定界符会让载荷提前闭合，因此编译期静态门禁显式拒绝。
pub const PGTLE_PACKAGE_DELIMITER: &str = "$holtfs_pgtle_pkg$";

/// 默认运行时角色名（与 `KernelEmitConfig` 的默认授权目标一致）。
pub const DEFAULT_RUNTIME_ROLE: &str = "holtfs_runtime";

/// 默认扩展描述。
pub const DEFAULT_PACKAGE_DESCRIPTION: &str =
    "HoltFS — transactional virtual filesystem kernel for AI agents";

/// 接受最小表级 DML 授权的业务/协调表（9 张）。
const DML_TABLES: [&str; 9] = [
    "workspaces",
    "nodes",
    "revisions",
    "revision_metadata",
    "op_log",
    "staging_sessions",
    "staged_ops",
    "upload_requests",
    "object_leases",
];

/// 仅允许只读的控制/记账表（2 张）。
const READ_ONLY_TABLES: [&str; 2] = ["control", "schema_migrations"];

/// 扩展版本串允许的最大字节数。
const MAX_KERNEL_VERSION_LEN: usize = 64;

/// 扩展描述允许的最大字符数。
const MAX_DESCRIPTION_CHARS: usize = 200;

/// 扩展打包配置。
///
/// 全部字段在 [`PgKernelPackager::emit`] 前经边界校验；构造器 [`Self::new`] 提供与
/// `holtfs doctor` 内部 `KernelEmitConfig::from_layout` 逐字节对齐的默认值。
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct KernelPackageConfig {
    /// 协调表与全部内核函数所在的 managed schema（默认 `"holtfs"`）。
    pub managed_schema: String,
    /// 写入扩展文件名、`capabilities()` 与控制行的内核版本串。
    pub kernel_version: String,
    /// 安装后授权脚本的最小权限运行时角色（默认 `"holtfs_runtime"`）。
    pub runtime_role: String,
    /// 扩展控制文件与 `pgtle.install_extension` 的描述文本。
    pub description: String,
}

impl KernelPackageConfig {
    /// 以默认值构造配置：`holtfs` schema、当前 crate 版本、`holtfs_runtime` 角色。
    #[must_use]
    pub fn new() -> Self {
        Self {
            managed_schema: "holtfs".to_string(),
            kernel_version: DEFAULT_KERNEL_VERSION.to_string(),
            runtime_role: DEFAULT_RUNTIME_ROLE.to_string(),
            description: DEFAULT_PACKAGE_DESCRIPTION.to_string(),
        }
    }

    /// 覆盖 managed schema。
    ///
    /// # Errors
    /// `invalid_input`：非法的未引用 SQL 标识符。
    pub fn with_managed_schema(mut self, schema: impl Into<String>) -> Result<Self, FsError> {
        let schema = schema.into();
        validate_package_schema(&schema)?;
        self.managed_schema = schema;
        Ok(self)
    }

    /// 覆盖内核版本串（校验 PG 扩展版本的安全字符集）。
    ///
    /// # Errors
    /// `invalid_input`：空串、超长、非 ASCII 字母/数字/`.`/`_`/`-`、首字符非字母数字、
    /// 含 `--` 或 `..`。
    pub fn with_kernel_version(mut self, version: impl Into<String>) -> Result<Self, FsError> {
        let version = version.into();
        validate_extension_version(&version)?;
        self.kernel_version = version;
        Ok(self)
    }

    /// 覆盖运行时角色名。
    ///
    /// # Errors
    /// `invalid_input`：非法的未引用 SQL 标识符。
    pub fn with_runtime_role(mut self, role: impl Into<String>) -> Result<Self, FsError> {
        let role = role.into();
        validate_schema_name(&role)?;
        self.runtime_role = role;
        Ok(self)
    }

    /// 覆盖扩展描述。
    ///
    /// # Errors
    /// `invalid_input`：空串、超过 200 字符、含控制字符或单引号。
    pub fn with_description(mut self, description: impl Into<String>) -> Result<Self, FsError> {
        let description = description.into();
        validate_description(&description)?;
        self.description = description;
        Ok(self)
    }
}

impl Default for KernelPackageConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// `pg_tle`（Supabase `database.dev`）安装包。
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PgTlePackage {
    /// `pgtle_extension.sql`：头注释 + `pgtle.install_extension(...)` 注册调用。
    pub extension_sql: String,
    /// `post_install_grants.sql`：安装后最小权限授权。
    pub post_install_grants_sql: String,
}

/// Pigsty `pgext` 纯 SQL 扩展安装包。
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PgExtPackage {
    /// 控制文件名（`holtfs.control`）。
    pub control_file_name: String,
    /// 控制文件内容（`trusted = true`、`relocatable = false`、`schema = '<managed>'`）。
    pub control_content: String,
    /// 版本化 SQL 文件名（`holtfs--<ver>.sql`）。
    pub sql_file_name: String,
    /// 版本化 SQL 内容（managed DDL + 函数内核 + `pg_kernel` 控制行）。
    pub sql_content: String,
    /// `post_install_grants.sql`：安装后最小权限授权。
    pub post_install_grants_sql: String,
}

/// 一次打包发射的全部产物与稳定元信息。
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct EmittedKernelPackages {
    /// `pg_tle` 形态。
    pub pgtle: PgTlePackage,
    /// `pgext` 形态。
    pub pgext: PgExtPackage,
    /// managed schema。
    pub managed_schema: String,
    /// 内核版本串。
    pub kernel_version: String,
    /// managed 布局的稳定 fingerprint。
    pub layout_fingerprint: String,
    /// 函数内核规范化字节的 SHA-256 hex（与 `holtfs.control['pg_kernel']` 一致）。
    pub kernel_sql_sha256: String,
    /// 发射的函数总数（含 `_` 前缀辅助函数）。
    pub function_count: usize,
    /// 公开函数数量（`op_*` 与 `capabilities`）。
    pub public_function_count: usize,
}

/// 纯 SQL 扩展打包编译器。
#[derive(Debug)]
pub struct PgKernelPackager;

impl PgKernelPackager {
    /// 为给定配置确定性编译两种纯 SQL 扩展形态。
    ///
    /// # Errors
    /// `invalid_input`：schema / 角色 / 版本 / 描述不合法；
    /// `internal`：打包产物违反静态安全门禁（含任何 `CREATE EXTENSION`、`pg_trgm`、
    /// `SECURITY DEFINER`、`ALTER SYSTEM`、`LANGUAGE c` / `plpython`、`COPY ... PROGRAM`）。
    #[must_use = "the emitted packages are the deliverable"]
    pub fn emit(config: &KernelPackageConfig) -> Result<EmittedKernelPackages, FsError> {
        validate_package_schema(&config.managed_schema)?;
        validate_schema_name(&config.runtime_role)?;
        validate_extension_version(&config.kernel_version)?;
        validate_description(&config.description)?;

        let layout = DbLayout::managed().validate(Dialect::Postgres)?;
        let emit_config = KernelEmitConfig::new(&config.managed_schema, layout)?
            .with_runtime_role(&config.runtime_role)?
            .with_kernel_version(&config.kernel_version)?;
        let bundle = PgKernelEmitter::emit(&emit_config)?;
        let control_sql = render_control_upsert_sql(&config.managed_schema, &bundle, &emit_config)?;

        // pg_tle 的 4 参数 install_extension 没有 `.control` 的 `schema = ...` 指令，
        // 由脚本幂等建 schema；pgext 的 `.control` 声明 schema 后由 PostgreSQL 自动创建。
        let pgtle_inner =
            assemble_package_sql(&config.managed_schema, true, &bundle, &control_sql)?;
        let pgext_sql = assemble_package_sql(&config.managed_schema, false, &bundle, &control_sql)?;

        enforce_sql_safety("pg_tle payload", &pgtle_inner, true)?;
        let extension_sql = canonicalize_sql(&render_pgtle_extension(config, &pgtle_inner));
        enforce_sql_safety("pg_tle package", &extension_sql, false)?;
        enforce_sql_safety("pgext package", &pgext_sql, true)?;

        let grants_sql = render_post_install_grants(config, &bundle)?;

        let function_count = bundle.functions.len();
        let public_function_count = bundle.public_function_count();
        Ok(EmittedKernelPackages {
            pgtle: PgTlePackage {
                extension_sql,
                post_install_grants_sql: grants_sql.clone(),
            },
            pgext: PgExtPackage {
                control_file_name: PGEXT_CONTROL_FILE.to_string(),
                control_content: render_control_file(config),
                sql_file_name: format!("holtfs--{}.sql", config.kernel_version),
                sql_content: pgext_sql,
                post_install_grants_sql: grants_sql,
            },
            managed_schema: config.managed_schema.clone(),
            kernel_version: config.kernel_version.clone(),
            layout_fingerprint: emit_config.layout.fingerprint().to_string(),
            kernel_sql_sha256: bundle.kernel_sql_sha256,
            function_count,
            public_function_count,
        })
    }
}

/// 校验 managed schema：合法未引用标识符且必须已是小写。
///
/// 打包的 managed 表 DDL 来自 [`crate::plan`]，schema 以**未引用**标识符文本替换；
/// `HoltFS` 这类混合大小写会被 PostgreSQL 折叠成 `holtfs`，而函数与授权脚本使用
/// `quote_pg_ident` 保留大小写，两者会指向不同 schema。边界处直接拒绝，避免产出
/// 安装即失败的扩展包。
fn validate_package_schema(schema: &str) -> Result<(), FsError> {
    validate_schema_name(schema)?;
    if schema != schema.to_ascii_lowercase() {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "managed_schema must be lowercase: packaged DDL substitutes it as an unquoted \
             identifier",
        )
        .with_constraint("managed_schema"));
    }
    Ok(())
}

/// 校验扩展版本串：`1..=64` 字节，仅 ASCII 字母/数字/`.`/`_`/`-`，首字符为字母或
/// 数字，禁止 `--` 与 `..`（保证 `holtfs--<ver>.sql` 文件名与 PG 扩展版本合法）。
fn validate_extension_version(version: &str) -> Result<(), FsError> {
    // 先复用内核发射器的版本校验（非空、<=64、无控制字符、无单引号）。
    KernelEmitConfig::new("holtfs", DbLayout::managed().validate(Dialect::Postgres)?)?
        .with_kernel_version(version)?;

    let invalid = |message: &str| {
        FsError::new(ErrorCode::InvalidInput, message.to_string()).with_constraint("kernel_version")
    };

    if version.len() > MAX_KERNEL_VERSION_LEN {
        return Err(invalid(
            "kernel_version must be at most 64 bytes for a PostgreSQL extension version",
        ));
    }
    let mut chars = version.chars();
    let Some(first) = chars.next() else {
        return Err(invalid("kernel_version must not be empty"));
    };
    if !first.is_ascii_alphanumeric()
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return Err(invalid(
            "kernel_version may contain only ASCII letters, digits, '.', '_' and '-' and must \
             start with a letter or digit",
        ));
    }
    if version.contains("--") || version.contains("..") {
        return Err(invalid(
            "kernel_version must not contain '--' or '..' (unsafe extension file name)",
        ));
    }
    Ok(())
}

/// 校验扩展描述：非空、`<= 200` 字符、无控制字符、无单引号。
fn validate_description(description: &str) -> Result<(), FsError> {
    if description.is_empty()
        || description.chars().count() > MAX_DESCRIPTION_CHARS
        || description.chars().any(|ch| ch.is_control() || ch == '\'')
    {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "description must be 1..=200 characters without control characters or single quotes",
        )
        .with_constraint("description"));
    }
    Ok(())
}

/// 由迁移计划切出 managed 表 DDL，剔除可选 `pg_trgm` 与（可选）`CREATE SCHEMA`。
///
/// 表 DDL 的单一事实源是 [`crate::plan`]：这里只做过滤，绝不复制粘贴表定义。
fn managed_ddl_statements(
    managed_schema: &str,
    include_create_schema: bool,
) -> Result<Vec<String>, FsError> {
    let migration_plan = plan(Dialect::Postgres, managed_schema)?;
    let mut statements = Vec::new();
    for migration in &migration_plan.migrations {
        for statement in split_statements(&migration.sql) {
            let normalized = statement.trim_start().to_ascii_uppercase();
            // 0024 D24-5：pg_tle 禁止嵌套 CREATE EXTENSION，grep 不依赖 pg_trgm。
            if normalized.starts_with("CREATE EXTENSION") {
                continue;
            }
            if normalized.contains("REVISIONS_CONTENT_TRGM_IDX") {
                continue;
            }
            if !include_create_schema && normalized.starts_with("CREATE SCHEMA") {
                continue;
            }
            statements.push(format!("{};", statement.trim_end()));
        }
    }
    Ok(statements)
}

/// 拼装单个安装包的 SQL：managed DDL + 函数内核 + `pg_kernel` 控制行。
fn assemble_package_sql(
    managed_schema: &str,
    include_create_schema: bool,
    bundle: &EmittedKernelBundle,
    control_sql: &str,
) -> Result<String, FsError> {
    let mut sql = managed_ddl_statements(managed_schema, include_create_schema)?.join("\n");
    sql.push_str("\n\n");
    sql.push_str(bundle.kernel_sql.trim_end());
    sql.push_str("\n\n");
    sql.push_str(control_sql.trim_end());
    Ok(canonicalize_sql(&sql))
}

/// 渲染 `pgtle.install_extension(...)` 注册脚本（头注释 + 单条调用）。
fn render_pgtle_extension(config: &KernelPackageConfig, inner_sql: &str) -> String {
    let version = &config.kernel_version;
    let schema = &config.managed_schema;
    let role = &config.runtime_role;
    let mut sql = String::new();
    let _ = write!(
        sql,
        "-- HoltFS pg_tle extension registration (kernel v{version}, schema \"{schema}\", runtime \
         role \"{role}\")\n--\n-- This file only registers the kernel payload with pg_tle; it \
         installs nothing by\n-- itself. Run the three steps below as a role that is a member of \
         `pgtle_admin`:\n--\n--   1. psql -v ON_ERROR_STOP=1 -f pgtle_extension.sql\n--   2. \
         CREATE EXTENSION holtfs;\n--   3. psql -v ON_ERROR_STOP=1 -f \
         post_install_grants.sql\n--\n-- Step 2 executes the payload as the installing role. \
         Every function is\n-- SECURITY INVOKER and no privilege is granted to any business role, \
         so installing\n-- the extension is NOT granting access: step 3 binds the least-privilege \
         runtime\n-- role explicitly. The payload contains no optional extension (no trigram \
         index)\n-- and no statement that requires superuser.\n\n"
    );
    let _ = write!(
        sql,
        "SELECT pgtle.install_extension('holtfs', {}, {}, {}\n{}\n{});\n",
        sql_string_literal(version),
        sql_string_literal(&config.description),
        PGTLE_PACKAGE_DELIMITER,
        inner_sql.trim_end(),
        PGTLE_PACKAGE_DELIMITER,
    );
    sql
}

/// 渲染 `holtfs.control`。
///
/// `superuser = false` 是必需的：`trusted = true` 只有在 `superuser = false` 时才让
/// **安装者本人**执行扩展脚本并拥有其对象。若省略（默认 `superuser = true`），PostgreSQL
/// 会以 bootstrap superuser 身份执行脚本，对象归 superuser 所有，非 superuser 的数据库
/// owner 随后既无法执行 `post_install_grants.sql`，也无法把函数授权给 runtime 角色。
fn render_control_file(config: &KernelPackageConfig) -> String {
    format!(
        "# HoltFS — transactional virtual filesystem kernel for AI agents\ncomment = \
         {}\ndefault_version = {}\nschema = {}\nrelocatable = false\nsuperuser = false\ntrusted = \
         true\n",
        sql_string_literal(&config.description),
        sql_string_literal(&config.kernel_version),
        sql_string_literal(&config.managed_schema),
    )
}

/// 渲染两种形态共用的安装后最小权限授权脚本。
fn render_post_install_grants(
    config: &KernelPackageConfig,
    bundle: &EmittedKernelBundle,
) -> Result<String, FsError> {
    let schema_q = quote_pg_ident(&config.managed_schema);
    let role_q = quote_pg_ident(&config.runtime_role);
    let mut sql = String::new();
    let _ = write!(
        sql,
        "-- HoltFS least-privilege grants (kernel v{}, schema \"{}\", runtime role \
         \"{}\")\n--\n-- Installing the extension does NOT grant access to any business role. Run \
         this\n-- script once after `CREATE EXTENSION holtfs;`, as the extension owner (the \
         role\n-- that installed it) or a superuser. It is idempotent and may be re-run after \
         an\n-- upgrade.\n--\n-- Supabase mapping:\n--   * Prefer a dedicated least-privilege \
         login role for the application and pass it\n--     to `holtfs kernel package \
         --runtime-role <role>`; this file then targets that\n--     role.\n--   * Binding to \
         `service_role` is supported, but service_role bypasses RLS and is\n--     an \
         administrative fallback, not the default.\n--   * NEVER grant the kernel to \
         `anon`.\n--\n-- The role itself is provisioned by your platform (example, commented \
         out):\n--   -- CREATE ROLE {role_name} LOGIN PASSWORD '<secret>' NOSUPERUSER\n--   --     \
         NOCREATEDB NOCREATEROLE;\n--   -- GRANT CONNECT ON DATABASE <database> TO \
         {role_name};\n--\n-- Every executable statement below is schema-qualified and quoted.\n\n",
        config.kernel_version,
        config.managed_schema,
        config.runtime_role,
        role_name = config.runtime_role,
    );

    let _ = writeln!(sql, "GRANT USAGE ON SCHEMA {schema_q} TO {role_q};");
    for statement in &bundle.grants_sql {
        if statement.starts_with("REVOKE ALL ON FUNCTION ")
            || statement.starts_with("GRANT EXECUTE ON FUNCTION ")
        {
            sql.push_str(statement);
            sql.push('\n');
        } else if !(statement.starts_with("GRANT USAGE ON SCHEMA ")
            || statement.starts_with("GRANT SELECT ON TABLE "))
        {
            // grants_sql 的形状是内核授权契约的一部分；出现未知语句说明发射器漂移，
            // 静默丢弃会让 runtime 缺少权限或越权，必须 fail-closed。
            return Err(FsError::new(
                ErrorCode::Internal,
                "kernel grants contain a statement the packaging compiler does not recognise",
            )
            .with_constraint("kernel_package_grants"));
        }
    }

    for table in DML_TABLES {
        let table_q = quote_pg_ident(table);
        let _ = writeln!(
            sql,
            "GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE {schema_q}.{table_q} TO {role_q};"
        );
    }
    for table in READ_ONLY_TABLES {
        let table_q = quote_pg_ident(table);
        let _ = writeln!(
            sql,
            "GRANT SELECT ON TABLE {schema_q}.{table_q} TO {role_q};"
        );
        let _ = writeln!(
            sql,
            "REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON TABLE {schema_q}.{table_q} FROM {role_q};"
        );
    }
    Ok(canonicalize_sql(&sql))
}

/// 剥离 `--` 注释行后的可执行 SQL（静态安全门禁与单测共用同一事实源）。
fn executable_sql(sql: &str) -> String {
    sql.lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 编译期静态安全门禁：任何违规直接 `internal`，不产出可疑安装包。
fn enforce_sql_safety(label: &str, sql: &str, forbid_pgtle_delimiter: bool) -> Result<(), FsError> {
    let stripped = executable_sql(sql);
    let upper = stripped.to_ascii_uppercase();

    let mut violation = None;
    if upper.contains("CREATE EXTENSION") {
        violation = Some("CREATE EXTENSION");
    } else if upper.contains("PG_TRGM") {
        violation = Some("pg_trgm");
    } else if upper.contains("SECURITY DEFINER") {
        violation = Some("SECURITY DEFINER");
    } else if upper.contains("ALTER SYSTEM") {
        violation = Some("ALTER SYSTEM");
    } else if contains_language(&upper, "C") || contains_language(&upper, "PLPYTHON") {
        violation = Some("untrusted procedural language");
    } else if contains_copy_program(&upper) {
        violation = Some("COPY ... PROGRAM");
    } else if forbid_pgtle_delimiter && stripped.contains(PGTLE_PACKAGE_DELIMITER) {
        violation = Some("pg_tle payload delimiter");
    }

    match violation {
        None => Ok(()),
        Some(token) => Err(FsError::new(
            ErrorCode::Internal,
            format!("packaged kernel SQL for {label} violates the static safety gate: {token}"),
        )
        .with_constraint("kernel_package_safety")),
    }
}

/// 是否存在 `LANGUAGE <name>` 声明（`name` 以给定前缀开头，大小写不敏感）。
fn contains_language(upper_sql: &str, prefix: &str) -> bool {
    let tokens: Vec<&str> = upper_sql.split_whitespace().collect();
    tokens.windows(2).any(|window| {
        let (Some(keyword), Some(name)) = (window.first(), window.get(1)) else {
            return false;
        };
        *keyword == "LANGUAGE"
            && name
                .trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                .starts_with(prefix)
    })
}

/// 是否存在 `COPY ... PROGRAM`（同一语句内出现 `PROGRAM`）。
fn contains_copy_program(upper_sql: &str) -> bool {
    upper_sql.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with("COPY") && trimmed.contains("PROGRAM")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> KernelPackageConfig {
        KernelPackageConfig::new()
    }

    fn emitted() -> EmittedKernelPackages {
        PgKernelPackager::emit(&sample()).expect("default package config must compile")
    }

    fn strict_bundle() -> EmittedKernelBundle {
        let layout = DbLayout::managed()
            .validate(Dialect::Postgres)
            .expect("managed layout validates");
        let config = KernelEmitConfig::new("holtfs", layout)
            .expect("default schema")
            .with_runtime_role(DEFAULT_RUNTIME_ROLE)
            .expect("default role")
            .with_kernel_version(DEFAULT_KERNEL_VERSION)
            .expect("default version");
        PgKernelEmitter::emit(&config).expect("kernel emits")
    }

    #[test]
    fn emit_is_byte_deterministic() {
        let first = emitted();
        let second = emitted();

        assert_eq!(first.pgtle, second.pgtle);
        assert_eq!(first.pgext, second.pgext);
        assert_eq!(first.layout_fingerprint, second.layout_fingerprint);
        assert_eq!(first.kernel_sql_sha256, second.kernel_sql_sha256);
        assert_eq!(first.function_count, second.function_count);
        assert_eq!(first.public_function_count, second.public_function_count);
        assert_eq!(first.managed_schema, "holtfs");
        assert_eq!(first.kernel_version, DEFAULT_KERNEL_VERSION);
        assert!(first.function_count >= first.public_function_count);
        assert!(first.public_function_count > 0);
    }

    #[test]
    fn artifacts_pass_the_static_safety_scan() {
        let packages = emitted();
        for (label, sql) in [
            ("pg_tle", packages.pgtle.extension_sql.as_str()),
            ("pgext", packages.pgext.sql_content.as_str()),
        ] {
            let stripped = executable_sql(sql);
            let upper = stripped.to_ascii_uppercase();
            for token in [
                "CREATE EXTENSION",
                "PG_TRGM",
                "SECURITY DEFINER",
                "EXECUTE ",
                "FORMAT(",
                "SELECT *",
                "RETURNING *",
            ] {
                assert!(
                    !upper.contains(token),
                    "{label} artifact must not contain {token}"
                );
            }
        }
        assert!(
            !packages.pgext.sql_content.contains(PGTLE_PACKAGE_DELIMITER),
            "pgext artifact must not contain the pg_tle payload delimiter"
        );
    }

    #[test]
    fn extension_shapes_match_the_two_distribution_channels() {
        let packages = emitted();

        assert!(
            packages
                .pgtle
                .extension_sql
                .contains("CREATE SCHEMA IF NOT EXISTS holtfs;")
        );
        assert!(
            packages
                .pgtle
                .extension_sql
                .contains("pgtle.install_extension('holtfs'")
        );
        assert!(
            packages
                .pgtle
                .extension_sql
                .contains(PGTLE_PACKAGE_DELIMITER)
        );
        assert!(
            packages
                .pgtle
                .extension_sql
                .contains("CREATE EXTENSION holtfs;")
        );

        assert!(!packages.pgext.sql_content.contains("CREATE SCHEMA"));
        assert_eq!(packages.pgext.control_file_name, PGEXT_CONTROL_FILE);
        assert_eq!(
            packages.pgext.sql_file_name,
            format!("holtfs--{DEFAULT_KERNEL_VERSION}.sql")
        );
        let control = &packages.pgext.control_content;
        assert!(control.contains("trusted = true"));
        assert!(control.contains("superuser = false"));
        assert!(control.contains("relocatable = false"));
        assert!(control.contains("schema = 'holtfs'"));
        assert!(control.contains(&format!("default_version = '{DEFAULT_KERNEL_VERSION}'")));
        assert!(control.contains(&format!("comment = '{DEFAULT_PACKAGE_DESCRIPTION}'")));
    }

    #[test]
    fn post_install_grants_cover_every_table_and_function() {
        let packages = emitted();
        let bundle = strict_bundle();
        for grants in [
            &packages.pgtle.post_install_grants_sql,
            &packages.pgext.post_install_grants_sql,
        ] {
            assert!(grants.contains("GRANT USAGE ON SCHEMA \"holtfs\" TO \"holtfs_runtime\";"));
            for table in DML_TABLES {
                assert!(
                    grants.contains(&format!(
                        "GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE \"holtfs\".\"{table}\" TO \
                         \"holtfs_runtime\";"
                    )),
                    "missing DML grant for {table}"
                );
            }
            for table in READ_ONLY_TABLES {
                assert!(
                    grants.contains(&format!(
                        "GRANT SELECT ON TABLE \"holtfs\".\"{table}\" TO \"holtfs_runtime\";"
                    )),
                    "missing read-only SELECT grant for {table}"
                );
                assert!(
                    grants.contains(&format!(
                        "REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON TABLE \"holtfs\".\"{table}\" \
                         FROM \"holtfs_runtime\";"
                    )),
                    "missing write revoke for {table}"
                );
            }
            for function in &bundle.functions {
                assert!(
                    grants.contains(&format!(
                        "REVOKE ALL ON FUNCTION \"holtfs\".{} FROM PUBLIC;",
                        function.signature
                    )),
                    "missing PUBLIC revoke for {}",
                    function.name
                );
                assert!(
                    grants.contains(&format!(
                        "GRANT EXECUTE ON FUNCTION \"holtfs\".{} TO \"holtfs_runtime\";",
                        function.signature
                    )),
                    "missing EXECUTE grant for {}",
                    function.name
                );
            }
            // 授权脚本可以直接整体执行：不含未注释的 CREATE ROLE。
            assert!(
                !executable_sql(grants)
                    .to_ascii_uppercase()
                    .contains("CREATE ROLE")
            );
        }
    }

    #[test]
    fn migrations_carry_real_checksums_and_control_matches_the_bundle() {
        let packages = emitted();
        let bundle = strict_bundle();
        let sql = &packages.pgext.sql_content;

        assert!(!sql.contains("$CHECKSUM$"));
        assert_eq!(
            sql.matches("INSERT INTO holtfs.schema_migrations").count(),
            4,
            "all four schema migrations must be recorded"
        );
        // 四条 INSERT 的 checksum 都是 64 位 hex 字面量。
        let hex_checksums = sql
            .lines()
            .filter(|line| line.trim_start().starts_with("VALUES ("))
            .filter(|line| line.contains(", now(), '"))
            .count();
        assert!(hex_checksums >= 4, "expected four checksum literals");
        assert!(sql.contains(&format!(
            "\"kernel_sql_sha256\":\"{}\"",
            bundle.kernel_sql_sha256
        )));
        assert!(packages.kernel_sql_sha256 == bundle.kernel_sql_sha256);
    }

    #[test]
    fn rejects_invalid_configuration() {
        let base = KernelPackageConfig::new();
        let long_version = "9".repeat(65);
        let long_description = "x".repeat(201);

        for schema in [
            "",
            "HoltFS",
            "holtfs-1",
            "a.b",
            "a b",
            "1holtfs",
            "\"holtfs\"",
        ] {
            let error = base
                .clone()
                .with_managed_schema(schema)
                .expect_err("invalid schema must be rejected");
            assert_eq!(error.code, ErrorCode::InvalidInput, "schema {schema:?}");
        }
        for role in ["", "role-1", "a.b", "a b"] {
            let error = base
                .clone()
                .with_runtime_role(role)
                .expect_err("invalid role must be rejected");
            assert_eq!(error.code, ErrorCode::InvalidInput, "role {role:?}");
        }
        for version in [
            "",
            "1..2",
            "1--2",
            "v1/2",
            "v1'2",
            "1 2",
            "1.0.0\n",
            long_version.as_str(),
            "-1",
            ".1",
            "1:2",
            "1!",
        ] {
            let error = base
                .clone()
                .with_kernel_version(version)
                .expect_err("invalid kernel version must be rejected");
            assert_eq!(error.code, ErrorCode::InvalidInput, "version {version:?}");
        }
        for description in ["", "it's fine", "line\nbreak", long_description.as_str()] {
            let error = base
                .clone()
                .with_description(description)
                .expect_err("invalid description must be rejected");
            assert_eq!(
                error.code,
                ErrorCode::InvalidInput,
                "description {description:?}"
            );
        }

        // 合法但非默认的配置仍能编译，并体现在全部产物中。
        let custom = base
            .with_managed_schema("holtfs_custom")
            .expect("valid custom schema")
            .with_runtime_role("holtfs_app")
            .expect("valid custom role")
            .with_kernel_version("1.2.3-rc.1")
            .expect("valid custom version")
            .with_description("Custom HoltFS kernel")
            .expect("valid custom description");
        let packages = PgKernelPackager::emit(&custom).expect("custom config compiles");
        assert_eq!(packages.managed_schema, "holtfs_custom");
        assert_eq!(packages.kernel_version, "1.2.3-rc.1");
        assert_eq!(packages.pgext.sql_file_name, "holtfs--1.2.3-rc.1.sql");
        assert!(
            packages
                .pgext
                .control_content
                .contains("schema = 'holtfs_custom'")
        );
        assert!(
            packages
                .pgext
                .post_install_grants_sql
                .contains("\"holtfs_app\"")
        );
        assert!(
            packages
                .pgext
                .sql_content
                .contains("CREATE OR REPLACE FUNCTION \"holtfs_custom\".\"capabilities\"()")
        );
    }
}
