# 0019-bound-capability-profiles-design —— bound 能力档位：`revision_chain`

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-10-01（按 0022 八阶段实施完毕并通过全部退出判据）
Depends on: [0014-db-layout-design](./0014-db-layout-design.md)、[0013-savepoint-session-undo-design](./0013-savepoint-session-undo-design.md)、[ADR-0012](../../docs/adr/0012-capability-profiles-not-migration-tools.md)、[ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)、[schema/0004-layout-control-contract](../schema/0004-layout-control-contract.md)、[schema/0005-current-only-layout-contract](../schema/0005-current-only-layout-contract.md)

## 1. Purpose

ADR-0012 移除了迁移工具路线，把「legacy 表语义对不齐」的答案定为能力档位。本 spec 定义首批能力档位的完整语义：`revision_chain: full | current_only`。`full` 保留 layout contract v1；`current_only` 使用显式声明的 layout contract v2，其列形状、约束、fingerprint 与持久结果 JSON 的唯一事实源为 [schema/0005](../schema/0005-current-only-layout-contract.md)。该契约不新增 managed DDL，`SCHEMA_VERSION` 仍为 4；bound 表 DDL 继续归宿主。

**边界复述（不可谈判）**：可降级的只是能力；权限/trigger/RLS/relkind/约束/fingerprint 门禁在任何档位下 fail-closed（ADR-0011 不变）。档位由宿主显式声明，不由门禁失败推导。

**`current_only` 服务的形态**：宿主文件表自带当前内容（inline 文本或外部对象 key 直接挂在文件行上），没有版本链语义。它得到的 HoltFS 能力是：稳定 `node_id`、树语义（ls/mv/rename）、受限写 op 集、op_log 审计、软删除/restore、staging、adopt/GC——只是**没有历史**。

## 2. 档位模型与配置形态

```yaml
database:
  layout:
    mode: bound
    contract_version: 2              # current_only 必须显式声明 layout contract v2
    revision_chain: current_only      # 默认 full
    file_graph:                       # current_only 时只有 nodes 一张表
      nodes:
        table: legacy.files
        columns:
          id: id
          workspace_id: workspace_id
          parent_id: parent_file_id
          name: basename
          kind: node_kind
          current_revision_id: current_version_id   # current_only 下不使用，见 §3
          deleted_at: deleted_at
          created_at: created_at
          modified_at: updated_at
          # —— current_only 追加的内容列（full 档不允许出现在 nodes 绑定上）——
          content_text: content
          content_key: object_key
          content_hash: content_hash
          size_bytes: size
          mime_type: mime
          actor: actor
          integrity_status: integrity_status
          content_ownership: content_ownership
```

规则：

1. `revision_chain` 缺省 = `full`；`full` 档的 `file_graph` 必须是三表闭包（ADR-0011），`current_only` 档的 `file_graph` 只有 `nodes` 一张表，且 nodes 绑定必须**追加内容列**（`content_text/content_key/content_hash/size_bytes/mime_type/actor/integrity_status/content_ownership`）；
2. `current_only` 下给出 `revisions`/`revision_metadata` 绑定 → `layout_invalid`（档位与表集不匹配）；`full` 下 nodes 绑定出现内容列 → `layout_invalid`（列形状与档位不匹配）；
3. 支持的组合为 `managed + full + contract_version: 1`、`bound + full + contract_version: 1`、`bound + current_only + contract_version: 2`；缺省版本恒为 1，版本默认值与支持版本集合分开定义，不能因为支持 v2 就修改旧配置的缺省值。current_only 的版本必须显式给出，其他组合在解析/校验期返回 `layout_invalid`，不得按门禁失败或版本不匹配自动降档；
4. **既有 full fingerprint 字节保持不变**：layout contract v1 沿用原 canonical serialization，缺省或显式的 `revision_chain: full` 均不进入 hash，升级 runtime 不要求既有 full 部署重新 claim。layout contract v2 的 canonical serialization 必含 `revision_chain: current_only`，并含版本与完整映射；不存在 v2 校验失败后回退 v1 的路径；
5. `current_revision_id` 在 current_only 语义上不承载指针语义（无 revision 表可指），保留绑定列并以 `CHECK (current_revision_id IS NULL)` 固定为空（见 D19-4）；
6. 切换档位是部署操作：先停写并排空旧进程/在途操作，宿主自行准备目标表形状与数据，再携目标版本及档位执行 `holtfs migrate up` claim，校验通过后启动新进程。claim 不迁移数据，也不能靠仅在 open 时检查 fingerprint 阻止已打开的旧进程继续写入。

