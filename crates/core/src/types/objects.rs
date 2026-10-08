//! Upload, adopt, object-lease, and orphan-GC domain types (schema contract v2).

use std::{collections::BTreeMap, fmt, num::NonZeroUsize, time::Duration};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use typed_builder::TypedBuilder;
use uuid::Uuid;

use super::{Actor, Node, is_sha256_hex};
use crate::{ErrorCode, FsError, WorkspacePath, capabilities::RevisionChain};

/// Maximum candidate keys accepted by one parameterized DB reference query.
///
/// Keeping this bound in the core contract prevents GC callers and adapter implementations from
/// drifting to different parameter limits.
pub const MAX_REFERENCE_KEY_BATCH: usize = 256;

/// How strongly HoltFS verified a revision's content digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrityStatus {
    /// HoltFS streamed the bytes and calculated the digest itself.
    Verified,
    /// The adopt caller declared the digest; HoltFS only checked object size.
    Declared,
}
impl IntegrityStatus {
    /// Stable schema representation.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Declared => "declared",
        }
    }
}

impl TryFrom<&str> for IntegrityStatus {
    type Error = FsError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "verified" => Ok(Self::Verified),
            "declared" => Ok(Self::Declared),
            other => Err(FsError::new(
                ErrorCode::Internal,
                format!("unknown integrity status from database: {other:?}"),
            )),
        }
    }
}

impl fmt::Display for IntegrityStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether HoltFS owns an external object and may garbage-collect it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentOwnership {
    /// HoltFS created the object under a reserved managed prefix.
    Managed,
    /// The caller owns the object; HoltFS must never delete it.
    Borrowed,
}

impl ContentOwnership {
    /// Stable schema representation.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::Borrowed => "borrowed",
        }
    }
}

impl TryFrom<&str> for ContentOwnership {
    type Error = FsError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "managed" => Ok(Self::Managed),
            "borrowed" => Ok(Self::Borrowed),
            other => Err(FsError::new(
                ErrorCode::Internal,
                format!("unknown content ownership from database: {other:?}"),
            )),
        }
    }
}

impl fmt::Display for ContentOwnership {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------- ObjectLocator 与对象 key 校验（0015 §2.1/§2.4；0023 D-impl-3 单一事实源） ----------

/// 校验逻辑对象 key 的字符规则（reject, don't sanitize）。
///
/// 所有后端共享同一语法（storage 此前私有实现的同源上移）：不带前导 `/`、不含 NUL、
/// 禁止空段与 `.`/`..` 段。adapter 入口与 locator 构造器共用本函数——语义漂移
/// （如 local-fs 接受绝对路径而 S3 静默去掉前导 `/`）在编译期不可能发生。
pub fn validate_object_key(key: &str) -> Result<(), FsError> {
    validate_object_key_shape(key, false, false)
}

/// 校验 list/config 用的逻辑前缀（允许空串与末尾 `/`）。
pub fn validate_object_prefix(prefix: &str) -> Result<(), FsError> {
    validate_object_key_shape(prefix, true, true)
}

fn validate_object_key_shape(
    key: &str,
    allow_empty: bool,
    allow_trailing_slash: bool,
) -> Result<(), FsError> {
    if key.is_empty() {
        return if allow_empty {
            Ok(())
        } else {
            Err(FsError::new(
                ErrorCode::InvalidPath,
                "object key must not be empty",
            ))
        };
    }
    if key.starts_with('/') || key.contains('\0') {
        return Err(FsError::new(
            ErrorCode::InvalidPath,
            format!("invalid object key: {key:?}"),
        ));
    }
    let segments: Vec<_> = key.split('/').collect();
    let last = segments.len().saturating_sub(1);
    for (index, segment) in segments.iter().enumerate() {
        if segment.is_empty() && allow_trailing_slash && index == last {
            continue;
        }
        if segment.is_empty() || matches!(*segment, "." | "..") {
            return Err(FsError::new(
                ErrorCode::InvalidPath,
                format!("invalid object key: {key:?}"),
            ));
        }
    }
    Ok(())
}

/// 保留前缀判定（`content/` 与 `staging/` 是 HoltFS 的 managed 命名空间）：
/// locator 构造器、adapter 入口复检、`NewRevision::validate_committed`、adopt 的
/// borrowed key 拒绝共用本函数——此前散在两处的同一规则（0023 D-impl-3）。
#[must_use]
pub fn is_reserved_object_key(key: &str) -> bool {
    key == "content"
        || key.starts_with("content/")
        || key == "staging"
        || key.starts_with("staging/")
}

/// 对象在存储后端的定位符（0015 §2.1）。core 由 revision 的 `content_ownership`
/// 重建；调用方与 adapter 都**不得按字符串前缀猜测所有权**。
///
/// 变体字段公开（与类型同可见性），因此构造器校验只是 DX 层（早失败、好错误消息）；
/// 安全层是各 storage adapter 入口的复检（§2.4，不依赖调用方自觉，0023 D-impl-3）。
/// runtime 派生类型：不进 serde、不进持久载荷、不进 FFI。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ObjectLocator {
    /// HoltFS 管理的逻辑 key（保留前缀 `content/` 或 `staging/`）；
    /// adapter 负责叠加后端前缀。
    Managed {
        /// 逻辑 key（`content/<sha256>` 或 `staging/<ws>/<upload-id>` 等）。
        logical_key: String,
    },
    /// 宿主 bucket 内既有对象的原始 key（borrowed adopt）；adapter 永不叠加前缀、
    /// 永不 delete（§2.4）。
    Borrowed {
        /// 原始对象 key（禁止保留前缀）。
        object_key: String,
    },
}

