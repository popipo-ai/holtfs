//! savepoint 与会话级 undo（`specs/feat/0013-savepoint-session-undo-design.md`）。
//!
//! 设计约束（不可谈判）：
//! - 历史只增不改：undo 是一批新的补偿 op（前滚），不改写任何既有行；
//! - 内容寻址红利：write 补偿 = 追加指向旧 `content/<sha256>` 的新 revision，零字节搬运；
//! - 受限写语义不破：补偿只用既有写原语（create/write/move/delete/restore）；
//! - op_log 是事实源：批次 marker + 派生幂等键（`{batch}:undo-comp:{log_id}`）， 重放返回首次报告；
//! - 自治多步协调器：不进 `ScopedFs`、不持有宿主事务（D4）；Abort 策略经 `begin_batch`
//!   把全批放进一个内部事务边界（§2.5）。

use std::any::Any;

use chrono::Utc;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::{
    error::{ErrorCode, FsError},
    ports::DbAdapter,
    types::{
        Actor, ConflictPolicy, ContentWriteResult, DbReadCtx, NewRevision, OpCtx, OpEntry,
        OpFilter, OpKind, RevertedOp, RevisionStatus, Savepoint, UndoConflict, UndoOpts,
        UndoReport,
    },
};

/// 读取当前水位并返回 token（服务端零存储——op_log 即全部状态）。
pub async fn savepoint(db: &dyn DbAdapter, ws: Uuid) -> Result<Savepoint, FsError> {
    let ops = db
        .query_ops(ws, OpFilter::new().with_limit(1), DbReadCtx::autonomous())
        .await?;
    let watermark = ops.first().map_or(Uuid::nil(), |entry| entry.log_id);
    Ok(Savepoint {
        workspace: ws,
        watermark,
        created_at: Utc::now(),
    })
}

/// 逆序补偿：把水位之后的整批写操作倒回。补偿批次的冲突语义见 0013 §2.4——
/// 目标当前状态必须等于「水位后 op 序列推出的应有状态」，否则按策略跳过或回滚。
pub async fn undo_to(
    db: &dyn DbAdapter,
    ws: Uuid,
    actor: &Actor,
    savepoint: &Savepoint,
    opts: UndoOpts,
) -> Result<UndoReport, FsError> {
    if savepoint.workspace != ws {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "savepoint belongs to a different workspace",
        ));
    }
    let batch_fp = batch_fingerprint(ws, savepoint.watermark, opts.on_conflict);

    // 批次重放：同键同指纹返回首次报告（不重做任何补偿）。
    if let Some(key) = opts.idempotency_key.as_deref() {
        let prior = db
            .query_ops(
                ws,
                OpFilter::new()
                    .with_op(OpKind::Undo)
                    .with_idempotency_key(key)
                    .with_limit(1),
                DbReadCtx::autonomous(),
            )
            .await?;
        if let Some(entry) = prior.first() {
            let stored = entry
                .detail
                .get("request_fingerprint")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if stored != batch_fp {
                return Err(FsError::idempotency_conflict(key));
            }
            if let Some(report_value) = entry.detail.get("report") {
                let report: UndoReport =
                    serde_json::from_value(report_value.clone()).map_err(|_| {
                        FsError::new(
                            ErrorCode::Internal,
                            "undo replay record holds an undecodable report",
                        )
                    })?;
                return Ok(report);
            }
            return Err(FsError::new(
                ErrorCode::Internal,
                "undo replay record is missing its report",
            ));
        }
    }

    let entries = db
        .query_ops(
            ws,
            OpFilter::new().with_after(savepoint.watermark),
            DbReadCtx::autonomous(),
        )
        .await?;

    // 已被既往 undo 批次补偿过的原 op 不再重复补偿——否则嵌套 undo（redo 语义，
    // 0013 §2.3 逆映射表 undo 行）会把已倒回的 op 再倒一次。补偿行的派生幂等键
    // 携带 `{batch}:undo-comp:{source_log_id}`，扫描时还原出已补偿集合。
    let compensated = compensated_sources(&entries);
    // 补偿行始终携带派生键（调用方没给批次键时内部生成），保证后续批次能识别。
    let batch_key = opts
        .idempotency_key
        .clone()
        .unwrap_or_else(|| format!("undo-{}", Uuid::new_v4()));
    let scan = Scan {
        entries: &entries,
        compensated: &compensated,
        batch_key: &batch_key,
    };

    let mut report = UndoReport::default();
    match opts.on_conflict {
        ConflictPolicy::Abort => {
            apply_abort_batch(db, ws, actor, &scan, &opts, &batch_fp, &mut report).await?;
        }
        ConflictPolicy::Skip => {
            apply_all(db, ws, actor, &scan, None, &mut report).await?;
            report.completed = report.conflicts.is_empty();
            write_marker(db, ws, actor, &opts, &batch_fp, &report, None).await?;
        }
    }
    Ok(report)
}

