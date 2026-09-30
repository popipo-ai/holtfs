//! PostgreSQL row decoders.

use holtfs_core::{
    Actor, ContentOwnership, ContentSnapshot, ErrorCode, FsError, IntegrityStatus, Node, NodeKind,
    OpEntry, OpKind, Revision, RevisionChain, RevisionContent, RevisionStatus, StagedCommit,
    StagedOpRecord, StagingSessionInfo, StagingStatus, Storage, StoredUploadResult, UploadRequest,
    UploadStatus, WorkspacePath,
};
use sqlx::{Row as _, postgres::PgRow};

use crate::error::map_db_err;

pub(crate) fn row_to_node(r: &PgRow) -> Result<Node, FsError> {
    let kind_str: String = r.try_get("kind").map_err(|e| map_db_err("read kind", &e))?;
    Ok(Node::new(
        r.try_get("id").map_err(|e| map_db_err("read id", &e))?,
        r.try_get("workspace_id")
            .map_err(|e| map_db_err("read ws", &e))?,
        r.try_get("parent_id")
            .map_err(|e| map_db_err("read parent_id", &e))?,
        r.try_get("name").map_err(|e| map_db_err("read name", &e))?,
        NodeKind::try_from(kind_str.as_str())?,
        r.try_get("current_revision_id")
            .map_err(|e| map_db_err("read cur_rev", &e))?,
        r.try_get("deleted_at")
            .map_err(|e| map_db_err("read deleted_at", &e))?,
        r.try_get("created_at")
            .map_err(|e| map_db_err("read created_at", &e))?,
        r.try_get("modified_at")
            .map_err(|e| map_db_err("read modified_at", &e))?,
    ))
}

pub(crate) fn row_to_revision(r: &PgRow) -> Result<Revision, FsError> {
    let storage_str: String = r
        .try_get("storage")
        .map_err(|e| map_db_err("read storage", &e))?;
    let storage = Storage::try_from(storage_str.as_str())?;
    let content = match storage {
        Storage::Inline => RevisionContent::Inline {
            text: r
                .try_get::<Option<String>, _>("content_text")
                .map_err(|e| map_db_err("read content_text", &e))?
                .ok_or_else(|| {
                    FsError::new(
                        ErrorCode::Internal,
                        "inline revision is missing content_text",
                    )
                })?,
        },
        Storage::External => RevisionContent::External {
            content_key: r
                .try_get::<Option<String>, _>("content_key")
                .map_err(|e| map_db_err("read content_key", &e))?
                .ok_or_else(|| {
                    FsError::new(
                        ErrorCode::Internal,
                        "external revision is missing content_key",
                    )
                })?,
        },
    };
    let status_str: String = r
        .try_get("status")
        .map_err(|e| map_db_err("read status", &e))?;
    let integrity_status = optional_postgres_text(r, "integrity_status")?
        .map_or(Ok(IntegrityStatus::Verified), |value| {
            IntegrityStatus::try_from(value.as_str())
        })?;
    let content_ownership = optional_postgres_text(r, "content_ownership")?
        .map_or(Ok(ContentOwnership::Managed), |value| {
            ContentOwnership::try_from(value.as_str())
        })?;
    Ok(Revision::new(
        r.try_get("id").map_err(|e| map_db_err("read id", &e))?,
        r.try_get("node_id")
            .map_err(|e| map_db_err("read node_id", &e))?,
        r.try_get("base_revision_id")
            .map_err(|e| map_db_err("read base_rev", &e))?,
        content,
        r.try_get("content_hash")
            .map_err(|e| map_db_err("read hash", &e))?,
        r.try_get("size_bytes")
            .map_err(|e| map_db_err("read size", &e))?,
        r.try_get("mime_type")
            .map_err(|e| map_db_err("read mime", &e))?,
        RevisionStatus::try_from(status_str.as_str())?,
        r.try_get("actor")
            .map_err(|e| map_db_err("read actor", &e))?,
        r.try_get("created_at")
            .map_err(|e| map_db_err("read created_at", &e))?,
    )
    .with_provenance(integrity_status, content_ownership))
}

pub(crate) fn optional_postgres_text(row: &PgRow, column: &str) -> Result<Option<String>, FsError> {
    row.try_get(column)
        .map_err(|error| map_db_err("read revision metadata", &error))
}

