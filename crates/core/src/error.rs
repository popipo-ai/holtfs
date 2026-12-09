//! 结构化错误体系（anchor spec §8 差异化要点）。
//!
//! `FsError` 是三层 API 的公共契约：L0 ops、L1 语义接口、L2 shell 共享同一套
//! 错误形状。agent 面向的错误必须可机器解析——单行 JSON 序列化供 shell 的
//! stderr 通道使用（见 [`FsError::to_json_line`]）。

use std::fmt;

use serde::{Deserialize, Serialize};

/// 稳定的机器可读错误码。这是 API 契约的一部分——新增错误码是 additive 变更，
/// 删除/重命名是 breaking。serde 表示为 snake_case 字符串。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorCode {
    /// 路径或节点不存在。
    NotFound,
    /// 同名同级节点已存在（唯一约束）。
    AlreadyExists,
    /// CAS 冲突：`base_revision_id` 与当前版本不一致。
    Conflict,
    /// 同一幂等键携带了不同的请求指纹。
    IdempotencyConflict,
    /// 宿主事务连接的方言与 adapter 方言不匹配。
    DialectMismatch,
    /// 后端不支持该能力（如 memory/local-fs 的 presign）。
    Unsupported,
    /// Shell 语法合法，但不在 HoltFS 的受限执行面内。
    UnsupportedSyntax,
    /// 路径非法（相对路径、空段、`.`、`..`、NUL、超长段等）。
    InvalidPath,
    /// 非法参数（超出路径本身，如非法 glob、size 超限）。
    InvalidInput,
    /// 对目录做了文件操作，或反之。
    WrongKind,
    /// 删除非空目录且未指定 recursive。
    NotEmpty,
    /// 读文件时目标为目录。
    IsDirectory,
    /// 超过配额（max_file_size / max_nodes_per_workspace 等）。
    QuotaExceeded,
    /// A bounded operation exceeded its configured deadline.
    Timeout,
    /// 上游 DB / 对象存储错误。
    Backend,
    /// schema 契约缺失（未迁移；runtime 的只读检查不可关闭）。
    SchemaMissing,
    /// schema 契约版本低于运行时下限。
    SchemaVersionTooOld,
    /// `DbLayout` 配置或物理标识符非法（mode/闭包完备性/identifier 文法）。
    LayoutInvalid,
    /// bound 表的物理形状、约束、权限或 layout fingerprint 不符合逻辑契约。
    LayoutContractViolation,
    /// 未分类内部错误。
    Internal,
}