## 3. current_only 的数据模型

单表承载：`legacy.files` 一行 = 一个节点的当前内容快照。

| 逻辑角色 | 列 | 语义 |
|---|---|---|
| 树字段 | id/workspace_id/parent_id/name/kind/deleted_at/created_at/modified_at | 与 full 一致 |
| 当前内容 | content_text / content_key | 文件严格二选一；目录两列均 NULL |
| 内容事实 | content_hash/size_bytes/mime_type/actor | 文件写时由 HoltFS 重算/记录；目录均 NULL |
| 所有权 | integrity_status / content_ownership | 文件承载 adopt provenance（schema v2 语义不变）；目录均 NULL |
| current_revision_id | 保留列 | 无 revision 可指；任何节点恒 NULL，以 CHECK 强制（见 D19-4） |

不变量变化：revision 不可变、CAS、current 指针一致性**不再适用**（无 revision 表）；同级唯一、软删除、ownership（borrowed 永不由 GC 删）不变；`op_log` 幂等/at-most-once 不变。

### 3.1 文件与目录的条件约束

8 个内容列在物理层均允许 NULL，不能照搬 `revisions` / `revision_metadata` 的无条件 NOT NULL。由按 `kind` 分支的 CHECK 承载完整性：

- `Directory`：8 列全部为 NULL；
- `File`：`content_text` / `content_key` 严格 XOR，`content_hash` / `size_bytes` / `mime_type` / `integrity_status` / `content_ownership` 明确非 NULL；`actor` 可 NULL。内容 hash、非负 size、完整性/所有权枚举及 provenance 组合沿用相应领域值校验，具体 CHECK 与 nullability 以 schema/0005 为准。CHECK 必须显式测试这些非空条件，不能让 SQL 的 NULL/UNKNOWN 放过半成品文件。

目录以一次空内容 INSERT 创建；文件必须在一次 INSERT 内写齐树字段和全部内容事实，禁止先插空文件行再 UPDATE 内容。覆写以一次 UPDATE 同时更新内容与 provenance，防止旧的 borrowed/declared 标记残留。catalog 门禁、descriptor、fixture 和 doctor 共享这一条件形状。

### 3.2 当前内容与写入结果的类型

无版本内容不能用 `Uuid::nil()` 合成 Revision。core 定义两个显式分支类型，adapter 与上层按分支消费：

```rust
pub enum CurrentContent {
    Versioned(Revision),
    Unversioned(ContentSnapshot),
}

pub enum ContentWriteResult {
    Versioned(Revision),
    Unversioned(Node),
}
```

`read_current` 返回 `CurrentContent`；port `write_revision` 更名为 `write_content`，返回 `ContentWriteResult`；`create_node` 保持返回 `Node`。`ContentSnapshot` 包含读取时的实际内容与 hash/size/MIME/actor/provenance，不含伪造 revision id，也不是可回读的历史版本。`ContentWriteResult::Unversioned(Node)` 是首次写入完成后的节点结果快照，不包含正文。

current_only 的公开 `Node.current_revision_id`、`NodeStat.current_revision_id` 均为 `None`；`UploadCommit.revision_id` 改为 `Option<Uuid>`，current_only 为 `None`；`StagedOpResult` 既有可选 revision 字段同样为 `None`。full 各路径继续返回真实 UUID。`undo` 只在 `Versioned` 分支取得真实 Revision，其他分支返回 `unsupported`；任何持久载荷、L1 返回值或 SDK DTO 都不使用 nil UUID 哨兵。

