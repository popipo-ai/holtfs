# Spike: 宿主能否在自己的事务里调用 HoltFS，同时保住 `Arc<dyn DbAdapter>`？

Status: Done · Owner: holtfs 团队 · Date: 2026-08-15 · Outcome: **GO-with-amendments**

## Question

设计文档 §1 把「同事务域」（文件树变更与业务表变更在同一个 DB 事务里提交）定为唯一护城河，但 §7 的 `DbAdapter` 方法签名不接受宿主传入的事务或连接，宿主无法在自己的 `BEGIN` 里调用 HoltFS。

**若无解，护城河在 API 层面无法兑现，§1 的差异化论证全部作废。** 约束有三条且必须同时满足：

1. `DbAdapter` 保持 object-safe（§4/§7 假设 `Arc<dyn DbAdapter>`，AGENTS.md 亦以此为 `async-trait` 的存在理由）；
2. 双方言（postgres / sqlite）共用同一个 trait；
3. 宿主 `ROLLBACK` 时 HoltFS 的写入必须一起消失。

## Method

独立 crate `/tmp/holtfs-spikes/external-transaction-handle/`，rustc 1.95.0 / edition 2024 / sqlx 0.8.6（features: `runtime-tokio-rustls, postgres, sqlite, uuid`）/ async-trait 0.1。SQLite 内存库、连接池 `max_connections(1)`（内存库按连接隔离，池大小 1 才能让事务与校验查询看到同一个库）。

建两张表模拟真实场景：`app_orders`（宿主业务表）与 `holtfs_nodes`（HoltFS 表）。每个候选方案跑「宿主 BEGIN → 写业务行 → 经 HoltFS 写文件行 → ROLLBACK/COMMIT → 计数校验」。四个候选：

- **A** trait 方法带泛型 `E: Executor`（feature `prove_generic_breaks_dyn` 门控，预期编译失败）
- **B** 独立参数 `&mut (dyn Any + Send)`，adapter 内 downcast
- **C** 控制反转：HoltFS 持有事务，`executor()` 把连接借给宿主
- **D** 把句柄放进 §7 既有的 `OpCtx`（落地形态）

## Findings

1. ❌ **候选 A 编译失败，泛型 executor 与 `Arc<dyn>` 互斥**。`cargo check --features prove_generic_breaks_dyn`：

   ```text
   error[E0038]: the trait `candidate_a_generic::DbAdapter` is not dyn compatible
      --> src/main.rs:50:43
   50 |     pub fn require_object_safety() -> Arc<dyn DbAdapter> {
      |                                           ^^^^^^^^^^^^^ not dyn compatible
   note: ...because method `write_node` has generic type parameters
   ```

   → 「让 adapter 方法泛型化以接受任意 sqlx `Executor`」这条最直觉的路被类型系统封死。sqlx 的 `Executor` 自身也不是 dyn-compatible（泛型方法 + 关联 `Database` 类型），无法 `&mut dyn Executor`。

2. ✅ **候选 B 三条约束全部满足**。实测输出：

   ```text
   [B] adapter behind Arc<dyn DbAdapter>: dialect=sqlite
   [B] after host ROLLBACK: app_orders=0, holtfs_nodes=0
   [B] PASS: 宿主事务回滚同时抹掉业务行与 HoltFS 行 —— 同事务域成立
   [B] after host COMMIT:   app_orders=1, holtfs_nodes=1
   [B] PASS: 宿主事务提交同时落盘业务行与 HoltFS 行
   [B] PASS: 单个 object-safe trait 容纳双方言 ["sqlite", "postgres"]
   ```

   `PgAdapter` 与 `SqliteAdapter` 并存于 `Vec<Arc<dyn DbAdapter>>`，各自 downcast 到 `PgConnection` / `SqliteConnection`。

3. ⚠️ **候选 B 的代价：方言不匹配退化为运行时错误**。

   ```text
   [B] runtime dialect check: dialect mismatch: expected SqliteConnection
   ```

   类型擦除买到了 object safety，卖掉了编译期方言检查。

4. ⚠️ **只能传解引用后的连接，不能传 `Transaction` 本身**。`Any` 要求 `'static`，而 `Transaction<'c, DB>` 带生命周期参数，因此调用点必须写 `&mut *tx`（deref 到 `PgConnection`/`SqliteConnection`），`&mut tx` 编译不过。这一条是 ergonomics 陷阱，但失败发生在编译期，可接受。

5. ✅ **候选 C 同样贯穿回滚，且无需 downcast**，代价是入口为方言具体类型：

   ```text
   [C] after HoltFS-owned ROLLBACK: app_orders=1, holtfs_nodes=1
   [C] PASS: 控制反转同样贯穿回滚，且无 downcast、编译期类型安全
   [C] COST: 入口是 SqliteFs/SqliteFsTx 具体类型，无法经 Arc<dyn> 统一
   ```

