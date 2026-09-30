//! 能力发现聚合类型（`specs/feat/0019-bound-capability-profiles-design.md` §6，
//! 0022 D-impl-6）。
//!
//! `Capabilities` 在 open 期由 `ValidatedLayout` + [`StorageCaps`] 合成一次（facade
//! `open_inner`，0022 Phase 4 接线），热路径直接读取，不为能力发现新增 adapter 查询。
//! 本模块只承载类型与序列化形状；`WorkspaceFs::capabilities()` 的接入不在本阶段。

use serde::{Deserialize, Serialize};

use crate::ports::StorageCaps;

/// bound 布局的 revision 链档位（`specs/schema/0005` §1）。
///
/// 这是**封闭集合**（同 [`crate::Dialect`] 的论证）：档位集合由契约固定，新增档位
/// 是破坏性变更，有意不加 `#[non_exhaustive]`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevisionChain {
    /// 完整 revision 链（默认；既有契约行为）。
    #[default]
    Full,
    /// 仅当前内容：节点行直接承载内容列，无 revision 历史（bound + layout contract v2）。
    CurrentOnly,
}

impl RevisionChain {
    /// 契约中的文本形式。
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::CurrentOnly => "current_only",
        }
    }

    /// 是否为 `full`（缺省档）。
    #[must_use]
    pub fn is_full(&self) -> bool {
        matches!(self, Self::Full)
    }
}

impl std::fmt::Display for RevisionChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// presign 能力（[`StorageCaps`] 的 presign 子集投影；L1 的 `read_url` /
/// `request_upload` 由它门控）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PresignSupport {
    /// 支持 presign GET。
    pub get: bool,
    /// 支持 presign PUT。
    pub put: bool,
}

impl From<StorageCaps> for PresignSupport {
    fn from(caps: StorageCaps) -> Self {
        Self {
            get: caps.presign_get,
            put: caps.presign_put,
        }
    }
}

/// workspace 的能力声明：调用方据此在发起操作前降级（0019 §4 的 `unsupported`
/// hint 指向本类型）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Capabilities {
    /// revision 链档位（决定 undo/history/CAS 的可用性）。
    pub revision_chain: RevisionChain,
    /// 对象存储 presign 能力。
    pub presign: PresignSupport,
}

impl Capabilities {
    /// open 期合成（`ValidatedLayout` 档位 + storage 能力；0022 D-impl-6）。
    #[must_use]
    pub const fn new(revision_chain: RevisionChain, presign: PresignSupport) -> Self {
        Self {
            revision_chain,
            presign,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_chain_serde_is_snake_case() {
        assert_eq!(
            serde_json::to_string(&RevisionChain::Full).expect("serialize full"),
            "\"full\""
        );
        assert_eq!(
            serde_json::to_string(&RevisionChain::CurrentOnly).expect("serialize current_only"),
            "\"current_only\""
        );
        assert_eq!(
            serde_json::from_str::<RevisionChain>("\"current_only\"").expect("deserialize"),
            RevisionChain::CurrentOnly
        );
        assert_eq!(RevisionChain::default(), RevisionChain::Full);
        assert!(RevisionChain::Full.is_full());
        assert!(!RevisionChain::CurrentOnly.is_full());
        assert!(serde_json::from_str::<RevisionChain>("\"partial\"").is_err());
    }

    #[test]
    fn presign_support_projects_storage_caps() {
        let full = PresignSupport::from(StorageCaps::full());
        assert!(full.get && full.put);
        let local = PresignSupport::from(StorageCaps::local());
        assert!(!local.get && !local.put);
    }

    #[test]
    fn capabilities_serde_roundtrip() {
        let caps = Capabilities {
            revision_chain: RevisionChain::CurrentOnly,
            presign: PresignSupport::from(StorageCaps::full()),
        };
        let json = serde_json::to_string(&caps).expect("serialize capabilities");
        assert_eq!(
            json,
            r#"{"revision_chain":"current_only","presign":{"get":true,"put":true}}"#
        );
        let decoded: Capabilities = serde_json::from_str(&json).expect("deserialize capabilities");
        assert_eq!(decoded, caps);
    }
}