impl ErrorCode {
    /// 机器可读的稳定字符串形式（snake_case）。
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::AlreadyExists => "already_exists",
            Self::Conflict => "conflict",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::DialectMismatch => "dialect_mismatch",
            Self::Unsupported => "unsupported",
            Self::UnsupportedSyntax => "unsupported_syntax",
            Self::InvalidPath => "invalid_path",
            Self::InvalidInput => "invalid_input",
            Self::WrongKind => "wrong_kind",
            Self::NotEmpty => "not_empty",
            Self::IsDirectory => "is_directory",
            Self::QuotaExceeded => "quota_exceeded",
            Self::Timeout => "timeout",
            Self::Backend => "backend",
            Self::SchemaMissing => "schema_missing",
            Self::SchemaVersionTooOld => "schema_version_too_old",
            Self::LayoutInvalid => "layout_invalid",
            Self::LayoutContractViolation => "layout_contract_violation",
            Self::Internal => "internal",
        }
    }

    /// 默认的 retryable 语义：后端瞬态错误可重试，其余一律不可。
    /// 调用方可在构造时覆盖（见 [`FsError::with_retryable`]）。
    #[must_use]
    pub fn default_retryable(&self) -> bool {
        matches!(self, Self::Backend | Self::Timeout)
    }

    /// PostgreSQL 静态函数内核使用的自定义 `SQLSTATE`（`P0101..=P0120`；0024 §5.1）。
    ///
    /// 与 [`Self::from_pg_sqlstate`] 构成穷尽双射：新增 [`ErrorCode`] variant 时
    /// 编译期强制同步此处，并由单测钉死双射与区间不变量。
    #[must_use]
    pub const fn pg_sqlstate(self) -> &'static str {
        match self {
            Self::NotFound => "P0101",
            Self::AlreadyExists => "P0102",
            Self::Conflict => "P0103",
            Self::IdempotencyConflict => "P0104",
            Self::Unsupported => "P0105",
            Self::UnsupportedSyntax => "P0106",
            Self::InvalidInput => "P0107",
            Self::InvalidPath => "P0108",
            Self::WrongKind => "P0109",
            Self::NotEmpty => "P0110",
            Self::QuotaExceeded => "P0111",
            Self::IsDirectory => "P0112",
            Self::Timeout => "P0113",
            Self::Backend => "P0114",
            Self::DialectMismatch => "P0115",
            Self::SchemaMissing => "P0116",
            Self::SchemaVersionTooOld => "P0117",
            Self::LayoutInvalid => "P0118",
            Self::LayoutContractViolation => "P0119",
            Self::Internal => "P0120",
        }
    }

    /// 从 PostgreSQL 静态函数内核的自定义 `SQLSTATE` 反向解析 [`ErrorCode`]。
    #[must_use]
    pub fn from_pg_sqlstate(state: &str) -> Option<Self> {
        match state {
            "P0101" => Some(Self::NotFound),
            "P0102" => Some(Self::AlreadyExists),
            "P0103" => Some(Self::Conflict),
            "P0104" => Some(Self::IdempotencyConflict),
            "P0105" => Some(Self::Unsupported),
            "P0106" => Some(Self::UnsupportedSyntax),
            "P0107" => Some(Self::InvalidInput),
            "P0108" => Some(Self::InvalidPath),
            "P0109" => Some(Self::WrongKind),
            "P0110" => Some(Self::NotEmpty),
            "P0111" => Some(Self::QuotaExceeded),
            "P0112" => Some(Self::IsDirectory),
            "P0113" => Some(Self::Timeout),
            "P0114" => Some(Self::Backend),
            "P0115" => Some(Self::DialectMismatch),
            "P0116" => Some(Self::SchemaMissing),
            "P0117" => Some(Self::SchemaVersionTooOld),
            "P0118" => Some(Self::LayoutInvalid),
            "P0119" => Some(Self::LayoutContractViolation),
            "P0120" => Some(Self::Internal),
            _ => None,
        }
    }

    /// 全量稳定错误码枚举，供编译器/一致性测试作为单一事实源遍历。
    pub const ALL: [Self; 20] = [
        Self::NotFound,
        Self::AlreadyExists,
        Self::Conflict,
        Self::IdempotencyConflict,
        Self::DialectMismatch,
        Self::Unsupported,
        Self::UnsupportedSyntax,
        Self::InvalidPath,
        Self::InvalidInput,
        Self::WrongKind,
        Self::NotEmpty,
        Self::IsDirectory,
        Self::QuotaExceeded,
        Self::Timeout,
        Self::Backend,
        Self::SchemaMissing,
        Self::SchemaVersionTooOld,
        Self::LayoutInvalid,
        Self::LayoutContractViolation,
        Self::Internal,
    ];

    /// 每个 code 的默认教学 hint（R10/0012-G5）：指名规则 + 纠正动作。
    /// `FsError::new` 自动携带；构造点可用 `with_hint` 覆盖为更具体的指引。
    /// 文档对照表见 `docs/errors.md`（新增 code 必须同步，有一致性测试）。
    #[must_use]
    pub fn default_hint(&self) -> &'static str {
        match self {
            Self::NotFound => {
                "check the path, or list the parent directory to discover available entries"
            }
            Self::AlreadyExists => {
                "choose a different name, or remove/restore the existing entry first"
            }
            Self::Conflict => {
                "the entry changed underneath you; re-read the current revision and retry with the \
                 fresh base_revision_id"
            }
            Self::IdempotencyConflict => {
                "this idempotency key was used for a different request; replay with the exact same \
                 request or pick a fresh key"
            }
            Self::DialectMismatch => {
                "the transaction handle belongs to a different database dialect; pass the \
                 dereferenced host connection (`&mut *tx`) matching this adapter"
            }
            Self::Unsupported => {
                "this backend does not advertise the capability; check capabilities() and pick a \
                 supported backend or operation"
            }
            Self::UnsupportedSyntax => {
                "this syntax is outside the supported shell subset; check the documented grammar \
                 and simplify the command"
            }
            Self::InvalidPath => {
                "paths must be absolute and canonical: no `.`/`..` segments, NUL, or control \
                 characters"
            }
            Self::InvalidInput => {
                "an argument is invalid; check the documented command/API shape and limits"
            }
            Self::WrongKind => {
                "the operation targets the wrong entry kind (file vs directory); stat or list it \
                 first"
            }
            Self::NotEmpty => {
                "the directory is not empty; remove it recursively (rm -r / recursive=true)"
            }
            Self::IsDirectory => {
                "the target is a directory; list it instead of reading it as a file"
            }
            Self::QuotaExceeded => {
                "a configured limit was exceeded; the constraint field names which one—narrow the \
                 operation or raise that limit"
            }
            Self::Timeout => {
                "the operation exceeded its configured deadline; narrow the scope or raise the \
                 timeout"
            }
            Self::Backend => {
                "transient backend failure; safe to retry—if it persists, check DB/storage health \
                 (e.g. holtfs doctor)"
            }
            Self::SchemaMissing => {
                "the HoltFS schema is not provisioned; run `holtfs migrate up` or provision the \
                 contract tables"
            }
            Self::SchemaVersionTooOld => {
                "the schema is older than this runtime requires; run `holtfs migrate up`"
            }
            Self::LayoutInvalid => {
                "the DbLayout config is invalid; check the constraint field for the offending \
                 path—identifiers must be valid PostgreSQL names, file_graph bindings must cover \
                 all three tables, and bound mode requires PostgreSQL"
            }
            Self::LayoutContractViolation => {
                "a bound table violates the logical contract (shape, constraints, privileges, or \
                 layout fingerprint); run `holtfs doctor` for the exact table/column, or re-claim \
                 the intended layout with `holtfs migrate up`"
            }
            Self::Internal => {
                "unexpected internal error; retry once, then report with the failing operation \
                 context"
            }
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// HoltFS 的结构化错误。
///
/// agent 面向的序列化形状（单行 JSON）：
/// `{"code":"not_found","message":"...","hint":"...","path":"...","retryable":false}`
///
/// - `message`：人类可读、面向 agent 的事实陈述。
/// - `hint`：自纠正提示（"use `ls /` to discover available paths"）——L2 差异化要点。
/// - `path`：相关工作区路径（若有）。
/// - `constraint`：被违反的 DB 约束名（若有，供宿主调试）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
#[non_exhaustive]
pub struct FsError {
    /// 稳定机器码。
    pub code: ErrorCode,
    /// 事实陈述（agent 可读）。
    pub message: String,
    /// 自纠正提示（可选但强烈建议）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// 相关工作区路径（可选）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 被违反的 DB 约束（可选，面向宿主调试）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constraint: Option<String>,
    /// 是否可重试。
    pub retryable: bool,
}

impl FsError {
    /// 构造一个错误；`retryable` 取错误码默认值。
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: Some(code.default_hint().to_string()),
            path: None,
            constraint: None,
            retryable: code.default_retryable(),
        }
    }

    /// 附自纠正提示。
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// 附工作区路径。
    #[must_use]
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// 附 DB 约束名。
    #[must_use]
    pub fn with_constraint(mut self, constraint: impl Into<String>) -> Self {
        self.constraint = Some(constraint.into());
        self
    }

    /// 覆盖默认 retryable。
    #[must_use]
    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    /// `not_found` 快捷构造。
    #[must_use]
    pub fn not_found(path: impl Into<String>) -> Self {
        let path = path.into();
        Self::new(ErrorCode::NotFound, format!("path not found: {path}"))
            .with_path(path)
            .with_hint("use `ls` on the parent directory to discover available entries")
    }

    /// `already_exists` 快捷构造。
    #[must_use]
    pub fn already_exists(path: impl Into<String>) -> Self {
        let path = path.into();
        Self::new(
            ErrorCode::AlreadyExists,
            format!("path already exists: {path}"),
        )
        .with_path(path)
        .with_hint("choose a different name, or `rm` the existing entry first")
    }

    /// `unsupported` 快捷构造（能力缺失，如 memory/local 后端的 presign）。
    #[must_use]
    pub fn unsupported(what: impl Into<String>, backend: impl Into<String>) -> Self {
        let what = what.into();
        Self::new(
            ErrorCode::Unsupported,
            format!("{what} is not supported by this backend"),
        )
        .with_hint(format!(
            "backend `{}` does not advertise this capability; check `capabilities()` first",
            backend.into()
        ))
    }

    /// current_only 档位的 `unsupported` 快捷构造（0019 §4）：显式 CAS base、
    /// undo/history 等在 revision 链缺席的 layout 上不可用。
    ///
    /// hint 指名档位并指向 `capabilities()`——agent 据此在调用前降级。L1 门禁
    ///（`fs.rs`/`lifecycle.rs`）与 adapter 兜底（`holtfs-db`）共用同一文案。
    #[must_use]
    pub fn current_only_unsupported(what: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::Unsupported,
            format!(
                "{} is not available: this workspace's layout has no revision chain",
                what.into()
            ),
        )
        .with_hint(
            "the layout's revision_chain is current_only; check capabilities() and use \
             current-content operations (no base_revision_id, no undo) instead",
        )
    }

    /// `conflict` 快捷构造（CAS 版本不匹配）。
    #[must_use]
    pub fn conflict(path: impl Into<String>, detail: impl Into<String>) -> Self {
        let path = path.into();
        Self::new(
            ErrorCode::Conflict,
            format!("version conflict on {path}: {}", detail.into()),
        )
        .with_path(path)
        .with_hint("re-read the current revision and retry with the fresh base_revision_id")
    }

    /// `idempotency_conflict` 快捷构造（同键异指纹）。
    #[must_use]
    pub fn idempotency_conflict(key: impl Into<String>) -> Self {
        let key = key.into();
        Self::new(
            ErrorCode::IdempotencyConflict,
            format!("idempotency key reused with a different request: {key}"),
        )
        .with_hint(
            "use a fresh idempotency key for a different request, or reuse the exact same one to \
             replay",
        )
    }

    /// `dialect_mismatch` 快捷构造（宿主事务连接方言 ≠ adapter 方言）。
    #[must_use]
    pub fn dialect_mismatch(expected: crate::types::Dialect, actual: &str) -> Self {
        Self::new(
            ErrorCode::DialectMismatch,
            format!(
                "dialect mismatch: adapter expects {} connection, received {actual} connection",
                expected.as_str()
            ),
        )
        .with_hint(
            "pass a transaction connection matching the adapter's dialect (see OpCtx::in_host_tx)",
        )
    }

    /// 序列化为单行 JSON（L2 shell 的 stderr 通道格式）。
    ///
    /// serde_json 序列化该结构保证单行（字段值内的换行会被转义）。
    #[must_use]
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            r#"{"code":"internal","message":"error serialization failed","retryable":false}"#
                .to_string()
        })
    }

    /// 从单行 JSON 解析（供 SDK/CLI 反序列化）。
    pub fn from_json_line(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line)
    }
}

