# Spike: PG 静态函数内核（Rust Layout 编译器 → PL/pgSQL）

Status: Done · Owner: holtfs 团队 · Date: 2026-12-04 · Outcome: **GO-with-amendments**

## Question

HoltFS 目前是「Rust FFI 厚运行时」：`PostgresAdapter` 在进程内把一次逻辑操作展开成多条 SQL，
经 sqlx 逐条往返；Node/Python/Go 客户端必须经过各自的 native binding 才能共享同一套语义。

本 spike 验证另一条路径是否成立：

> 把 `DbLayout` 编译成安装在 `holtfs` schema 的**静态 PL/pgSQL 函数内核**，
> 对外以纯 SQL 扩展发布（Supabase `database.dev` / `pg_tle`、Pigsty `pgext`），
> 对内由 `holtfs migrate up` 按校验后的布局生成专属内核；客户端只做一次函数调用，
> 零 FFI、单 RTT。

必须在真实 PostgreSQL 17 上同时证明 6 道门禁，且不得破坏：

- **红线 4**：runtime 永不执行 DDL（内核安装属于 migrate，不属于 runtime）；
- **红线 7**：字段级表所有权、bound 表列级 `GRANT`、未映射列零授权；
- **红线 9**：仍是库/能力沙箱，不引入挂载形态或用户代码执行。

## Method

### 原型

独立工程 `/tmp/holtfs-spikes/pg-kernel-emitter`（不在仓库内），以 path dependency 引用
`holtfs-core` / `holtfs-schema`，因此：

- bound 宿主 DDL 直接复用 `emit_file_graph_fixture` / `emit_current_only_fixture`；
- 列级授权直接复用 `BoundFixture::grant_sql("holtfs_runtime")`；
- 列映射、类型、nullability 全部来自 `holtfs-core` 的 contract descriptor / `ValidatedLayout`；
- fingerprint 直接取 `DbLayout::validate(Dialect::Postgres)` 的真实值，不在 spike 里另算。

生成器对每个 arm 输出 `kernel.sql`（5 个操作 + 3 个 helper，共 8 个函数）、`grants.sql`、
`control_claim.sql`、`setup.sql`；managed arm 另外输出 `pgtle_extension.sql` 与
`holtfs.control` + `holtfs--0.1.0-spike.sql`（传统纯 SQL 扩展）。

### 三个布局臂

| Arm | mode | revision_chain | file_graph 物理位置 | layout fingerprint |
|---|---|---|---|---|
| `managed` | managed | full | `holtfs.nodes` / `revisions` / `revision_metadata` | `b9860425722fb86bba8ed9b3296208a5cce8b07199637dc876f9b001b076c8db` |
| `bound-full` | bound | full | `host_full.workspace_files` / `workspace_revisions` / `workspace_revision_provenance` | `afaa48122ab5d5b4ab8f4517575f133abc5f740b1d29e2dc0139daaca2d4cd7f` |
| `bound-current-only` | bound | current_only | `host_co.workspace_files`（9 树列 + 8 内容列） | `37da8855867f89ec2b877f1a35afa25af327ffee9efb5e5553f6159435e1f0d1` |

### 五个代表性操作

1. `holtfs.capabilities()` — 返回 `layout_mode` / `revision_chain` / `kernel_version` / `layout_fingerprint`；
2. `holtfs.op_create_node(...)` — 目录/文件创建、配额、幂等键命中/异指纹冲突、同级唯一、`op_log`；
3. `holtfs.op_write_content(...)` — full 档 CAS `base_revision_id` + revision/metadata 写入；current_only 档整体覆写 + 首次回执；
4. `holtfs.op_grep(...)` — 递归子树子串匹配、`-i`、`limit + 1` 探测超限后显式报错（不截断）；
5. `holtfs.op_commit_staged(...)` — 按 `ordinal` 原子应用 staged ops（`write` / `mkdir`）+ 幂等重放。

### 环境

- 真实 PostgreSQL **17.12**（`postgres:17`，aarch64）用于门禁 1–4、6；
- Supabase Postgres **17.12** + **pg_tle 1.4.0** 用于门禁 5 live 安装；
- 客户端：Python `psycopg 3.2.13`（libpq，无 Rust FFI）与 `psql`；
- 基线：仓库内真实 `holtfs_db::PostgresAdapter::write_content`。

