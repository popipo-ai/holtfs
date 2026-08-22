//! 路径边界（AGENTS.md「reject, don't sanitize」+ 路径穿越零容忍）。
//!
//! `WorkspacePath` 是验证型 newtype：**解析即验证**——构造时拒绝一切非法形态
//! （相对路径、空段、`.`、`..`、NUL、斜杠后缀、超长段），构造成功的值天然合法，
//! 之后所有层无需再检查。sdk-node 的 just-bash `IFileSystem` 适配层对越根 `..`
//! 同样**拒绝**（不 clamp），与 core 语义一致；不得在调用 core 前把越界路径规整掉。

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as DeError};

use crate::error::{ErrorCode, FsError};

/// 单段名的最大字符数（与契约 `nodes.name` CHECK 一致）。
pub const MAX_SEGMENT_LEN: usize = 255;

/// 校验 `find` 使用的 basename glob。
///
/// P1 只支持 `find -name` 语义：pattern 匹配后代节点的单个 basename，`*` 与 `?`
/// 为通配符，`/`、控制字符和空 pattern 拒绝。控制字符在 INV-1 下不可能出现在
/// 任何 basename 中，接受它等于承诺一个永不命中的语义。
pub fn validate_name_glob(glob: &str) -> Result<(), FsError> {
    if glob.is_empty() || glob.contains('/') || glob.chars().any(char::is_control) {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            format!("invalid basename glob: {glob:?}"),
        )
        .with_hint("use a non-empty find -name pattern without / or control characters")
        .with_constraint("name_glob"));
    }
    Ok(())
}

/// 工作区绝对路径的验证型表示。
///
/// 不变量（构造即保证）：
/// - 以 `/` 开头（workspace 根为 `/`）
/// - 无空段（无 `//`）、无 `.` 段、无 `..` 段
/// - 无 Unicode `Cc` 控制字符（含 NUL、`\n`、`\t`、DEL、C1）
/// - 不以 `/` 结尾（根 `/` 除外）
/// - 每段 ≤ 255 个 Unicode 标量值，段内无 `/`
///
/// 控制字符的拒绝承载 INV-1（元数据完整性，`specs/feat/0009` §4.1）：路径会被
/// 渲染进 `ls -l` / `stat` / `find` / `log` 的行与 TSV 字段，含 `\n` / `\t` 的名字
/// 能在这些通道里伪造出 agent 会误信的假条目。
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
        if input.chars().any(char::is_control) {
            return Err(Self::reject(
                input,
                "path contains a control character",
                "control characters are rejected, not escaped; remove them from the name",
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
            || segment.chars().any(char::is_control)
            || segment.chars().count() > MAX_SEGMENT_LEN
        // 与契约 length(name) 对齐（字符数）
        {
            return Err(FsError::new(
                ErrorCode::InvalidPath,
                format!("invalid segment: {segment:?}"),
            )
            .with_hint(
                "segments must be non-empty, contain no `/` or control characters, and not be `.` \
                 or `..`",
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

    // INV-1a：控制字符是元数据伪造的载体（`\n` 伪造 ls -l 的整行、`\t` 伪造 TSV
    // 字段、`\x1b` 注入 ANSI 转义），一律拒绝而非转义。
    #[test]
    fn rejects_control_characters() {
        for p in [
            "/a\0b",     // NUL
            "/a\nb",     // 换行：伪造输出行
            "/a\tb",     // 制表：伪造 TSV 字段
            "/a\rb",     // 回车：终端视觉覆写
            "/a\u{7f}b", // DEL
            "/a\u{1b}[31mb",
            "/a\u{85}b", // C1 NEL
            "/\u{9f}",   // C1 APC
        ] {
            let err = WorkspacePath::new(p).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidPath, "path {p:?}");
            assert!(err.hint.is_some(), "path {p:?} must carry a hint");
        }
    }

    #[test]
    fn join_rejects_control_characters() {
        let p = WorkspacePath::new("/a").unwrap();
        for bad in ["b\nc", "b\tc", "b\0c", "b\u{7f}c", "b\u{1b}[0mc"] {
            let err = p.join(bad).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidPath, "segment {bad:?}");
        }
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
            prop_assert!(!s.chars().any(char::is_control));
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

        /// INV-1a：控制字符注入到任意位置都必被拒绝——这是「元数据行/字段边界
        /// 不可伪造」的载体证明，故用 proptest 而非枚举用例。
        #[test]
        fn control_characters_always_rejected(
            prefix in "[a-z]{0,5}",
            control in proptest::char::range('\u{0}', '\u{1f}'),
            suffix in "[a-z]{0,5}",
            leading_segments in proptest::collection::vec("[a-z]{1,5}", 0..3),
        ) {
            let mut segs = leading_segments;
            segs.push(format!("{prefix}{control}{suffix}"));
            let input = format!("/{}", segs.join("/"));
            let error = WorkspacePath::new(&input)
                .expect_err("control characters must be rejected");
            prop_assert_eq!(error.code, ErrorCode::InvalidPath);
        }

        /// `join` 与 `new` 对控制字符的判定必须一致——两条构造路径不得有松紧差。
        #[test]
        fn join_and_new_agree_on_control_characters(
            prefix in "[a-z]{0,4}",
            control in proptest::char::range('\u{7f}', '\u{9f}'),
            suffix in "[a-z]{0,4}",
        ) {
            let segment = format!("{prefix}{control}{suffix}");
            let root = WorkspacePath::root();
            prop_assert!(root.join(&segment).is_err(), "join must reject {segment:?}");
            prop_assert!(
                WorkspacePath::new(&format!("/{segment}")).is_err(),
                "new must reject {segment:?}"
            );
        }
    }
}
