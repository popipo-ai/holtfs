//! PostgreSQL 静态函数内核的控制面接线（0024 §7 / 0025 Phase 3）。
//!
//! - [`install_pg_kernel`]：在**单个事务**内逐条安装 `EmittedFunction::sql` 并 upsert
//!   `holtfs.control['pg_kernel']`；只写函数与控制行，绝不改动角色权限或 `layout_fingerprint`
//!   控制行。
//! - [`verify_pg_kernel`]：**严格只读**地比对控制行、`capabilities()` 与 `pg_catalog.pg_proc`，
//!   检测半安装、缺函数、`SECURITY DEFINER`、空 `search_path` 缺失及函数体 checksum 漂移。
//! - [`render_control_upsert_sql`]：为 `holtfs kernel emit` 生成确定性的离线控制行 SQL。
//!
//! 驱动错误只归类为固定分类短语；本模块不持有、不转述 `sqlx` 错误原文
//! （0012 G2 / `make error-redaction-lint`）。

use holtfs_core::{ErrorCode, FsError, layout::quote_pg_ident, validate_schema_name};
use serde::{Deserialize, Serialize};
use sqlx::{Connection as _, Row as _, postgres::PgConnection};

use super::{
    EmittedKernelBundle, KERNEL_CONTRACT_VERSION, KernelEmitConfig, PG_KERNEL_CONTROL_KEY,
    PgKernelEmitter, canonicalize_sql, sha256_hex, sql_string_literal,
};

/// `holtfs.control['pg_kernel']` 的控制面载荷（0024 §7）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PgKernelControlRecord {
    /// 内核契约版本（[`KERNEL_CONTRACT_VERSION`]）。
    pub kernel_contract_version: u32,
    /// 写入 `capabilities()` 的内核版本串。
    pub kernel_version: String,
    /// `managed` 或 `bound`。
    pub layout_mode: String,
    /// `full` 或 `current_only`。
    pub revision_chain: String,
    /// 编译期物化的 layout fingerprint。
    pub layout_fingerprint: String,
    /// `kernel_sql` 规范化字节的 SHA-256 hex。
    pub kernel_sql_sha256: String,
    /// 本次安装发射的全部函数数量（含 `_` 前缀辅助函数）。
    pub function_count: usize,
}

/// 一次 `install_pg_kernel` 的稳定摘要。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct KernelInstallReport {
    /// 已安装的内核版本串。
    pub kernel_version: String,
    /// 已安装 `kernel_sql` 的规范化 SHA-256 hex。
    pub kernel_sql_sha256: String,
    /// 布局模式（`managed` / `bound`）。
    pub layout_mode: String,
    /// revision 链档位（`full` / `current_only`）。
    pub revision_chain: String,
    /// 已安装函数总数（含内部辅助函数）。
    pub function_count: usize,
    /// 公开 API 函数数量（`op_*` 与 `capabilities`）。
    pub public_function_count: usize,
}

/// `verify_pg_kernel` 的结论。
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum KernelVerifyStatus {
    /// 控制行不存在且没有任何期望函数：内核尚未安装（既有纯 Rust adapter 部署的正常态）。
    NotInstalled,
    /// 控制行、`capabilities()`、函数集合与全部安全属性均与当前发射器一致。
    Installed,
    /// 任一项不符；`reasons` 逐条定位到具体函数名或控制字段名（fail-closed）。
    Drifted {
        /// 具体漂移原因，按稳定顺序排列。
        reasons: Vec<String>,
    },
}

/// 一次 `verify_pg_kernel` 的只读报告。
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct KernelVerifyReport {
    /// 验证结论。
    pub status: KernelVerifyStatus,
    /// 控制行记录的内核版本（控制行缺失或损坏时为 `None`）。
    pub kernel_version: Option<String>,
    /// 当前发射器期望的函数总数。
    pub expected_function_count: usize,
    /// 在 `pg_proc` 中实际找到的期望函数数量。
    pub installed_function_count: usize,
}

/// 由已发射 bundle 与配置构造控制面载荷。
fn control_record(
    bundle: &EmittedKernelBundle,
    config: &KernelEmitConfig,
) -> PgKernelControlRecord {
    PgKernelControlRecord {
        kernel_contract_version: KERNEL_CONTRACT_VERSION,
        kernel_version: config.kernel_version.clone(),
        layout_mode: config.layout.mode().as_str().to_string(),
        revision_chain: config.layout.revision_chain().as_str().to_string(),
        layout_fingerprint: config.layout.fingerprint().to_string(),
        kernel_sql_sha256: bundle.kernel_sql_sha256.clone(),
        function_count: bundle.functions.len(),
    }
}