## Findings

### 操作覆盖（三个 arm × 五个操作）

| 操作 | managed | bound-full | bound-current-only |
|---|---|---|---|
| `capabilities()` | PASS | PASS | PASS（`revision_chain=current_only`） |
| `op_create_node`（目录/文件、配额、幂等、同级唯一、op_log） | PASS | PASS | PASS（单条 INSERT 写齐树字段 + 8 内容列） |
| `op_write_content` | PASS CAS + revision/metadata | PASS CAS + revision/metadata | PASS 两态覆写 + 首次回执（`current_only_result`，无 base、无 revision 身份） |
| `op_grep`（递归子树、`-i`、超限显式报错） | PASS | PASS | PASS（直读 nodes 内容列） |
| `op_commit_staged`（ordinal 原子应用、重放） | PASS | PASS | PASS |

full 档每次写返回真实 revision（含 `integrity_status` / `content_ownership`）；current_only 档返回
首次写入完成后的节点快照，`current_revision_id` 恒 `NULL`，幂等重放返回同一回执，不读当前行、不重写。

### 门禁 1 · 零动态 SQL 与防劫持 —— PASS

三个 arm 的静态扫描（去掉注释后）：

```text
== managed ==
  EXECUTE: 0  format(: 0  functions: 8  security_invoker: 8  empty_search_path: 8
  unquoted schema-qualified identifiers: []
== bound-full ==
  EXECUTE: 0  format(: 0  functions: 8  security_invoker: 8  empty_search_path: 8
  unquoted schema-qualified identifiers: []
== bound-current-only ==
  EXECUTE: 0  format(: 0  functions: 8  security_invoker: 8  empty_search_path: 8
  unquoted schema-qualified identifiers: []
```

- 每个函数都是 `SECURITY INVOKER` + `SET search_path = ''`；
- 表名/列名全部在生成期经 `quote_pg_ident` 编译进函数体（bound 例：
  `"host_full"."workspace_files"`、`"basename"`；managed 例：`"holtfs"."nodes"`、`"current_revision_id"`）；
- 无 `EXECUTE`、无 `format()`、无 `SELECT *` / `RETURNING *`；
- 函数调用自身也全限定（`"holtfs"."op_create_node"`），空 `search_path` 下不会解析到宿主同名对象。

### 门禁 2 · 红线 7 列级权限硬隔离 —— PASS（正向 + 反向）

正向：用仓库真实门禁、以最小权限角色 `holtfs_runtime` 连接两个 bound arm：

```text
PASS gate2 check_bound_open_gates db=holtfs_bound_full fingerprint=afaa48122ab5d5b4ab8f4517575f133abc5f740b1d29e2dc0139daaca2d4cd7f
PASS gate2 check_bound_open_gates db=holtfs_bound_co fingerprint=37da8855867f89ec2b877f1a35afa25af327ffee9efb5e5553f6159435e1f0d1
```

`asset_name` / `tenant_slug` 两个未映射业务列保持零授权；内核 SQL 从未引用它们。

反向（证明 `SECURITY INVOKER` 真实生效、无提权）：

```text
PASS bound-full revoked INSERT(content_hash): SQLSTATE=42501 (permission denied for table workspace_revisions)
PASS bound-current_only revoked UPDATE(content_hash): SQLSTATE=42501 (permission denied for table workspace_files)
```

即：撤销一个必需映射列后，`op_write_content` 立刻被 PostgreSQL 权限系统拒绝；
函数没有把调用者提升为 owner，也没有把权限错误吞成业务错误。

### 门禁 3/4 · 结构化 `FsError`、宿主同事务域、零 FFI —— PASS

宿主业务表 `app_orders` 与 HoltFS 写在同一个 `BEGIN ... COMMIT` 中（Python psycopg，无 Rust FFI），
三个 arm 全部通过：

```text
PASS managed: host ROLLBACK removed app_orders + HoltFS rows
PASS managed: host COMMIT persisted app_orders + HoltFS rows
PASS bound-full: host ROLLBACK removed app_orders + HoltFS rows
PASS bound-full: host COMMIT persisted app_orders + HoltFS rows
PASS bound-current-only: host ROLLBACK removed app_orders + HoltFS rows
PASS bound-current-only: host COMMIT persisted app_orders + HoltFS rows
```