impl ObjectLocator {
    /// 构造 Managed locator（构造即校验：字符规则 + 必须落在保留前缀）。
    ///
    /// # Errors
    /// `invalid_path`：key 语法非法；`invalid_input`：不在 `content/`/`staging/` 前缀。
    pub fn managed(logical_key: impl Into<String>) -> Result<Self, FsError> {
        let logical_key = logical_key.into();
        validate_object_key(&logical_key)?;
        if !(logical_key.starts_with("content/") || logical_key.starts_with("staging/")) {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                format!(
                    "managed object key must use the reserved content/ or staging/ prefix: \
                     {logical_key}"
                ),
            )
            .with_constraint("managed_key_prefix"));
        }
        Ok(Self::Managed { logical_key })
    }

    /// 构造 Borrowed locator（构造即校验：字符规则 + 禁止保留前缀）。
    ///
    /// # Errors
    /// `invalid_path`：key 语法非法；`invalid_input`：占用保留前缀。
    pub fn borrowed(object_key: impl Into<String>) -> Result<Self, FsError> {
        let object_key = object_key.into();
        validate_object_key(&object_key)?;
        if is_reserved_object_key(&object_key) {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                format!(
                    "borrowed object key cannot use the reserved content/ or staging/ prefix: \
                     {object_key}"
                ),
            )
            .with_constraint("borrowed_key_reserved_prefix"));
        }
        Ok(Self::Borrowed { object_key })
    }

    /// core 调用点的唯一重建规则（0015 §2.1）：`Managed → Managed(content_key)`，
    /// `Borrowed → Borrowed(content_key)`；inline revision 不触 storage，无 locator。
    ///
    /// # Errors
    /// 与 [`Self::managed`] / [`Self::borrowed`] 相同——DB 读回的 key 理论上已被
    /// `NewRevision::validate_committed` 校验过，构造失败即数据损坏，按结构化错误上抛。
    pub fn for_revision_content(
        content_key: &str,
        ownership: ContentOwnership,
    ) -> Result<Self, FsError> {
        match ownership {
            ContentOwnership::Managed => Self::managed(content_key),
            ContentOwnership::Borrowed => Self::borrowed(content_key),
        }
    }

    /// 逻辑 key（错误消息/`ObjectInfo.key` 用——永不带后端物理前缀）。
    #[must_use]
    pub fn key(&self) -> &str {
        match self {
            Self::Managed { logical_key } => logical_key,
            Self::Borrowed { object_key } => object_key,
        }
    }
}

/// Verification policy for registering an existing external object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AdoptMode {
    /// Stream the entire object and calculate its SHA-256 digest.
    Verify,
    /// Trust a caller-declared digest after checking object size with HEAD.
    Declare {
        /// Caller-declared lowercase SHA-256 digest.
        sha256: String,
        /// Expected object size.
        size_bytes: u64,
    },
}

impl AdoptMode {
    /// Validate caller-declared values at the API boundary.
    pub fn validate(&self) -> Result<(), FsError> {
        if let Self::Declare { sha256, .. } = self {
            if !is_sha256_hex(sha256) {
                return Err(FsError::new(
                    ErrorCode::InvalidInput,
                    "adopt sha256 must be a lowercase 64-character hex digest",
                ));
            }
        }
        Ok(())
    }
}

/// Persisted browser-upload request state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadStatus {
    /// The staging object may be uploaded and finalized.
    Pending,
    /// Finalization committed a revision.
    Committed,
    /// The request was explicitly aborted or expired.
    Aborted,
}

impl UploadStatus {
    /// Stable schema representation.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Committed => "committed",
            Self::Aborted => "aborted",
        }
    }

    /// Enforce the upload state machine while allowing idempotent replay.
    pub fn ensure_transition(self, next: Self) -> Result<(), FsError> {
        if self == next
            || matches!(
                (self, next),
                (Self::Pending, Self::Committed | Self::Aborted)
            )
        {
            return Ok(());
        }
        Err(FsError::new(
            ErrorCode::Conflict,
            format!(
                "invalid upload transition from {} to {}",
                self.as_str(),
                next.as_str()
            ),
        )
        .with_hint("terminal upload requests are immutable"))
    }
}

impl TryFrom<&str> for UploadStatus {
    type Error = FsError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "pending" => Ok(Self::Pending),
            "committed" => Ok(Self::Committed),
            "aborted" => Ok(Self::Aborted),
            other => Err(FsError::new(
                ErrorCode::Internal,
                format!("unknown upload status from database: {other:?}"),
            )),
        }
    }
}

impl fmt::Display for UploadStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validated input used to persist a pending browser-upload request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct NewUpload {
    /// Upload request id.
    pub id: Uuid,
    /// Target workspace.
    pub workspace_id: Uuid,
    /// Target file path.
    pub path: WorkspacePath,
    /// Reserved staging object key.
    pub staging_key: String,
    /// Expected lowercase SHA-256 digest.
    pub expected_hash: String,
    /// Expected byte length.
    pub expected_size: u64,
    /// Expected MIME type.
    pub mime_type: String,
    /// Optional CAS base revision.
    #[builder(default, setter(strip_option))]
    pub base_revision_id: Option<Uuid>,
    /// Finalization deadline.
    pub expires_at: DateTime<Utc>,
}

