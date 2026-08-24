# ADR-0010: 逻辑契约与物理布局分离——`DbLayout` 与字段级表所有权

**Status:** Superseded by [ADR-0011](0011-file-graph-closure-and-fail-closed-gates.md)（逐表绑定收紧为 `file_graph` 关系闭包；trigger/越权/附加约束升级为 hard failure；privilege manifest 与 fingerprint 持久化。逻辑/物理分离、列级 GRANT、PG-only、identifier-only、业务表 API 禁令经 ADR-0011 §Decision 6 承接）
**Date:** 2026-08-23

Supersedes [ADR-0003](0003-table-ownership-boundary.md)（其结论凡未被本决策修订的，由 §Decision 6 原样承接）。

## Context

ADR-0003 把表所有权冻结为绝对形式：fs 表全部位于可配 `holtfs` schema，HoltFS 永不读写该 schema 之外的任何表。它的核心论证至今成立——L2 shell 是 prompt injection 的天然靶子，必须把可触及边界由**数据库权限系统**钉死，而不是靠信任调用方；由此得来的红利是「宿主可只授予 `holtfs` schema 权限」的最小特权角色。

新证据来自 [`study-legacy-workspace-native-oss-integration`](../research/study-legacy-workspace-native-oss-integration.md)（2026-08-23）：一类真实消费者——**已有自己的文件表、revision 链与业务外键的既有 workspace 产品**——在绝对形式下只剩三条路，且三条都更坏：

1. 把既有行**复制**进 `holtfs` schema 的规范表：制造第二真相源与迁移状态，直接违背 ADR-0002 的精神；
2. rename 既有表或套 writable view：view 对约束/CHECK/默认值的表达力弱，仍然越过 schema 边界却没有列粒度控制，脆弱且同样违反绝对形式；
3. 绕过 SDK 用 hardcoded SQL 直连 HoltFS 私有 schema：调研时已经实际发生——SDK 与 schema 私有实现同时成为宿主依赖，边界名存实亡。

anchor spec §5.4 曾明确拒绝「列名/表名全映射（ORM 式 BYO-schema）」，理由是「SQL 生成全面动态化的复杂度爆炸换不来现实收益」。该判断写于没有任何具体消费者之时；调研提供了具体消费者，并证明只要 binding 严格限定为 **identifier mapping**，复杂度是有界的（契约矩阵用 canonical 与 bound 双 fixture 跑同一行为套件即可钉死）。

不决策的后果：每个既有系统接入都会重演一次「复制行 / 套 view / hardcoded SQL」的三选一，三者都在侵蚀 HoltFS 真正想守的东西——逻辑契约的唯一权威。

## Decision

1. **HoltFS 固定逻辑契约，不再固定物理命名。** `nodes` / `revisions` / `revision_metadata` / `op_log` / `workspaces` 及 staging/upload/lease 协调表的**字段、关系、值语义与不变量**（类型、nullability、同级唯一、revision 不可变、CAS、软删除、ownership、幂等）由逻辑契约唯一规定；物理 schema/table/column 名由版本化、强类型的 `DbLayout` 声明，两种模式：
   - **`managed`（默认，即现状）**：HoltFS 以规范名称自建、迁移、验证自己的表，位于可配 schema 内；
   - **`bound`**：**仅 PostgreSQL**。宿主管理物理 DDL，HoltFS 把逻辑表/列绑定到宿主既有的合约兼容标识符；允许逐表绑定（如 nodes/revisions bound、staging/upload/lease 保持 managed），单次 operation 涉及的表必须处于同一数据库事务域。
