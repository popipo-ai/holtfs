# Schema Contract v4 —— layout control 表

Status: Implemented · Contract version: **4** · Supersedes: none（对 [v1](./0001-contract.md)–[v3](./0003-name-integrity-contract.md) 纯 additive，既有表形状不变）

唯一事实源。`holtfs-schema` crate 的 DDL 必须与本文件逐字一致；runtime（`holtfs-db` / `holtfs-core`）按本文件假设表形状，永不执行 DDL。动机与门禁语义：[`feat/0014-db-layout-design`](../feat/0014-db-layout-design.md) 与 [ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md) §Decision 5（F7）。

## 1. 本版改了什么

新增 managed 侧控制表 `holtfs.control`（SQLite：`holtfs_control`）——一张通用的数据库级控制记录表，首个键为 `layout_fingerprint`。它让「当前数据库被哪份 `DbLayout` claim」成为可强制的事实：bound 模式 open 时比对 fingerprint，不一致即 `layout_contract_violation`，在两个进程以不同 layout 打开同一 workspace 之前阻止 split-brain（0017 复审 F7）。

除新表外无其他变更：既有全部表形状、约束、索引不变；v4 对 v1–v3 是纯 additive。

## 2. 迁移 DDL

### PostgreSQL — `migrations/postgres/0004_layout_control.sql`

```sql
-- 契约 v4：managed 控制记录表。通用 key/value 形态，首键 layout_fingerprint。
CREATE TABLE IF NOT EXISTS holtfs.control (
    key         TEXT PRIMARY KEY,
    value       JSONB NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

INSERT INTO holtfs.schema_migrations (version, applied_at, checksum)
VALUES (4, now(), '$CHECKSUM$')
ON CONFLICT (version) DO NOTHING;
```

### SQLite — `migrations/sqlite/0004_layout_control.sql`

```sql
-- 契约 v4：SQLite 同构（JSONB → TEXT；时间戳由写入方给 RFC 3339 UTC 文本，同 op_log 惯例）。
CREATE TABLE IF NOT EXISTS holtfs_control (
    key         TEXT PRIMARY KEY,
    value       TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

INSERT OR IGNORE INTO holtfs_schema_migrations (version, applied_at, checksum)
VALUES (4, strftime('%Y-%m-%dT%H:%M:%fZ','now'), '$CHECKSUM$');
```

## 3. `layout_fingerprint` 键的语义

**canonical serialization**：`DbLayout` 的规范化表示——`mode`、`contract_version`、`file_graph` 绑定（qualified table + 每逻辑字段的物理列名）——序列化为**键排序、无空白**的 JSON，取 sha256 hex（小写、64 字符）。任何字段重排、缺省值显式化或等价空白差异不得改变 fingerprint；序列化规则随 layout contract version 版本化。

**档位版本化**（0022，additive）：本节描述的是 layout contract **v1**（`full` 档，含缺省）的字节形状——full 的 canonical JSON 永不携带 `revision_chain` 键，既有 claim 升级 runtime 后直配、无需 re-claim。`current_only` 档必须显式声明 **v2**（canonical JSON 含 `revision_chain: "current_only"`），其形状与切档流程以 [`0005-current-only-layout-contract`](./0005-current-only-layout-contract.md) §1/§5 为准。

**value 载荷**（PG JSONB；SQLite 为同构 JSON 文本）：

```json
{
  "sha256": "<fingerprint hex>",
  "layout_contract_version": 1
}
```

**读写规则**：

1. **claim 是 provision 动作，不是 open 或诊断的副作用**：`holtfs migrate up` 在携带 bound layout 的配置下，于全部 managed 迁移完成后 upsert 控制行（首次 claim 与布局轮换同一路径）；v4 迁移只建表——**控制行存在 ⟺ 发生过 bound claim**，空表即「从未 claim」的显式状态（见 D4-3，不落常量行）。open **保持只读**——bound open 时控制行缺失 → `layout_contract_violation`，hint 指向「携带目标 layout 配置执行 `holtfs migrate up`」；fingerprint 不一致 → `layout_contract_violation`，message 含期望/实际 fingerprint 各前 12 hex（fingerprint 非秘密，可入日志）。doctor 同样保持只读：只报告 match/mismatch 与完整检查明细，不写控制行。
2. **managed-only open 不读不写** `holtfs.control`：零开销，managed-only 部署无需理解 layout 概念（D4-5）。
3. **轮换即重跑 migrate**：布局变更后，以新配置重跑 `holtfs migrate up` 重算 fingerprint 并 UPDATE 控制行与 `updated_at`。轮换是运维动作，不附带数据迁移——bound 表 DDL 调整归宿主（ADR-0011 §Decision 6）。
4. runtime 对控制行只做 `SELECT`；`INSERT/UPDATE` 仅由 migrate 的 claim 路径执行；`DELETE` 无正当用途，最小权限角色不授予。