impl NewUpload {
    /// Canonical managed staging key for an upload id.
    #[must_use]
    pub fn canonical_staging_key(workspace_id: Uuid, id: Uuid) -> String {
        format!("staging/{workspace_id}/{id}")
    }

    /// Validate all caller-controlled values before DB or object-store access.
    pub fn validate(&self) -> Result<(), FsError> {
        validate_upload_fields(
            self.id,
            self.workspace_id,
            &self.path,
            &self.staging_key,
            &self.expected_hash,
            self.expected_size,
            &self.mime_type,
        )
    }

    /// Stable request representation for idempotency conflict detection.
    #[must_use]
    pub fn request_fingerprint(&self) -> String {
        upload_request_fingerprint(
            self.workspace_id,
            &self.path,
            &self.expected_hash,
            self.expected_size,
            &self.mime_type,
            self.base_revision_id,
        )
    }
}

fn validate_upload_fields(
    id: Uuid,
    workspace_id: Uuid,
    path: &WorkspacePath,
    staging_key: &str,
    expected_hash: &str,
    expected_size: u64,
    mime_type: &str,
) -> Result<(), FsError> {
    if path.is_root() {
        return Err(FsError::new(
            ErrorCode::InvalidPath,
            "cannot upload to the workspace root",
        )
        .with_path(path.as_str()));
    }
    if staging_key != NewUpload::canonical_staging_key(workspace_id, id) {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "upload staging_key does not match its workspace and id",
        ));
    }
    if !is_sha256_hex(expected_hash) {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "upload sha256 must be a lowercase 64-character hex digest",
        ));
    }
    if expected_size > i64::MAX.cast_unsigned() {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "upload size exceeds the supported i64 range",
        ));
    }
    if mime_type.is_empty() || mime_type.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "upload mime_type must be non-empty and contain no control characters",
        ));
    }
    Ok(())
}

fn upload_request_fingerprint(
    workspace_id: Uuid,
    path: &WorkspacePath,
    expected_hash: &str,
    expected_size: u64,
    mime_type: &str,
    base_revision_id: Option<Uuid>,
) -> String {
    serde_json::json!({
        "base": base_revision_id,
        "hash": expected_hash,
        "mime": mime_type,
        "path": path,
        "size": expected_size,
        "workspace": workspace_id,
    })
    .to_string()
}

/// Stable result stored when an upload finalization commits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UploadCommit {
    /// Upload request id.
    pub upload_id: Uuid,
    /// Created or updated node id.
    pub node_id: Uuid,
    /// Committed revision id（`current_only` 档位无 revision 链，恒为 `None`；
    /// schema/0005 §3.3）。
    pub revision_id: Option<Uuid>,
    /// Database commit time.
    pub committed_at: DateTime<Utc>,
}

impl UploadCommit {
    /// Construct a committed upload result.
    #[must_use]
    pub fn new(
        upload_id: Uuid,
        node_id: Uuid,
        revision_id: Option<Uuid>,
        committed_at: DateTime<Utc>,
    ) -> Self {
        Self {
            upload_id,
            node_id,
            revision_id,
            committed_at,
        }
    }
}

/// `current_only` 档位写入的持久回执（schema/0005 §3.2）：首次完成写入后的完整
/// `Node` 快照（`current_revision_id` 为 null），不含正文、对象 key 或伪造的 revision。
///
/// 同幂等键同指纹的重放返回这份快照，不读当前行、不重新执行；快照只保存映射树
/// 字段与真实时间戳（op_log.detail 可能随 log API 返回，内容最小化规则不变）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CurrentOnlyWriteReceipt {
    /// 回执载荷版本（当前恒 1；未知版本按坏结果拒绝）。
    pub version: u32,
    /// 首次事务完成变更后的节点快照。
    pub node: Node,
}

impl CurrentOnlyWriteReceipt {
    /// 当前唯一的回执版本。
    pub const VERSION: u32 = 1;

    /// 构造 v1 回执。
    #[must_use]
    pub fn new(node: Node) -> Self {
        Self {
            version: Self::VERSION,
            node,
        }
    }

    /// 版本门：未知版本是 `internal`（不降级为重新执行，schema/0005 §3.2）。
    pub fn validate(&self) -> Result<(), FsError> {
        if self.version != Self::VERSION {
            return Err(FsError::new(
                ErrorCode::Internal,
                format!(
                    "unknown current_only result version {} (runtime supports {})",
                    self.version,
                    Self::VERSION
                ),
            ));
        }
        Ok(())
    }
}

/// adapter 与 core 间传递的完整 upload 结果 envelope（schema/0005 §3.3）：
/// 公开 commit 字段 + current_only 的首次 Node 回执。FFI/SDK 只投影公开 commit 字段。
///
/// 序列化形状：full 与既有 `UploadCommit` JSON **逐字节一致**（平铺，不嵌套
/// `commit` 层）；current_only 在原字段旁追加 `current_only_result`。
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct StoredUploadResult {
    /// 公开 upload commit 字段。
    pub commit: UploadCommit,
    /// `current_only` 档位的首次写入回执（`full` 恒为 `None`）。
    pub current_only_result: Option<CurrentOnlyWriteReceipt>,
}

impl StoredUploadResult {
    /// `full` 档位的结果：必须携带真实 revision id，无回执。
    pub fn versioned(commit: UploadCommit) -> Result<Self, FsError> {
        if commit.revision_id.is_none() {
            return Err(FsError::new(
                ErrorCode::Internal,
                "versioned upload result requires a committed revision id",
            ));
        }
        Ok(Self {
            commit,
            current_only_result: None,
        })
    }

