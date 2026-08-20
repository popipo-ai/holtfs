# ADR-0006: 三层 API 与受限写操作集

**Status:** Accepted
**Date:** 2026-08-20

## Context

HoltFS 同时服务内部编排、应用开发者与 agent shell。若所有入口直接调用 adapter，会重复路径校验、事务、CAS、幂等与审计逻辑；若用一个庞大接口承载全部层级，底层机制与上层命令策略会互相渗透。另一方面，库形态并不需要完整 POSIX 写语义，部分写、随机写与文件锁会显著扩大并发状态空间，并削弱能力沙箱的安全边界。

## Decision

1. API 分为三层：L0 op 原语负责组合 port 与单次变更机制；L1 `WorkspaceFs` 提供应用语义；L2 shell 把受支持命令解析后经 `CommandRegistry` 分发。
2. 调用方向固定为 `shell → core → adapters`；crate 依赖固定为 `shell → core ← db/storage`。port trait 与领域类型只定义在 `holtfs-core`，adapter crate 依赖 core，core 不依赖 adapter。
3. adapter 只实现机制，不携带 shell 或产品策略；facade 是唯一装配层，负责选择并组合具体 adapter。
4. shell 命令不得绕过 `CommandRegistry` 直连 core，也不得从解析器 AST 直接执行宿主命令。L2 只支持登记的文件操作子集，其余语法显式拒绝并返回结构化错误。
5. 写语义恒为整体覆写、追加、软删除、移动，以及由这些原语安全组合出的 edit/restore/undo/staging 操作。永不加入部分写、随机写、文件锁、mmap 或用户代码执行。
6. 每个公开 surface 都必须保留同一套路径验证、结构化 `FsError`、CAS、幂等与审计契约；上层不得复制一份较弱实现。

## Consequences

### Benefits

- 路径、写一致性和错误语义集中在 core，Rust API、CLI、shell 与后续 SDK 不会各自漂移。
- adapter 可以独立跑契约矩阵，shell 与存储/数据库实现解耦。
- 受限写集合显著缩小竞态与攻击面，是库形态可兑现的语义安全网。
- `CommandRegistry` 让命令能力表面可枚举、可测试，并支持明确拒绝未登记语法。

### Costs / Risks

- 用户不能把依赖完整 POSIX 的程序原样迁入；此类需求必须使用真正的执行沙箱或挂载型系统。
- L0、L1、L2 的错误映射与功能覆盖需要 parity 测试，否则可能出现某层遗漏能力。
- facade 装配可能随 SDK 增多而变复杂；应通过小配置类型与生成绑定控制重复，而不是反转依赖方向。

## Alternatives Considered

- **shell 或 CLI 直接调用数据库/storage adapter**——绕开核心不变量并制造重复策略，拒绝。
- **把具体 adapter 放进 core**——形成循环依赖并让领域层绑定基础设施，拒绝。
- **提供完整 POSIX 兼容层**——与库形态和能力沙箱决策冲突，拒绝。
- **为每种语言原生重写领域逻辑**——会复制路径、CAS、幂等与审计语义，长期必然漂移，拒绝。

## Amendments

（后补，逐条带日期）
