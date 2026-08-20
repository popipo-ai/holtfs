# ADR-0005: 邻接树与不可变 revision 链作为权威数据模型

**Status:** Accepted
**Date:** 2026-08-20

## Context

workspace 文件系统需要同时表达稳定的文件身份、目录移动、版本历史、CAS、软删除与审计。如果把完整路径和当前内容放在同一张 `files` 表里，移动目录会改写整棵子树，历史内容会退化为覆盖或额外的影子表，`undo` 与并发基线也缺少稳定引用。若改成 inode/dentry、extent、锁等完整 POSIX 模型，又会把项目带入 [ADR-0001](0001-library-not-mount.md) 已拒绝的挂载型复杂度。

这个选择已经出现在 anchor spec 与 schema v1 中，并由 P1 双方言实现验证；P0 仍需要把它固化为独立、可机械审查的架构决策。

## Decision

HoltFS 的权威文件树采用以下模型：

1. `nodes` 用 `parent_id` 邻接表表达目录树；`workspace_id + parent_id + name` 在未软删除节点中唯一。节点 `id` 是跨移动、重命名与版本变化保持稳定的身份。
2. 文件正文不存于 `nodes`。每次成功写入都追加一条不可变 `revisions` 记录，`nodes.current_revision_id` 只指向当前已提交版本。
3. revision 通过 `base_revision_id` 表达写入所基于的版本并执行 CAS；`undo` 追加一个引用旧内容的新 revision，不改写或删除历史。
4. 目录没有 revision；目录移动只更新目标节点的父引用与名称，不批量改写后代路径。
5. 删除采用节点软删除并保留 revision 链；递归恢复只恢复同一删除批次的后代，不能复活更早独立删除的节点。
6. 路径是从已验证的节点名称与父链解析出的视图，不是节点身份。根目录是每个 workspace 的隐式边界，不以可移动节点表示。

规范形状与双方言约束以 [`specs/schema/0001-contract.md`](../../specs/schema/0001-contract.md) 为唯一事实源；本 ADR 记录模型选择，不复制 DDL。

## Consequences

### Benefits

- 移动和重命名保持节点身份稳定，且无需改写整棵子树。
- revision 链天然提供 CAS、history 与追加式 undo；审计记录可以稳定引用前后 revision。
- 小文本可随 revision 内联并下推 grep，大内容可只在 revision 中保存对象引用，两者共享同一版本语义。
- 双方言只需邻接查询与明确约束，不依赖特定数据库的路径扩展类型。

### Costs / Risks

- 路径解析和递归遍历需要查询父子关系；深树性能必须测量后再优化，不能预先引入物化路径双写。
- `nodes.current_revision_id` 与 revision 插入必须在同一数据库事务内更新，否则会产生不可见版本或悬空当前指针。
- 软删除行不占用名称唯一位，因此恢复时可能与后来重建的同名节点冲突；必须返回结构化冲突错误，不能静默覆盖。
- revision 历史会持续增长，后续保留策略只能新增明确机制，不能破坏当前不可变契约。

## Alternatives Considered

- **单表 `files(path, content, version)`**——目录移动需要批量路径改写，稳定身份与版本链都不自然，拒绝。
- **物化路径作为权威字段**——读取较快但移动子树造成大范围写放大，并引入 `parent_id` 与路径双真相，拒绝；未来只能把它作为可重建索引评估。
- **完整 inode/dentry + extent 模型**——适合 POSIX 随机写和硬链接，但这些能力已明确不提供，复杂度没有对应收益，拒绝。
- **原地更新 revision 内容**——破坏审计、undo 与 CAS 的可证明性，拒绝。

## Amendments

（后补，逐条带日期）