    /// `current_only` 档位的结果：无 revision id，必须携带 v1 回执。
    pub fn unversioned(
        commit: UploadCommit,
        receipt: CurrentOnlyWriteReceipt,
    ) -> Result<Self, FsError> {
        if commit.revision_id.is_some() {
            return Err(FsError::new(
                ErrorCode::Internal,
                "unversioned upload result must not carry a revision id",
            ));
        }
        receipt.validate()?;
        Ok(Self {
            commit,
            current_only_result: Some(receipt),
        })
    }

    /// 持久 JSON 的按档位解码（raw shadow + 校验；schema/0005 §3.3）。
    ///
    /// 内部不变量（恰好一态：有 revision 或有回执）由反序列化承载；本入口再按
    /// profile 校验：full 必须有真实 revision 且无 `current_only_result`；
    /// current_only 必须有 version 1 回执且 revision 为 `None`。任何违反都是
    /// `internal`——缺失/损坏的已提交结果不得降级为重新执行。
    ///
    /// # Errors
    /// `internal`：JSON 形状、不变量或档位组合不合法。
    pub fn decode_json(value: serde_json::Value, profile: RevisionChain) -> Result<Self, FsError> {
        let parsed: Self = serde_json::from_value(value).map_err(|error| {
            FsError::new(
                ErrorCode::Internal,
                format!("invalid upload result JSON in database: {error}"),
            )
        })?;
        match (profile, parsed.current_only_result.is_some()) {
            (RevisionChain::Full, true) => Err(FsError::new(
                ErrorCode::Internal,
                "invalid upload result JSON in database: current_only receipt under the full \
                 revision-chain profile",
            )),
            (RevisionChain::CurrentOnly, false) => Err(FsError::new(
                ErrorCode::Internal,
                "invalid upload result JSON in database: current_only profile requires the \
                 version-1 receipt",
            )),
            _ => Ok(parsed),
        }
    }

    fn from_raw(
        upload_id: Uuid,
        node_id: Uuid,
        revision_id: Option<Uuid>,
        committed_at: DateTime<Utc>,
        current_only_result: Option<CurrentOnlyWriteReceipt>,
    ) -> Result<Self, FsError> {
        if revision_id.is_some() == current_only_result.is_some() {
            return Err(FsError::new(
                ErrorCode::Internal,
                "upload result must carry exactly one of a revision id or a current_only receipt",
            ));
        }
        if let Some(receipt) = &current_only_result {
            receipt.validate()?;
        }
        Ok(Self {
            commit: UploadCommit::new(upload_id, node_id, revision_id, committed_at),
            current_only_result,
        })
    }
}

impl Serialize for StoredUploadResult {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // full 编码不新增嵌套 commit 层（schema/0005 §3.3）：平铺公开字段，
        // 回执仅在 current_only 出现。
        #[derive(Serialize)]
        struct FlatRef<'a> {
            upload_id: Uuid,
            node_id: Uuid,
            revision_id: Option<Uuid>,
            committed_at: DateTime<Utc>,
            #[serde(skip_serializing_if = "Option::is_none")]
            current_only_result: Option<&'a CurrentOnlyWriteReceipt>,
        }
        FlatRef {
            upload_id: self.commit.upload_id,
            node_id: self.commit.node_id,
            revision_id: self.commit.revision_id,
            committed_at: self.commit.committed_at,
            current_only_result: self.current_only_result.as_ref(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for StoredUploadResult {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            upload_id: Uuid,
            node_id: Uuid,
            revision_id: Option<Uuid>,
            committed_at: DateTime<Utc>,
            #[serde(default)]
            current_only_result: Option<CurrentOnlyWriteReceipt>,
        }
        let raw = Raw::deserialize(deserializer)?;
        Self::from_raw(
            raw.upload_id,
            raw.node_id,
            raw.revision_id,
            raw.committed_at,
            raw.current_only_result,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// Persisted browser-upload request snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct UploadRequest {
    /// Upload request id.
    pub id: Uuid,
    /// Target workspace.
    pub workspace_id: Uuid,
    /// Target file path.
    pub path: WorkspacePath,
    /// Reserved staging object key.
    pub staging_key: String,
    /// Expected lowercase SHA-256 digest.
    pub expected_hash: String,
    /// Expected byte length.
    pub expected_size: u64,
    /// Expected MIME type.
    pub mime_type: String,
    /// Optional CAS base revision.
    #[builder(default, setter(strip_option))]
    pub base_revision_id: Option<Uuid>,
    /// Current state.
    pub status: UploadStatus,
    /// Request creator.
    #[builder(default, setter(strip_option))]
    pub actor: Option<Actor>,
    /// Caller-supplied idempotency key.
    #[builder(default, setter(strip_option))]
    pub idempotency_key: Option<String>,
    /// Stable request fingerprint.
    pub request_fingerprint: String,
    /// Finalization deadline.
    pub expires_at: DateTime<Utc>,
    /// Stable committed result for replay（完整 envelope：公开 commit + current_only 回执）。
    #[builder(default, setter(strip_option))]
    pub result: Option<StoredUploadResult>,
    /// Database creation time.
    pub created_at: DateTime<Utc>,
    /// Terminal transition time.
    #[builder(default, setter(strip_option))]
    pub finalized_at: Option<DateTime<Utc>>,
}

impl UploadRequest {
    /// Validate state-dependent fields and the canonical staging key.
    pub fn validate(&self) -> Result<(), FsError> {
        validate_upload_fields(
            self.id,
            self.workspace_id,
            &self.path,
            &self.staging_key,
            &self.expected_hash,
            self.expected_size,
            &self.mime_type,
        )?;
        if self.expires_at <= self.created_at {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "upload expiry must be later than creation time",
            ));
        }
        let expected_fingerprint = upload_request_fingerprint(
            self.workspace_id,
            &self.path,
            &self.expected_hash,
            self.expected_size,
            &self.mime_type,
            self.base_revision_id,
        );
        if self.request_fingerprint != expected_fingerprint {
            return Err(FsError::new(
                ErrorCode::Internal,
                "upload request fingerprint does not match its fields",
            ));
        }
        let state_fields_are_valid = match self.status {
            UploadStatus::Pending => self.result.is_none() && self.finalized_at.is_none(),
            UploadStatus::Committed => self.result.is_some() && self.finalized_at.is_some(),
            UploadStatus::Aborted => self.result.is_none() && self.finalized_at.is_some(),
        };
        if !state_fields_are_valid {
            return Err(FsError::new(
                ErrorCode::Internal,
                "upload result/finalized_at fields do not match request status",
            ));
        }
        if self
            .result
            .as_ref()
            .is_some_and(|result| result.commit.upload_id != self.id)
        {
            return Err(FsError::new(
                ErrorCode::Internal,
                "upload result belongs to a different request",
            ));
        }
        Ok(())
    }
}