/// 渲染确定性的 `holtfs.control['pg_kernel']` upsert SQL。
///
/// 供 `holtfs kernel emit` 导出给宿主审阅；安装路径使用同一载荷的参数化 upsert。
///
/// # Errors
/// `invalid_input`（非法 schema）或 `internal`（载荷序列化失败）。
pub fn render_control_upsert_sql(
    managed_schema: &str,
    bundle: &EmittedKernelBundle,
    config: &KernelEmitConfig,
) -> Result<String, FsError> {
    validate_schema_name(managed_schema)?;
    let record = control_record(bundle, config);
    let payload = serde_json::to_string(&record).map_err(|_| {
        FsError::new(
            ErrorCode::Internal,
            "failed to serialize the pg_kernel control record",
        )
    })?;
    let schema_q = quote_pg_ident(managed_schema);
    Ok(format!(
        "INSERT INTO {schema_q}.\"control\" (key, value, updated_at) VALUES ({}, {}::jsonb, \
         now()) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = \
         EXCLUDED.updated_at;",
        sql_string_literal(PG_KERNEL_CONTROL_KEY),
        sql_string_literal(&payload),
    ))
}

/// 在单事务内安装/刷新 PG 函数内核并 upsert `holtfs.control['pg_kernel']`。
///
/// 只安装函数与更新控制行；**不**修改角色权限，也**不**触碰 `layout_fingerprint`
/// 控制行（claim 仍由 `holtfs_schema::bound::claim_layout_fingerprint` 独占）。
///
/// # Errors
/// `backend`：任一函数安装或控制行写入失败（事务整体回滚）。
pub async fn install_pg_kernel(
    conn: &mut PgConnection,
    config: &KernelEmitConfig,
) -> Result<KernelInstallReport, FsError> {
    validate_schema_name(&config.managed_schema)?;
    let bundle = PgKernelEmitter::emit(config)?;
    let record = control_record(&bundle, config);
    let payload = serde_json::to_string(&record).map_err(|_| {
        FsError::new(
            ErrorCode::Internal,
            "failed to serialize the pg_kernel control record",
        )
    })?;
    let schema_q = quote_pg_ident(&config.managed_schema);
    let upsert = format!(
        "INSERT INTO {schema_q}.\"control\" (key, value, updated_at) VALUES ($1, $2::jsonb, \
         now()) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = \
         EXCLUDED.updated_at"
    );

    let mut transaction = conn
        .begin()
        .await
        .map_err(|_| backend_error("failed to begin the PostgreSQL kernel install transaction"))?;
    for function in &bundle.functions {
        sqlx::query(&function.sql)
            .execute(&mut *transaction)
            .await
            .map_err(|_| {
                FsError::new(
                    ErrorCode::Backend,
                    format!(
                        "failed to install PostgreSQL kernel function `{}`",
                        function.name
                    ),
                )
                .with_constraint("pg_kernel_install")
            })?;
    }
    sqlx::query(&upsert)
        .bind(PG_KERNEL_CONTROL_KEY)
        .bind(&payload)
        .execute(&mut *transaction)
        .await
        .map_err(|_| backend_error("failed to write the pg_kernel control row"))?;
    transaction
        .commit()
        .await
        .map_err(|_| backend_error("failed to commit the PostgreSQL kernel install transaction"))?;

    let function_count = bundle.functions.len();
    let public_function_count = bundle.public_function_count();
    Ok(KernelInstallReport {
        kernel_version: config.kernel_version.clone(),
        kernel_sql_sha256: bundle.kernel_sql_sha256,
        layout_mode: config.layout.mode().as_str().to_string(),
        revision_chain: config.layout.revision_chain().as_str().to_string(),
        function_count,
        public_function_count,
    })
}

/// `pg_proc` 中一个已安装函数的安全相关事实。
struct InstalledFunction {
    security_definer: bool,
    proconfig: Option<Vec<String>>,
    prosrc: String,
}

/// `proconfig` 中是否存在表示空 `search_path` 的配置项。
fn has_empty_search_path(proconfig: &[String]) -> bool {
    proconfig.iter().any(|entry| {
        entry
            .strip_prefix("search_path=")
            .is_some_and(|value| value.is_empty() || value == "\"\"")
    })
}

/// 读取当前角色对 `capabilities()` 的 `EXECUTE` 权限（函数缺失时视为无权）。
async fn capabilities_executable(
    conn: &mut PgConnection,
    function_ref: &str,
) -> Result<bool, FsError> {
    sqlx::query_scalar::<_, bool>(
        "SELECT COALESCE(pg_catalog.has_function_privilege(current_user, \
         pg_catalog.to_regprocedure($1), 'EXECUTE'), false)",
    )
    .bind(function_ref)
    .fetch_one(&mut *conn)
    .await
    .map_err(|_| backend_error("failed to probe capabilities() EXECUTE privilege"))
}

