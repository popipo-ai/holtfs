# 0013-savepoint-session-undo-design —— savepoint 与会话级 undo

Status: Draft · Owner: holtfs 团队 · Last updated: 2026-08-22
Depends on: [0001-holtfs-design](./0001-holtfs-design.md)（§6 数据模型、§8 L1）、[0009-agent-output-integrity-design](./0009-agent-output-integrity-design.md)

## 1. Purpose

现有 undo 是**单文件**的：`undo(path, to_revision)` 追加一个指向旧内容的新 revision。agent 的真实工作单元是「一轮 turn 的一批改动」——保存上下文、写三个文件、移动一个目录——出错时需要的是**把这批改动整体倒回**，而不是逐个文件找 revision id。本 spec 定义 savepoint（标记一个时间点）与会话级 undo（把水位之后的整批写操作补偿倒回）。

设计约束（来自现有架构，不可谈判）：

- **历史只增不改**：undo 本身也是一批新的 op_log 记录（前滚补偿），不改写任何既有行；
- **内容寻址红利**：revisions 指向 `content/<sha256>`，「倒回内容」= 追加指向旧 key 的新 revision，**零字节搬运**；
- **受限写语义不破**：补偿 op 依然是那四种写操作，不引入新原语；
- **op_log 已是事实源**：不新建表、不出 schema v4。

## 2. 核心模型

### 2.1 Savepoint 是轻量水位，不是实体

```rust
pub struct Savepoint {
    workspace: Uuid,
    watermark: Uuid,        // 当前最大 op_log.log_id（UUIDv7，时间有序）
    created_at: DateTime<Utc>,
}
```

`fs.savepoint()` 读当前水位并返回 token（`#[non_exhaustive]`、serde 可序列化、调用方可持久化）。**服务端零存储**：op_log 本身就是全部状态。命名的、服务端持久化的 savepoint（"checkpoint v3" 这类）是产品语义，留 v1.x 再评估——先把语义正确性做对，不背新表。

### 2.2 `undo_to`：逆序补偿

```rust
impl WorkspaceFs {
    async fn savepoint(&self) -> Result<Savepoint, FsError>;
    async fn undo_to(&self, savepoint: &Savepoint, opts: UndoOpts) -> Result<UndoReport, FsError>;
}

pub struct UndoOpts {
    pub idempotency_key: Option<String>,
    pub on_conflict: ConflictPolicy,   // Skip（默认，进报告）| Abort（任一冲突全回滚）
}

pub struct UndoReport {
    pub reverted: Vec<RevertedOp>,    // 每条：原 op 的 log_id + 补偿 op 的 log_id
    pub conflicts: Vec<UndoConflict>, // 每个：节点路径 + 期望状态 vs 实际状态
    pub completed: bool,              // conflicts 非空且 Skip 时为 true（部分完成）
}
```

执行流程：取水位后的全部写 op（`op_log where workspace_id and log_id > watermark order by log_id desc`）→ 逐条生成补偿 op 并执行（每条补偿都是既有写原语，走既有单事务原子性 + 幂等 + op log 路径）→ 汇总报告。补偿批次整体携带调用方幂等键，重放返回首次报告。

**已补偿跳过（嵌套 undo 的机制闭环）**：每条补偿行携带派生幂等键 `{batch}:undo-comp:{source_log_id}`（调用方未给批次键时内部生成一个，保证后续批次总能识别）。后续 `undo_to` 扫描水位后的 op 序列时，从补偿行的派生键还原出「已被既往批次补偿过的原 op」集合并跳过它们——否则嵌套 undo 会把已倒回的原 op 再倒一次，redo 语义（§2.3 逆映射表 undo 行）不成立。既往批次的补偿行本身**不**跳过：它们按同样的逆映射再补偿，历史链由此自洽。

### 2.3 逐 op 逆映射表

| 原 op | 补偿 op | 依据 |
|---|---|---|
| `create` / `mkdir` | 软删除该节点（`recursive=false`） | detail.result_node；若节点在水位后获得新子节点 → 冲突（NotEmpty） |
| `write` | 追加指向 `from_revision_id` 内容的新 revision | 现有单节点 undo 逻辑的复用；`from_revision_id` 为空（首次创建后的首写）按 create 补偿 |
| `move` | 移回 `from_parent`/`from_name` | **detail 需补记这两个字段**（见 §3.1——JSONB additive，无 DDL） |
| `delete` | `restore`（按删除批次标记恢复） | 既有 restore 语义：只复活同批删除的后代 |
| `restore` | 重新软删除（同批次） | 与 delete 对称 |
| `undo`（含既往 undo_to 的补偿记录） | 按同样规则再补偿（即 redo 语义） | 历史链自洽 |
| `commit` marker | 跳过（不映射） | staging commit 的内部 per-op 记录各自参与逆映射 |

**明确不入镜**：GC（物理删孤儿字节，不影响树状态，op_log 无记录）；adopt 本体可入镜（逆 = 软删除节点，borrowed 字节不动）；upload finalize 落到树的是 create/write，已被覆盖。

### 2.4 冲突语义（安全关键）

补偿前对每个目标节点做状态校验：**当前状态必须等于「水位后 op 序列推出的应有状态」**。第三方在水位后动过同一节点 → 该节点补偿跳过并进入 `conflicts` 报告（Skip 策略）；Abort 策略下任一冲突即整批回滚（补偿批次的各 op 共享一个外层事务边界——见 §2.5）。报告精确到节点路径与期望/实际状态，调用方（agent 或宿主）据此决定下一步——这正是 0009「不许从成功响应得出假结论」的延伸：`completed=false` 时必须如实呈现。