/// Presigned browser-upload authorization.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UploadTicket {
    /// Upload request id to pass to finalize.
    pub upload_id: Uuid,
    /// Presigned PUT URL.
    pub url: String,
    /// Required request headers.
    pub headers: BTreeMap<String, String>,
    /// Authorization expiry.
    pub expires_at: DateTime<Utc>,
}

impl UploadTicket {
    /// Construct a presigned PUT ticket.
    #[must_use]
    pub fn new(
        upload_id: Uuid,
        url: String,
        headers: BTreeMap<String, String>,
        expires_at: DateTime<Utc>,
    ) -> Self {
        Self {
            upload_id,
            url,
            headers,
            expires_at,
        }
    }
}

impl fmt::Debug for UploadTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadTicket")
            .field("upload_id", &self.upload_id)
            .field("url", &"<redacted presigned URL>")
            .field("headers", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Object metadata returned by storage HEAD/list streams.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ObjectInfo {
    /// Logical object key with any backend prefix removed.
    pub key: String,
    /// Object byte length.
    pub size_bytes: u64,
    /// Backend last-modified timestamp.
    pub last_modified: DateTime<Utc>,
    /// Optional backend entity tag.
    pub e_tag: Option<String>,
}

impl ObjectInfo {
    /// Construct storage object metadata.
    #[must_use]
    pub fn new(
        key: String,
        size_bytes: u64,
        last_modified: DateTime<Utc>,
        e_tag: Option<String>,
    ) -> Self {
        Self {
            key,
            size_bytes,
            last_modified,
            e_tag,
        }
    }
}

/// Digest and byte count calculated while consuming an object byte stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ContentDigest {
    /// Lowercase hexadecimal SHA-256 digest.
    pub sha256: String,
    /// Number of streamed bytes included in the digest.
    pub size_bytes: u64,
}

impl ContentDigest {
    /// Construct a stream digest result.
    #[must_use]
    pub fn new(sha256: String, size_bytes: u64) -> Self {
        Self { sha256, size_bytes }
    }
}

/// Temporary protection for a managed content object before DB commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ObjectLease {
    /// Lease id.
    pub id: Uuid,
    /// Workspace performing the write.
    pub workspace_id: Uuid,
    /// Managed `content/<sha256>` key.
    pub content_key: String,
    /// Protection deadline.
    pub expires_at: DateTime<Utc>,
    /// Database creation time.
    pub created_at: DateTime<Utc>,
}

impl ObjectLease {
    /// Construct an object lease; call [`Self::validate`] at the persistence boundary.
    #[must_use]
    pub fn new(
        id: Uuid,
        workspace_id: Uuid,
        content_key: String,
        expires_at: DateTime<Utc>,
        created_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id,
            workspace_id,
            content_key,
            expires_at,
            created_at,
        }
    }

    /// Validate the managed key and positive lifetime.
    pub fn validate(&self) -> Result<(), FsError> {
        let digest = self.content_key.strip_prefix("content/").ok_or_else(|| {
            FsError::new(
                ErrorCode::InvalidInput,
                "object lease key must use the managed content/ prefix",
            )
        })?;
        if !is_sha256_hex(digest) {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "object lease content key must end in a lowercase SHA-256 digest",
            ));
        }
        if self.expires_at <= self.created_at {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "object lease expiry must be later than creation time",
            ));
        }
        Ok(())
    }
}

/// Orphan collector behavior for one scan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct GcOptions {
    /// Objects newer than this age are never candidates.
    pub grace_period: Duration,
    /// Maximum keys in one parameterized DB reference query.
    pub batch_size: NonZeroUsize,
    /// Report candidates without deleting objects.
    pub dry_run: bool,
}

impl GcOptions {
    /// Construct validated GC options.
    pub fn new(
        grace_period: Duration,
        batch_size: NonZeroUsize,
        dry_run: bool,
    ) -> Result<Self, FsError> {
        let options = Self {
            grace_period,
            batch_size,
            dry_run,
        };
        options.validate()?;
        Ok(options)
    }