错误通过 `ERRCODE = 'P0xxx'` + `DETAIL = <6 字段 JSON>` 抛出。实测样本：

```text
PASS managed error sibling: ERRCODE=P0102
  DETAIL={"code":"already_exists","constraint":"sibling_name_unique","hint":"choose another name or delete the existing node first","message":"a live sibling with this name already exists","path":null,"retryable":false}

PASS managed error idem: ERRCODE=P0104
  DETAIL={"code":"idempotency_conflict","constraint":"idempotency_key","hint":"retry with the original payload or use a new idempotency key","message":"the idempotency key was reused with a different request","path":null,"retryable":false}

PASS managed error cas: ERRCODE=P0103
  DETAIL={"code":"conflict","constraint":"base_revision_id","hint":"re-read the node and retry with the current revision id","message":"base_revision_id does not match the node's current revision","path":null,"retryable":false}

PASS bound-current-only error unsupported_base: ERRCODE=P0105
  DETAIL={"code":"unsupported","constraint":"base_revision_id","hint":"omit base_revision_id; current_only writes are last-writer-wins","message":"current_only layouts do not support base_revision_id","path":null,"retryable":false}
```

harness 断言 DETAIL 恰好 6 个字段、无表名/SQL 片段泄漏（`workspace_files`、`holtfs.nodes`、
`select `、`insert `、` from ` 等均不得出现）。

**客户端错误处理模式（已实测）**：任何 `RAISE` 都会 abort 当前事务，因此宿主必须在每次内核调用前
建 savepoint：

```sql
BEGIN;
INSERT INTO app_orders ...;
SAVEPOINT holtfs_op;
SELECT holtfs.op_create_node(...);   -- 失败：SQLSTATE=P0102 / DETAIL=<FsError JSON>
-- 捕获错误、解析 DETAIL
ROLLBACK TO SAVEPOINT holtfs_op;     -- 外层业务事务恢复可用
INSERT INTO app_orders ...;
COMMIT;
```

实测该模式在错误后仍能继续写业务表并完整提交；失败的 HoltFS 写没有留下任何行。

补充：`CONTEXT` 字段是服务端噪声（函数名/行号），客户端不得解析它；错误契约只认
`SQLSTATE` + `DETAIL`。若不想让客户端手工管理 savepoint，可在内核生成
`op_*_safe(...)` 包装（`BEGIN ... EXCEPTION WHEN OTHERS` 捕获 `SQLSTATE` / `PG_EXCEPTION_DETAIL`
并返回 `{ok:false,error:{...}}`），但这会把错误从 SQL 异常改成结果 envelope，需另行设计。

### 门禁 3 补充 · `commit_staged` 原子性与重放 —— PASS

三个 arm 都实测「mkdir + write」两步 staged ops：

```text
PASS managed: 2 staged ops applied in ordinal order; replay identical; grep found content
PASS bound-full: 2 staged ops applied in ordinal order; replay identical; grep found content
PASS bound-current-only: 2 staged ops applied in ordinal order; replay identical; grep found content
```

失败回滚：op 0 的 `mkdir /e` 成功、op 1 是非法 write；函数抛出 `P0107` 后：

```text
failing staged op -> ERRCODE=P0107; whole commit rolled back
nodes after rollback (expect 0) = 0
session status = open, result IS NULL
commit op_log count = 0
```

即：多步 staged 应用与单步写共享同一事务边界；失败时前序步骤一起消失，session 保持可重试。

### 并发与锁语义 —— 原型限制（必须在实现前修正）

对照 `crates/db/src/postgres/locks.rs` 的真实 adapter：

- tree 锁：`format!("tree:{workspace_id}")`；
- idempotency 锁：`format!("{workspace_id}:{key}")`，workspace 级。

原型为了可读性使用了不同的 key（`'holtfs:tree:' || ws` / `'holtfs:idem:' || node || ':' || key`），
且 `op_create_node` 只依赖 tree 锁、没有单独的 idempotency advisory lock。后果：