/// 读取并解析 `capabilities()` 的 JSON 快照。
async fn capabilities_snapshot(
    conn: &mut PgConnection,
    schema_q: &str,
) -> Result<Option<CapabilitiesSnapshot>, FsError> {
    let query = format!("SELECT {schema_q}.\"capabilities\"()::text");
    let result = sqlx::query_scalar::<_, String>(&query)
        .fetch_one(&mut *conn)
        .await;
    match result {
        Ok(text) => serde_json::from_str::<CapabilitiesSnapshot>(&text)
            .map(Some)
            .map_err(|_| {
                FsError::new(
                    ErrorCode::Internal,
                    "capabilities() returned a malformed JSON snapshot",
                )
            }),
        // 函数存在且当前角色可执行时仍失败，只能归因为损坏或被篡改的函数体；
        // 调用方据此生成 drift reason，而不是把驱动原文暴露出去。
        Err(_) => Ok(None),
    }
}

/// `capabilities()` 中参与控制行核对的字段子集。
#[derive(Debug, Deserialize)]
struct CapabilitiesSnapshot {
    layout_mode: String,
    revision_chain: String,
    kernel_version: String,
    layout_fingerprint: String,
    kernel_contract_version: u32,
}

/// 严格只读地验证已安装内核与当前发射器是否一致。
///
/// # Errors
/// `backend` / `internal`：探测本身失败（连接、权限或解码），不等同于漂移；
/// 漂移一律以 [`KernelVerifyStatus::Drifted`] 返回并逐条定位。
#[allow(clippy::too_many_lines)] // 控制行、函数集、安全属性与 capabilities 按固定顺序线性核对
pub async fn verify_pg_kernel(
    conn: &mut PgConnection,
    config: &KernelEmitConfig,
) -> Result<KernelVerifyReport, FsError> {
    validate_schema_name(&config.managed_schema)?;
    let bundle = PgKernelEmitter::emit(config)?;
    let schema_q = quote_pg_ident(&config.managed_schema);
    let expected_function_count = bundle.functions.len();

    let control_ref = format!("{schema_q}.\"control\"");
    let control_exists: Option<String> =
        sqlx::query_scalar::<_, Option<String>>("SELECT pg_catalog.to_regclass($1)::text")
            .bind(&control_ref)
            .fetch_one(&mut *conn)
            .await
            .map_err(|_| backend_error("failed to probe the pg_kernel control table"))?;

    let control_text: Option<String> = if control_exists.is_some() {
        let query = format!("SELECT value::text FROM {schema_q}.\"control\" WHERE key = $1");
        sqlx::query_scalar::<_, String>(&query)
            .bind(PG_KERNEL_CONTROL_KEY)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|_| backend_error("failed to read the pg_kernel control row"))?
    } else {
        None
    };

    // 逐函数按 `to_regprocedure(<schema>."name"(argtypes))` 精确解析 OID。
    // 不用 `pg_get_function_identity_arguments`：它在声明了参数名时会返回
    // `p_ws uuid, ...`（形如 `pg_get_function_arguments`），与编译期 type-only
    // 签名不同形，会把全部函数误报为缺失。
    let mut probes: Vec<Option<InstalledFunction>> = Vec::with_capacity(bundle.functions.len());
    for function in &bundle.functions {
        let function_ref = format!("{schema_q}.{}", function.signature);
        let row = sqlx::query(
            "SELECT p.prosecdef AS security_definer, p.proconfig AS proconfig, p.prosrc AS prosrc \
             FROM pg_catalog.pg_proc p WHERE p.oid = pg_catalog.to_regprocedure($1)",
        )
        .bind(&function_ref)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|_| backend_error("failed to probe installed kernel functions"))?;
        probes.push(match row {
            Some(row) => Some(InstalledFunction {
                security_definer: row
                    .try_get("security_definer")
                    .map_err(|_| decode_error("function security flag"))?,
                proconfig: row
                    .try_get("proconfig")
                    .map_err(|_| decode_error("function configuration"))?,
                prosrc: row
                    .try_get("prosrc")
                    .map_err(|_| decode_error("function source"))?,
            }),
            None => None,
        });
    }

    let expected_present = probes.iter().filter(|probe| probe.is_some()).count();

    if control_text.is_none() && expected_present == 0 {
        return Ok(KernelVerifyReport {
            status: KernelVerifyStatus::NotInstalled,
            kernel_version: None,
            expected_function_count,
            installed_function_count: 0,
        });
    }

    let mut reasons = Vec::new();
    let record = match &control_text {
        None => {
            reasons.push(
                "holtfs.control row `pg_kernel` is missing while kernel functions are installed"
                    .to_string(),
            );
            None
        }
        Some(text) => {
            if let Ok(record) = serde_json::from_str::<PgKernelControlRecord>(text) {
                Some(record)
            } else {
                reasons.push("holtfs.control row `pg_kernel` is malformed".to_string());
                None
            }
        }
    };

    if let Some(record) = &record {
        if record.kernel_contract_version != KERNEL_CONTRACT_VERSION {
            field_mismatch(&mut reasons, "kernel_contract_version");
        }
        if record.kernel_version != config.kernel_version {
            field_mismatch(&mut reasons, "kernel_version");
        }
        if record.layout_mode != config.layout.mode().as_str() {
            field_mismatch(&mut reasons, "layout_mode");
        }
        if record.revision_chain != config.layout.revision_chain().as_str() {
            field_mismatch(&mut reasons, "revision_chain");
        }
        if record.layout_fingerprint != config.layout.fingerprint() {
            field_mismatch(&mut reasons, "layout_fingerprint");
        }
        if record.kernel_sql_sha256 != bundle.kernel_sql_sha256 {
            field_mismatch(&mut reasons, "kernel_sql_sha256");
        }
        if record.function_count != expected_function_count {
            field_mismatch(&mut reasons, "function_count");
        }
    }

    let mut capabilities_present = false;
    for (function, probe) in bundle.functions.iter().zip(probes.iter()) {
        let Some(candidate) = probe else {
            reasons.push(format!(
                "function `{}` is missing from schema `{}`",
                function.name, config.managed_schema
            ));
            continue;
        };
        if function.name == "capabilities" {
            capabilities_present = true;
        }
        if candidate.security_definer {
            reasons.push(format!(
                "function `{}` is SECURITY DEFINER (must be SECURITY INVOKER)",
                function.name
            ));
        }
        let search_path_ok = candidate
            .proconfig
            .as_deref()
            .is_some_and(has_empty_search_path);
        if !search_path_ok {
            reasons.push(format!(
                "function `{}` does not set an empty search_path",
                function.name
            ));
        }
        let body_sha256 = sha256_hex(canonicalize_sql(&candidate.prosrc).as_bytes());
        if body_sha256 != function.body_sha256 {
            reasons.push(format!(
                "function `{}` body checksum drifted",
                function.name
            ));
        }
    }

    if let Some(record) = &record {
        if capabilities_present {
            let function_ref = format!("{schema_q}.\"capabilities\"()");
            if capabilities_executable(conn, &function_ref).await? {
                match capabilities_snapshot(conn, &schema_q).await? {
                    Some(snapshot) => {
                        compare_capabilities(&mut reasons, record, &snapshot);
                    }
                    None => reasons.push(
                        "capabilities() invocation failed against the installed kernel".to_string(),
                    ),
                }
            }
        }
    }

    let status = if reasons.is_empty() {
        KernelVerifyStatus::Installed
    } else {
        KernelVerifyStatus::Drifted { reasons }
    };
    Ok(KernelVerifyReport {
        status,
        kernel_version: record.map(|record| record.kernel_version),
        expected_function_count,
        installed_function_count: expected_present,
    })
}