    /// Revalidate deserialized or otherwise reconstructed options at the operation boundary.
    pub fn validate(&self) -> Result<(), FsError> {
        if self.grace_period.is_zero() {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                "GC grace period must be non-zero",
            ));
        }
        if self.batch_size.get() > MAX_REFERENCE_KEY_BATCH {
            return Err(FsError::new(
                ErrorCode::InvalidInput,
                format!("GC batch_size must not exceed {MAX_REFERENCE_KEY_BATCH} keys"),
            )
            .with_constraint("gc_batch_size"));
        }
        Ok(())
    }
}

/// One object deletion failure; collection continues after recording it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct GcFailure {
    /// Logical object key.
    pub key: String,
    /// Structured storage error.
    pub error: FsError,
}

impl GcFailure {
    /// Construct a per-key collection failure.
    #[must_use]
    pub fn new(key: String, error: FsError) -> Self {
        Self { key, error }
    }
}

/// Exact report from an orphan collection pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
#[non_exhaustive]
pub struct GcReport {
    /// Objects observed under the two managed prefixes.
    pub scanned_objects: u64,
    /// Old-enough objects checked against DB references.
    pub eligible_objects: u64,
    /// Eligible objects protected by a live DB reference.
    pub protected_objects: u64,
    /// Objects deleted during an execute pass.
    #[builder(default)]
    pub deleted_keys: Vec<String>,
    /// Candidates reported during a dry run.
    #[builder(default)]
    pub would_delete_keys: Vec<String>,
    /// Per-key deletion failures.
    #[builder(default)]
    pub failures: Vec<GcFailure>,
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::types::{
        ContentSnapshot, ContentWriteResult, CurrentContent, NodeKind, RevisionContent, Storage,
    };