- **纯 kernel 部署**：串行测试正确；并发正确性未证明（本次未做并发压测）。
- **Rust adapter 与 kernel 混部**：锁不互斥，同 workspace 的并发 create/write 可互相穿透。
  这是生产化前必须消除的高风险差异。

生产生成器必须复用同一个 key 生成函数（workspace 级 idem key + `tree:{ws}`），并在 create/write
两条路径都先取 idem 锁，再查 `op_log`；同时补并发契约测试（两个连接、同 key、不同 payload）。

### 门禁 5 · `pg_tle` / Pigsty 兼容性 —— PASS（pg_tle live；Pigsty 静态）

**pg_tle（Supabase Postgres 17.12 + pg_tle 1.4.0）live 实测**：

```text
pg_tle version: 1.4.0
installer superuser: False
install_extension: True
create extension: CREATE EXTENSION
capabilities: {"layout_mode": "managed", "kernel_version": "0.1.0-spike", "revision_chain": "full", "layout_fingerprint": "b986..."}
function languages: [('_ensure_dir','plpgsql'), ('_raise_fs_error','plpgsql'),
  ('_split_parent_path','plpgsql'), ('capabilities','plpgsql'),
  ('op_commit_staged','plpgsql'), ('op_create_node','plpgsql'),
  ('op_grep','plpgsql'), ('op_write_content','plpgsql')]
runtime superuser: False
create+write node/revision: c05d265e-... 7689a29e-...
grep: [{'line':'hello updated', ...}]
```

关键点：

- `pgtle.install_extension` 由 **非 superuser** 的 `pgtle_admin` 成员调用成功；
- `CREATE EXTENSION` 后 8 个函数全部是 `plpgsql`，没有 C、没有 `SECURITY DEFINER`；
- 非 superuser 运行角色在获得 schema/表授权后可执行 create/write/grep。

**传统纯 SQL 扩展（Pigsty pgext 打包形态）**：同一份 managed 产物生成
`holtfs.control`（`trusted = true`、`relocatable = false`、`schema = 'holtfs'`）与
`holtfs--0.1.0-spike.sql`，在 vanilla PG 17 上由**非 superuser 的数据库 owner** 安装成功：

```text
non-superuser owner: False
available: [('holtfs', '0.1.0-spike', True, False)]
create extension: CREATE EXTENSION
capabilities: {...}
functions: 8
```

Pigsty `pgext` 侧为**静态核对、未本地执行 RPM/DEB 构建**：

- pgext 的纯 SQL 扩展形态是 `kind=puresql` / `lang=SQL` / `has_lib=false` / `has_bin=false` / `need_ddl=true`
  （对照 catalog 中的 `pg_readme`、`drop_role_helper`）；
- 本产物无 C、无外部 `.so`、无 `CREATE EXTENSION` 依赖、只使用 PG 15+ 标准特性
  （`NULLS NOT DISTINCT` 已由既有 schema 使用；内核只依赖 `jsonb`、`WITH ORDINALITY`、
  `regexp_split_to_table`、`hashtextextended`、`gen_random_uuid` 等内置能力）；
- 需要补的打包件：`.control`（已生成）+ 版本化 SQL（已生成）+ pgext recipe/目录条目；
- **未实测项**：pgext CLI 的 RPM/DEB 构建、Pigsty 仓库签名/发布流程、PG 15/16 回归。

**package 约束**：`pg_tle` 脚本中不能包含 `CREATE EXTENSION`，因此 managed 安装包移除了
可选的 `pg_trgm` 与 `gin_trgm_ops` 索引；grep 用 `strpos`，不依赖任何扩展。

### 门禁 6 · 延迟、RTT、计划缓存与代码体积 —— PASS

同一 PG 17.12 实例，200 次串行写入（`write_content`，64 字节正文）：

| 路径 | P50 | P95 |
|---|---:|---:|
| `PostgresAdapter::write_content`（多 RTT） | **2.860 ms** | **3.496 ms** |
| `holtfs.op_write_content` managed（单 RTT，auto） | **0.598 ms** | **1.138 ms** |
| `holtfs.op_write_content` bound-current_only（单 RTT，auto） | **0.596 ms** | **1.203 ms** |
| managed，`force_generic_plan` | 0.600 ms | 1.146 ms |

