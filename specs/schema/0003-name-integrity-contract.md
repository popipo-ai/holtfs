# Schema Contract v3 —— 节点名完整性

Status: Implemented · Contract version: **3** · Supersedes: none（对 [v1](./0001-contract.md) §3.2 的 `nodes.name` CHECK 做收紧修订，v1/v2 的其余部分不变）

唯一事实源。`holtfs-schema` crate 的 DDL 必须与本文件逐字一致；runtime（`holtfs-db` / `holtfs-core`）按本文件假设表形状，永不执行 DDL。锚点：[`feat/0001-holtfs-design`](../feat/0001-holtfs-design.md) §5/§6，动机与不变量见 [`feat/0009-agent-output-integrity-design`](../feat/0009-agent-output-integrity-design.md) §4.1。

## 1. 本版改了什么

v1 的 `nodes.name` CHECK 覆盖「非空 / ≤255 / 无 `/` / 非 `.` `..`」（SQLite 另含无 NUL）。[v1 §4](./0001-contract.md#4-负载约束为什么每条约束承载语义) 声明该约束承载的语义是「树完整性的最后防线……脏数据进入树后，路径解析产生歧义或安全问题」。

控制字符（C0 `U+0000–U+001F`、DEL `U+007F`）正属于该声明要防的脏数据，但 v1 的表达式未覆盖：节点名可含 `\n` / `\t`，进而在 L2 的行/TSV 输出里伪造条目（[`0009`](../feat/0009-agent-output-integrity-design.md) §2 的 F1）。v3 把 CHECK 补齐到声明的语义边界。

**v3 只在 PostgreSQL 方言增加 DDL 约束**；SQLite 侧的等价保证由应用边界承担。该不对称是经过论证的选择，见 §4 D3-2。

## 2. 迁移 DDL

### PostgreSQL — `migrations/postgres/0003_name_integrity.sql`

```sql
-- 契约 v3：nodes.name 禁止 C0 控制字符与 DEL。
-- NUL 不在字符类中：PostgreSQL 的 TEXT 类型在输入层即拒绝 NUL
-- （见 v1 决策 D1a），把 \x00 写进正则字面量会在 DDL 执行期报错。
ALTER TABLE holtfs.nodes
    ADD CONSTRAINT nodes_name_no_control_chars
    CHECK (name !~ '[\x01-\x1F\x7F]');

INSERT INTO holtfs.schema_migrations (version, applied_at, checksum)
VALUES (3, now(), '$CHECKSUM$')
ON CONFLICT (version) DO NOTHING;
```

`ADD CONSTRAINT … CHECK` 取 ACCESS EXCLUSIVE 锁并**全表校验存量行**。这是有意的：校验失败即说明库里已有违规名，必须在迁移前处理（§3）。**不得**改用 `NOT VALID` —— 那会跳过存量行，正好放过本次要消灭的脏数据。

### SQLite — 无 DDL 变更

SQLite 不支持 `ALTER TABLE … ADD CONSTRAINT`；增加 CHECK 需要官方文档的 12 步整表重建（建新表 → 拷数据 → 删旧表 → 改名 → 重建索引）。当前 `holtfs-schema::migrate()**逐条**执行语句且不包裹事务**，重建中途失败会留下「旧表已删、新表未就绪」的破损库。结论：SQLite 侧不做 DDL 变更，见 §4 D3-2。

为保持双方言版本号一致（runtime 只检查 `max(version) >= SCHEMA_VERSION`），SQLite 侧仍需一个 v3 迁移文件，内容只有记账行：

```sql
-- 契约 v3：SQLite 侧无 DDL 变更（见契约 v3 §2 与 D3-2）。
-- nodes.name 的控制字符拒绝由应用边界 WorkspacePath 保证；
-- 版本行使双方言的契约版本号保持一致。
INSERT OR IGNORE INTO holtfs_schema_migrations (version, applied_at, checksum)
VALUES (3, strftime('%Y-%m-%dT%H:%M:%fZ','now'), '$CHECKSUM$');
```

时间戳与幂等写法沿用 v1/v2 SQLite 迁移的既有形式（`strftime` 产生 RFC 3339 UTC 文本 + `INSERT OR IGNORE`），不引入新机制。

## 3. 升级前置条件

存量库可能已有含控制字符的 `nodes.name`（v1/v2 允许）。PG 迁移会因此**失败**，且失败发生在 `ALTER TABLE` 而非静默跳过。

- `holtfs doctor` 必须新增前置检查，在迁移前报告违规行数与样例 `node_id`（**不回显名字本身**——它含控制字符，打印会污染终端并可能伪造 doctor 自己的输出行；只报 `node_id` 与 workspace）。
- 检查语句（PG）：`SELECT id, workspace_id FROM holtfs.nodes WHERE name ~ '[\x01-\x1F\x7F]'`。
- 补救由运维执行：按 `node_id` 重命名或软删除违规节点。HoltFS 不提供自动补救命令——重命名策略是业务决策（改名 vs 删除），且 v3 之后应用层已无法构造这些名字，写一个只在升级窗口有用的命令不划算。
- **本项目当前处于 0.1 未发布状态**（anchor spec §10：公共 registry 发布尚未启用），实际存量部署为零，因此该前置检查主要服务 BYO-schema 用户（[`feat/0001`](../feat/0001-holtfs-design.md) §5.4）与本仓库自身的升级测试。

## 4. 负载约束与决策记录

| 约束 | 承载的语义 | 缺了会怎样 |
|---|---|---|
| `nodes_name_no_control_chars`（PG） | 元数据输出通道的行/字段边界不可伪造：agent 从 `ls -l` / `stat` / `find` / `log` 读到的每一行对应恰好一个真实节点 | 节点名可含 `\n`/`\t`，伪造出 agent 会误信并据此写操作的假条目（[`0009`](../feat/0009-agent-output-integrity-design.md) F1） |

- **D3-1（2026-08-21）· 字符范围取 C0 + DEL，不含 C1**
  C1（`U+0080–U+009F`）不进 DB CHECK。理由见 [`0009`](../feat/0009-agent-output-integrity-design.md) D2：C1 不构成任何渲染格式的行/字段分隔符，无伪造能力；应用边界的 `char::is_control()` 已全量拦下。PG 侧字符类不含 `\x00`，沿用 v1 的 D1a 结论（`TEXT` 类型在输入层拒绝 NUL）。

- **D3-2（2026-08-21）· SQLite 不加 CHECK，接受方言不对称**
  三条理由，按权重排序：
  1. **风险不成比例**：SQLite 加 CHECK 需整表重建，而 `migrate()` 当前逐条执行且无事务包裹，中途失败会破坏 `holtfs_nodes`——`holtfs_revisions.node_id` 与自引用 `parent_id` 都指向它。用「可能丢失整棵文件树」换一层纵深防御，不成立。
  2. **该方言的定位不同**：anchor spec §7 把 SQLite 定位为 dev/test/嵌入式，PostgreSQL 是主目标。生产级纵深防御的价值集中在 PG，而 PG 侧恰好只需一条原子 `ALTER TABLE`。
  3. **HoltFS 可观测行为无分歧**：应用边界（INV-1a）在两个方言上一致拒绝，经 HoltFS API 不可能写入违规名。差异只对绕过 HoltFS 直连 DB 的写入者可见，而那已在 API 契约之外。此不对称的形态与 v1 的 D1a 同类（DB 层表达式因方言而异，HoltFS 可观测语义一致）。
  **未做而记录在案**：若将来要给 SQLite 补上等价 CHECK，前置条件是先让 `migrate()` 具备单迁移原子性（事务包裹或等价机制）。该改造不在 [`0010`](../feat/0010-agent-output-integrity-impl-plan.md) 范围内，登记到 `specs/feat/9000-deferred-findings-review.md` 的 backlog。

- **D3-3（2026-08-21）· `verify()` 必须核对本约束**
  v1 的 `verify()` 只核对列/类型与必要索引，不核对 CHECK。若不扩展，v3 的约束被手工 `DROP CONSTRAINT` 后 `doctor` 不会报 drift，「DB 层不可绕过」的承诺就落空。因此 PG 侧的 conformance 检查须新增 `nodes_name_no_control_chars` 的存在性核对（查 `pg_constraint`），与既有的 `nodes_current_revision_fk` 核对同处。

## 5. 版本规则

沿用 [v1 §1](./0001-contract.md#1-版本规则)：契约版本单调递增；`SCHEMA_VERSION` 升到 **3**；runtime `open()` 要求 `max(schema_migrations.version) >= 3`，否则 `schema_version_too_old`。任何 DDL 变更 = 新版本号的契约文档 + `holtfs-schema` 新迁移文件 + 契约文档修订，三者同一 commit 落地。

v3 对 v1/v2 是**收紧**而非 additive：旧 runtime 可以在 v3 契约上运行（它只检查 `>= 2`，而 v3 的表形状对它是超集且约束更严），但 v1/v2 曾接受的含控制字符的名字在 v3 上会被 DB 拒绝。这是有意的行为变更，不视为兼容性回归。

## Cross-references

- ← [`feat/0001-holtfs-design`](../feat/0001-holtfs-design.md) §5（契约分层）、§6（数据模型）、§7（方言定位）
- ← [`schema/0001-contract`](./0001-contract.md) §3.2、§4、D1a
- ← [`feat/0009-agent-output-integrity-design`](../feat/0009-agent-output-integrity-design.md) §4.1（INV-1）、D2
- → [`feat/0010-agent-output-integrity-impl-plan`](../feat/0010-agent-output-integrity-impl-plan.md) Phase 9.3
- ↔ [`feat/0011-agent-output-integrity-verification-plan`](../feat/0011-agent-output-integrity-verification-plan.md) §3
