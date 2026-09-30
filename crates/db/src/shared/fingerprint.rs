use holtfs_core::{CurrentOnlyWriteReceipt, ErrorCode, FsError, Node};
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

/// Decode the `current_only_result` write receipt from an op-log detail payload
///（schema/0005 §3.2：current_only 文件 create/write 的首次 `Node` 快照）。
///
/// 返回 `None` 表示该 detail 不携带回执（目录创建等沿用 `result_node` 的条目）；
/// 回执存在但形状非法/版本未知即 `internal`——缺失或损坏的已提交结果不得降级为
/// 重新执行。
pub(crate) fn replay_current_only_receipt(detail: &Value) -> Result<Option<Node>, FsError> {
    let Some(receipt_value) = detail.get("current_only_result") else {
        return Ok(None);
    };
    let receipt: CurrentOnlyWriteReceipt =
        serde_json::from_value(receipt_value.clone()).map_err(|error| {
            FsError::new(
                ErrorCode::Internal,
                format!("invalid current_only write receipt in idempotency record: {error}"),
            )
        })?;
    receipt.validate()?;
    // 纵深校验：current_only 快照的 revision 指针恒为空（schema/0005 §3.2）。
    if receipt.node.current_revision_id.is_some() {
        return Err(FsError::new(
            ErrorCode::Internal,
            "current_only write receipt carries a revision id (snapshot invariant violated)",
        ));
    }
    Ok(Some(receipt.node))
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;
    use holtfs_core::NodeKind;
    use uuid::Uuid;

    use super::*;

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

    #[test]
    fn current_only_receipt_decodes_the_first_snapshot() {
        let node = sample_node();
        let detail = serde_json::json!({
            "request_fingerprint": "fp",
            "current_only_result": { "version": 1, "node": &node },
        });
        let replayed = replay_current_only_receipt(&detail)
            .expect("valid receipt")
            .expect("receipt present");
        assert_eq!(replayed, node);
    }

    #[test]
    fn current_only_receipt_absent_is_not_a_receipt() {
        // 目录创建等沿用 result_node 的条目不携带回执 → None（由调用方走快照路径）。
        let detail = serde_json::json!({
            "request_fingerprint": "fp",
            "result_node": sample_node(),
        });
        assert_eq!(
            replay_current_only_receipt(&detail).expect("no receipt"),
            None
        );
    }

    #[test]
    fn current_only_receipt_rejects_bad_payloads() {
        let node = sample_node();
        // 未知版本 → internal（不降级重执行）。
        let bad_version = serde_json::json!({
            "current_only_result": { "version": 2, "node": &node },
        });
        let err = replay_current_only_receipt(&bad_version).expect_err("must reject");
        assert_eq!(err.code, ErrorCode::Internal);
        // 形状非法（node 缺字段）→ internal。
        let malformed = serde_json::json!({
            "current_only_result": { "version": 1, "node": { "id": Uuid::new_v4() } },
        });
        let err = replay_current_only_receipt(&malformed).expect_err("must reject");
        assert_eq!(err.code, ErrorCode::Internal);
        // 快照携带 revision 指针 → 违反 current_only 快照不变量，internal。
        let mut pinned = sample_node();
        pinned.current_revision_id = Some(Uuid::new_v4());
        let with_revision = serde_json::json!({
            "current_only_result": { "version": 1, "node": &pinned },
        });
        let err = replay_current_only_receipt(&with_revision).expect_err("must reject");
        assert_eq!(err.code, ErrorCode::Internal);
        assert!(err.message.contains("revision id"), "{err}");
        // 回执不是对象 → internal。
        let not_object = serde_json::json!({ "current_only_result": "nope" });
        let err = replay_current_only_receipt(&not_object).expect_err("must reject");
        assert_eq!(err.code, ErrorCode::Internal);
    }
}
