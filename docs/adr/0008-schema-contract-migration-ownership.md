# ADR-0008: Schema 契约独立于迁移机制

**Status:** Accepted
**Date:** 2026-08-20

## Context

HoltFS 既要为从零用户提供可执行迁移，也要允许已有数据库治理体系的团队自行 provision。若 runtime adapter 自动执行 DDL，会越过宿主的变更审批与权限边界；若完全不提供迁移，又会让本地开发和首次接入成本过高。两者的共同基础应是稳定、可验证的 schema 契约，而不是某个迁移工具的内部状态。

## Decision

1. [`specs/schema/`](../../specs/schema/) 是 schema 契约的唯一事实源；列、约束、索引、版本规则与双方言 DDL 必须同步评审。
2. 只有 `holtfs-schema` crate 可以包含或执行 DDL。它提供迁移、状态与 conformance 验证机制，并维护与契约同步的 `SCHEMA_VERSION`。
3. `holtfs-core` 与 `holtfs-db` 永不执行 DDL。runtime 只读 `schema_migrations` 的最大版本并要求版本不低于其所需契约。
4. adapter 假设连接目标已经满足契约；测试通过 dev-dependency 使用与用户相同的 `holtfs-schema` DDL provision 测试库。
5. facade 可以显式组合“迁移后打开”的便利入口，但该入口不得把 migration 逻辑下沉到 core 或 adapter。生产用户可以关闭该 feature 并在自己的变更系统中应用规范 DDL。
6. 任何 DDL 变更都必须同步契约文档、双方言迁移、checksum 与 `SCHEMA_VERSION`；runtime 兼容判断采用 `>= required_version`，不把 migration 工具绑定成运行时依赖。

## Consequences

### Benefits

- 生产连接可只授予 runtime DML 权限，不需要危险的建表或改表权限。
- 自管迁移与内建迁移消费同一份规定性契约，BYO provision 不等于宽松猜测兼容。
- core 与 adapter 保持小而可复用，迁移工具演进不会改变领域 API。
- SQLite 与 PostgreSQL 的语义差异在契约与测试矩阵中显式管理。

### Costs / Risks

- 每次 schema 变更必须维护文档、双方言 DDL、版本常量和验证用例，流程成本高但必要。
- 仅检查版本号不能发现手工漂移；`holtfs doctor` **始终**执行逐列、约束、索引与 checksum 的 schema conformance（无独立 `--check-schema` 开关——该检查不可关闭，避免部署把未知结构误报为健康）。
- facade 的便利迁移入口可能被误用于应用启动热路径；文档应把生产变更审批与 runtime 打开流程分开说明。

## Alternatives Considered

- **adapter 启动时自动迁移**——要求 runtime 拥有 DDL 权限，越过宿主治理并反转职责边界，拒绝。
- **只发布 SQL，不提供 schema crate**——首次接入和测试 provision 体验差，且难以保证双方言使用同一制品，拒绝。
- **用 ORM 模型作为契约事实源**——无法精确表达全部负载约束与双方言差异，也不利于非 Rust 团队审查，拒绝。
- **要求数据库版本恰好等于 runtime 版本**——阻止 additive 向前兼容并增加滚动升级风险，拒绝。

## Amendments

- **2026-08-21**：澄清 doctor 的 schema conformance 为 always-on 默认路径，不存在单独的 `--check-schema` 旗标；与 anchor §5.5 对齐。
