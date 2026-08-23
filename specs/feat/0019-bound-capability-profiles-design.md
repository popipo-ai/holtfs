# 0019-bound-capability-profiles-design —— bound 能力档位：`revision_chain`

Status: Draft · Owner: holtfs 团队 · Last updated: 2026-08-23
Depends on: [0014-db-layout-design](./0014-db-layout-design.md)、[0013-savepoint-session-undo-design](./0013-savepoint-session-undo-design.md)、[ADR-0012](../../docs/adr/0012-capability-profiles-not-migration-tools.md)、[ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)、[schema/0004-layout-control-contract](../schema/0004-layout-control-contract.md)

## 1. Purpose

ADR-0012 移除了迁移工具路线，把「legacy 表语义对不齐」的答案定为能力档位。本 spec 定义 v1 唯一档位的完整语义：`revision_chain: full | current_only`。

**边界复述（不可谈判）**：可降级的只是能力；权限/trigger/RLS/relkind/约束/fingerprint 门禁在任何档位下 fail-closed（ADR-0011 不变）。档位由宿主显式声明，不由门禁失败推导。

**`current_only` 服务的形态**：宿主文件表自带当前内容（inline 文本或外部对象 key 直接挂在文件行上），没有版本链语义。它得到的 HoltFS 能力是：稳定 `node_id`、树语义（ls/mv/rename）、受限写 op 集、op_log 审计、软删除/restore、staging、adopt/GC——只是**没有历史**。

## 2. 档位模型与配置形态

