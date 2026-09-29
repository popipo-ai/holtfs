//! SQLite row decoders and timestamp helpers.

use holtfs_core::{
    Actor, ContentOwnership, ErrorCode, FsError, IntegrityStatus, Node, NodeKind, OpEntry, OpKind,
    Revision, RevisionChain, RevisionContent, RevisionStatus, StagedCommit, StagedOpRecord,
    StagingSessionInfo, StagingStatus, Storage, StoredUploadResult, UploadRequest, UploadStatus,
    WorkspacePath,
};
use sqlx::Row as _;
use uuid::Uuid;

use crate::error::map_db_err;

pub(crate) fn parse_uuid(s: &str) -> Result<Uuid, FsError> {
    Uuid::parse_str(s)
        .map_err(|e| FsError::new(ErrorCode::Internal, format!("bad uuid in db: {e}")))
}

pub(crate) fn parse_ts(s: &str) -> Result<chrono::DateTime<chrono::Utc>, FsError> {
    s.parse::<chrono::DateTime<chrono::Utc>>()
        .map_err(|e| FsError::new(ErrorCode::Internal, format!("bad timestamp in db: {e}")))
}

pub(crate) fn opt_uuid(s: Option<String>) -> Result<Option<Uuid>, FsError> {
    s.map(|v| parse_uuid(&v)).transpose()
}

pub(crate) fn row_to_node(r: &sqlx::sqlite::SqliteRow) -> Result<Node, FsError> {
    let kind_str: String = r.try_get("kind").map_err(|e| map_db_err("read kind", &e))?;
    Ok(Node::new(
        parse_uuid(
            &r.try_get::<String, _>("id")
                .map_err(|e| map_db_err("read id", &e))?,
        )?,
        parse_uuid(
            &r.try_get::<String, _>("workspace_id")
                .map_err(|e| map_db_err("read ws", &e))?,
        )?,
        opt_uuid(
            r.try_get("parent_id")
                .map_err(|e| map_db_err("read parent_id", &e))?,
        )?,
        r.try_get("name").map_err(|e| map_db_err("read name", &e))?,
        NodeKind::try_from(kind_str.as_str())?,
        opt_uuid(
            r.try_get("current_revision_id")
                .map_err(|e| map_db_err("read cur_rev", &e))?,
        )?,
        r.try_get::<Option<String>, _>("deleted_at")
            .map_err(|e| map_db_err("read deleted_at", &e))?
            .map(|s| parse_ts(&s))
            .transpose()?,
        parse_ts(
            &r.try_get::<String, _>("created_at")
                .map_err(|e| map_db_err("read created_at", &e))?,
        )?,
        parse_ts(
            &r.try_get::<String, _>("modified_at")
                .map_err(|e| map_db_err("read modified_at", &e))?,
        )?,
    ))
}

pub(crate) fn row_to_revision(r: &sqlx::sqlite::SqliteRow) -> Result<Revision, FsError> {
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
    let integrity_status = optional_sqlite_text(r, "integrity_status")?
        .map_or(Ok(IntegrityStatus::Verified), |value| {
            IntegrityStatus::try_from(value.as_str())
        })?;
    let content_ownership = optional_sqlite_text(r, "content_ownership")?
        .map_or(Ok(ContentOwnership::Managed), |value| {
            ContentOwnership::try_from(value.as_str())
        })?;
    Ok(Revision::new(
        parse_uuid(
            &r.try_get::<String, _>("id")
                .map_err(|e| map_db_err("read id", &e))?,
        )?,
        parse_uuid(
            &r.try_get::<String, _>("node_id")
                .map_err(|e| map_db_err("read node_id", &e))?,
        )?,
        opt_uuid(
            r.try_get("base_revision_id")
                .map_err(|e| map_db_err("read base_rev", &e))?,
        )?,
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
        parse_ts(
            &r.try_get::<String, _>("created_at")
                .map_err(|e| map_db_err("read created_at", &e))?,
        )?,
    )
    .with_provenance(integrity_status, content_ownership))
}

pub(crate) fn optional_sqlite_text(
    row: &sqlx::sqlite::SqliteRow,
    column: &str,
) -> Result<Option<String>, FsError> {
    row.try_get(column)
        .map_err(|error| map_db_err("read revision metadata", &error))
}

pub(crate) fn row_to_opentry(r: &sqlx::sqlite::SqliteRow) -> Result<OpEntry, FsError> {
    let op_str: String = r.try_get("op").map_err(|e| map_db_err("read op", &e))?;
    let detail_str: String = r
        .try_get("detail")
        .map_err(|e| map_db_err("read detail", &e))?;
    Ok(OpEntry::new(
        parse_uuid(
            &r.try_get::<String, _>("log_id")
                .map_err(|e| map_db_err("read log_id", &e))?,
        )?,
        parse_uuid(
            &r.try_get::<String, _>("workspace_id")
                .map_err(|e| map_db_err("read ws", &e))?,
        )?,
        opt_uuid(
            r.try_get("node_id")
                .map_err(|e| map_db_err("read node_id", &e))?,
        )?,
        OpKind::try_from(op_str.as_str())?,
        r.try_get("actor")
            .map_err(|e| map_db_err("read actor", &e))?,
        r.try_get("idempotency_key")
            .map_err(|e| map_db_err("read idem", &e))?,
        opt_uuid(
            r.try_get("from_revision_id")
                .map_err(|e| map_db_err("read from_rev", &e))?,
        )?,
        opt_uuid(
            r.try_get("to_revision_id")
                .map_err(|e| map_db_err("read to_rev", &e))?,
        )?,
        serde_json::from_str(&detail_str).map_err(|e| {
            FsError::new(ErrorCode::Internal, format!("bad op_log detail json: {e}"))
        })?,
        parse_ts(
            &r.try_get::<String, _>("created_at")
                .map_err(|e| map_db_err("read created_at", &e))?,
        )?,
    ))
}

