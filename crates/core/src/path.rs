//! 路径边界（AGENTS.md「reject, don't sanitize」+ 路径穿越零容忍）。
//!
//! `WorkspacePath` 是验证型 newtype：**解析即验证**——构造时拒绝一切非法形态
//! （相对路径、空段、`.`、`..`、NUL、斜杠后缀、超长段），构造成功的值天然合法，
//! 之后所有层无需再检查。这与 just-bash `IFileSystem` 契约的 clamp 语义不冲突：
//! clamp 是 sdk-node 适配层（P4）在调用 core **之前**做的规整，core 自身永远拒绝。

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as DeError};

use crate::error::{ErrorCode, FsError};

/// 单段名的最大字符数（与契约 `nodes.name` CHECK 一致）。
pub const MAX_SEGMENT_LEN: usize = 255;

/// 校验 `find` 使用的 basename glob。
///
/// P1 只支持 `find -name` 语义：pattern 匹配后代节点的单个 basename，`*` 与 `?`
/// 为通配符，`/`、NUL 和空 pattern 拒绝。
pub fn validate_name_glob(glob: &str) -> Result<(), FsError> {
    if glob.is_empty() || glob.contains('/') || glob.contains('\0') {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("invalid basename glob: {glob:?}"),
        )
        .with_hint("use a non-empty find -name pattern without / or NUL"));
    }
    Ok(())
}

/// 工作区绝对路径的验证型表示。
///
/// 不变量（构造即保证）：
/// - 以 `/` 开头（workspace 根为 `/`）
/// - 无空段（无 `//`）、无 `.` 段、无 `..` 段、无 NUL
/// - 不以 `/` 结尾（根 `/` 除外）
/// - 每段 ≤ 255 个 Unicode 标量值，段内无 `/`
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorkspacePath(String);

impl WorkspacePath {
    /// 解析并验证。拒绝一切非规范形态（不做规整化——规整是上层的事）。
    pub fn new(input: &str) -> Result<Self, FsError> {
        if input.is_empty() {
            return Err(Self::reject(
                input,
                "path is empty",
                "use `/` for the workspace root",
            ));
        }
        if !input.starts_with('/') {
            return Err(Self::reject(
                input,
                "path is relative",
                "paths must be workspace-absolute, starting with `/`",
            ));
        }
        if input.contains('\0') {
            return Err(Self::reject(
                input,
                "path contains a NUL byte",
                "remove NUL bytes",
            ));
        }
        if input.len() > 1 && input.ends_with('/') {
            return Err(Self::reject(
                input,
                "path has a trailing `/`",
                "drop the trailing slash: use `/a/b`, not `/a/b/`",
            ));
        }
        if input != "/" {
            for seg in input.split('/').skip(1) {
                if seg.is_empty() {
                    return Err(Self::reject(
                        input,
                        "path contains an empty segment",
                        "remove duplicate `/` separators",
                    ));
                }
                if seg == "." || seg == ".." {
                    return Err(Self::reject(
                        input,
                        "path contains `.` or `..`",
                        "`.` and `..` segments are rejected, not normalized; resolve them before \
                         calling",
                    ));
                }
                // 契约 CHECK 用 length(name)（字符数），此处用 chars().count() 对齐——
                // 100 字符的 CJK 名（300 字节）在两侧都应合法。
                if seg.chars().count() > MAX_SEGMENT_LEN {
                    return Err(Self::reject(
                        input,
                        format!("segment exceeds {MAX_SEGMENT_LEN} characters"),
                        "shorten the file or directory name",
                    ));
                }
            }
        }
        Ok(Self(input.to_string()))
    }

    fn reject(input: &str, message: impl Into<String>, hint: impl Into<String>) -> FsError {
        FsError::new(ErrorCode::InvalidPath, message)
            .with_path(if input.is_empty() {
                "<empty>".to_string()
            } else {
                input.to_string()
            })
            .with_hint(hint)
    }

    /// 根路径 `/`。
    #[must_use]
    pub fn root() -> Self {
        Self("/".to_string())
    }

    /// 是否根路径。
    #[must_use]
    pub fn is_root(&self) -> bool {
        self.0 == "/"
    }

    /// 字符串形式（`/` 开头）。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 段迭代器（根路径产生零段）。
    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/').skip(1).filter(|s| !s.is_empty())
    }

    /// 叶名（根路径为 `None`）。
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.segments().last()
    }

    /// 父路径（根的父路径为 `None`）。
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        if self.is_root() {
            return None;
        }
        let segs: Vec<&str> = self.segments().collect();
        if segs.len() == 1 {
            return Some(Self::root());
        }
        let parent_len = segs.len().checked_sub(1)?;
        let parent = segs.get(..parent_len)?;
        Some(Self(format!("/{}", parent.join("/"))))
    }

    /// 追加一段（子路径）。段名校验沿用同一套规则。
    pub fn join(&self, segment: &str) -> Result<Self, FsError> {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains('/')
            || segment.contains('\0')
            || segment.chars().count() > MAX_SEGMENT_LEN
        // 与契约 length(name) 对齐（字符数）
        {
            return Err(FsError::new(
                ErrorCode::InvalidPath,
                format!("invalid segment: {segment:?}"),
            )
            .with_hint(
                "segments must be non-empty, contain no `/` or NUL, and not be `.` or `..`",
            ));
        }
        if self.is_root() {
            Ok(Self(format!("/{segment}")))
        } else {
            Ok(Self(format!("{}/{segment}", self.0)))
        }
    }
}

impl fmt::Display for WorkspacePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<&str> for WorkspacePath {
    type Error = FsError;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<String> for WorkspacePath {
    type Error = FsError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(&value)
    }
}