2. **表所有权边界重述**（替代 ADR-0003 的绝对形式）：**映射字段的 mutation authority 由 HoltFS 独占；HoltFS 永不读写未映射的宿主字段，永不提供访问宿主业务表的 API，永不 join 业务表；宿主拥有物理 DDL 与未映射字段，且永不直接写映射字段（single writer）。** 名字可变，含义不能变。
3. **安全强制不降级为信任。** bound 表的数据库角色使用 **column-level GRANT**：仅对映射列授予 `SELECT/INSERT/UPDATE`，对业务扩展列零授权。ADR-0003 的「权限系统强制」从 schema 粒度降为列粒度，但不退化为信任调用方。`holtfs doctor` 的越权探测同步扩展到 bound 表的列级授权。SQLite 无 schema/role/column-grant 模型，**bound 不可用**，保持 managed 固定命名（SQLite 侧隔离继续依赖文件权限与进程边界）。
4. **binding 配置边界**：仅 identifier mapping，所有 identifier 在打开连接前校验并安全 quote；拒绝任意 SQL 表达式、read/write expression 与宿主回调——否则成为不可静态验证的宿主 SQL DSL。
5. **DDL 与迁移记账**：managed 表继续由 `holtfs-schema` 拥有（`SCHEMA_VERSION` + `schema_migrations` 不变）；bound 表的 DDL 与迁移记账由宿主拥有，runtime open 改为校验 layout contract version + catalog/语义验证，不要求宿主伪造 `schema_migrations` 行。
6. **ADR-0003 其余结论原样承接**：通用 DB 表挂载继续排除；`tx.query` 逃生舱继续排除；事务共享 ≠ 表交集（`OpCtx.tx` 在宿主连接上写的仍只是 HoltFS 自己的映射字段）；SDK 侧 staging saga 替代路径不变。

## Consequences

### Benefits

- **同库既有系统可 in-place 接管**：保留原行、原主键、原业务 FK 与 revision 历史链，零行复制、零字节复制（与 borrowed adopt 组合），第二真相源无从产生。
- 安全承诺以列粒度继续由权限系统强制：即便 L2 shell 被 prompt injection 攻破，可触及边界仍止于映射字段；业务扩展列在 DB 层不可达。
- 「逻辑契约」取代「固定表名」成为真正的公开面，schema 契约文档随之重构为逻辑契约 + canonical managed DDL 两层（见 §Consequences 的同步义务）。

### Costs / Risks

- db adapter 的 SQL 生成从「固定名 + `SELECT *`」改为显式 canonical 投影 + identifier 校验/quote——这正是 §5.4 当年拒绝的复杂度，用两条限制压住：identifier-only binding；契约矩阵 canonical/bound 双 fixture 跑同一行为套件，漂移即红灯。
- `doctor` 职责扩大：catalog/类型/nullability/约束（按定义不按名）/extra-column insertability/存量行不变量/列级授权探测。
- **同组变更的同步义务**（不允许静默漂移）：AGENTS.md 红线 7 改写；anchor spec §2 硬约束 6、§5.3/§5.4、§6、§10、§12 修订；ADR-0003 标记 Superseded；设计细节落 `specs/feat/0014-db-layout-design.md`。
- 宿主侧义务——single-writer fence、列级 GRANT、bound 表位于 exposed schema 时的 RLS——必须成文于 `docs/sdk.md` 安全模型章节；否则边界只在纸面上成立。

## Alternatives Considered

- **维持绝对形式，宿主复制行到规范表**——第二真相源 + 迁移状态，违背 ADR-0002；拒绝。
- **writable view 映射宿主表**——约束/CHECK/默认值表达力弱，越界且无列粒度；拒绝。
- **identifier 之外允许 SQL 表达式或读写回调 binding**——不可静态验证读写对称与注入边界，形成宿主 SQL DSL；拒绝。
- **bound 表用表级 GRANT、信任 HoltFS 不碰扩展列**——从权限强制退回信任调用方，违背 ADR-0003 的核心论证；拒绝。
- **SQLite 同样支持 bound**——无列级授权模型，安全论证不成立；拒绝（managed 固定命名已满足 SQLite 的全部既定场景）。

## Amendments

- **2026-08-23**：发布当天经 [`specs/feat/0017-db-layout-review.md`](../../specs/feat/0017-db-layout-review.md) 复审，由 [ADR-0011](0011-file-graph-closure-and-fail-closed-gates.md) supersede：§Decision 1 的「允许逐表绑定」与既有 FK 不相容（F1），收紧为 `file_graph` 关系闭包；以 warning 表述的 trigger/越权/附加约束检查升级为 hard failure（F3/F4/F6）；补 privilege manifest（F5）与 fingerprint 持久化（F7）。历史正文不再改写。
