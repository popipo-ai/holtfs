# Bound current_only — layout 契约 v2 与结果载荷

Status: Implemented · Created: 2026-09-29 · Implemented: 2026-10-01 · Layout contract version: **2** · Managed schema version: **4（不变）**

本文件的 `0005` 是文档序号，**不是第五次 managed 迁移**。这是 [0019](../feat/0019-bound-capability-profiles-design.md) / [0022](../feat/0022-p7-current-only-impl-plan.md) 的待实施契约，当前运行时代码尚不支持。bound 物理表由宿主 provision；HoltFS 不生成或执行其 DDL。本扩展使用现有 `op_log.detail`、`staging_sessions.result` 和 `upload_requests.result` JSON 列，不改变 managed DDL，也不提高 `SCHEMA_VERSION`。以下为 current_only 的唯一 schema 事实源；full 继续遵守 [0001](./0001-contract.md)–[0004](./0004-layout-control-contract.md)。

## 1. profile 与版本组合

| mode | revision_chain | contract_version | 结果 |
|---|---|---|---|
| managed | full（含缺省） | 1（含缺省） | 既有契约 |
| bound | full（含缺省） | 1（含缺省） | 既有三表闭包 |
| bound | current_only | 2（必须显式） | 本契约，只有 nodes 绑定 |
| 其余组合 | 任意 | 任意 | `layout_invalid`，constraint 指向不兼容字段 |

不根据门禁失败自动换档，不把未知版本解释为兼容。current_only 仍绑定全部 9 个树列及 8 个内容列；映射字段不允许省略。只有 `nodes` 使用新形状，协调表恒 managed。

## 2. nodes 列与行约束

9 个树列沿用 full 的类型和 nullability。`current_revision_id` 保留 UUID nullable 形状，但所有行必须满足 `current_revision_id IS NULL`；不建立指向 revisions 的 FK。parent 自引用 FK、节点名/kind 校验、同级唯一、软删除及树字段权限语义继续适用。

8 个内容列**物理上全部 nullable**：

| 列 | PostgreSQL 类型 | file 行要求 | directory 行要求 |
|---|---|---|---|
| content_text | text | 与 content_key 严格二选一，空字符串是合法正文 | NULL |
| content_key | text | 与 content_text 严格二选一；沿用对象 key 边界校验 | NULL |
| content_hash | text | 非 NULL，符合既有 SHA-256 契约 | NULL |
| size_bytes | bigint | 非 NULL，且 >= 0 | NULL |
| mime_type | text | 非 NULL，符合既有 MIME 校验 | NULL |
| actor | text | nullable，记录实际写入者 | NULL |
| integrity_status | text | 非 NULL，`declared` 或 `verified` | NULL |
| content_ownership | text | 非 NULL，`managed` 或 `borrowed` | NULL |

行级 CHECK 必须按 kind 分支：directory 的 8 列全部 `IS NULL`；file 显式检查上述必填列 `IS NOT NULL`，再验证内容 XOR、size、provenance 枚举及对应契约值域。不得只写可求值为 SQL NULL 的比较表达式充当必填约束。inline 必须为 `verified + managed`；borrowed 必须是 external，且 key 不得属于 HoltFS 管理前缀。原有应用边界校验仍保留，不能用 SQL CHECK 替代。

文件创建必须在**同一条 INSERT** 中提供树字段与全部内容事实；目录 INSERT 提供树字段并使 8 个内容列为 NULL。禁止先插入不完整文件再 UPDATE 补内容。覆写在同一条 UPDATE 中替换完整内容事实与 `modified_at`；inline/external 和 managed/borrowed 切换必须清除上一状态的互斥列。soft delete 只改删除标记，保留原内容。

descriptor、catalog allowlist、fixture、doctor 共用此形状与约束期望。内容列的 UPDATE 权限从 current_only compiled plan 生成；不能复制 full revision 的只读/只插入 manifest。宿主扩展列依旧零授权，其他安全门禁没有豁免。

## 3. 当前内容与持久化结果

### 3.1 无虚构的 revision 身份