fn compare_capabilities(
    reasons: &mut Vec<String>,
    record: &PgKernelControlRecord,
    snapshot: &CapabilitiesSnapshot,
) {
    if snapshot.layout_mode != record.layout_mode {
        capabilities_mismatch(reasons, "layout_mode");
    }
    if snapshot.revision_chain != record.revision_chain {
        capabilities_mismatch(reasons, "revision_chain");
    }
    if snapshot.kernel_version != record.kernel_version {
        capabilities_mismatch(reasons, "kernel_version");
    }
    if snapshot.layout_fingerprint != record.layout_fingerprint {
        capabilities_mismatch(reasons, "layout_fingerprint");
    }
    if snapshot.kernel_contract_version != record.kernel_contract_version {
        capabilities_mismatch(reasons, "kernel_contract_version");
    }
}

fn field_mismatch(reasons: &mut Vec<String>, field: &str) {
    reasons.push(format!(
        "pg_kernel control field `{field}` does not match the emitted kernel"
    ));
}

fn capabilities_mismatch(reasons: &mut Vec<String>, field: &str) {
    reasons.push(format!(
        "capabilities() field `{field}` does not match the pg_kernel control row"
    ));
}

fn backend_error(operation: &str) -> FsError {
    FsError::new(ErrorCode::Backend, format!("{operation} (backend)"))
}

fn decode_error(field: &str) -> FsError {
    FsError::new(
        ErrorCode::Internal,
        format!("failed to decode the PostgreSQL kernel {field}"),
    )
}