// thiserror 提供了 Display/Error；以下是手写的 Display 细节由 `#[error(...)]` 模板表达，
// hint/path 不进入 Display（它们属于结构化通道）。

#[cfg(test)]
mod tests {
    use super::*;

    /// 新增 `ErrorCode` variant 时必须同步两处：本数组与 `docs/errors.md` 对照表。
    /// 下方两个一致性测试会拦截遗漏。
    const ALL_CODES: [ErrorCode; 20] = [
        ErrorCode::NotFound,
        ErrorCode::AlreadyExists,
        ErrorCode::Conflict,
        ErrorCode::IdempotencyConflict,
        ErrorCode::DialectMismatch,
        ErrorCode::Unsupported,
        ErrorCode::UnsupportedSyntax,
        ErrorCode::InvalidPath,
        ErrorCode::InvalidInput,
        ErrorCode::WrongKind,
        ErrorCode::NotEmpty,
        ErrorCode::IsDirectory,
        ErrorCode::QuotaExceeded,
        ErrorCode::Timeout,
        ErrorCode::Backend,
        ErrorCode::SchemaMissing,
        ErrorCode::SchemaVersionTooOld,
        ErrorCode::LayoutInvalid,
        ErrorCode::LayoutContractViolation,
        ErrorCode::Internal,
    ];