impl FromStr for WorkspacePath {
    type Err = FsError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl AsRef<str> for WorkspacePath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Serialize for WorkspacePath {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for WorkspacePath {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::new(&s).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_canonical_paths() {
        for p in ["/", "/a", "/a/b/c.md", "/notes/2026/plan.md", "/a-b_c.d/e"] {
            assert!(WorkspacePath::new(p).is_ok(), "should accept {p}");
        }
    }

    #[test]
    fn rejects_relative() {
        for p in ["", "a", "a/b.md", "./a", "../a"] {
            let err = WorkspacePath::new(p).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidPath, "path {p:?}");
        }
    }

    #[test]
    fn rejects_empty_segments_and_trailing_slash() {
        for p in ["//", "/a//b", "/a/", "/a/b/"] {
            assert!(WorkspacePath::new(p).is_err(), "should reject {p}");
        }
    }

    #[test]
    fn rejects_dot_segments_anywhere() {
        for p in ["/.", "/..", "/a/./b", "/a/../b", "/a/b/.."] {
            let err = WorkspacePath::new(p).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidPath, "path {p:?}");
            assert!(err.hint.is_some());
        }
    }

    #[test]
    fn rejects_nul() {
        assert!(WorkspacePath::new("/a\0b").is_err());
    }

    #[test]
    fn rejects_overlong_segment() {
        let long = format!("/{}", "x".repeat(MAX_SEGMENT_LEN + 1));
        assert!(WorkspacePath::new(&long).is_err());
        let ok = format!("/{}", "x".repeat(MAX_SEGMENT_LEN));
        assert!(WorkspacePath::new(&ok).is_ok());
    }

    #[test]
    fn basename_glob_boundary() {
        for valid in ["*", "*.md", "file?.txt", "[literal]"] {
            assert!(validate_name_glob(valid).is_ok(), "valid glob {valid:?}");
        }
        for invalid in ["", "dir/*.md", "nul\0glob"] {
            let error = validate_name_glob(invalid).expect_err("invalid glob must fail");
            assert_eq!(error.code, ErrorCode::InvalidInput);
        }
    }

    #[test]
    fn structural_accessors() {
        let root = WorkspacePath::root();
        assert!(root.is_root());
        assert_eq!(root.name(), None);
        assert_eq!(root.parent(), None);
        assert_eq!(root.segments().count(), 0);

        let p = WorkspacePath::new("/a/b/c.md").unwrap();
        assert_eq!(p.name(), Some("c.md"));
        assert_eq!(p.parent().unwrap().as_str(), "/a/b");
        assert_eq!(p.segments().collect::<Vec<_>>(), ["a", "b", "c.md"]);

        let top = WorkspacePath::new("/a").unwrap();
        assert_eq!(top.parent().unwrap().as_str(), "/");
    }

    #[test]
    fn join_builds_valid_children() {
        let root = WorkspacePath::root();
        assert_eq!(root.join("a").unwrap().as_str(), "/a");
        let p = WorkspacePath::new("/a/b").unwrap();
        assert_eq!(p.join("c.md").unwrap().as_str(), "/a/b/c.md");
        for bad in ["", ".", "..", "x/y", "x\0y"] {
            assert!(p.join(bad).is_err(), "should reject segment {bad:?}");
        }
    }

    #[test]
    fn serde_roundtrip_validates() {
        let p = WorkspacePath::new("/a/b").unwrap();
        let json = serde_json::to_string(&p).unwrap();
        assert_eq!(json, "\"/a/b\"");
        let back: WorkspacePath = serde_json::from_str(&json).unwrap();
        assert_eq!(back, p);
        assert!(serde_json::from_str::<WorkspacePath>("\"a/b\"").is_err());
    }

    #[test]
    fn error_is_agent_parseable_json() {
        let err = WorkspacePath::new("/a/../b").unwrap_err();
        let line = err.to_json_line();
        assert!(line.contains("\"invalid_path\""));
        assert!(line.contains("\"hint\""));
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::*;

    // 路径边界是安全边界（路径穿越零容忍）——用 proptest 钉住不变量而非枚举用例。
    proptest! {
        /// 接受 ⇒ 全部规范不变量成立。
        #[test]
        fn accepted_paths_are_canonical(
            segments in proptest::collection::vec(
                "[a-zA-Z0-9][a-zA-Z0-9._-]{0,20}", 1..5
            )
        ) {
            let input = format!("/{}", segments.join("/"));
            let p = WorkspacePath::new(&input).expect("canonical input must parse");
            // 不变量：以 / 开头、无空段、无 . 或 ..、无 NUL、不以 / 结尾
            let s = p.as_str();
            prop_assert!(s.starts_with('/'));
            prop_assert!(!s.ends_with('/') || s == "/");
            prop_assert!(s.split('/').skip(1).all(|seg| !seg.is_empty() && seg != "." && seg != ".."));
            prop_assert!(!s.contains('\0'));
            prop_assert!(s.split('/').skip(1).all(|seg| seg.chars().count() <= MAX_SEGMENT_LEN));
            // serde 往返保持值
            let json = serde_json::to_string(&p).unwrap();
            let back: WorkspacePath = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(back, p);
        }

        /// 含 `..` 或 `.` 段的输入一律拒绝。
        #[test]
        fn dot_segments_always_rejected(
            before in proptest::collection::vec("[a-z]{1,5}", 0..3),
            dot in proptest::sample::select(vec![".", ".."]),
            after in proptest::collection::vec("[a-z]{1,5}", 0..3),
        ) {
            let mut segs = before.clone();
            segs.push(dot.to_string());
            segs.extend(after);
            let input = format!("/{}", segs.join("/"));
            prop_assert!(WorkspacePath::new(&input).is_err(), "must reject {input:?}");
        }
    }
}