### 3.3 首次结果与幂等重放

current_only 的文件创建和覆写在写入节点、追加 op_log 的同一事务中，将首次返回的 `Node` 快照记录到 `op_log.detail.current_only_result = {version: 1, node: <首次 Node 快照>}`；`from_revision_id` / `to_revision_id` 均为 NULL。该快照只保存写入结果，不保存正文或形成历史内容链。

相同幂等键、相同语义指纹的重试必须返回这份首次快照，不得读取后来变化的当前节点充当原结果，也不得再次写入；相同键但不同指纹仍为结构化冲突。文件首次创建、后续覆写、staging 内部幂等键及 upload finalize 共用此规则。L1 普通 write 必须先按 workspace、幂等键与语义指纹查询已有结果，再解析当前路径；首次写入后路径被移动或软删除，不得阻止同一请求重放。

staging/upload 持久结果的 revision 字段允许无版本结果，重放保持首次提交事实。current_only 的 `upload_requests.result` 在原 `UploadCommit` 字段旁追加 `current_only_result: {version: 1, node: <首次 Node 快照>}`，作为内部持久化 envelope；full 不追加此字段。`commit_upload` 返回及 `UploadRequest.result` 承载 `StoredUploadResult`，adapter 解码后仍向 core 保留回执，FFI/SDK 才投影公开 commit 字段。current_only 首次 finalize、结果重放与并发 finalize 的恢复路径统一返回该快照，不能按 node id 回读当前行；full 的既有持久结果和重放行为不变。结果 JSON 的形状与兼容规则见 schema/0005。

## 4. API 降级矩阵（L1 逐方法）

| L1 方法 | `current_only` 行为 |
|---|---|
| `read` / `read_url` | 读当前内容列（external 走 storage adapter，borrowed 同 full） |
| `stat` / `list` / `find` / `grep` / `log` | 正常（grep 走 content_text 列；log 走 managed op_log） |
| `write`（无 base_revision） | 整体覆写内容列 + 重算 hash/size + `modified_at`；op_log 记 `write` 与首次 Node 快照，`from/to_revision_id` 为 NULL |
| `write`（携带 `base_revision_id`） | 结构化 `unsupported`（CAS 在 current_only 不存在——不伪造版本语义） |
| `edit`（无 base_revision） | 读当前 → 替换 → 覆写，不自动补 CAS base；并发边界见 §4.1 |
| L2 `>>` append | 保持既有 inline 限制；读当前 → 拼接 → 覆写，不自动补 CAS base；并发边界见 §4.1 |
| `mkdir` / `move` / `remove` / `restore` | 正常（树与软删除语义不变） |
| `undo` / `read_revision` / history | 结构化 `unsupported`（无历史可读、无版本可回） |
| `savepoint` / `undo_to`（0013） | `unsupported`（内容无历史，补偿无从构造） |
| staging（write/edit/mkdir/move/remove/restore → commit） | **可用**：staged 状态在 managed 协调表；commit 时按上表逐 op 应用（write → 覆写内容列）——提交点仍是唯一可见性边界 |
| `request_upload` / `finalize_upload` | 可用：finalize 写内容列（无 revision 行），持久结果 revision 为 None |
| `adopt` | 可用：borrowed 语义写入内容列 + ownership 列；GC 引用扫描按 §5 |
| `gc_orphans` | 可用（见 §5） |

错误语义：`unsupported` 的 hint 必须指名「该 workspace 的 layout 是 current_only，无 revision 链」并指向 `capabilities()`——agent 可据此在调用前降级（SKILL.md/errors.md 同步义务）。

### 4.1 edit、append 与 staging 的并发边界