    #[test]
    fn docs_table_covers_all_error_codes() {
        const DOCS: &str = include_str!("../../../docs/errors.md");
        const SKILL: &str = include_str!("../../../skills/holtfs/errors.md");
        for code in ALL_CODES {
            let anchor = format!("`{}`", code.as_str());
            assert!(
                DOCS.contains(&anchor),
                "docs/errors.md is missing a row for `{}`",
                code.as_str()
            );
            assert!(
                SKILL.contains(&anchor),
                "skills/holtfs/errors.md is missing a play for `{}`",
                code.as_str()
            );
        }
        // 反向：表中的每个 code 必须能反序列化为真实 variant（防文档写了不存在的 code）
        for doc in [DOCS, SKILL] {
            for line in doc.lines().filter(|line| line.starts_with("| `")) {
                let token = line
                    .split('`')
                    .nth(1)
                    .expect("table row must start with a backticked code");
                let json = format!("\"{token}\"");
                serde_json::from_str::<ErrorCode>(&json)
                    .unwrap_or_else(|_| panic!("error table lists unknown code `{token}`"));
            }
        }
    }

    #[test]
    fn every_code_carries_a_teaching_hint_by_default() {
        for code in ALL_CODES {
            let error = FsError::new(code, "probe message");
            let hint = error
                .hint
                .as_deref()
                .expect("default hint must exist for every code");
            assert!(
                hint.len() >= 20,
                "hint for `{}` is too thin to teach: {hint}",
                code.as_str()
            );
            let lower = hint.to_lowercase();
            assert!(
                !lower.contains("contact your administrator") && !lower.contains("contact admin"),
                "hint for `{}` must name the rule and the remedy, not deflect",
                code.as_str()
            );
        }
    }