P50 约 **4.8×** 改善，P95 约 **3.1×** 改善。收益来自客户端往返次数：Rust adapter 每条写路径
包含读节点/锁、插 revision、插 metadata、更新 current、写 op_log、回读等多次往返；内核把这些
全部放进一次 `SELECT`。

计划缓存（n=300，managed）：

| `plan_cache_mode` | P50 | P95 |
|---|---:|---:|
| `auto` | 0.596 ms | 1.109 ms |
| `force_custom_plan` | 0.774 ms | 1.473 ms |
| `force_generic_plan` | 0.619 ms | 1.327 ms |

`auto` 与 generic 基本持平；强制 custom 反而更慢（每次重规划）。本工作负载下没有计划缓存退化。

`auto_explain` 抓到的嵌套计划是正常的索引/小表计划，例如：

```text
NOTICE: duration: 0.021 ms  plan:
Query Text: SELECT n."workspace_id", n."kind", n."current_revision_id"
            FROM "holtfs"."nodes" n WHERE n."id" = p_node AND n."deleted_at" IS NULL FOR UPDATE
LockRows  (cost=0.00..1.11 rows=1 width=43) (actual time=0.020..0.020 rows=1 loops=1)
  ->  Seq Scan on nodes n  (cost=0.00..1.10 rows=1 width=43) ...
NOTICE: duration: 0.495 ms  plan:
Query Text: INSERT INTO "holtfs"."revisions" (...) VALUES (...)
Insert on revisions  (cost=0.00..0.01 rows=0 width=0) (actual time=0.366..0.367 rows=0 loops=1)
```

（小表 Seq Scan 是数据量导致，不是计划缺陷；bound 表在真实数据量下应走 sibling/children 索引（需用大样本复测）。）

代码体积（每个 arm 总计）：

| Arm | 总字节 | 总行数 | 函数数 |
|---|---:|---:|---:|
| managed | 31,383 | 571 | 8 |
| bound-full | 31,793 | 571 | 8 |
| bound-current-only | 30,142 | 559 | 8 |

单函数最大是 `op_create_node`（约 8.1 KB / 140 行），`op_commit_staged` 约 6.6 KB / 122 行。
5 个操作的可读性可控；复杂度随 op 面线性增长，完整 op 面（find/move/delete/restore/upload/staging/undo）
需要按 5–8× 预算评估。

## Decision

**GO-with-amendments。** 门禁 1–4 与门禁 5 的 `pg_tle` live 路径全部成立；Pigsty `pgext` 的纯 SQL
产物形态静态核对通过（RPM/DEB 构建未实测）。门禁 6 无性能退化，生成代码复杂度对 5 个操作可控；
「Rust Layout 编译器 → 静态 PL/pgSQL 内核 → 零 FFI 薄客户端」在技术上是可行的。

但在进入实现前，以下修订项必须逐条落地，否则不能宣称与现有 Rust 运行时等价：

1. **客户端 savepoint 约定**：任何内核异常都会 abort 宿主事务。薄客户端必须在每次调用前
   `SAVEPOINT`、出错后 `ROLLBACK TO SAVEPOINT`；或将 `op_*` 生成 `op_*_safe` 结果 envelope 变体。
   Rust adapter 目前由 sqlx `Transaction`/savepoint 隐式提供该语义，不能在新路径上丢失。
2. **pg_tle/database.dev 授权打包**：`SECURITY INVOKER` 是红线，不能改成 `SECURITY DEFINER`。
   安装包必须附带「运行时角色 + 列级/表级 GRANT」的 post-install 步骤，或由平台在安装后执行
   manifest GRANT；本次 live 测试是手工授权的，不能当作开箱即用。
3. **staged op 覆盖补齐**：本次只实现 `write` / `mkdir`；`move` / `delete` / `restore` 必须在
   `commit_staged` 内补齐，或明确把 kernel 版 staging 限制为可表达的子集，并在 skill/文档中如实声明。
4. **路径/名称/错误/锁的单一事实源**：PL/pgSQL 目前重复实现了路径拆分、name 校验、
   `ErrorCode → SQLSTATE` 映射与 advisory lock key。必须由 Rust 侧 descriptor/生成器机械输出，
   并加一致性测试；尤其锁 key（`tree:{workspace_id}` / `{workspace_id}:{idempotency_key}`，见第 11 条）
   必须与现有 adapter 完全一致，否则 Rust 与 kernel 混部时锁不互斥。