full 的 `edit` / append 继续自动钉住实际观察到的 revision，保持 CAS 保护。current_only 中，显式携带 `base_revision_id` 的写入入口（包括 edit、staging write/edit、upload、adopt）在读取/上传等副作用前返回 `unsupported`；普通 edit/append 不注入 base，也不以 content hash、时间戳或 nil UUID 伪造 CAS。

current_only 的读改写采用 last writer wins：读取与覆写之间的其他写入可能被覆盖，edit/append 不提供丢失更新保护。staged edit 在追加 staged op 时读取当前快照并计算替换结果，commit 时整体覆写这份结果，不在提交时重新求值。`ScopedFs` 服从宿主事务的隔离级别，不为 current_only 额外加锁或补出隐式冲突检测。此差异必须进入 capabilities 指引和 skill 配方，让调用方需要冲突保护时选择 full。

## 5. adopt 与 GC 在 current_only

- **adopt**：登记外部对象为节点内容（`content_key` + `content_hash` + `size_bytes` + `content_ownership=borrowed` + `integrity_status=declared|verified`），no-copy 语义与 GC 保护不变；
- **GC 引用扫描**：managed 前缀的候选对象不得被以下引用——任何持久节点的 `content_key`（bound nodes 表，**包含 `deleted_at IS NOT NULL` 的 tombstone**）、未过期 open staged op、未过期 pending upload、未过期 lease（后三者恒 managed）。引用查询经 plan 渲染，档位感知（`full` 查 revisions，`current_only` 查全部持久 nodes.content_key，不加 live-node 谓词）；软删除不解除对象引用，remove → GC → restore 后必须能读回完整内容；
- **borrowed 永不删**：`content_ownership=borrowed` 的列值参与引用扫描时天然被纳入（borrowed 对象在 GC 扫描前缀之外，同 full）。

## 6. 能力发现 API

`WorkspaceFs::capabilities() -> Capabilities`（`#[non_exhaustive]` + serde）：

```rust
pub struct Capabilities {
    pub revision_chain: RevisionChain,   // Full | CurrentOnly
    pub presign: PresignSupport,         // 沿用现有 storage 能力
}
```

facade open 时由 layout 构造一次，热路径直接读。SDK 四语言 parity（FFI DTO 加 `capabilities` 查询）。L2 shell：`undo`/`log` 语义在 current_only 下由同一 capabilities 驱动（`undo` 返回结构化 unsupported；`log` 正常）。

## 7. 门禁与测试矩阵

- **不变的安全门禁**（ADR-0011 全文适用于任何档位）；`current_only` 的 catalog 门禁收窄为只验 `nodes` 绑定（含追加的内容列/ownership 列），不要求不存在的 revision 表及其 FK。sibling 唯一、name/kind CHECK、§3.1 的文件/目录条件形状、内容值校验和 `current_revision_id IS NULL` CHECK 均必需；内容列从 revision 搬至 nodes 不代表取消其值约束；
- **fingerprint**：按 §2 的版本组合验证；既有 full v1 的固定 hash 向量不变，显式 full 与缺省 full 等值，current_only v2 参与档位字段，错误组合及版本回退均拒绝；
- **契约矩阵**：新增第四 db fixture `PostgresBoundCurrentOnly`（renamed 单表 + 内容列 + manifest 收窄授权），db 四档 × storage 三后端共 12 组合。仅 CAS/undo/history/read_revision/savepoint/undo_to 在 current_only 断言结构化 `unsupported`；树/审计/软删除/staging/adopt/upload/GC 套件照常跑通，禁止整组跳过生命周期测试；
- descriptor：`file_graph` 单元的列集按档位分形（0018 Phase 1 的一致性测试同步覆盖两种形态）。

本轮评审问题及实施归属的总清单见 [0022](./0022-p7-current-only-impl-plan.md)。本设计的退出证据至少包括：