/// Abort 策略：全批补偿 + marker 放进一个内部事务，任一冲突即整批回滚（0013 §2.5）。
async fn apply_abort_batch(
    db: &dyn DbAdapter,
    ws: Uuid,
    actor: &Actor,
    scan: &Scan<'_>,
    opts: &UndoOpts,
    batch_fp: &str,
    report: &mut UndoReport,
) -> Result<(), FsError> {
    let mut batch = db.begin_batch().await?;
    let outcome = apply_all(db, ws, actor, scan, Some(&mut *batch), report).await;
    match outcome {
        Ok(()) if report.conflicts.is_empty() => {
            write_marker(db, ws, actor, opts, batch_fp, report, Some(&mut *batch)).await?;
            db.commit_batch(batch).await?;
            report.completed = true;
        }
        Ok(()) => {
            // 任一冲突 → 整批回滚（补偿与 marker 都不落）。
            let _ = db.rollback_batch(batch).await;
            report.reverted.clear();
            report.completed = false;
        }
        Err(error) => {
            let _ = db.rollback_batch(batch).await;
            return Err(error);
        }
    }
    Ok(())
}

/// 补偿行派生幂等键的中缀（`{batch}:undo-comp:{source_log_id}`）。
const COMP_KEY_INFIX: &str = ":undo-comp:";

/// 从扫描到的 op 行还原「已被既往批次补偿过的原 op log_id」集合。
fn compensated_sources(entries: &[OpEntry]) -> std::collections::HashSet<Uuid> {
    entries
        .iter()
        .filter_map(|entry| entry.idempotency_key.as_deref())
        .filter_map(|key| key.rsplit_once(COMP_KEY_INFIX).map(|(_, source)| source))
        .filter_map(|source| Uuid::parse_str(source).ok())
        .collect()
}

/// 补偿计划（逆映射表，0013 §2.3）。
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// commit/undo marker：不映射。
    Skip,
    /// 无法补偿（如 move 的 detail 缺 from_parent/from_name）——直接进冲突报告。
    Uncompensatable(String),
    /// create/mkdir 的补偿，或 restore 的补偿（同批次再软删除）。
    SoftDelete(Uuid),
    /// write 的补偿：追加指向 from_revision 内容的新 revision。
    WriteBack { node: Uuid, target: Uuid },
    /// move 的补偿：移回 from_parent/from_name。
    MoveBack {
        node: Uuid,
        parent: Option<Uuid>,
        name: String,
    },
    /// delete 的补偿：恢复同批删除。
    Restore(Uuid),
}

fn classify(entry: &OpEntry) -> Plan {
    let Some(node) = entry.node_id else {
        return Plan::Skip; // commit/undo 批次 marker（node 为空）
    };
    match entry.op {
        OpKind::Commit => Plan::Skip,
        // create/mkdir 补偿为软删除；restore 的补偿对称地也是软删除（同批次）。
        OpKind::Create | OpKind::Mkdir | OpKind::Restore => Plan::SoftDelete(node),
        // write 与其补偿行（op='undo' 的 write-back，from_revision 指向待恢复内容）
        // 共用同一逆映射——嵌套 undo 由此获得 redo 语义（0013 §2.3）。
        OpKind::Write | OpKind::Undo => match entry.from_revision_id {
            Some(target) => Plan::WriteBack { node, target },
            // 首次创建后的首写没有 from_revision——按 create 补偿（软删除节点）。
            None => Plan::SoftDelete(node),
        },
        OpKind::Move => {
            let from_parent = entry
                .detail
                .get("from_parent")
                .and_then(serde_json::Value::as_str)
                .and_then(|raw| Uuid::parse_str(raw).ok());
            let missing_parent_key = entry.detail.get("from_parent").is_none();
            let from_name = entry
                .detail
                .get("from_name")
                .and_then(serde_json::Value::as_str);
            match (missing_parent_key, from_name) {
                (false, Some(name)) => Plan::MoveBack {
                    node,
                    parent: from_parent,
                    name: name.to_string(),
                },
                _ => Plan::Uncompensatable(
                    "move record predates from_parent/from_name detail (cannot compensate)"
                        .to_string(),
                ),
            }
        }
        OpKind::Delete => Plan::Restore(node),
    }
}

