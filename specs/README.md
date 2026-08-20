# Specs

HoltFS 的规格说明书目录。所有 spec 供 AI 与人类共同生成/消费代码。

## 约定

- **Feature specs**：`feat/{NNNN}-{feature-name}-{type}.md`
  - `NNNN`：零填充序号，按构建顺序分配（新 spec 取当前最大序号 +1）
  - `type`：`prd` | `design` | `impl-plan` | `verification-plan` | `review`
  - 保留号段：`9000-deferred-findings-review.md` 为 deferred-findings backlog（由 impl skill 按需创建）
- **Schema contracts**：`schema/{NNNN}-{name}.md` —— DB 契约的唯一事实源；`holtfs-schema` crate 的 DDL 必须与之同步
- **Anchor spec**：`feat/0001-holtfs-design.md` 定义项目总体架构；新 spec 必须与之对齐或显式修订
- **Status**：`Draft` → `Implemented`（或 `Superseded`）；变更时更新本索引

## Index

### feat/

| Spec | Type | Status | Description |
|------|------|--------|-------------|
| [feat/0001-holtfs-design](./feat/0001-holtfs-design.md) | Design | Draft | HoltFS 总体设计（anchor spec）：定位与差异化论证（库型三护城河）、三层 API、adapter、schema 契约分层、数据模型与业务集成契约、四语言 SDK、三层事务能力、分期实施 |
| [feat/0002-p1-core-impl-plan](./feat/0002-p1-core-impl-plan.md) | Impl-plan | Implemented | P1 实施计划：core 类型/错误体系 → schema 迁移 → db 双方言 → storage memory/local/最小 s3 → L0/L1 + op log → 六组合契约测试矩阵，含退出判据 |

### schema/

| Spec | Type | Status | Description |
|------|------|--------|-------------|
| [schema/0001-contract](./schema/0001-contract.md) | Design | Active (v1) | Schema 契约 v1：双方言（PG/SQLite）规范 DDL、负载约束语义、版本规则；`holtfs-schema` crate 的 DDL 必须与之逐字一致 |

## Reading Order

1. `feat/0001-holtfs-design.md` — 项目全貌（背景论证、硬约束、架构、数据模型、分期）
2. `schema/0001-contract.md` — DB 契约 v1（含双方言 DDL 与决策记录）
3. `feat/0002-p1-core-impl-plan.md` — P1 实施计划（任务分解 + 退出判据）
4. 后续 impl-plan / verification-plan 按序号阅读
