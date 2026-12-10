//! holtfs-db 的错误映射：把 sqlx/驱动错误归类为结构化 `FsError`。
//!
//! 原则（AGENTS.md）：边界处映射，错误码面向 agent 稳定；完整 cause 进
//! `message`（面向宿主日志），agent 面向的 `hint` 单独给。

use holtfs_core::{ErrorCode, FsError};

/// 把 PostgreSQL 静态函数内核抛出的错误映射为 `FsError`（0024 §5.2 / 0025 Phase 4）。
///
/// 内核通过 `P0101..=P0120` + 固定 6 键 JSON `DETAIL` 表达结构化错误。映射规则：
///
/// 1. 自定义 `SQLSTATE` 命中 `ErrorCode::from_pg_sqlstate` 时，**只**读取 `DETAIL` 并用
///    [`FsError::from_json_line`] 无损还原；`DETAIL` 缺失/非法时返回同码的 脱敏错误（绝不读取或转述
///    `CONTEXT`、表名、SQL 片段）。
/// 2. `57014`（`query_canceled` / statement timeout）映射为可重试的 `timeout`。
/// 3. 其余原生 PG 错误（权限拒绝、连接失败等）回落至 [`map_db_err`]。
///
/// 本函数必须留在本模块：`make error-redaction-lint` 只允许归类映射器持有并
/// 转述驱动错误类型。
#[must_use]
pub fn map_rpc_err(op: &str, error: &sqlx::Error) -> FsError {
    if let Some(database) = error.as_database_error() {
        let state = database.code().map(std::borrow::Cow::into_owned);
        if let Some(state) = state.as_deref() {
            let detail = database
                .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
                .and_then(sqlx::postgres::PgDatabaseError::detail);
            if let Some(mapped) = map_kernel_sqlstate(op, state, detail) {
                return mapped;
            }
        }
    }
    map_db_err(op, error)
}

/// 内核 open 期只读探测（`capabilities()`）的错误映射。
///
/// 函数/schema 缺失说明内核尚未安装（或 `migrate up` 未完成），返回 fail-closed
/// 的 `schema_missing`；其余错误仍走 [`map_rpc_err`] 的结构化解包。
#[must_use]
pub fn map_kernel_probe_err(op: &str, error: &sqlx::Error) -> FsError {
    if let Some(database) = error.as_database_error() {
        let missing = matches!(
            database.code().as_deref(),
            Some("42883" | "3F000" | "42P01")
        );
        if missing {
            return FsError::new(
                ErrorCode::SchemaMissing,
                format!("{op}: the PostgreSQL function kernel is not installed in this schema"),
            )
            .with_constraint("pg_kernel");
        }
    }
    map_rpc_err(op, error)
}

/// 归类单个内核 `SQLSTATE`；非内核错误返回 `None`。
fn map_kernel_sqlstate(op: &str, state: &str, detail: Option<&str>) -> Option<FsError> {
    if let Some(code) = ErrorCode::from_pg_sqlstate(state) {
        return Some(
            detail
                .and_then(|detail| FsError::from_json_line(detail).ok())
                .unwrap_or_else(|| {
                    FsError::new(
                        code,
                        format!("{op}: kernel returned malformed error detail"),
                    )
                }),
        );
    }
    if state == "57014" {
        return Some(
            FsError::new(
                ErrorCode::Timeout,
                format!("{op}: database query timed out"),
            )
            .with_retryable(true),
        );
    }
    None
}

/// 把 sqlx 错误映射为 `FsError`。
///
/// - 唯一约束冲突 → `already_exists`（含约束名，供宿主调试）
/// - 外键约束 → `constraint_violation`（归入 `WrongKind` 之外的非法操作，见契约 §4）
/// - 连接/超时等瞬态 → `backend`（默认 retryable=true）
/// - 其余 → `backend`（保守可重试，由调用方决定是否覆盖）
#[must_use]
pub fn map_db_err(op: &str, e: &sqlx::Error) -> FsError {
    let msg = e.to_string();
    if let Some(database) = e.as_database_error() {
        let constraint = database.constraint().map(str::to_string);
        let with_constraint = |error: FsError| match constraint.as_deref() {
            Some(name) => error.with_constraint(name),
            None => error,
        };
        if database.is_unique_violation() {
            return with_constraint(
                FsError::new(ErrorCode::AlreadyExists, format!("{op}: {msg}"))
                    .with_retryable(false),
            );
        }
        if database.is_foreign_key_violation() {
            return with_constraint(
                FsError::new(ErrorCode::WrongKind, format!("{op}: {msg}"))
                    .with_hint("referenced parent does not exist or is deleted")
                    .with_retryable(false),
            );
        }
        if matches!(
            database.kind(),
            sqlx::error::ErrorKind::NotNullViolation | sqlx::error::ErrorKind::CheckViolation
        ) {
            return with_constraint(
                FsError::new(ErrorCode::InvalidInput, format!("{op}: {msg}")).with_retryable(false),
            );
        }
    }
    FsError::new(ErrorCode::Backend, format!("{op}: {msg}")).with_retryable(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_detail_is_restored_without_loss() {
        let detail = FsError::new(ErrorCode::NotFound, "path not found: /missing.md")
            .with_hint("list the parent directory")
            .with_path("/missing.md")
            .with_constraint("workspace_path")
            .with_retryable(false)
            .to_json_line();
        let mapped = map_kernel_sqlstate("op_resolve_path", "P0101", Some(&detail))
            .expect("kernel state must map");
        assert_eq!(mapped.code, ErrorCode::NotFound);
        assert_eq!(mapped.message, "path not found: /missing.md");
        assert_eq!(mapped.path.as_deref(), Some("/missing.md"));
        assert_eq!(mapped.constraint.as_deref(), Some("workspace_path"));
        assert_eq!(mapped.hint.as_deref(), Some("list the parent directory"));
        assert!(!mapped.retryable);
    }

    #[test]
    fn malformed_or_missing_detail_falls_back_to_a_redacted_error() {
        let missing = map_kernel_sqlstate("op_find", "P0111", None).expect("state maps");
        assert_eq!(missing.code, ErrorCode::QuotaExceeded);
        assert!(missing.message.contains("malformed error detail"));
        assert!(!missing.message.contains("P0111"));

        let malformed =
            map_kernel_sqlstate("op_find", "P0111", Some("not-json")).expect("state maps");
        assert_eq!(malformed.code, ErrorCode::QuotaExceeded);
        assert!(malformed.message.contains("malformed error detail"));
        assert!(!malformed.message.contains("not-json"));
    }

    #[test]
    fn statement_timeout_maps_to_a_retryable_timeout() {
        let mapped = map_kernel_sqlstate("op_grep", "57014", None).expect("timeout maps");
        assert_eq!(mapped.code, ErrorCode::Timeout);
        assert!(mapped.retryable);
    }

    #[test]
    fn native_sqlstates_do_not_claim_a_kernel_code() {
        assert!(map_kernel_sqlstate("op", "42501", None).is_none());
        assert!(map_kernel_sqlstate("op", "40P01", None).is_none());
        assert!(map_kernel_sqlstate("op", "P0199", None).is_none());
    }
}