### 2.5 事务与并发形态

`undo_to` 是**自治多步协调器**（与 staging commit / GC 同一类），不进入 `ScopedFs`、不持有宿主事务。补偿批次在 workspace tree lock 内串行化执行（沿用 advisory lock / `BEGIN IMMEDIATE`）；Skip 策略下每个补偿 op 各自一个事务（单 op 失败只影响该 op 并进报告），Abort 策略下全批一个事务。

### 2.6 actor 范围

v1.1 只支持**全 workspace** 的水位回滚。「只撤销某个 actor 的操作」在交叉写场景下语义是泥潭（A 删了目录、B 在里面写了文件，撤 A 的怎么办），明确 defer——触发重估的条件是出现真实多 actor 共写同一 workspace 的产品形态。

## 3. Interface deltas

### 3.1 op_log detail 增补（无 DDL）

`move` 的 detail 增加 `from_parent` / `from_name`（JSONB additive 字段；既有行缺省为 null，兼容读取）。这是逆映射唯一的结构性缺口——当前 detail 只记 `new_parent`/`new_name`/`result_node`。**双方言同步修改 + 契约矩阵断言**，并更新 [schema/0001](../schema/0001-contract.md) §3.4 的 detail 说明（契约文档是事实源）。

### 3.2 L1 API

`WorkspaceFs` 增加 `savepoint()` / `undo_to()`（§2.1/§2.2 签名）；`Savepoint`/`UndoOpts`/`UndoReport` 均为 `#[non_exhaustive]` + serde。L2 shell 增加 `undo --since <savepoint-token>`?——**不做**：shell 的 undo 保持单文件；会话级 undo 走 L1/SDK（L2 暴露待真实需求，避免 speculative surface）。SDK 四语言在 P5 实施时同步 parity fixture 增加 savepoint/undo_to 用例。

### 3.3 与 staging 的关系（并立的两种写保护模式）

staging（事前评审）与 savepoint-undo（事后回滚）是 HoltFS **并立支持、地位相等的两种写保护模式**，不是彼此的替代品，也不存在「二选一」的规劝：

- **staging**：提交前不可见——适用于评审流、沙箱回写（sandbox writeback）；
- **undo**：生效后可倒回——适用于直写流（含 shell 直通，agent「写了马上读回」的原生工作方式）。

宿主按产品形态自由选择：单用其一、按操作混用（默认直写 + 敏感操作评审）、或全量叠加（直写兜底 + 评审拦截敏感面）——实现上两种模式完整支持、互不排他。HoltFS 不替宿主做偏好预设；文档只如实写明各自覆盖的相位（事前/事后）与代价（staging 需全程走 session；undo 需处理冲突报告），评审漏网时 undo 也是 staging 流的兜底。

**staging 的可见性细化（2026-08-23 决策）**：「提交前不可见」指**跨 session** 不可见，这一点不变。同 session 的 read-your-writes（session view：staged 内容在同 session 内可读、可列）已决策由 HoltFS 提供，设计随 P6 integration API spec 序列落地；落地前，「暂存内容读不回」仍是现状代价，直写 + undo 是「写了马上读回」工作方式的可用路径。session view 只影响同 session 视角，不改变 staging 对其他会话的不可见性与 commit 原子性。

## 4. 验证要点（verification-plan 另出）

- 逆映射表每行至少一个 happy-path + 一个冲突用例（六组合矩阵）；
- 嵌套 undo（undo 一个 undo）、savepoint 重放（同键返回首次报告）、Abort 策略的全批回滚、Skip 策略的部分完成报告准确性；
- 第三方并发写同一节点的冲突检出（契约矩阵并发用例）；
- `from_parent`/`from_name` 增补后：既有 op_log 行（无该字段）的读取兼容 + 新行逆映射正确；
- SDK parity：四语言 savepoint → 写批 → undo_to → 报告形状一致。

## 5. 决策记录

- **D1 · savepoint 不建表**：水位即 log_id，op_log 已是全部所需状态；持久化命名 checkpoint 留 v1.x（触发条件：宿主需要跨进程共享/长期持有检查点）。
- **D2 · 前滚补偿而非状态快照**：与 revision 链「undo = 追加指向旧内容的新 revision」一脉相承；快照式回滚会破坏审计链（op_log 出现无法解释的状态跳变）。
- **D3 · 冲突默认 Skip+报告**：Abort（全批回滚）可选；默认 Skip 因为 agent 场景下「能倒回多少算多少 + 如实报告」比全有或全无更有用，且报告满足 0009 的诚实性要求。
- **D4 · 不进 ScopedFs**：多步协调器不持有宿主事务（与 staging/adopt/GC 同原则）；宿主需要「业务回滚 + fs 回滚」原子性时，用各自的事务分侧提交，文档如实说明这不是分布式原子。
- **D5 · L2 不暴露**：shell 的 undo 保持单文件语义；`undo_to` 走 L1/SDK，等真实 agent 使用模式出现后再评估是否下沉。

## 6. Cross-references

- ← [0001-holtfs-design](./0001-holtfs-design.md) §6（op_log/ revision 链）、§12（P5 出处）
- ← [0009-agent-output-integrity-design](./0009-agent-output-integrity-design.md)（冲突报告的诚实性要求）
- ← [schema/0001-contract](../schema/0001-contract.md) §3.4（detail 增补需同步此处）