`Node.current_revision_id`、`NodeStat.current_revision_id` 在 current_only 下为 `None`（JSON `null`）。当前内容读模型不创建 `Revision` 或 nil UUID；full 的真实 revision 不受影响。core port 的两态返回类型与转换规则见 [0019 §3](../feat/0019-bound-capability-profiles-design.md#3-current_only-的数据模型)。

### 3.2 write/create 的幂等结果

current_only 文件 create/write 在数据变更的**同一事务**中写入 op log；`from_revision_id` / `to_revision_id` 为 SQL NULL，`detail` 保留既有 `request_fingerprint`，并增加以下内部结果载荷：

```jsonc
{
  "request_fingerprint": "<既有语义请求指纹>",
  "current_only_result": {
    "version": 1,
    "node": { /* 首次完成写入后的完整 Node 快照；current_revision_id 为 null */ }
  }
}
```

快照必须来自首次事务完成变更后的节点状态，包含真实时间戳及树字段，不含正文、内容 key 或伪造的 revision。它仅作为首次操作的稳定回执，不提供历史内容读取能力。这个载荷属于 current_only，full 继续使用既有 `result_node` / `to_revision_id` 重放机制；旧 full 日志无需回填。

同幂等键同指纹返回该首次快照；即使节点随后被覆写、移动或软删除，也不能改读当前行、重新写入或返回后一次结果。L1 文件写的幂等路由须能在目标路径已不存在时找到原操作，不能因先解析当前路径而绕过重放。不同指纹返回 `idempotency_conflict`。载荷缺失、版本未知或形状不合法返回结构化 `internal`，不得降级为重新执行。命中重放不得再写 op log；宿主外层事务回滚时数据和回执一同回滚。

op_log.detail 可能随现有 log API 返回，因此回执只保存映射树字段与真实时间戳，不保存正文或对象 key；不得把它扩展为历史内容读取 API。请求指纹的既有内容最小化规则不变。

### 3.3 staging / upload

- 共享 apply-write 结果为 `(node_id, Option<revision_id>)`：full 有真实 UUID，current_only 为 None；新建文件不再要求 node 一定有 revision。
- `StagedOpResult.revision_id` 保持现有 optional 类型；current_only write 项序列化为 `null`。session result 与 commit marker detail 都保存相同结果，不能落 nil UUID。
- `UploadCommit.revision_id` 改为 optional：current_only 为 `null`，full 仍是 UUID 字符串。current_only 的 `upload_requests.result` 在原有 upload_id/node_id/revision_id/committed_at 字段旁增加 `current_only_result: {version:1,node:<首次 Node 快照>}`；这是内部持久 envelope，解码后公开 UploadCommit 不暴露该附加字段。full 不增加 envelope 字段，已有 full JSON 继续成功解码且无需回填。
- adapter 与 core 间用具体类型 `StoredUploadResult { commit: UploadCommit, current_only_result: Option<CurrentOnlyWriteReceipt> }` 传递完整结果，`CurrentOnlyWriteReceipt` 持 version 与 Node。`commit_upload` 返回 StoredUploadResult，`UploadRequest.result` 同步改为 `Option<StoredUploadResult>`，使 get_upload 的重连/竞争恢复路径不会在解码时丢失快照。raw JSON 经 TryFrom 按 profile 校验：full 必须有真实 revision 且无 current_only_result；current_only 必须有 version 1 回执且 revision 为 None。构造入口强制同一不变量，FFI/SDK 仅投影公开 commit 字段。full 编码不新增嵌套 commit 层，保持原 JSON 形状。
- current_only 的首次 finalize、`upload_result_node` 及竞争恢复路径都返回 envelope 中同一 Node 快照，不能按 node_id 回读已被覆写/移动/删除的当前行。envelope 与内容变更、commit 状态同事务落地，缺失/未知版本按坏结果拒绝。
- commit/finalize 成功后，重复请求、重连 attach、进程重启均从协调表首次 result 重放。缺失/损坏的 committed result 是 `internal`，不得再次执行内容变更。
- staged payload 与 upload request 中显式 `base_revision_id` 在 current_only 返回 `unsupported`；追加/申请入口及 commit/finalize adapter 均校验，不能只在一个 L1 调用点检查。

JSON null 及可选类型的改变属于公开 DTO 契约变更，必须随 0.2.0 的四语言类型、解码器和 parity 一起交付；“无 managed DDL”不等于“无契约变更”。

## 4. GC 引用与恢复

current_only 的节点引用集合是**全部持久 file 节点**的 `content_key`，不加 `deleted_at IS NULL` 条件；软删除节点仍可 restore，必须保留其字节。本阶段没有 hard purge 或删除内容的 tombstone 过期策略。open staged op、pending upload、object lease 的期限规则按 [0002 §4.3](./0002-staging-contract.md#43-object-gc) 保留；borrowed 永不进入删除候选。

最小回归：创建 external 文件 → 使对象年龄超过 grace → remove → 真实 GC → restore → read，字节及 hash 必须与首次写入一致。递归删除/恢复也执行同一断言，不能只验证 GC dry-run 数量。

## 5. fingerprint 与升级

full/version 1 的 canonical JSON **保持现有字节表示**：只序列化原有 `mode`、`contract_version` 与绑定；缺省 full 和显式 full 均不插入 `revision_chain` 键。已有 bound-full claim 在升级到支持 current_only 的 runtime 后直接匹配，不要求重新 migrate，不自动改写 control。

current_only/version 2 的 canonical JSON 含 `revision_chain: "current_only"` 和 `contract_version: 2`，其余排序、标识符规范化和 sha256 规则按 [0004 §3](./0004-layout-control-contract.md#3-layout_fingerprint-键的语义)。claim 的 `layout_contract_version` 同样为 2。不得接受旧 hash 作为 current_only 的兼容后门。

切换 profile 是显式运维动作：停止相关写入并关闭/排空旧 runtime，处置未完成 session/upload，由宿主自己的变更流程准备目标表和数据，再运行目标 layout 的 `migrate up` claim、doctor、open。仅重算 hash 不代表数据已完成转换；HoltFS 不自动转换或迁移数据。回滚 current_only 也必须经过相同停写和宿主准备流程，不能把旧 full runtime 直接连到新 profile 上。普通 full runtime 升级/回退无需切档或重写 claim。

验证须保存升级前 full/version 1 的固定 canonical JSON/hash/control 夹具，不能只用新算法互相比较；覆盖缺省/显式 full、旧 claim open、current_only 未 claim/mismatch 拒绝、旧 runtime 对 version 2 拒绝。

## 6. 交付边界

本 Draft 与 0019/0022 同步实施后才能标记 Implemented。实现 PR 同步更新 schema/0001 的 profile 适用范围、schema/0002 的结果与 GC 说明、schema/0004 的版本化引用及 anchor 的 port/API 示意；现有 full DDL 与其历史结论不改写。bound fixture 由 `holtfs-schema` 的测试 fixture 机制生成，生产 bound DDL 始终归宿主。