5. **UUID/时间语义对齐**：原型用 `gen_random_uuid()`（v4）与 `now()`；生产应保持 adapter 的
   UUIDv7（`op_log`、staging）与 `statement_timestamp()`/`now()` 的既有差别。
6. **`holtfs migrate up` 绑定 kernel 版本**：安装时把 `kernel_version` + `layout_fingerprint`
   写入 `control`，runtime 只读校验；这是红线 4 的延伸（runtime 仍不做 DDL）。
7. **完整 op 面的体积/评审预算**：5 个 op ≈ 31 KB / 570 行；补齐 find/move/delete/restore/upload/undo
   前先做生成器分层（共享片段 + 每 op 模板），否则单文件会迅速不可评审。
8. **可选扩展依赖剥离**：`pg_tle` 包不能含 `CREATE EXTENSION pg_trgm`；grep 已改为 `strpos`。
   `pgext` 打包需补 `.control`、版本化 SQL 与 recipe；RPM/DEB 构建未实测。
9. **Pigsty/pg_tle 版本矩阵**：本次只测 pg_tle 1.4.0 / PG 17.12；pg_tle 1.5.x 与 PG 15/16 需回归。
10. **bound 权限门禁继续保持 fail-closed**：新增任何列/语句都必须同步 descriptor manifest 与
    `check_bound_open_gates`；绝不能用表级 GRANT 换便利。
11. **advisory lock key 与作用域对齐**：必须复用 `tree:{workspace_id}` 与
    `{workspace_id}:{idempotency_key}`；create/write 都要先取 workspace 级 idem 锁。原型的
    `holtfs:*` key 与 node 级 idem 作用域不能进入生产（混部不互斥）。
12. **semantic fingerprint 单一事实源**：原型用 `md5(concat_ws(...))`，adapter 用 canonical JSON +
    core semantic fingerprint；混部重试时两者不会命中同一幂等记录。必须由同一生成器/函数实现
    完全相同的规范化算法，或由 core 显式传入 fingerprint。
13. **`commit_staged` 内层幂等键对齐**：adapter 用 `staging:{session}:{op}` 作为内层 write 的
    idempotency key；原型传 `NULL`。为保持重放/审计语义一致，内核必须使用同一 key。
14. **managed schema/role 名称参数化**：原型固定 `holtfs` 与 `holtfs_runtime`；生产必须把
    配置的 schema 与 `--runtime-role` 经 `quote_pg_ident` 编译进函数与 GRANT。
15. **grep 的环检测与输出字节上限**：递归 CTE 目前没有 `CYCLE` 子句/深度上限，损坏的父子环
    会导致无限递归；adapter 在 Rust 侧检测环并返回 `internal`。生产内核应使用 PG 14+ 的
    `CYCLE` 或显式深度上限，并在 SQL 侧或客户端继续执行 `max_output_bytes` 配额。

## Risks identified

1. **混部锁不一致**（高）：Rust adapter 与 kernel 若使用不同 advisory lock key，同一 workspace
   的并发写会互相穿透；这是最危险的回归。
2. **权限模型漂移**（高）：bound 列级 GRANT 由 descriptor 机械生成，任何手写 SQL 新增未映射列
   都会破坏红线 7；`check_bound_open_gates` 必须在 CI 全矩阵跑。
3. **错误契约漂移**（中）：`ErrorCode → SQLSTATE` 与 DETAIL 6 字段是 API 契约；新增 code 必须
   同步 `docs/errors.md` / skill，并加 SQLSTATE 一致性测试。
4. **staging 语义缺口**（中）：`move/delete/restore` 未实现；若 kernel 版 staging 与 Rust 版
   混用同一 `staged_ops` 表，必须保证两边对 payload 的解释一致。
5. **计划缓存/数据倾斜**（中）：generic plan 在当前小数据量下无退化；大 workspace / 倾斜分布下
   需用真实数据复测，并准备 `plan_cache_mode` 兜底。
