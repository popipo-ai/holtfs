# 0014-approval-events-design —— 审批事件接口

Status: Draft · Owner: holtfs 团队 · Last updated: 2026-08-22
Depends on: [0001-holtfs-design](./0001-holtfs-design.md)（§3 v1 边界「审批 webhook 只留事件接口」、§7 三层事务）、[0012-security-policy-design](./0012-security-policy-design.md)

## 1. Purpose

anchor 的 v1 边界把「审批 webhook」划为 OUT，只保留事件接口。本 spec 定义这个接口：宿主（而非 HoltFS）实现审批流时，需要一个**可靠的领域事件触发器**——「agent 提交了一批暂存改动」「有人 finalize 了一个上传」——宿主收到事件后去评审、再决定是否 `commit_staged`。

典型审批流（sandbox writeback / 人工评审场景）：

```text
agent:  stage() → write/edit/move... → （停）
HoltFS: 发出 staging_session_created / staging_ops_appended 事件
宿主:   收到事件 → 通知评审（自己的 webhook/队列/工单，随便）→ 人审通过
宿主:   commit_staged(session)   ← 「门」在宿主手里
```

**核心边界（写死，防止误读）**：事件只是**触发器**，不是「门」。门是「commit 只能由宿主发起」这个事实。因此事件发射的失败/缓慢**绝不能**影响 op 本身的成败——否则一个挂掉的 webhook 会把文件系统拖成不可用。

## 2. 接口形态

```rust
/// 宿主实现，经 facade 装配注入；None 时零开销。
#[async_trait]
pub trait EventSink: Send + Sync + Debug {
    /// 尽力发射；实现自身负责超时/重试/持久化。
    async fn emit(&self, event: DomainEvent) -> Result<(), EventSinkError>;
}

pub struct DomainEvent {
    pub id: Uuid,                 // 等于 op_log.log_id（写 op 事件）或新生成（生命周期事件）
    pub kind: EventKind,
    pub workspace: Uuid,
    pub actor: Option<String>,
    pub path: Option<String>,     // 已经过 INV-1 净化（控制字符在写入边界被拒）
    pub node_id: Option<Uuid>,
    pub at: DateTime<Utc>,
    pub detail: serde_json::Value, // 小payload：staging op 数、upload size 等；永不含内容字节与秘密
}

pub enum EventKind {
    OpCommitted(OpKind),          // create/write/mkdir/move/delete/restore/undo/commit
    StagingCreated, StagingOpsAppended { count: u32 },
    StagingCommitted, StagingAborted, StagingExpired,
    UploadRequested, UploadFinalized, UploadAborted, UploadExpired,
    Adopted, GcCompleted { deleted: u64 },
}
```

装配：`FsConfig` 增加 `event_sink: Option<Arc<dyn EventSink>>`（默认 None；builder 链式设置）。**只对 Rust in-process 宿主开放**——跨 FFI 的回调要解决生命周期/线程模型，v1.1 不做；Node/Python/Go 宿主的审批流继续走 staging 轮询（`get_staging`），这条限制写进 SDK 文档。

## 3. 发射语义（这些是故意的取舍）

1. **发射点**：op 在 DB 事务**提交成功后**发射（提交前发射会让宿主观察到可能回滚的幻象状态）。staging 的生命周期事件在状态机转换成功后发射。
2. **best-effort**：core 把事件推进有界内存 channel，独立 task 消费；channel 满 → 丢弃并计入 `events_dropped` 计数（ facade 暴露只读指标）。sink 返回错误只记录，不回传 op 调用方。
3. **顺序**：同一 workspace 的事件按 op_log 顺序（log_id 有序）发射；跨 workspace 不保证顺序。
4. **至少一次 vs 精确一次**：不承诺。事件是触发器不是账本——账本永远是 op_log；宿主对同 id 事件幂等处理（id 就是 log_id，天然可去重）。
5. **崩溃窗口**：进程在「提交成功」与「发射」之间崩溃 → 事件丢失。可接受的依据：宿主的对账机制是轮询 op_log/staging 状态（`query_ops`/`get_staging`），事件只是低延迟优化。需要无丢失的宿主应轮询而不是依赖事件——文档写明。

## 4. 与安全契约的关系（0012）

- 事件 payload 属于 R1 管辖：**不含内容字节、连接串、bucket、宿主路径**；path 字段是 workspace 相对路径（写入边界已过 INV-1 控制字符拒绝）；
- `EventSink` 是宿主提供的代码，运行在宿主信任域；sink 拿到的事件只含 §2 列出的字段（类型层保证，非纪律保证）；
- 事件接口不改变表所有权（R5）：它是只读投影，宿主对 op_log 的直接 SQL 读取仍是宿主自己的连接自己的事。

## 5. Interface deltas

- `holtfs-core`：`EventSink` trait + `DomainEvent`/`EventKind`（`#[non_exhaustive]` + serde）；`FsConfig` 增加可选 sink；facade 装配注入。
- 发射点：写 op 成功路径（ops 层）+ staging/upload 生命周期（lifecycle 层）。
- 无 schema 变更、无 SDK 变更、无 CLI 变更。
- 文档：docs/sdk.md 增加「审批流怎么接」一节（事件接口 for Rust 宿主；staging 轮询 for FFI 宿主）。

## 6. 验证要点

- sink 收到的事件顺序、字段、id 与 op_log 行一一对应（契约矩阵六组合）；
- sink 抛错/阻塞不传播到 op 调用方（op 照常成功）；channel 满时丢弃计数正确；
- staging 全生命周期事件序列正确（created → appended×N → committed/aborted/expired 恰一）；
- 崩溃窗口措辞的文档断言（docs 检查）。

## 7. 决策记录

- **D1 · 事件 ≠ 门**：审批的强制点是「commit 由宿主发起」，事件只触发。把发射做成同步阻塞会破坏 R8（有界执行）与可用性——sink 故障不应拖垮文件操作。
- **D2 · 提交后发射**：宁可让宿主晚看到，不可让宿主看到幻象。宿主需要事务内观察时用 `OpCtx.tx`（Rust 宿主本就同连接可读）。
- **D3 · 只对 Rust 宿主开放**：FFI 回调的生命周期/线程成本超过 v1.1 收益；FFI 宿主用 staging 轮询（语义等价，延迟略高）。触发重估：真实 FFI 宿主提出事件推送需求。
- **D4 · 不建事件表**：事件是 op_log 的领域投影 + staging 状态机转换；需要持久事件的宿主在自己的 sink 里落库/入队（那是宿主的存储决策，不是 HoltFS 的）。
- **D5 · 可丢弃 + 可轮询对账**：channel 有界、满则丢弃并计数；语义完整性由「op_log 可轮询」兜底——事件通道只承诺低延迟，不承诺不丢。

## 8. Cross-references

- ← [0001-holtfs-design](./0001-holtfs-design.md) §3（v1 边界出处）、§7（三层事务）
- ← [0012-security-policy-design](./0012-security-policy-design.md)（R1/R5 对事件 payload 的管辖）
- ← [0009-agent-output-integrity-design](./0009-agent-output-integrity-design.md)（path 净化）
- ↔ [0013-savepoint-session-undo-design](./0013-savepoint-session-undo-design.md)（补偿 op 也走 OpCommitted 事件）