    #[test]
    fn json_line_is_single_line_and_roundtrips() {
        let err = FsError::not_found("/notes/missing.md");
        let line = err.to_json_line();
        assert!(
            !line.contains('\n'),
            "json line must not contain newline: {line}"
        );
        let back = FsError::from_json_line(&line).expect("roundtrip");
        assert_eq!(back.code, ErrorCode::NotFound);
        assert_eq!(back.path.as_deref(), Some("/notes/missing.md"));
        assert!(back.hint.is_some());
        assert!(!back.retryable);
    }

    #[test]
    fn json_shape_snapshot() {
        let err = FsError::new(ErrorCode::Conflict, "base revision mismatch")
            .with_hint("re-read the file and retry")
            .with_path("/a/b.md")
            .with_retryable(true);
        let line = err.to_json_line();
        let expected = "{\"code\":\"conflict\",\"message\":\"base revision \
                        mismatch\",\"hint\":\"re-read the file and \
                        retry\",\"path\":\"/a/b.md\",\"retryable\":true}";
        assert_eq!(line, expected);
    }

    #[test]
    fn json_skips_absent_optionals() {
        // hint 由 default_hint 恒携带；path/constraint 缺省时不序列化
        let err = FsError::new(ErrorCode::Backend, "storage probe failed");
        let line = err.to_json_line();
        assert!(!line.contains("\"path\""), "absent path serialized: {line}");
        assert!(
            !line.contains("\"constraint\""),
            "absent constraint serialized: {line}"
        );
        assert!(line.contains("\"hint\""), "default hint missing: {line}");
    }

    #[test]
    fn unsupported_syntax_json_shape_is_stable() {
        let line = FsError::new(
            ErrorCode::UnsupportedSyntax,
            "parameter expansion is not supported",
        )
        .with_hint("pass the expanded value as a literal argument")
        .to_json_line();
        assert_eq!(
            line,
            "{\"code\":\"unsupported_syntax\",\"message\":\"parameter expansion is not \
             supported\",\"hint\":\"pass the expanded value as a literal \
             argument\",\"retryable\":false}"
        );
    }

    #[test]
    fn codes_are_snake_case() {
        assert_eq!(
            ErrorCode::IdempotencyConflict.as_str(),
            "idempotency_conflict"
        );
        assert_eq!(ErrorCode::DialectMismatch.as_str(), "dialect_mismatch");
        assert_eq!(ErrorCode::UnsupportedSyntax.as_str(), "unsupported_syntax");
        assert_eq!(ErrorCode::NotFound.to_string(), "not_found");
    }

    #[test]
    fn pg_sqlstate_mapping_is_bijective_and_in_reserved_range() {
        let mut seen = std::collections::BTreeSet::new();
        for code in ErrorCode::ALL {
            let state = code.pg_sqlstate();
            assert!(
                state.starts_with("P01") && state.len() == 5,
                "SQLSTATE `{state}` for `{code}` must be in P01xx"
            );
            assert!(
                seen.insert(state),
                "duplicate SQLSTATE `{state}` for `{code}`"
            );
            assert_eq!(
                ErrorCode::from_pg_sqlstate(state),
                Some(code),
                "roundtrip failed for `{code}` -> `{state}`"
            );
        }
        assert_eq!(seen.len(), ALL_CODES.len());
        assert_eq!(ErrorCode::from_pg_sqlstate("P0199"), None);
        assert_eq!(ErrorCode::from_pg_sqlstate("42501"), None);
    }

    #[test]
    fn serialization_never_panics_on_weird_content() {
        let err = FsError::new(ErrorCode::Internal, "line1\nline2\0nul");
        let line = err.to_json_line();
        assert!(!line.contains('\n'));
        let back = FsError::from_json_line(&line).expect("roundtrip");
        assert_eq!(back.message, "line1\nline2\0nul");
    }
}