/// current_only 档位的当前内容行解码（nodes 内容列；schema/0005 §2）。
///
/// 文件行的 `content_text`/`content_key` 严格二选一；其余内容事实列按 CHECK 非空。
/// 违反即 `internal`（宿主食表坏了契约，降级为猜测比报错更糟）。
pub(crate) fn row_to_content_snapshot(r: &PgRow) -> Result<ContentSnapshot, FsError> {
    let content_text: Option<String> = r
        .try_get("content_text")
        .map_err(|e| map_db_err("read content_text", &e))?;
    let content_key: Option<String> = r
        .try_get("content_key")
        .map_err(|e| map_db_err("read content_key", &e))?;
    let content = match (content_text, content_key) {
        (Some(text), None) => RevisionContent::Inline { text },
        (None, Some(content_key)) => RevisionContent::External { content_key },
        (None, None) => {
            return Err(FsError::new(
                ErrorCode::Internal,
                "current_only file row carries neither content_text nor content_key",
            ));
        }
        (Some(_), Some(_)) => {
            return Err(FsError::new(
                ErrorCode::Internal,
                "current_only file row violates the content_text/content_key XOR",
            ));
        }
    };
    let required = |column: &str| -> Result<String, FsError> {
        r.try_get::<Option<String>, _>(column)
            .map_err(|e| map_db_err("read content fact", &e))?
            .ok_or_else(|| {
                FsError::new(
                    ErrorCode::Internal,
                    format!("current_only file row is missing content fact {column}"),
                )
            })
    };
    let required_i64 = |column: &str| -> Result<i64, FsError> {
        r.try_get::<Option<i64>, _>(column)
            .map_err(|e| map_db_err("read content fact", &e))?
            .ok_or_else(|| {
                FsError::new(
                    ErrorCode::Internal,
                    format!("current_only file row is missing content fact {column}"),
                )
            })
    };
    let integrity_status = IntegrityStatus::try_from(required("integrity_status")?.as_str())?;
    let content_ownership = ContentOwnership::try_from(required("content_ownership")?.as_str())?;
    Ok(ContentSnapshot::new(
        r.try_get("id").map_err(|e| map_db_err("read id", &e))?,
        content,
        required("content_hash")?,
        required_i64("size_bytes")?,
        required("mime_type")?,
        integrity_status,
        content_ownership,
        r.try_get("actor")
            .map_err(|e| map_db_err("read actor", &e))?,
    ))
}

pub(crate) fn row_to_opentry(r: &PgRow) -> Result<OpEntry, FsError> {
    let op_str: String = r.try_get("op").map_err(|e| map_db_err("read op", &e))?;
    Ok(OpEntry::new(
        r.try_get("log_id")
            .map_err(|e| map_db_err("read log_id", &e))?,
        r.try_get("workspace_id")
            .map_err(|e| map_db_err("read ws", &e))?,
        r.try_get("node_id")
            .map_err(|e| map_db_err("read node_id", &e))?,
        OpKind::try_from(op_str.as_str())?,
        r.try_get("actor")
            .map_err(|e| map_db_err("read actor", &e))?,
        r.try_get("idempotency_key")
            .map_err(|e| map_db_err("read idem", &e))?,
        r.try_get("from_revision_id")
            .map_err(|e| map_db_err("read from_rev", &e))?,
        r.try_get("to_revision_id")
            .map_err(|e| map_db_err("read to_rev", &e))?,
        r.try_get("detail")
            .map_err(|e| map_db_err("read detail", &e))?,
        r.try_get("created_at")
            .map_err(|e| map_db_err("read created_at", &e))?,
    ))
}

pub(crate) fn decode_postgres_json<T: serde::de::DeserializeOwned>(
    value: serde_json::Value,
    field: &str,
) -> Result<T, FsError> {
    serde_json::from_value(value).map_err(|error| {
        FsError::new(
            ErrorCode::Internal,
            format!("invalid {field} JSON in database: {error}"),
        )
    })
}

pub(crate) fn row_to_staging_session(row: &PgRow) -> Result<StagingSessionInfo, FsError> {
    let result = row
        .try_get::<Option<serde_json::Value>, _>("result")
        .map_err(|error| map_db_err("read staging result", &error))?
        .map(|value| decode_postgres_json::<StagedCommit>(value, "staging result"))
        .transpose()?;
    let mut session = StagingSessionInfo::builder()
        .id(row
            .try_get("id")
            .map_err(|error| map_db_err("read staging id", &error))?)
        .workspace_id(
            row.try_get("workspace_id")
                .map_err(|error| map_db_err("read staging workspace", &error))?,
        )
        .status(StagingStatus::try_from(
            row.try_get::<String, _>("status")
                .map_err(|error| map_db_err("read staging status", &error))?
                .as_str(),
        )?)
        .request_fingerprint(
            row.try_get("request_fingerprint")
                .map_err(|error| map_db_err("read staging fingerprint", &error))?,
        )
        .expires_at(
            row.try_get("expires_at")
                .map_err(|error| map_db_err("read staging expiry", &error))?,
        )
        .created_at(
            row.try_get("created_at")
                .map_err(|error| map_db_err("read staging creation", &error))?,
        )
        .build();
    session.actor = row
        .try_get::<Option<String>, _>("actor")
        .map_err(|error| map_db_err("read staging actor", &error))?
        .map(Actor::raw)
        .transpose()?;
    session.idempotency_key = row
        .try_get("idempotency_key")
        .map_err(|error| map_db_err("read staging idempotency key", &error))?;
    session.result = result;
    session.finalized_at = row
        .try_get("finalized_at")
        .map_err(|error| map_db_err("read staging finalized time", &error))?;
    session.validate()?;
    Ok(session)
}

