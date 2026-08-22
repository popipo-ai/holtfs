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
| [feat/0001-holtfs-design](./feat/0001-holtfs-design.md) | Design | Implemented | HoltFS 总体设计（anchor spec）：定位与差异化论证（库型三护城河）、三层 API、adapter、schema 契约分层、数据模型与业务集成契约、四语言 SDK、三层事务能力、分期实施 |
| [feat/0002-p1-core-impl-plan](./feat/0002-p1-core-impl-plan.md) | Impl-plan | Implemented | P1 实施计划：core 类型/错误体系 → schema 迁移 → db 双方言 → storage memory/local/最小 s3 → L0/L1 + op log → 六组合契约测试矩阵，含退出判据 |
| [feat/0003-p2-staging-cli-impl-plan](./feat/0003-p2-staging-cli-impl-plan.md) | Impl-plan | Implemented | P2 实施计划：schema v2 → staging/直传/adopt/GC → limits/facade/config → migrate/doctor/demo → 六组合收口 |
| [feat/0004-p2-verification-plan](./feat/0004-p2-verification-plan.md) | Verification-plan | Implemented | P2 验证矩阵：升级、状态机失败窗口、对象一致性、adopt/GC、CLI 与真实 PG17+MinIO 可用性 |
| [feat/0005-p3-shell-impl-plan](./feat/0005-p3-shell-impl-plan.md) | Impl-plan | Implemented | P3 实施计划：shell limits → brush AST 拒绝边界 → CommandRegistry/执行器 → 18 个内建命令 → `holtfs sh` 与全矩阵收口 |
| [feat/0006-p3-shell-verification-plan](./feat/0006-p3-shell-verification-plan.md) | Verification-plan | Implemented | P3 验证矩阵：parser 安全边界、registry/pipeline、命令行为、CLI/PTY 与六组合可用性 |
| [feat/0007-p4-sdk-release-impl-plan](./feat/0007-p4-sdk-release-impl-plan.md) | Impl-plan | Implemented | P4 实施计划：Go UniFFI vertical gate → 完整 Go API → Node napi/just-bash → Python PyO3 → 多语言发布制品 |
| [feat/0008-p4-sdk-release-verification-plan](./feat/0008-p4-sdk-release-verification-plan.md) | Verification-plan | Implemented | P4 验证矩阵：跨语言 parity、FFI 内存/取消/close、Go glibc/musl、Node/Python 包与供应链 |
| [feat/0009-agent-output-integrity-design](./feat/0009-agent-output-integrity-design.md) | Design | Implemented | agent 结论可信性契约：元数据完整性（INV-1）、有界结果诚实性（INV-2）、退化参数拒绝（INV-3）；数据/元数据通道分离 |
| [feat/0010-agent-output-integrity-impl-plan](./feat/0010-agent-output-integrity-impl-plan.md) | Impl-plan | Implemented | 0009 的落地顺序：core 校验边界 → 有界检索 → shell 表面 → schema 契约 v3 → SDK/文档收口 |
| [feat/0011-agent-output-integrity-verification-plan](./feat/0011-agent-output-integrity-verification-plan.md) | Verification-plan | Implemented | INV-1/2/3 的不变量→证据映射、跨方言一致性验证方式、被改写旧断言的回归防护清单 |
| [feat/0012-security-policy-design](./feat/0012-security-policy-design.md) | Design | Draft | 安全策略体系：威胁模型、R1..R10 安全契约、脱敏金丝雀注入测试（G1）与源码门禁（G2）、THREAT_MODEL.md 成文与发布物接线 |
| [feat/0013-savepoint-session-undo-design](./feat/0013-savepoint-session-undo-design.md) | Design | Draft | P5：savepoint（op_log 水位）与会话级 undo（前滚补偿 + 冲突报告）；op_log detail 增补 from_parent/from_name |
| [feat/0014-approval-events-design](./feat/0014-approval-events-design.md) | Design | Draft | P5：审批事件接口（EventSink/DomainEvent）；事件≠门、提交后发射、best-effort 可丢弃 + op_log 轮询对账 |

### schema/

| Spec | Type | Status | Description |
|------|------|--------|-------------|
| [schema/0001-contract](./schema/0001-contract.md) | Design | Implemented | Schema 契约 v1：双方言（PG/SQLite）文件树、revision、op log 与迁移记账 |
| [schema/0002-staging-contract](./schema/0002-staging-contract.md) | Design | Implemented | Schema 契约 v2：staging session/op、直传授权、对象 lease、revision 完整性与所有权 metadata |
| [schema/0003-name-integrity-contract](./schema/0003-name-integrity-contract.md) | Design | Implemented | Schema 契约 v3：`nodes.name` 禁控制字符（PG CHECK；SQLite 由应用边界承担，不对称已论证） |

## Reading Order

1. `feat/0001-holtfs-design.md` — 项目全貌（背景论证、硬约束、架构、数据模型、分期）
2. `schema/0001-contract.md` — DB 契约 v1（含双方言 DDL 与决策记录）
3. `feat/0002-p1-core-impl-plan.md` — P1 实施计划（任务分解 + 退出判据）
4. `schema/0002-staging-contract.md` — P2 additive schema 与状态机边界
5. `feat/0003-p2-staging-cli-impl-plan.md` — P2 实施计划
6. `feat/0004-p2-verification-plan.md` — P2 验证矩阵
7. `feat/0005-p3-shell-impl-plan.md` — P3 实施计划
8. `feat/0006-p3-shell-verification-plan.md` — P3 验证矩阵
9. `feat/0007-p4-sdk-release-impl-plan.md` — P4 三语言 SDK 与发布实施计划
10. `feat/0008-p4-sdk-release-verification-plan.md` — P4 parity、生命周期与发布验证矩阵
11. `feat/0009-agent-output-integrity-design.md` — agent 结论可信性契约（INV-1/2/3）
12. `schema/0003-name-integrity-contract.md` — DB 契约 v3（节点名完整性与方言不对称）
13. `feat/0010-agent-output-integrity-impl-plan.md` — 0009 的分阶段落地
14. `feat/0011-agent-output-integrity-verification-plan.md` — INV-1/2/3 的验证矩阵
15. 后续 impl-plan / verification-plan 按序号阅读
