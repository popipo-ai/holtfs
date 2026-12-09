# ADR（Architecture Decision Records）

架构决策记录。每个 ADR 记录一个**负载性**架构决策：决策内容、备选方案、理由、后果。

## 约定

- 命名：`{NNNN}-{kebab-case-title}.md`（四位序号，按时间顺序）
- Status：`Proposed` → `Accepted`（或 `Superseded by NNNN-xxx`、`Deprecated`）
- 一旦 Accepted，正文只追加 `Amendments` 小节，不改写历史结论；推翻旧决策 = 新 ADR + 旧 ADR 标记 Superseded

## 模板

```markdown
# ADR-NNNN: <标题>

**Status:** Proposed | Accepted | Superseded by [ADR-XXXX](xxxx-....md)
**Date:** YYYY-MM-DD

## Context

什么力量在拉扯这个决策（约束、需求、先例）。写清楚「不决策会怎样」。

## Decision

我们做什么。具体到可以机械检查的程度。

## Consequences

### Benefits
### Costs / Risks

## Alternatives Considered

每个备选：一句话 + 拒绝理由。

## Amendments

（后补，逐条带日期）
```

## Index

| ADR | Status | Title |
|-----|--------|-------|
| [0001](./0001-library-not-mount.md) | Accepted | 交付为进程内库，而非可挂载文件系统 |
| [0002](./0002-direct-use-not-sync.md) | Accepted | 业务侧直接使用 HoltFS，不与外部文件系统做同步 |
| [0003](./0003-table-ownership-boundary.md) | Superseded by 0010 | 表所有权边界——HoltFS 只碰 `holtfs` schema |
| [0004](./0004-shell-layer-reuse-strategy.md) | Accepted | L2 shell 层的复用策略——Rust 取 `brush-parser`，Node 实现 just-bash `IFileSystem` |
| [0005](./0005-adjacency-tree-immutable-revisions.md) | Accepted | 邻接树与不可变 revision 链作为权威数据模型 |
| [0006](./0006-layered-api-restricted-writes.md) | Accepted | 三层 API 与受限写操作集 |
| [0007](./0007-db-authority-external-bytes.md) | Accepted | 数据库持有权威元数据，对象存储只持有外部字节 |
| [0008](./0008-schema-contract-migration-ownership.md) | Accepted | Schema 契约独立于迁移机制 |
| [0009](./0009-native-binding-generated-unsafe-boundary.md) | Accepted | Native binding 的生成 unsafe 边界 |
| [0010](./0010-logical-contract-physical-layout.md) | Superseded by 0011 | 逻辑契约与物理布局分离——`DbLayout` 与字段级表所有权 |
| [0011](./0011-file-graph-closure-and-fail-closed-gates.md) | Accepted | `file_graph` 关系闭包与 fail-closed bound 门禁 |
| [0012](./0012-capability-profiles-not-migration-tools.md) | Accepted | 能力档位——可降级的是能力，不是安全（移除迁移工具路线） |
| [0013](./0013-pg-static-function-kernel.md) | Accepted | PostgreSQL 静态函数内核与零 FFI 薄客户端架构 |

P0 架构决策已全部冻结；后续推翻既有决定时必须新增 ADR，并把旧 ADR 标记为 `Superseded`。