```yaml
database:
  layout:
    mode: bound
    contract_version: 1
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
3. 档位参与 fingerprint（canonical serialization 增加 `revision_chain` 字段）——变更档位即布局变更，需 migrate 重新 claim（schema/0004）；
4. `current_revision_id` 在 current_only 语义上不承载指针语义（无 revision 表可指），绑定字段保留仅为列形状统一；宿主可给空列。**这是档位语义上最不优雅的一点**，见 §8 D19-4 的备选。

## 3. current_only 的数据模型

单表承载：`legacy.files` 一行 = 一个节点的当前内容快照。

| 逻辑角色 | 列 | 语义 |
|---|---|---|
| 树字段 | id/workspace_id/parent_id/name/kind/deleted_at/created_at/modified_at | 与 full 一致 |
| 当前内容 | content_text / content_key | inline 或外部对象 key（二选一 CHECK 同契约） |
| 内容事实 | content_hash/size_bytes/mime_type/actor | 写时由 HoltFS 重算/记录 |
| 所有权 | integrity_status / content_ownership | adopt 的 borrowed 语义在此承载（schema v2 语义不变，只是换了表） |
| current_revision_id | 保留列 | 无 revision 可指；恒 NULL（见 D19-4） |

不变量变化：revision 不可变、CAS、current 指针一致性**不再适用**（无 revision 表）；同级唯一、软删除、ownership（borrowed 永不由 GC 删）不变；`op_log` 幂等/at-most-once 不变。

## 4. API 降级矩阵（L1 逐方法）

| L1 方法 | `current_only` 行为 |
|---|---|
| `read` / `read_url` | 读当前内容列（external 走 storage adapter，borrowed 同 full） |
| `stat` / `list` / `find` / `grep` / `log` | 正常（grep 走 content_text 列；log 走 managed op_log） |
| `write`（无 base_revision） | 整体覆写内容列 + 重算 hash/size + `modified_at`；op_log 记 `write`，`from/to_revision_id` 为 NULL |
| `write`（携带 `base_revision_id`） | 结构化 `unsupported`（CAS 在 current_only 不存在——不伪造版本语义） |
| `edit` | 读当前 → 替换 → 覆写（同 write） |
| `mkdir` / `move` / `remove` / `restore` | 正常（树与软删除语义不变） |
| `undo` / `read_revision` / history | 结构化 `unsupported`（无历史可读、无版本可回） |
| `savepoint` / `undo_to`（0013） | `unsupported`（内容无历史，补偿无从构造） |
| staging（write/edit/mkdir/move/remove/restore → commit） | **可用**：staged 状态在 managed 协调表；commit 时按上表逐 op 应用（write → 覆写内容列）——提交点仍是唯一可见性边界 |
| `request_upload` / `finalize_upload` | 可用：finalize 写内容列（无 revision 行） |
| `adopt` | 可用：borrowed 语义写入内容列 + ownership 列；GC 引用扫描按 §5 |
| `gc_orphans` | 可用（见 §5） |

错误语义：`unsupported` 的 hint 必须指名「该 workspace 的 layout 是 current_only，无 revision 链」并指向 `capabilities()`——agent 可据此在调用前降级（SKILL.md/errors.md 同步义务）。

## 5. adopt 与 GC 在 current_only

- **adopt**：登记外部对象为节点内容（`content_key` + `content_hash` + `size_bytes` + `content_ownership=borrowed` + `integrity_status=declared|verified`），no-copy 语义与 GC 保护不变；
- **GC 引用扫描**：managed 前缀的候选对象不得被以下引用——live 节点的 `content_key`（bound nodes 表）、open staged op、pending upload、未过期 lease（后三者恒 managed）。引用查询经 plan 渲染，档位感知（`full` 查 revisions，`current_only` 查 nodes.content_key）；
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

- **不变的安全门禁**（ADR-0011 全文适用于任何档位）；`current_only` 的 catalog 门禁收窄为只验 `nodes` 绑定（含追加的内容列/ownership 列），约束清单按档位定义（无 revision 相关 CHECK/FK；sibling 唯一、name/kind CHECK、内容二选一 CHECK 仍必需）；
- **fingerprint**：档位参与 canonical serialization（§2.3）；
- **契约矩阵**：新增第四 db fixture `PostgresBoundCurrentOnly`（renamed 单表 + 内容列 + manifest 收窄授权），行为套件按能力档位分流——`full` 系套件（CAS/undo/history/staging/adopt/GC）在 current_only 档断言结构化 `unsupported`，树/审计/软删除套件照常跑通；
- descriptor：`file_graph` 单元的列集按档位分形（0018 Phase 1 的一致性测试同步覆盖两种形态）。

## 8. 决策记录

- **D19-1 · 单一档位，不做细粒度开关**：CAS 依赖 revision 链，GC/adopt 依赖 ownership provenance——级联依赖使独立开关的组合无法诚实论证（ADR-0012 §Alternatives）。
- **D19-2 · current_only 用单表承载内容**：没有版本语义的系统内容就在文件行上；强行要求宿主建一个「只有一行 current 的 revision 表」是把形态伪装成语义，比显式降档更糟。
- **D19-3 · 档位声明式，不经门禁推导**：权限/trigger/RLS 错误永远 hard fail；档位只收窄验证范围。退档不是错误状态的逃生门。
- **D19-4 · `current_revision_id` 列保留但恒 NULL**：为统一列形状与未来的档位演进留位（若宿主后来引入 revision 表，切档是布局变更 + claim 轮换）。备选是列可选——增加了一个只有形状价值的空列 vs 绑定结构两态的复杂度；取前者，记录在案。
- **D19-5 · staging 在 current_only 保留**：staged 状态在 managed 协调表，不依赖 revision 表；commit 应用为覆写。撤销保护语义退化为「提交前不可见」，事后回滚不存在（`undo_to` unsupported）——宿主选档位时应知此取舍（0013 §3.3 的写保护双模式在 full 档才完整）。
- **D19-6 · 不提供任何迁移工具**：bulk import manifest 路线移除（ADR-0012 §Decision 1）。语义对不齐 → current_only；跨库 → 本仓库无内建路径。

## 9. Cross-references

- ← [ADR-0012](../../docs/adr/0012-capability-profiles-not-migration-tools.md)（路线决策与边界）
- ← [0014-db-layout-design](./0014-db-layout-design.md)（bound 基础；本 spec 的能力档位扩展其 §2.1 决策树）
- ← [0013-savepoint-session-undo-design](./0013-savepoint-session-undo-design.md)（D19-5 的交互：current_only 下 undo_to 不可用）
- ← [schema/0002-staging-contract](../schema/0002-staging-contract.md)（ownership/integrity 语义在 current_only 的承载位置）
- 实施顺序另出 impl-plan（本 spec 落地前不进入实现）。