## 4. 负载约束与决策记录

| 约束 | 承载的语义 | 缺了会怎样 |
|---|---|---|
| `holtfs.control` PK `key` | 数据库级控制记录唯一、可点查 | split-brain 只能事后目击（F7） |
| `value NOT NULL`（JSONB/同构 TEXT） | 控制记录必为结构化 JSON，拒绝自由文本 | 各写入方自创格式，读取方无法版本化解析 |

- **D4-1（2026-08-23）· 通用 control 表，而非 layout 专用表**
  数据库级控制记录今后还会有（fingerprint 只是首键）；每来一类就出新表会让迁移历史被琐事淹没。`key`/`value` 是最小形态：键语义由消费方各自版本化，表形状不变。

- **D4-2（2026-08-23）· 控制记录必须在 managed 侧**
  fingerprint 的可信度依赖「HoltFS 拥有该记录」。bound 表 DDL 归宿主，宿主可改写其内容与 shape；把防伪证据放在宿主可写的表里，split-brain 的其中一方可以顺手改掉证据。managed 侧由 HoltFS 迁移与权限模型保护，是唯一诚实的承载位置。

- **D4-3（2026-08-23）· claim 挂在 migrate，open 与 doctor 双双只读**
  三个候选——open 首次写入、doctor `--accept-layout`、`migrate up` 携带配置 upsert——取第三个。理由：(a) open 的只读姿态是全仓库一致前提（`ensure_schema` 只读检查、红线 4），为 fingerprint 开口子会让「open 会不会写库」变成需要逐案回答的问题；(b) doctor 的既有姿态是纯诊断（不写任何状态），把写路径塞进去破坏其可重入性；(c) migrate 本来就是 provision 动作，「provision managed 表 + claim 当前 layout」是同一次运维意图的两半——一份打错字但本身合法的 layout 无法静默 claim，因为操作者必须先显式执行 migrate；(d) v4 迁移只建表、**不落常量 managed 行**——常量 fingerprint 必须与 canonical serialization 同步演化，写死在静态 SQL 里即制造第二事实源；改为「控制行存在 ⟺ 发生过 bound claim」，空表即显式的「从未 claim」状态，状态机同样无隐式起点。注意 migrate 的 DDL 范围仍 layout-blind（永远 provision 全量 canonical managed 表，bound 对应的 canonical 副本闲置）；layout 只影响 claim 动作，不影响 DDL scoping。

- **D4-4（2026-08-23）· PG JSONB / SQLite TEXT 同构**
  沿用 `op_log.detail` 的双方言映射惯例；SQLite 侧 `updated_at` 由写入方给 RFC 3339 UTC 文本（同 v1/v2 迁移与 op_log 惯例），不设表级默认值。

- **D4-5（2026-08-23）· managed-only open 不触碰 control**
  managed 模式没有 layout 分叉问题（物理命名恒为 canonical）；要求它读写 control 只会增加一次无谓 round trip 与一个需要解释的权限项。

## 5. 版本规则

沿用 [v1 §1](./0001-contract.md#1-版本规则)：契约版本单调递增；`SCHEMA_VERSION` 升到 **4**；runtime `open()` 要求 `max(schema_migrations.version) >= 4`，否则 `schema_version_too_old`。任何 DDL 变更 = 新版本号的契约文档 + `holtfs-schema` 新迁移文件 + 契约文档修订，三者同一 commit 落地。

v4 对 v1–v3 是**纯 additive**：要求 `>= 3` 的旧 runtime 在 v4 库上照常运行（control 表对它透明）；新 runtime 在 `< 4` 的库上按既有规则拒绝并提示 `holtfs migrate up`。

`holtfs-schema` 的 `verify()`/shape 期望必须同步纳入 `holtfs.control`（列、PK），使手工 `DROP TABLE holtfs.control` 成为 doctor 可见的 drift（同 v3 D3-3 的论证）。

## Cross-references

- ← [ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md) §Decision 5（fingerprint 持久化决策）
- ← [`feat/0017-db-layout-review`](../feat/0017-db-layout-review.md) F7（split-brain 发现）
- → [`feat/0014-db-layout-design`](../feat/0014-db-layout-design.md) §3（fingerprint 配置侧规则）
- → [`feat/0018-p6-db-layout-impl-plan`](../feat/0018-p6-db-layout-impl-plan.md)（落地顺序）
- ← [`schema/0001-contract`](./0001-contract.md) §1（版本规则）、§3.5（schema_migrations 形态）
- → [`schema/0005-current-only-layout-contract`](./0005-current-only-layout-contract.md) §1/§5（current_only 档的 v2 形状与切档流程，0022）