    fn sample_node() -> Node {
        Node::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            None,
            "file.md".to_string(),
            NodeKind::File,
            None,
            None,
            DateTime::from_timestamp(1_757_000_000, 0).expect("valid timestamp"),
            DateTime::from_timestamp(1_757_000_000, 0).expect("valid timestamp"),
        )
    }

    /// schema/0005 §3.3：full 的持久结果不新增嵌套 commit 层——envelope 的编码与
    /// 既有 `UploadCommit` JSON 形状逐字节一致（平铺四字段、无回执键）。
    #[test]
    fn stored_upload_result_full_json_keeps_the_legacy_byte_shape() {
        let upload_id = Uuid::from_u128(0xAAAA_BBBB_CCCC_DDDD_1111_2222_3333_4444);
        let node_id = Uuid::from_u128(0x5555_6666_7777_8888_9999_0000_1111_2222);
        let revision_id = Uuid::from_u128(0xDEAD_BEEF_0000_1111_2222_3333_4444_5555);
        let committed_at = DateTime::from_timestamp(1_757_000_000, 0).expect("valid timestamp");
        let result = StoredUploadResult::versioned(UploadCommit::new(
            upload_id,
            node_id,
            Some(revision_id),
            committed_at,
        ))
        .expect("versioned result");
        let encoded = serde_json::to_string(&result).expect("serialize");
        let expected = format!(
            "{{\"upload_id\":\"{upload_id}\",\"node_id\":\"{node_id}\",\"revision_id\":\"\
             {revision_id}\",\"committed_at\":\"{}\"}}",
            committed_at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
        );
        assert_eq!(encoded, expected);
        // 同一字节流必须能被 full 档位解码回来（旧持久数据的兼容路径）。
        let decoded = StoredUploadResult::decode_json(
            serde_json::from_str(&encoded).expect("json"),
            RevisionChain::Full,
        )
        .expect("legacy full json decodes");
        assert_eq!(decoded, result);
    }

    /// current_only envelope：revision 为 null + 附加 v1 回执；同形状往返。
    #[test]
    fn stored_upload_result_current_only_envelope_roundtrips() {
        let commit = UploadCommit::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            None,
            DateTime::from_timestamp(1_757_000_000, 0).expect("valid timestamp"),
        );
        let result =
            StoredUploadResult::unversioned(commit, CurrentOnlyWriteReceipt::new(sample_node()))
                .expect("unversioned result");
        let encoded = serde_json::to_string(&result).expect("serialize");
        let value: serde_json::Value = serde_json::from_str(&encoded).expect("json");
        assert_eq!(value.get("revision_id"), Some(&serde_json::Value::Null));
        let receipt = value.get("current_only_result").expect("receipt key");
        assert_eq!(receipt.get("version"), Some(&serde_json::json!(1)));
        // 无嵌套 commit 层：upload_id 在顶层。
        assert!(value.get("commit").is_none());
        assert!(value.get("upload_id").is_some());
        let decoded = StoredUploadResult::decode_json(value, RevisionChain::CurrentOnly)
            .expect("current_only envelope decodes");
        assert_eq!(decoded, result);
    }

    #[test]
    fn stored_upload_result_rejects_profile_and_shape_violations() {
        let upload_id = Uuid::new_v4();
        let node_id = Uuid::new_v4();
        let committed_at = DateTime::from_timestamp(1_757_000_000, 0).expect("valid timestamp");
        let revision_id = Uuid::new_v4();

        // full 必须有真实 revision：revision_id 为 null 且无回执 → 拒绝。
        let missing_revision = serde_json::json!({
            "upload_id": upload_id,
            "node_id": node_id,
            "revision_id": null,
            "committed_at": committed_at,
        });
        for profile in [RevisionChain::Full, RevisionChain::CurrentOnly] {
            let error = StoredUploadResult::decode_json(missing_revision.clone(), profile)
                .expect_err("empty result must fail");
            assert_eq!(error.code, ErrorCode::Internal);
        }

        // full 不得携带 current_only 回执。
        let receipt_under_full = serde_json::json!({
            "upload_id": upload_id,
            "node_id": node_id,
            "revision_id": null,
            "committed_at": committed_at,
            "current_only_result": { "version": 1, "node": sample_node() },
        });
        let error = StoredUploadResult::decode_json(receipt_under_full, RevisionChain::Full)
            .expect_err("receipt under full must fail");
        assert_eq!(error.code, ErrorCode::Internal);

        // current_only 必须有回执（仅 revision 是拒绝的）。
        let versioned_only = serde_json::json!({
            "upload_id": upload_id,
            "node_id": node_id,
            "revision_id": revision_id,
            "committed_at": committed_at,
        });
        let error = StoredUploadResult::decode_json(versioned_only, RevisionChain::CurrentOnly)
            .expect_err("versioned result under current_only must fail");
        assert_eq!(error.code, ErrorCode::Internal);

        // revision 与回执并存 → 内部不变量拒绝。
        let both = serde_json::json!({
            "upload_id": upload_id,
            "node_id": node_id,
            "revision_id": revision_id,
            "committed_at": committed_at,
            "current_only_result": { "version": 1, "node": sample_node() },
        });
        assert!(serde_json::from_value::<StoredUploadResult>(both).is_err());

        // 未知回执版本 → 拒绝（不降级为重新执行）。
        let unknown_version = serde_json::json!({
            "upload_id": upload_id,
            "node_id": node_id,
            "revision_id": null,
            "committed_at": committed_at,
            "current_only_result": { "version": 2, "node": sample_node() },
        });
        assert!(serde_json::from_value::<StoredUploadResult>(unknown_version).is_err());

        // 未知键 → 拒绝（raw shadow 的 deny_unknown_fields 语义）。
        let unknown_key = serde_json::json!({
            "upload_id": upload_id,
            "node_id": node_id,
            "revision_id": revision_id,
            "committed_at": committed_at,
            "surprise": 1,
        });
        assert!(serde_json::from_value::<StoredUploadResult>(unknown_key).is_err());
    }

    #[test]
    fn current_only_write_receipt_enforces_its_version() {
        let mut receipt = CurrentOnlyWriteReceipt::new(sample_node());
        receipt.validate().expect("v1 receipt validates");
        receipt.version = 2;
        let error = receipt.validate().expect_err("unknown version must fail");
        assert_eq!(error.code, ErrorCode::Internal);
    }

    #[test]
    fn content_snapshot_roundtrips_without_revision_identity() {
        let snapshot = ContentSnapshot::new(
            Uuid::new_v4(),
            RevisionContent::External {
                content_key: "content/abc".to_string(),
            },
            "a".repeat(64),
            7,
            "application/octet-stream".to_string(),
            IntegrityStatus::Verified,
            ContentOwnership::Managed,
            Some("agent:s/t".to_string()),
        );
        let encoded = serde_json::to_string(&snapshot).expect("serialize snapshot");
        let value: serde_json::Value = serde_json::from_str(&encoded).expect("json");
        for forbidden in ["id", "base_revision_id", "status", "created_at"] {
            assert!(
                value.get(forbidden).is_none(),
                "snapshot must not carry revision identity field {forbidden}: {value}"
            );
        }
        let decoded: ContentSnapshot = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, snapshot);
        assert_eq!(snapshot.content.storage(), Storage::External);
    }

    #[test]
    fn two_state_content_types_roundtrip() {
        let snapshot = ContentSnapshot::new(
            Uuid::new_v4(),
            RevisionContent::Inline {
                text: "hello".to_string(),
            },
            "b".repeat(64),
            5,
            "text/plain".to_string(),
            IntegrityStatus::Verified,
            ContentOwnership::Managed,
            None,
        );
        let content = CurrentContent::Unversioned(snapshot.clone());
        let encoded = serde_json::to_string(&content).expect("serialize current content");
        let decoded: CurrentContent = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, content);

        let result = ContentWriteResult::Unversioned(sample_node());
        let encoded = serde_json::to_string(&result).expect("serialize write result");
        let decoded: ContentWriteResult = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, result);
    }

    #[test]
    fn terminal_upload_states_are_immutable() {
        assert!(
            UploadStatus::Pending
                .ensure_transition(UploadStatus::Committed)
                .is_ok()
        );
        assert!(
            UploadStatus::Committed
                .ensure_transition(UploadStatus::Aborted)
                .is_err()
        );
    }

    #[test]
    fn new_upload_enforces_canonical_key_and_digest() {
        let workspace_id = Uuid::new_v4();
        let id = Uuid::new_v4();
        let upload = NewUpload::builder()
            .id(id)
            .workspace_id(workspace_id)
            .path(WorkspacePath::new("/asset.bin").expect("valid path"))
            .staging_key(NewUpload::canonical_staging_key(workspace_id, id))
            .expected_hash("a".repeat(64))
            .expected_size(7)
            .mime_type("application/octet-stream".to_string())
            .expires_at(Utc::now() + chrono::Duration::minutes(5))
            .build();
        upload.validate().expect("valid upload");

        let mut invalid = upload;
        invalid.staging_key = "staging/wrong".to_string();
        assert_eq!(
            invalid.validate().expect_err("validation must fail").code,
            ErrorCode::InvalidInput
        );
    }

    #[test]
    fn presigned_ticket_debug_is_redacted() {
        let ticket = UploadTicket {
            upload_id: Uuid::new_v4(),
            url: "https://storage.invalid/key?X-Amz-Signature=secret".to_string(),
            headers: BTreeMap::from([("authorization".to_string(), "secret".to_string())]),
            expires_at: Utc::now(),
        };
        let debug = format!("{ticket:?}");
        assert!(!debug.contains("X-Amz-Signature"));
        assert!(!debug.contains("secret"));
        assert!(debug.contains("redacted"));
    }

    #[test]
    fn adopt_declare_rejects_noncanonical_digest() {
        let mode = AdoptMode::Declare {
            sha256: "ABC".to_string(),
            size_bytes: 3,
        };
        assert_eq!(
            mode.validate().expect_err("invalid digest").code,
            ErrorCode::InvalidInput
        );
    }

    #[test]
    fn gc_options_enforce_the_db_reference_batch_contract() {
        let too_large = NonZeroUsize::new(MAX_REFERENCE_KEY_BATCH + 1).unwrap_or(NonZeroUsize::MIN);
        let error = GcOptions::new(Duration::from_secs(1), too_large, false)
            .expect_err("oversized DB reference batches must fail");
        assert_eq!(error.code, ErrorCode::InvalidInput);
        assert_eq!(error.constraint.as_deref(), Some("gc_batch_size"));
    }
}

