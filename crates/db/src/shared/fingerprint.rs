use holtfs_core::{ErrorCode, FsError, Node};
use serde_json::Value;

/// Request fingerprint for idempotency conflict detection.
///
/// JSON is responsible for escaping hostile field values so delimiter collisions
/// cannot forge a colliding fingerprint.
pub(crate) fn fingerprint(pairs: &[(&str, &str)]) -> String {
    let fields = pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), Value::String((*value).to_string())))
        .collect::<serde_json::Map<_, _>>();
    Value::Object(fields).to_string()
}

/// Decode a stored `result_node` snapshot from an idempotency detail payload.
pub(crate) fn replay_node_snapshot(detail: &Value) -> Result<Option<Node>, FsError> {
    detail
        .get("result_node")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| {
            FsError::new(
                ErrorCode::Internal,
                format!("invalid node snapshot in idempotency record: {error}"),
            )
        })
}