6. **pg_tle 安装身份**（中）：TLE 对象归 installer 所有；runtime 角色需要显式授权。托管平台
   若不允许安装后 GRANT，需要平台侧模板支持。
7. **包体与可读性**（低-中）：完整 op 面可能达到 150–250 KB 生成 SQL；需要生成器分层、函数级
   golden 测试与静态分析（禁 `EXECUTE`/`format`/未 quote 标识符）。
8. **grep 有界性**（低）：`LIMIT limit+1` 已避免全量 count，但递归 CTE 仍会枚举子树；
   超大 workspace 需要索引/计划验证。INV-2（超限显式报错、不截断）已成立。
9. **对象存储不在内核内**（已知边界）：内核只处理 DB 元数据；external 内容、presign、GC
   仍由 Rust/storage 侧负责，不能把「零 FFI」误解为「对象存储也进了 DB 事务」。
10. **混部幂等指纹不一致**（高）：原型 `md5(concat_ws)` 与 adapter 的 canonical JSON 指纹不同；
    同一请求在 Rust 与 kernel 之间重试会各自执行一次。必须单一事实源。
11. **并发正确性未证明**（高）：本次只做串行测试；create/write 的 idem 锁作用域与 tree 锁
    必须按 §并发与锁语义 修正后，补两连接并发契约测试。
12. **grep 环/输出配额**（中）：无 `CYCLE` 的递归 CTE 在损坏树上不可 fail-closed；单行超大
    正文也可能突破 `max_output_bytes`。需要 SQL 侧环检测与输出预算。

## 复现

原型位于 `/tmp/holtfs-spikes/pg-kernel-emitter`（临时目录，不随仓库提交）。

```bash
# 1. PG 17
docker run -d --name holtfs-spike-pg -e POSTGRES_PASSWORD=spike \
  -e POSTGRES_DB=holtfs_spike -p 55432:5432 postgres:17

# 2. 生成三个 arm 的 kernel/grants/setup + 纯 SQL 扩展包
cd /tmp/holtfs-spikes/pg-kernel-emitter
cargo run --bin pg-kernel-emitter

# 3. 建角色/库、应用 setup.sql + control_claim.sql，然后跑全部门禁
./run_all.sh

# 4. 单独跑仓库真实 bound 门禁（最小权限角色）
./target/debug/check_gates

# 5. pg_tle live（Supabase PG 17.12 + pg_tle 1.4.0）
docker run -d --name holtfs-spike-pgtle -e POSTGRES_PASSWORD=spike \
  -e POSTGRES_DB=pgtle_test -p 55433:5432 supabase/postgres:17.12.0.006_arm64
# 以 pgtle_admin 成员调用 pgtle.install_extension(...)，再 CREATE EXTENSION holtfs_kernel

# 6. 传统纯 SQL 扩展（Pigsty pgext 形态）
#   将 out/managed/holtfs.control 与 holtfs--0.1.0-spike.sql 放入
#   /usr/share/postgresql/17/extension/，以非 superuser 数据库 owner 执行
#   CREATE EXTENSION holtfs;
```

关键产物：

- `out/<arm>/kernel.sql` — 静态内核；
- `out/<arm>/grants.sql` — 最小权限授权（bound manifest 来自 `BoundFixture::grant_sql`）；
- `out/managed/pgtle_extension.sql` — `pgtle.install_extension` 载荷；
- `out/managed/holtfs.control` + `holtfs--0.1.0-spike.sql` — 传统 SQL 扩展包；
- `out/gate6.json` — 延迟/体积原始数据。

## 红线对照

| 红线 | 结论 |
|---|---|
| 4 · runtime 永不 DDL | 内核只含 `CREATE FUNCTION` 与查询/DML，无 DDL；安装属于 migrate 路径。runtime 只 `SELECT`/调用函数。 |
| 7 · 字段级表所有权 / 列级 GRANT | 正反向门禁均通过；内核只引用映射列；`asset_name`/`tenant_slug` 零授权；`check_bound_open_gates` 全绿。 |
| 8 · `Arc<dyn DbAdapter>` object safety | 本 spike 未改 Rust trait；没有引入泛型方法。 |
| 9 · 库/能力沙箱 | 无 FUSE/NFS/CSI、无用户代码执行；内核只暴露受限 op 集。 |