- `mkdir` 空内容成功、文件单次完整 INSERT 成功；目录携内容、文件双空/双内容、缺必需事实、非空 current_revision_id 均拒绝；
- 旧 external 对象 remove → 超过 grace 的 GC → restore 后字节/hash 不变；
- 创建/覆写/上传/staging 的公开与持久结果无伪造 UUID；首次写入之后再写、移动或软删除节点，重试仍返回首次 Node 快照且不多记 op_log；
- full edit/append 既有 CAS 用例不变；current_only 普通 edit/append 与 staged edit 成功，显式 base 在副作用前拒绝，受控交错用例钉住已声明的 last writer wins 语义；
- v1 full 在升级前后使用同一已 claim fingerprint 正常打开；current_only 必须显式 v2，跨档配置误用或旧进程未排空不得被流程描述为在线热切换。

## 8. 决策记录

- **D19-1 · 单一档位，不做细粒度开关**：CAS 依赖 revision 链，GC/adopt 依赖 ownership provenance——级联依赖使独立开关的组合无法诚实论证（ADR-0012 §Alternatives）。
- **D19-2 · current_only 用单表承载内容**：没有版本语义的系统内容就在文件行上；强行要求宿主建一个「只有一行 current 的 revision 表」是把形态伪装成语义，比显式降档更糟。
- **D19-3 · 档位声明式，不经门禁推导**：权限/trigger/RLS 错误永远 hard fail；档位只收窄验证范围。退档不是错误状态的逃生门。
- **D19-4 · `current_revision_id` 列保留但恒 NULL**：为统一列形状与未来的档位演进留位（若宿主后来引入 revision 表，切档是布局变更 + claim 轮换）。备选是列可选——增加了一个只有形状价值的空列 vs 绑定结构两态的复杂度；取前者，记录在案。
- **D19-5 · staging 在 current_only 保留**：staged 状态在 managed 协调表，不依赖 revision 表；commit 应用为覆写。撤销保护语义退化为「提交前不可见」，事后回滚不存在（`undo_to` unsupported）——宿主选档位时应知此取舍（0013 §3.3 的写保护双模式在 full 档才完整）。
- **D19-6 · 不提供任何迁移工具**：bulk import manifest 路线移除（ADR-0012 §Decision 1）。语义对不齐 → current_only；跨库 → 本仓库无内建路径。
- **D19-7 · 版本缺席由类型与空值表达**：当前内容、写入结果分为 versioned/unversioned 两态；不用 nil Revision。首次 Node 快照由同事务的 op_log 结果载荷支撑重放，不从可变当前行重建旧结果（§3.2/§3.3）。
- **D19-8 · current_only 不提供读改写冲突保护**：edit/append 和 staged edit 明确 last writer wins；需要 CAS 的调用方使用 full，ScopedFs 的宿主隔离约定不变（§4.1）。
- **D19-9 · fingerprint 演化按 layout 契约版本隔离**：full v1 保留旧 canonical 字节；current_only 显式 v2。切档必须停写、排空旧进程、宿主准备数据并重新 claim，不自动搬运或转换（§2）。

## 9. Cross-references

- ← [ADR-0012](../../docs/adr/0012-capability-profiles-not-migration-tools.md)（路线决策与边界）
- ← [0014-db-layout-design](./0014-db-layout-design.md)（bound 基础；本 spec 的能力档位扩展其 §2.1 决策树）
- ← [0013-savepoint-session-undo-design](./0013-savepoint-session-undo-design.md)（D19-5 的交互：current_only 下 undo_to 不可用）
- ← [schema/0002-staging-contract](../schema/0002-staging-contract.md)（ownership/integrity 语义在 current_only 的承载位置）
- → [schema/0005-current-only-layout-contract](../schema/0005-current-only-layout-contract.md)（layout v2 列形状、约束、fingerprint 与结果 JSON 的 SSOT；无 managed DDL）
- → [0022-p7-current-only-impl-plan](./0022-p7-current-only-impl-plan.md)（评审问题处置、实施顺序与退出判据；本 spec 仍为 Draft，不代表实现完成）