pub(crate) fn row_to_staged_op(row: &PgRow) -> Result<StagedOpRecord, FsError> {
    let payload = row
        .try_get::<serde_json::Value, _>("payload")
        .map_err(|error| map_db_err("read staged payload", &error))?;
    let mut record = StagedOpRecord::builder()
        .op_id(
            row.try_get("op_id")
                .map_err(|error| map_db_err("read staged op id", &error))?,
        )
        .session_id(
            row.try_get("session_id")
                .map_err(|error| map_db_err("read staged session id", &error))?,
        )
        .ordinal(
            row.try_get::<i64, _>("ordinal")
                .map_err(|error| map_db_err("read staged ordinal", &error))?
                .try_into()
                .map_err(|error| {
                    FsError::new(
                        ErrorCode::Internal,
                        format!("invalid staged ordinal in database: {error}"),
                    )
                })?,
        )
        .operation(decode_postgres_json(payload, "staged payload")?)
        .request_fingerprint(
            row.try_get("request_fingerprint")
                .map_err(|error| map_db_err("read staged fingerprint", &error))?,
        )
        .created_at(
            row.try_get("created_at")
                .map_err(|error| map_db_err("read staged creation", &error))?,
        )
        .build();
    record.content_key = row
        .try_get("content_key")
        .map_err(|error| map_db_err("read staged content key", &error))?;
    record.validate()?;
    Ok(record)
}

pub(crate) fn row_to_upload_request(
    row: &PgRow,
    revision_chain: RevisionChain,
) -> Result<UploadRequest, FsError> {
    let result = row
        .try_get::<Option<serde_json::Value>, _>("result")
        .map_err(|error| map_db_err("read upload result", &error))?
        .map(|value| StoredUploadResult::decode_json(value, revision_chain))
        .transpose()?;
    let expected_size = row
        .try_get::<i64, _>("expected_size")
        .map_err(|error| map_db_err("read upload size", &error))?
        .try_into()
        .map_err(|error| {
            FsError::new(
                ErrorCode::Internal,
                format!("invalid upload size in database: {error}"),
            )
        })?;
    let path: String = row
        .try_get("path")
        .map_err(|error| map_db_err("read upload path", &error))?;
    let mut request = UploadRequest::builder()
        .id(row
            .try_get("id")
            .map_err(|error| map_db_err("read upload id", &error))?)
        .workspace_id(
            row.try_get("workspace_id")
                .map_err(|error| map_db_err("read upload workspace", &error))?,
        )
        .path(WorkspacePath::new(&path)?)
        .staging_key(
            row.try_get("staging_key")
                .map_err(|error| map_db_err("read upload staging key", &error))?,
        )
        .expected_hash(
            row.try_get("expected_hash")
                .map_err(|error| map_db_err("read upload hash", &error))?,
        )
        .expected_size(expected_size)
        .mime_type(
            row.try_get("mime_type")
                .map_err(|error| map_db_err("read upload MIME", &error))?,
        )
        .status(UploadStatus::try_from(
            row.try_get::<String, _>("status")
                .map_err(|error| map_db_err("read upload status", &error))?
                .as_str(),
        )?)
        .request_fingerprint(
            row.try_get("request_fingerprint")
                .map_err(|error| map_db_err("read upload fingerprint", &error))?,
        )
        .expires_at(
            row.try_get("expires_at")
                .map_err(|error| map_db_err("read upload expiry", &error))?,
        )
        .created_at(
            row.try_get("created_at")
                .map_err(|error| map_db_err("read upload creation", &error))?,
        )
        .build();
    request.base_revision_id = row
        .try_get("base_revision_id")
        .map_err(|error| map_db_err("read upload base revision", &error))?;
    request.actor = row
        .try_get::<Option<String>, _>("actor")
        .map_err(|error| map_db_err("read upload actor", &error))?
        .map(Actor::raw)
        .transpose()?;
    request.idempotency_key = row
        .try_get("idempotency_key")
        .map_err(|error| map_db_err("read upload idempotency key", &error))?;
    request.result = result;
    request.finalized_at = row
        .try_get("finalized_at")
        .map_err(|error| map_db_err("read upload finalized time", &error))?;
    request.validate()?;
    Ok(request)
}
