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
| [feat/0013-savepoint-session-undo-design](./feat/0013-savepoint-session-undo-design.md) | Design | Implemented | P5：savepoint（op_log 水位）与会话级 undo（前滚补偿 + 冲突报告）；op_log detail 增补 from_parent/from_name |
| [feat/0014-db-layout-design](./feat/0014-db-layout-design.md) | Design | Implemented | P6：`DbLayout` managed/bound 两模式——逻辑契约固定、物理命名可绑定宿主既有表（仅 PG、identifier-only、列级 GRANT）；adapter 显式投影与 bound-layout doctor |
| [feat/0015-native-oss-design](./feat/0015-native-oss-design.md) | Design | Implemented | P6：原生 OSS adapter（OpenDAL services-oss、双 endpoint presign、STS）与 typed `ObjectLocator`（Managed/Borrowed 进 storage port）；S3 borrowed prefix 兼容修复；矩阵 storage 维加 oss |
| [feat/0017-db-layout-review](./feat/0017-db-layout-review.md) | Review | Implemented | 0014 实施前复审：开源市场对照、关系闭包与逻辑字段 SSOT blocker、权限/trigger fail-closed 门禁、P6 进入判据与项目前景（F1–F7 已由 ADR-0011/0018 吸收） |
| [feat/0018-p6-db-layout-impl-plan](./feat/0018-p6-db-layout-impl-plan.md) | Impl-plan | Implemented | P6 实施计划：contract descriptor → layout 模型 → compiled SQL plan/PG 重构 → bound 三门禁 → 九组合矩阵 → doctor 分支 → legacy-adoption 验收，含退出判据 |
| [feat/0019-bound-capability-profiles-design](./feat/0019-bound-capability-profiles-design.md) | Design | Implemented | bound 能力档位：单表 current_only、目录/文件内容形状、真实两态结果与幂等回执、tombstone GC 保护、full v1 指纹兼容与显式 layout v2；安全门禁不降档（ADR-0012） |
| [feat/0020-p6-db-layout-review](./feat/0020-p6-db-layout-review.md) | Review | Implemented | P6 bound 实现评审：已验证成立的安全性质取证、9 项缺陷与处置、`ORDER BY` 别名解析的否决结论、CI 缺失的过程要求 |
| [feat/0021-adoption-scan-and-skill-design](./feat/0021-adoption-scan-and-skill-design.md) | Design | Implemented | P7：LLM 辅助 bound 接管——结构化 catalog 输出与字面量泄漏防护、provision/授权/verify/claim 顺序、按完整合约推荐 current_only、独立 adoption skill；含 R5/R7/R8 修订与验收 |
| [feat/0022-p7-current-only-impl-plan](./feat/0022-p7-current-only-impl-plan.md) | Impl-plan | Implemented | P7 实施计划：R1–R10 发现/解决/验收总表、两态内容与稳定回执、旧 full 升级兼容、查列 fail-fast、12 组合与 SDK parity、D-004/D-006/D-007 关闭条件 |
| [feat/0023-p8-native-oss-impl-plan](./feat/0023-p8-native-oss-impl-plan.md) | Impl-plan | Implemented | P8 实施计划：`ObjectLocator` 进 storage port（含 S3 borrowed prefix 修复）→ OssAdapter（OpenDAL services-oss）→ 配置贯穿四端与 parity → 16 组合矩阵 + 真实凭证 smoke + RAM policy → 文档收口 |
| [feat/0024-pg-kernel-emitter-design](./feat/0024-pg-kernel-emitter-design.md) | Design | Implemented | PG 静态函数内核编译器（`PgKernelEmitter`）与零 FFI 薄客户端契约：三臂静态 PL/pgSQL 生成、`SECURITY INVOKER` 列级隔离、混部锁/指纹/SQLSTATE SSOT、`pg_tle`/Pigsty 打包与端到端虚拟 Bash 接缝（ADR-0013） |
| [feat/0025-pg-kernel-emitter-impl-plan](./feat/0025-pg-kernel-emitter-impl-plan.md) | Impl-plan | Implemented | 0024 六阶段实施计划：SSOT/静态门禁 → 全量 28 函数发射器 → 控制面接线 → `PgRpcAdapter` 复跑契约矩阵与混部并发 → `pg_tle`/Pigsty 打包 → TypeScript 零 FFI 标杆与端到端虚拟 Bash |
| [feat/0026-pg-kernel-followup-impl-plan](./feat/0026-pg-kernel-followup-impl-plan.md) | Impl-plan | Implemented | 0025 §8 Follow-up 三阶段实施计划：纯 Python 零 FFI 客户端（`holtfs-pg`）→ 纯 Go 零 FFI 客户端（`sdk-go-pg`，`CGO_ENABLED=0`）→ Rust CLI `holtfs mcp` 标准 stdio MCP Server |