6. ✅ **候选 D（落地形态）借用检查通过**，同一个 `Arc<dyn DbAdapterCtx>` 同时支持自治事务与加入宿主事务：

   ```text
   [D] standalone write -> holtfs_nodes=2
   [D] after host ROLLBACK: app_orders=1, holtfs_nodes=2
   [D] PASS: OpCtx 承载事务句柄，借用检查通过，两种模式共用一个 Arc<dyn> adapter
   ```

   `tx: None` 走 adapter 自己的 pool（自治事务，立即落盘）；`tx: Some(&mut *tx)` 加入宿主事务（回滚贯穿）。语义正是 §8 L1 需要的两种模式。

## Decision

**GO-with-amendments。采用候选 D 作为主形态，候选 C 作为 SDK 与便利入口。** 以下是 spec 必须落地的实现规则：

1. **`OpCtx` 获得生命周期参数并承载事务句柄**：`OpCtx<'t> { actor, session, turn, idempotency_key, tx: Option<&'t mut (dyn Any + Send)> }`。`None` = HoltFS 自治事务（单 op 单事务，§7 现有语义不变）；`Some` = 加入宿主事务。§7 全部写方法签名随之从 `ctx: OpCtx` 变为 `ctx: OpCtx<'_>`。
2. **`DbAdapter` 保持 object-safe，`Arc<dyn DbAdapter>` 架构不变**。**禁止**在 trait 方法上引入泛型参数（含泛型 executor）——违反即 E0038，CI 应有一个 `Arc<dyn DbAdapter>` 的编译期断言测试钉死这条不变量。
3. **调用契约写进 trait 文档注释**：宿主必须传 `&mut *tx`（解引用后的方言连接），不是 `&mut tx`。
4. **方言不匹配必须映射为结构化错误**：`FsError { code: "dialect_mismatch", hint: "expected PgConnection, adapter dialect is postgres", retryable: false }`。adapter 在 `open()` 时即记录自身方言，错误消息带上双方方言名。
5. **L1 提供门面，不让宿主直面 `dyn Any`**：`WorkspaceFs::with_tx(&mut *tx) -> ScopedFs<'_>`，`ScopedFs` 的方法签名与 `WorkspaceFs` 一致但所有 op 落在宿主事务里。`dyn Any` 是 adapter 层的实现细节，不上浮到 L1/L2 用户面。
6. **staging 两阶段提交与外部事务的关系需明确**：宿主事务已提供原子性时，`stage()/commit_staged()` 是冗余的；文档必须说明二者的适用边界（staging 面向跨请求、跨 turn 的长事务；外部事务句柄面向单请求内的原子提交），不要让用户以为必须二选一或必须叠加。

## Risks identified

1. ✅ **已决策（2026-08-15）：第三层能力对 Node/Python SDK 不成立，且不为其开通道。** 事务能力分三层——① 单 op 原子性、② 多个 HoltFS op 的原子性（Rust 内部持有事务，SDK 只见门面），三语言等价；③ 与宿主自有业务表的原子性，仅 in-process Rust 可得。第三层跨不过 FFI 是结构性的：PG 事务边界即连接边界，Node 宿主的业务表由 node-postgres/Prisma 在另一条 TCP 连接上访问，napi 内部的 sqlx 连接无法与之合并（XA/`PREPARE TRANSACTION` 不予考虑，托管 PG 多数默认关闭 `max_prepared_transactions`）。
2. ✅ **已决策（2026-08-15）：不开 `tx.query(sql, params)` 逃生舱。** §2 新增硬约束 6「表所有权边界」：fs 相关表全部托管给 HoltFS，宿主业务表自行处理，二者无交集；HoltFS 永不读写 `holtfs` schema 之外的表，也永不提供访问业务表的 API。SDK 用户需要第三层语义时走 staging 可补偿两步提交（saga），文档如实措辞、不宣称原子性。该约束的红利是 DB 权限最小化（§10）：HoltFS 可以只被授予 `holtfs` schema 权限，把 prompt injection 的可触及边界钉死在 workspace 文件树内。
3. ⚠️ **`OpCtx.tx` 与硬约束 6 的关系需在文档中讲清**，否则易被误读为矛盾：事务共享是**连接级**的，表所有权是**表级**的，HoltFS 在宿主连接上写的仍然只是自己的表。审计闭环的 `JOIN` 方向同理——由宿主发起，HoltFS 侧永不 join 业务表。
4. ⚠️ **跨 adapter 的事务无法覆盖对象存储**。external 内容写 S3 是网络副作用，不受 DB 事务保护；宿主事务回滚后 staging 对象成为孤儿。现有设计的孤儿 sweeper（§7 写一致性）覆盖此场景，但文档必须明说「事务保护文件树与元数据，不保护对象字节」，否则是危险的误解。
5. ⚠️ **连接池饥饿**：宿主长事务持有连接期间 HoltFS 复用同一连接，不额外占池；但若用户误用自治模式（`tx: None`）于长事务内部，会额外借出一条连接并可能死锁于自身。`doctor` 或 debug 断言应提示这类误用。

## 复现

```bash
cd /tmp/holtfs-spikes/external-transaction-handle
cargo run                                        # 候选 B/C/D 全部 PASS
cargo check --features prove_generic_breaks_dyn  # 候选 A 预期 E0038
```

P1 落地时应把候选 D 的验证场景（回滚贯穿 + 自治模式）搬进 adapter 契约测试套件，作为全后端矩阵的必测用例。
