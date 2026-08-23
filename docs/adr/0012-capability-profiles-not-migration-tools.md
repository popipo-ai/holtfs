# ADR-0012: 能力档位——可降级的是能力，不是安全（移除迁移工具路线）

**Status:** Accepted
**Date:** 2026-08-23

## Context

0014/0017 的 bound layout 要求宿主既有表**完全**收敛到逻辑契约（revision 不可变链、CAS、软删除、幂等）。对不齐的系统——没有 revision 概念、revision 可变、或文件在另一个数据库——原计划的退路是「managed + bulk import manifest」迁移工具（0014 §2.1/§11、0018 §10）。

2026-08-23 项目拍板：**不做迁移工具路线**。理由：它并不解决「语义对不齐」的根本问题（搬完数据宿主仍要改模型才能享受契约红利），却把 HoltFS 拖进迁移工具的复杂度（manifest 版本化、重跑幂等、跨库校验）。对不齐的正确答案是**把一部分能力变成可选的**——宿主的表缺哪块语义，HoltFS 就如实降级哪块能力，而不是要求宿主先变形成全语义。

需要决策的两个点：能力可选的粒度（逐功能开关还是档位），以及它与 ADR-0011 fail-closed 门禁的关系——若「能跑通」与「可证明安全」之间重新出现灰色带，0017 复审的成果就丢了。

## Decision

1. **迁移工具路线从路线图移除**（bulk import manifest 不再规划）。这不是「暂缓」：真实的跨库/重建需求出现时按新需求立项——那是不同的问题（数据搬运与语义映射，不是一个文件系统契约问题）。
2. **能力档位（capability profile）**：`revision_chain: full | current_only`，宿主在 `DbLayout` 显式声明，默认 `full`。
   - `full`：现行完整逻辑契约（0014/0011 语义不变）；
   - `current_only`：无 revision 版本链，写为整体覆写当前内容；CAS、单节点 undo、history、`read_revision`、0013 的 `undo_to` 均返回结构化 `unsupported`（内容被覆写后无历史可回溯，语义上无法诚实提供）；`op_log` 审计、软删除/restore、staging、adopt/GC 按 [`0019`](../../specs/feat/0019-bound-capability-profiles-design.md) 的降级矩阵保留。
3. **边界：安全无降级，能力可降级**。权限（superuser/owner/表级授权/未映射列/manifest 缺口）、trigger/rule、RLS、relkind、约束 allowlist、fingerprint——这些门禁在任何档位下 fail-closed，无 profile 分支。档位只收窄「验证哪些逻辑表」（current_only 没有 revisions/revision_metadata 可验），不放宽任何一条安全规则。档位由宿主显式声明，**不由门禁失败推导**（退档不是出错状态的逃生门）。
4. 档位是契约级公开面：逐方法的降级行为、能力发现 API（`capabilities()`）与错误语义按 [`0019`](../../specs/feat/0019-bound-capability-profiles-design.md) 成文，SDK 四语言 parity 同步；0014 §2.1/§11 与 0018 §10 中的 bulk-import 退路随之移除（同批文档修订）。

## Consequences

### Benefits

- 语义对不齐的 legacy 系统可以在不放弃同事务域的前提下接入，HoltFS 不背迁移工具的复杂度；
- 门禁的全称命题保住——安全规则没有任何 profile 分支，「能 open」与「可证明安全」继续重合；
- 降级是诚实的：agent/宿主经 `capabilities()` 与结构化 `unsupported` 看到真实能力面，不存在伪装的 CAS 或假历史。

### Costs / Risks

- `current_only` 的逐方法语义需要 0019 的设计论证与测试矩阵新增一档 fixture（bound-current-only）；
- 0013 的 savepoint/undo_to 在 `current_only` 下不可用（内容无历史，补偿无从构造）——两者交互在 0019 成文；
- 档位一旦声明并被 claim，变更档位 = 布局变更（fingerprint 轮换），不是热切换。

## Alternatives Considered

- **细粒度 capability flags**（revision/CAS/adopt/GC 各自开关）——组合数爆炸，级联依赖（CAS 依赖 revision 链、GC/adopt 依赖 ownership provenance）的连贯性无法诚实论证；拒绝。
- **保留 bulk import 作为长期退路**——把复杂度留给「可能的需求」；拒绝（出现时按新需求立项）。
- **current_only 下用 content_hash 伪造 CAS**——把「内容碰巧相同」伪装成「版本一致」，语义造假，且覆写冲突检测仍不成立；拒绝——CAS 缺席就如实 `unsupported`。
- **门禁失败时自动降档**——把安全配置错误伪装成能力降级，破坏 fail-closed；拒绝（档位只能显式声明）。

## Amendments

（无）