/// 一次 undo 扫描的输入：水位后的 op 序列、既往批次已补偿集合、本批次派生键前缀。
struct Scan<'a> {
    entries: &'a [OpEntry],
    compensated: &'a std::collections::HashSet<Uuid>,
    batch_key: &'a str,
}

/// 逐 op 补偿。`batch` 为 `Some` 时全部 op 加入该事务边界（Abort 策略）。
/// `scan.compensated` 中的原 op（既往批次已补偿）跳过；其余补偿行携带
/// `{batch_key}:undo-comp:{source_log_id}` 派生键。
async fn apply_all(
    db: &dyn DbAdapter,
    ws: Uuid,
    actor: &Actor,
    scan: &Scan<'_>,
    batch: Option<&mut (dyn Any + Send)>,
    report: &mut UndoReport,
) -> Result<(), FsError> {
    let abort = batch.is_some();
    let mut batch = batch;
    for entry in scan.entries {
        if scan.compensated.contains(&entry.log_id) {
            continue;
        }
        let plan = classify(entry);
        if matches!(plan, Plan::Skip) {
            continue;
        }
        let comp_key = format!("{}:undo-comp:{}", scan.batch_key, entry.log_id);
        let outcome = apply_one(
            db,
            ws,
            actor,
            entry,
            &plan,
            Some(comp_key.clone()),
            batch.as_deref_mut(),
        )
        .await;
        match outcome {
            Ok(()) => {
                report.reverted.push(RevertedOp {
                    source_log_id: entry.log_id,
                    op: entry.op,
                    node_id: entry.node_id,
                    compensation_idempotency_key: Some(comp_key),
                });
            }
            Err(conflict) if conflict.code == ErrorCode::Conflict => {
                report.conflicts.push(conflict_to_entry(entry, conflict));
                if abort {
                    return Ok(());
                }
            }
            Err(error)
                if error.code == ErrorCode::NotFound || error.code == ErrorCode::NotEmpty =>
            {
                report.conflicts.push(conflict_to_entry(entry, error));
                if abort {
                    return Ok(());
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn conflict_to_entry(entry: &OpEntry, error: FsError) -> UndoConflict {
    UndoConflict {
        source_log_id: entry.log_id,
        op: entry.op,
        node_id: entry.node_id,
        expected: format!("post-state of {} op", entry.op.as_str()),
        actual: error.message,
    }
}

fn make_op_ctx<'t>(
    actor: &Actor,
    tx: Option<&'t mut (dyn Any + Send)>,
    comp_key: Option<&str>,
) -> OpCtx<'t> {
    let ctx = match tx {
        Some(handle) => OpCtx::in_host_tx(actor.clone(), handle),
        None => OpCtx::autonomous(actor.clone()),
    };
    match comp_key {
        Some(key) => ctx.with_idempotency_key(key),
        None => ctx,
    }
}

/// 单个补偿 op：冲突检查 + 应用。`Conflict`/`NotFound`/`NotEmpty` 由调用方归入报告。
async fn apply_one(
    db: &dyn DbAdapter,
    ws: Uuid,
    actor: &Actor,
    entry: &OpEntry,
    plan: &Plan,
    comp_key: Option<String>,
    mut batch: Option<&mut (dyn Any + Send)>,
) -> Result<(), FsError> {
    match plan {
        Plan::Skip => Ok(()),
        Plan::Uncompensatable(reason) => Err(FsError::new(ErrorCode::Conflict, reason.clone())),
        Plan::SoftDelete(node) => {
            db.soft_delete(*node, false, make_op_ctx(actor, batch, comp_key.as_deref()))
                .await?;
            Ok(())
        }
        Plan::Restore(node) => {
            db.restore(*node, make_op_ctx(actor, batch, comp_key.as_deref()))
                .await?;
            Ok(())
        }
        Plan::MoveBack { node, parent, name } => {
            // 状态校验：当前 parent/name 必须等于原 move 的 new_parent/new_name
            //（否则第三方在水位后动过它——0013 §2.4）。
            let expected_parent: Option<Uuid> = entry
                .detail
                .get("new_parent")
                .and_then(serde_json::Value::as_str)
                .and_then(|raw| Uuid::parse_str(raw).ok());
            let expected_name = entry
                .detail
                .get("new_name")
                .and_then(serde_json::Value::as_str);
            let current = db
                .get_node(
                    ws,
                    *node,
                    match batch.as_deref_mut() {
                        Some(handle) => DbReadCtx::in_host_tx(handle),
                        None => DbReadCtx::autonomous(),
                    },
                )
                .await?;
            let name_matches = expected_name == Some(current.name.as_str());
            if current.parent_id != expected_parent || !name_matches {
                return Err(FsError::new(
                    ErrorCode::Conflict,
                    format!(
                        "node {node} is now at parent={:?} name={}, expected the state after the \
                         original move",
                        current.parent_id, current.name
                    ),
                ));
            }
            db.move_node(
                *node,
                *parent,
                name,
                make_op_ctx(actor, batch, comp_key.as_deref()),
            )
            .await?;
            Ok(())
        }
        Plan::WriteBack { node, target } => {
            // 内容寻址：追加指向旧内容的新 revision；base = 原 write 的 to_revision，
            // write_content 内部的 CAS（WHERE current_revision_id=$3）原子兜底并发。
            let target_rev = db.read_revision(*target, DbReadCtx::autonomous()).await?;
            if target_rev.node_id != *node || target_rev.status != RevisionStatus::Committed {
                return Err(FsError::new(
                    ErrorCode::Conflict,
                    format!("revision {target} is not a committed revision of node {node}"),
                ));
            }
            let Some(base) = entry.to_revision_id else {
                return Err(FsError::new(
                    ErrorCode::Internal,
                    "write op is missing to_revision_id",
                ));
            };
            let compensation = NewRevision::new(
                Some(base),
                target_rev.content.clone(),
                target_rev.content_hash.clone(),
                target_rev.size_bytes,
                target_rev.mime_type.clone(),
                RevisionStatus::Committed,
            )
            .with_operation(OpKind::Undo);
            // full 档的撤销写回是真实 revision；Unversioned 分支在 current_only 分流
            // 落地前不可达（0022 Phase 4）。
            match db
                .write_content(
                    *node,
                    compensation,
                    make_op_ctx(actor, batch, comp_key.as_deref()),
                )
                .await?
            {
                ContentWriteResult::Versioned(_) => Ok(()),
                ContentWriteResult::Unversioned(_) => {
                    Err(crate::ops::unexpected_unversioned("write_content"))
                }
            }
        }
    }
}

/// 批次 marker：op='undo'，detail 携带水位、指纹与报告（重放据此返回首次报告）。
async fn write_marker(
    db: &dyn DbAdapter,
    ws: Uuid,
    actor: &Actor,
    opts: &UndoOpts,
    batch_fp: &str,
    report: &UndoReport,
    batch: Option<&mut (dyn Any + Send)>,
) -> Result<(), FsError> {
    let detail = json!({
        "request_fingerprint": batch_fp,
        "report": report,
        "watermark_ops": report.reverted.len() + report.conflicts.len(),
    });
    let ctx = match batch {
        Some(handle) => OpCtx::in_host_tx(actor.clone(), handle),
        None => OpCtx::autonomous(actor.clone()),
    };
    let ctx = match &opts.idempotency_key {
        Some(key) => ctx.with_idempotency_key(key.clone()),
        None => ctx,
    };
    db.log_operation(
        ws,
        crate::types::OpLogWrite {
            node: None,
            op: OpKind::Undo,
            actor: actor.as_str().to_string(),
            idempotency_key: opts.idempotency_key.clone(),
            from_revision: None,
            to_revision: None,
            detail,
        },
        ctx,
    )
    .await?;
    Ok(())
}

fn batch_fingerprint(ws: Uuid, watermark: Uuid, policy: ConflictPolicy) -> String {
    use std::fmt::Write as _;
    let policy_str = match policy {
        ConflictPolicy::Skip => "skip",
        ConflictPolicy::Abort => "abort",
    };
    let canonical = format!("undo_to|{ws}|{watermark}|{policy_str}");
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    hasher.finalize().iter().fold(String::new(), |mut acc, b| {
        let _ = write!(acc, "{b:02x}");
        acc
    })
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone as _;

    use super::*;

    fn entry(op: OpKind, node: Option<Uuid>, from_revision: Option<Uuid>) -> OpEntry {
        OpEntry {
            log_id: Uuid::now_v7(),
            workspace_id: Uuid::now_v7(),
            node_id: node,
            op,
            actor: None,
            idempotency_key: None,
            from_revision_id: from_revision,
            to_revision_id: None,
            detail: serde_json::json!({}),
            created_at: Utc.timestamp_opt(0, 0).unwrap(),
        }
    }

    #[test]
    fn classify_inverse_map_covers_every_op_kind() {
        let node = Uuid::now_v7();
        let rev = Uuid::now_v7();
        // commit marker 与无节点行跳过。
        assert_eq!(
            classify(&entry(OpKind::Commit, Some(node), None)),
            Plan::Skip
        );
        assert_eq!(classify(&entry(OpKind::Write, None, Some(rev))), Plan::Skip);
        // create/mkdir/restore → 软删除。
        for op in [OpKind::Create, OpKind::Mkdir, OpKind::Restore] {
            assert_eq!(
                classify(&entry(op, Some(node), None)),
                Plan::SoftDelete(node)
            );
        }
        // delete → restore。
        assert_eq!(
            classify(&entry(OpKind::Delete, Some(node), None)),
            Plan::Restore(node)
        );
        // write：有 from_revision → write-back；无（首写）→ 软删除。
        assert_eq!(
            classify(&entry(OpKind::Write, Some(node), Some(rev))),
            Plan::WriteBack { node, target: rev }
        );
        assert_eq!(
            classify(&entry(OpKind::Write, Some(node), None)),
            Plan::SoftDelete(node)
        );
        // undo 补偿行（write-back 留下 op='undo' 且 from_revision 指向待恢复内容）
        // 复用 write 逆映射 → redo 语义。
        assert_eq!(
            classify(&entry(OpKind::Undo, Some(node), Some(rev))),
            Plan::WriteBack { node, target: rev }
        );
    }

    #[test]
    fn classify_move_requires_from_fields() {
        let node = Uuid::now_v7();
        let parent = Uuid::now_v7();
        let mut row = entry(OpKind::Move, Some(node), None);
        row.detail = serde_json::json!({"from_parent": parent.to_string(), "from_name": "a.txt"});
        assert_eq!(
            classify(&row),
            Plan::MoveBack {
                node,
                parent: Some(parent),
                name: "a.txt".to_string()
            }
        );
        // 根目录移动：from_parent 显式为 null → parent None 仍可补偿。
        row.detail = serde_json::json!({"from_parent": null, "from_name": "a.txt"});
        assert_eq!(
            classify(&row),
            Plan::MoveBack {
                node,
                parent: None,
                name: "a.txt".to_string()
            }
        );
        // 旧行缺 from_parent 键 → 不可补偿。
        row.detail = serde_json::json!({"from_name": "a.txt"});
        assert!(matches!(classify(&row), Plan::Uncompensatable(_)));
        row.detail = serde_json::json!({"from_parent": parent.to_string()});
        assert!(matches!(classify(&row), Plan::Uncompensatable(_)));
    }

    #[test]
    fn compensated_sources_parses_only_derived_keys() {
        let source_id = Uuid::now_v7();
        let mut comp = entry(OpKind::Delete, Some(Uuid::now_v7()), None);
        comp.idempotency_key = Some(format!("batch-1:undo-comp:{source_id}"));
        let mut caller_keyed = entry(OpKind::Write, Some(Uuid::now_v7()), None);
        caller_keyed.idempotency_key = Some("caller-key".to_string());
        let plain = entry(OpKind::Write, Some(Uuid::now_v7()), None);
        let set = compensated_sources(&[comp, caller_keyed, plain]);
        assert!(set.contains(&source_id));
        assert_eq!(set.len(), 1);
    }

    #[test]
    fn batch_fingerprint_distinguishes_inputs() {
        let ws = Uuid::now_v7();
        let watermark = Uuid::now_v7();
        let base = batch_fingerprint(ws, watermark, ConflictPolicy::Skip);
        assert_eq!(base, batch_fingerprint(ws, watermark, ConflictPolicy::Skip));
        assert_ne!(
            base,
            batch_fingerprint(ws, watermark, ConflictPolicy::Abort)
        );
        assert_ne!(
            base,
            batch_fingerprint(ws, Uuid::now_v7(), ConflictPolicy::Skip)
        );
        assert_ne!(
            base,
            batch_fingerprint(Uuid::now_v7(), watermark, ConflictPolicy::Skip)
        );
    }
}