#[cfg(test)]
mod locator_tests {
    use super::*;

    #[test]
    fn managed_locator_requires_a_reserved_prefix() {
        for valid in ["content/abc", "staging/ws/upload-1", "staging/a/b/c"] {
            let locator = ObjectLocator::managed(valid).expect("reserved prefix");
            assert_eq!(locator.key(), valid);
        }
        for invalid in [
            "prod/a.png",
            "content",
            "staging",
            "contentx/abc",
            "",
            "/content/abc",
        ] {
            let error = ObjectLocator::managed(invalid).expect_err("off-prefix must fail");
            assert!(
                matches!(error.code, ErrorCode::InvalidInput | ErrorCode::InvalidPath),
                "{invalid}: {error:?}"
            );
        }
        // 保留前缀外的 key → managed_key_prefix；语法非法 → InvalidPath。
        let off = ObjectLocator::managed("prod/a.png").expect_err("off-prefix");
        assert_eq!(off.code, ErrorCode::InvalidInput);
        assert_eq!(off.constraint.as_deref(), Some("managed_key_prefix"));
        let bad = ObjectLocator::managed("content/a//b").expect_err("empty segment");
        assert_eq!(bad.code, ErrorCode::InvalidPath);
    }

    #[test]
    fn borrowed_locator_rejects_reserved_prefixes() {
        let locator = ObjectLocator::borrowed("prod/a.png").expect("borrowed");
        assert_eq!(locator.key(), "prod/a.png");
        for reserved in ["content", "content/abc", "staging", "staging/ws/1"] {
            let error = ObjectLocator::borrowed(reserved).expect_err("reserved must fail");
            assert_eq!(error.code, ErrorCode::InvalidInput, "{reserved}");
            assert_eq!(
                error.constraint.as_deref(),
                Some("borrowed_key_reserved_prefix"),
                "{reserved}"
            );
        }
        let bad = ObjectLocator::borrowed("a/./b").expect_err("dot segment");
        assert_eq!(bad.code, ErrorCode::InvalidPath);
    }

    #[test]
    fn for_revision_content_rebuilds_from_ownership_never_prefix_guessing() {
        // core 唯一重建规则（0015 §2.1）：按 content_ownership 而非字符串前缀。
        let managed = ObjectLocator::for_revision_content("content/abc", ContentOwnership::Managed)
            .expect("managed rebuild");
        assert_eq!(managed, ObjectLocator::managed("content/abc").expect("ok"));
        let borrowed =
            ObjectLocator::for_revision_content("imports/existing.bin", ContentOwnership::Borrowed)
                .expect("borrowed rebuild");
        assert_eq!(
            borrowed,
            ObjectLocator::borrowed("imports/existing.bin").expect("ok")
        );
        // 数据损坏（ownership 与 key 前缀矛盾）→ 结构化错误，不静默猜。
        assert!(
            ObjectLocator::for_revision_content("prod/a.png", ContentOwnership::Managed).is_err()
        );
        assert!(
            ObjectLocator::for_revision_content("content/abc", ContentOwnership::Borrowed).is_err()
        );
    }

    #[test]
    fn object_key_validation_matches_the_shared_character_rules() {
        for valid in ["a", "a/b/c", "staging/ws/upload"] {
            assert!(validate_object_key(valid).is_ok(), "{valid}");
        }
        for invalid in ["", "/abs", "a//b", "a/./b", "a/../b", "nul\0key", ".", ".."] {
            assert_eq!(
                validate_object_key(invalid).expect_err("invalid key").code,
                ErrorCode::InvalidPath,
                "{invalid:?}"
            );
        }
        assert!(validate_object_prefix("").is_ok());
        assert!(validate_object_prefix("staging/").is_ok());
        assert!(validate_object_prefix("a//b").is_err());
        for (key, reserved) in [
            ("content", true),
            ("content/abc", true),
            ("staging", true),
            ("staging/x", true),
            ("contentx/abc", false),
            ("prod/content/abc", false),
        ] {
            assert_eq!(is_reserved_object_key(key), reserved, "{key}");
        }
    }
}