pub(crate) fn decode_sqlite_json<T: serde::de::DeserializeOwned>(
    value: &str,
    field: &str,
) -> Result<T, FsError> {
    serde_json::from_str(value).map_err(|error| {
        FsError::new(
            ErrorCode::Internal,
            format!("invalid {field} JSON in database: {error}"),
        )
    })
}

pub(crate) fn row_to_staging_session(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<StagingSessionInfo, FsError> {
    let result = row
        .try_get::<Option<String>, _>("result")
        .map_err(|error| map_db_err("read staging result", &error))?
        .map(|value| decode_sqlite_json::<StagedCommit>(&value, "staging result"))
        .transpose()?;
    let mut session = StagingSessionInfo::builder()
        .id(parse_uuid(
            &row.try_get::<String, _>("id")
                .map_err(|error| map_db_err("read staging id", &error))?,
        )?)
        .workspace_id(parse_uuid(
            &row.try_get::<String, _>("workspace_id")
                .map_err(|error| map_db_err("read staging workspace", &error))?,
        )?)
        .status(StagingStatus::try_from(
            row.try_get::<String, _>("status")
                .map_err(|error| map_db_err("read staging status", &error))?
                .as_str(),
        )?)
        .request_fingerprint(
            row.try_get("request_fingerprint")
                .map_err(|error| map_db_err("read staging fingerprint", &error))?,
        )
        .expires_at(parse_ts(
            &row.try_get::<String, _>("expires_at")
                .map_err(|error| map_db_err("read staging expiry", &error))?,
        )?)
        .created_at(parse_ts(
            &row.try_get::<String, _>("created_at")
                .map_err(|error| map_db_err("read staging creation", &error))?,
        )?)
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
        .try_get::<Option<String>, _>("finalized_at")
        .map_err(|error| map_db_err("read staging finalized time", &error))?
        .map(|value| parse_ts(&value))
        .transpose()?;
    session.validate()?;
    Ok(session)
}

pub(crate) fn row_to_staged_op(row: &sqlx::sqlite::SqliteRow) -> Result<StagedOpRecord, FsError> {
    let payload = row
        .try_get::<String, _>("payload")
        .map_err(|error| map_db_err("read staged payload", &error))?;
    let mut record = StagedOpRecord::builder()
        .op_id(parse_uuid(
            &row.try_get::<String, _>("op_id")
                .map_err(|error| map_db_err("read staged op id", &error))?,
        )?)
        .session_id(parse_uuid(
            &row.try_get::<String, _>("session_id")
                .map_err(|error| map_db_err("read staged session id", &error))?,
        )?)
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
        .operation(decode_sqlite_json(&payload, "staged payload")?)
        .request_fingerprint(
            row.try_get("request_fingerprint")
                .map_err(|error| map_db_err("read staged fingerprint", &error))?,
        )
        .created_at(parse_ts(
            &row.try_get::<String, _>("created_at")
                .map_err(|error| map_db_err("read staged creation", &error))?,
        )?)
        .build();
    record.content_key = row
        .try_get("content_key")
        .map_err(|error| map_db_err("read staged content key", &error))?;
    record.validate()?;
    Ok(record)
}

pub(crate) fn row_to_upload_request(
    row: &sqlx::sqlite::SqliteRow,
    revision_chain: RevisionChain,
) -> Result<UploadRequest, FsError> {
    let result = row
        .try_get::<Option<String>, _>("result")
        .map_err(|error| map_db_err("read upload result", &error))?
        .map(|value| {
            let value: serde_json::Value = decode_sqlite_json(&value, "upload result")?;
            StoredUploadResult::decode_json(value, revision_chain)
        })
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
    let mut request = UploadRequest::builder()
        .id(parse_uuid(
            &row.try_get::<String, _>("id")
                .map_err(|error| map_db_err("read upload id", &error))?,
        )?)
        .workspace_id(parse_uuid(
            &row.try_get::<String, _>("workspace_id")
                .map_err(|error| map_db_err("read upload workspace", &error))?,
        )?)
        .path(WorkspacePath::new(
            &row.try_get::<String, _>("path")
                .map_err(|error| map_db_err("read upload path", &error))?,
        )?)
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
        .expires_at(parse_ts(
            &row.try_get::<String, _>("expires_at")
                .map_err(|error| map_db_err("read upload expiry", &error))?,
        )?)
        .created_at(parse_ts(
            &row.try_get::<String, _>("created_at")
                .map_err(|error| map_db_err("read upload creation", &error))?,
        )?)
        .build();
    request.base_revision_id = opt_uuid(
        row.try_get("base_revision_id")
            .map_err(|error| map_db_err("read upload base revision", &error))?,
    )?;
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
        .try_get::<Option<String>, _>("finalized_at")
        .map_err(|error| map_db_err("read upload finalized time", &error))?
        .map(|value| parse_ts(&value))
        .transpose()?;
    request.validate()?;
    Ok(request)
}

pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}