### schema/

| Spec | Type | Status | Description |
|------|------|--------|-------------|
| [schema/0001-contract](./schema/0001-contract.md) | Design | Implemented | Schema 契约 v1：双方言（PG/SQLite）文件树、revision、op log 与迁移记账 |
| [schema/0002-staging-contract](./schema/0002-staging-contract.md) | Design | Implemented | Schema 契约 v2：staging session/op、直传授权、对象 lease、revision 完整性与所有权 metadata |
| [schema/0003-name-integrity-contract](./schema/0003-name-integrity-contract.md) | Design | Implemented | Schema 契约 v3：`nodes.name` 禁控制字符（PG CHECK；SQLite 由应用边界承担，不对称已论证） |
| [schema/0004-layout-control-contract](./schema/0004-layout-control-contract.md) | Design | Implemented | Schema 契约 v4：managed 控制表 `holtfs.control`（首键 `layout_fingerprint`）；claim 归 migrate，open/doctor 只读 |
| [schema/0005-current-only-layout-contract](./schema/0005-current-only-layout-contract.md) | Design | Implemented | Layout 契约 v2（文档序号 0005，非 managed 迁移）：bound `current_only` 的 nodes 列/行约束、结果 JSON 载荷与 fingerprint 版本化 SSOT；无 managed DDL 变更（`SCHEMA_VERSION` 恒 4） |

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
16. `feat/0014-db-layout-design.md` — P6 逻辑契约与物理布局分离（现行决策 ADR-0011 的设计面；先行阅读 `docs/adr/0011`，其被承接的前身是 `docs/adr/0010`）
17. `feat/0017-db-layout-review.md` — P6 实施前复审与必须关闭的设计发现
18. `feat/0018-p6-db-layout-impl-plan.md` — P6 实施计划（含 descriptor SSOT 与门禁机制决策）
19. `feat/0019-bound-capability-profiles-design.md` — bound 能力档位（`revision_chain`）与迁移路线移除
20. `feat/0020-p6-db-layout-review.md` — P6 bound 实现评审（发现处置、取证、延后项去向）
21. `feat/0015-native-oss-design.md` — P6 原生 OSS adapter 与 typed `ObjectLocator`（对象存储侧的物理命名绑定，与 0014 的 DB 侧同族）
22. `feat/0021-adoption-scan-and-skill-design.md` — P7 LLM 辅助 bound 接管（scan/verify 命令 + adoption skill；依赖 0014/0019）
23. `feat/0022-p7-current-only-impl-plan.md` — 0019 的实施计划（含 D-004/D-006/D-007 处置与 12 组合矩阵）
24. `schema/0005-current-only-layout-contract.md` — 0019/0022 的 bound layout v2 与结果 JSON 契约（Implemented，无 managed DDL 变更）
25. `feat/0023-p8-native-oss-impl-plan.md` — 0015 的实施计划（locator 迁移次序与防线复检、OSS 凭证 CI 接线、16 组合矩阵与真实凭证 smoke）
26. `feat/0024-pg-kernel-emitter-design.md` — PG 静态函数内核编译器与零 FFI 薄客户端设计（先读 `docs/adr/0013` 与 `docs/research/spike-pg-kernel-emitter.md`）
27. `feat/0025-pg-kernel-emitter-impl-plan.md` — 0024 的六阶段实施计划（含 D-impl-1..7 与各阶段退出判据）
28. `feat/0026-pg-kernel-followup-impl-plan.md` — 0025 §8 Follow-up：Python/Go 零 FFI 薄客户端与 `holtfs mcp` 三阶段实施计划
