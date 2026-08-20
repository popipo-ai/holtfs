//! holtfs-db 的错误映射：把 sqlx/驱动错误归类为结构化 `FsError`。
//!
//! 原则（AGENTS.md）：边界处映射，错误码面向 agent 稳定；完整 cause 进
//! `message`（面向宿主日志），agent 面向的 `hint` 单独给。

use holtfs_core::{ErrorCode, FsError};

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
