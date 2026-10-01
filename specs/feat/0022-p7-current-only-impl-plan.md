# 0022-p7-current-only-impl-plan —— bound 能力档位 `current_only` 实施计划

Status: Implemented · Owner: holtfs 团队 · Created: 2026-09-29 · Reviewed: 2026-09-29（R1–R10 方案修订）· Implemented: 2026-10-01（八阶段全部落地，退出判据全绿）
Depends on: [0019-bound-capability-profiles-design](./0019-bound-capability-profiles-design.md)（设计 SSOT）、[ADR-0012](../../docs/adr/0012-capability-profiles-not-migration-tools.md)、[0014-db-layout-design](./0014-db-layout-design.md)、[0018-p6-db-layout-impl-plan](./0018-p6-db-layout-impl-plan.md)（门禁/plan/fixture 机制）、[9000 deferred backlog](./9000-deferred-findings-review.md)（D-004/D-006/D-007 处置）

## 1. 范围与顺序

落地 0019 与 [schema/0005](../schema/0005-current-only-layout-contract.md)：bound 布局的 `revision_chain: full | current_only` 档位、真实的当前内容/写入回执模型、`capabilities()` 发现 API（core → facade → FFI → 三 SDK + parity）、契约矩阵第四 fixture、doctor current_only 分支；同窗口打包 D-004（napi ABI）。按序执行，每 Phase 有独立退出判据。

**本轮不做**：0015 OSS（0023 另立）、0016 integration APIs、0021 的 `adopt scan/verify` 命令实现（独立实施线，verify 的 current_only 分支依赖本轮）、managed/full 的行为降级。full 的持久数据、结果与 fingerprint 保持兼容；共享 port 的 Rust 类型调整及 SDK 可选 DTO 属显式 0.2.0 API 变更，不能据此跳过 full 回归。

**计划级决策记录**：

- **D-impl-1 · 分流两层**：L1 入口（`fs.rs`/`lifecycle.rs`）按 capabilities 把「无历史」方法挡成结构化 `unsupported`（改动小）；读写路径的「改查 nodes 内容列」在 plan/adapter 层分形（中-大，不可避免——`rev_read_current`/`grep` 都 JOIN revisions）。adapter 层对 current_only 不可达方法仍兜底 `unsupported`（defense in depth，不依赖 L1 自觉）。
- **D-impl-2 · `FileGraphBinding` 两态用 raw shadow + TryFrom**：`revision_chain` 是 `DbLayout` 的兄弟字段，serde 无法按兄弟字段切枚举——先反序列化为保留 `deny_unknown_fields` 的 raw 影子结构，再 `TryFrom` 出类型层两态（`Full{nodes,revisions,revision_metadata}` | `CurrentOnly{nodes+内容列}`）。非法形状在解析期拒绝且带字段路径，类型层不可表示（AGENTS.md 类型编码不变量）。
- **D-impl-3 · descriptor 按档位与 kind 定义形状**：`table_for(name, profile)` 选择静态列集。current_only 的 9 树列 + 8 内容列只复用原有类型族；8 内容列物理 nullable，directory 全 NULL，file 显式非空事实 + text/key XOR，`current_revision_id` 恒 NULL CHECK。字段/约束 SSOT 是 schema/0005 §2；plan、bound、fixture、doctor 显式传档，revision 相关 FK 不登记，parent FK 保留。
- **D-impl-4 · D-007 在查列处 fail-fast**：`TableSql::col()` 返回 `Result<String, FsError>`，managed/bound 均先验证逻辑名属于当前 descriptor，bound 再要求实际映射存在；未知列或缺映射返回 `internal`。`pcol`、projection/partial_projection、insert_cols、usage 注册和 plan 构造传播错误，移除所有 canonical fallback。构造时覆盖检查保留作纵深校验，不能替代每次查列；不使用 panic/unwrap 断言。
- **D-impl-5 · 用真实两态返回值替代合成 Revision**：core 定义 `CurrentContent::{Versioned(Revision), Unversioned(ContentSnapshot)}` 与 `ContentWriteResult::{Versioned(Revision), Unversioned(Node)}`。`read_current` 返回前者；`write_revision` 重命名 `write_content` 并返回后者，旧名称直接移除。`ContentSnapshot` 持实际当前内容/provenance，不携带 revision 身份；Unversioned 写入结果是首次写入后的 Node 快照。current_only 的公开 revision 字段及 op_log 两列为空，永不生成 nil UUID。full undo 经检查取得 Versioned 分支的真实 Revision，既有公开返回行为不变。签名保持具体类型、无泛型，`Arc<dyn DbAdapter>` 编译断言继续生效。
- **D-impl-6 · capabilities 在 core 定义、open 期构造**：`Capabilities { revision_chain, presign }`（`#[non_exhaustive]` + serde）由 facade `open_inner` 的 `ValidatedLayout` + `StorageCaps` 合成，经 `WorkspaceFs::new` 新参数传入（core 公开签名变化，0.2.0 breaking 窗口吸收）。不为能力发现另加 adapter 查询；D-impl-5 的返回类型及 Phase 3 的回执 port 则随本轮明确调整。
- **D-impl-7 · D-004 选型 i64/number，不引 BigInt**：napi 侧 `operation_id: u32 → i64`、`remove()` 返回十进制字符串 → `i64`（napi 的 `u64` 映射 BigInt，只会把字符串复杂度换成 BigInt 复杂度；i64 覆盖 2^53 且 TS 侧保持 `number`）。TS `#allocateOperationId` 空间从 `1..=0xffff_ffff` 放宽到 `Number.MAX_SAFE_INTEGER` 内回绕。Python/Go 已是 u64，语义对齐。
- **D-impl-8 · parity fixture additive 加字段、不 bump 版本**：加 `capabilities_revision_chain: "full"` 类字段；`ContractFixture` 的 `deny_unknown_fields` 要求四端解码与 fixture 变更同 PR 落地（Rust/Go/Node/Python 四处 `version == 1` 硬断言不动）。
- **D-impl-9 · D-006 处置 = profile-scoped manifest + 论证闭合**：manifest 按档位从 compiled plan 机械聚合；current_only 不编译或访问 revisions/revision_metadata 的语句，nodes 内未映射列零权限门继续生效。映射列 exactness 仍不强制（D-006 原论证成立），doctor provenance 照旧输出；这不声称门禁会遍历全库所有未绑定表。完成相应实现与测试后再关闭 D-006/D-007。
- **D-impl-10 · 回执与数据同事务**：按 schema/0005 §3 在 current_only 文件 create/write 的 op_log.detail 写 `current_only_result: {version:1,node:<首次快照>}`。相同指纹重放快照，不读当前行、不重新执行；full 的旧日志重放路径不变。staging 的 revision_id 为 None；upload 的 revision_id 改 optional，持久结果同时保存 current_only Node 回执，finalize 首次与重试都返回它。无 managed DDL，但存在 JSON 载荷及公开 DTO 契约变更。
- **D-impl-11 · full v1 hash 不变，current_only 显式 v2**：默认 layout version 固定为 1，与支持版本集合分开；full 的 canonical JSON 不加入 profile 键，current_only 必须声明 version 2 且 hash 包含 profile。合法组合、claim 与停写切档流程按 schema/0005 §1/§5；禁止自动重新 claim 或多 hash 容错绕过。

### 1.1 评审发现与解决方案（2026-09-29）

编号对应本轮评审；下表的“方案已补充”不代表代码已修复。R5/R7/R8 在 0021 实施线交付，其余为本计划退出条件。

| 发现 | 解决方案 / 责任阶段 | 必需验收 |
|---|---|---|
| R1 · GC 漏掉可恢复的 tombstone | 0019 §5、schema/0005 §4；Phase 3/5 扫描全部持久 file 节点 | remove → 实际 GC → restore → 字节/hash 一致，含递归 |
| R2 · 目录/新建文件违反内容约束 | kind 条件约束、完整单次 INSERT；Phase 1/3/5/6 | mkdir、inline/external 创建成功；缺事实/双内容/目录带内容拒绝 |
| R3 · nil revision 与结果/重放冲突 | 两态 port + 首次回执 + optional DTO；Phase 1/3/4/7 | 覆写/移动/删除后重试仍得首次回执；重启后 commit/finalize 重放；无 nil |
| R4 · 新 hash 破坏旧 full claim | full v1 字节不变、current_only v2；Phase 1/5 | 升级前固定 golden/claim 经新 runtime open，显式/缺省 full 相等 |
| R5 · catalog 定义可能外发秘密 | 0021 结构化输出，不导出任意定义/字面量 | 零行表的 DEFAULT/CHECK/index/trigger 参数金丝雀零泄漏 |
| R6 · edit/append 自动补 CAS 被拒 | Phase 4 按档分流；current_only 不补 base，显式 base 提前拒绝 | Workspace/Scoped/staging 编辑、Rust shell/Node append 成功；full CAS 仍有效 |
| R7 · GRANT 早于 managed provision | 0021 拆 provision 与 bound claim | 从无 holtfs schema 的 baseline 完整跑到 runtime doctor/open |
| R8 · 单表被误判为零 DDL 可绑 | 0021 先查完整 profile 合约，缺项只走受审 additive 或拒绝 | 缺列/约束的单表不得输出零 DDL 结论 |
| R9 · 矩阵把保留能力断言为 unsupported | 0019 §7、Phase 5 统一按能力分流 | staging/adopt/upload/GC 真正执行，不能整套跳过 |
| R10 · 构造覆盖不等于查列 fail-fast | D-impl-4、Phase 2 消除全部 fallback | 映射完整但请求未知逻辑列，managed/bound 均在发 SQL 前 internal |

## 2. Phase 1 — layout/config 两态化 + descriptor 分形（`holtfs-core`）

- `crates/core/src/layout.rs`：`DbLayout` 增 `revision_chain: RevisionChain`（`full` 默认，serde snake_case）；`FileGraphBinding` 按 D-impl-2 两态化，`CurrentOnlyNodeColumns` = 9 树列 + 8 内容列。mode/profile/version 按 schema/0005 §1 校验，不合法即 `layout_invalid` 且 `constraint` 带路径。拆分 default version 与 supported versions，serde/builder/Default 均保持默认 1；full canonical JSON 与历史相同，current_only/version 2 才增加 profile 键（D-impl-11）。
- `crates/core/src/contract.rs`：current_only `nodes` 列集与 `table_for(name, profile)`（D-impl-3）；FK 登记按档收窄；`grant_manifest` 档位感知。
- `crates/core/src/capabilities.rs`（新）：`Capabilities`/`RevisionChain` 类型（D-impl-6）。
- `types` / `ports.rs`：落地 D-impl-5 两态返回值及 `ContentSnapshot`（node_id、实际 content/hash/size/MIME/actor/provenance，无 id/base/status；本轮不把节点 modified_at 伪装成内容版本时间）；迁移所有调用方与测试 double，full 分支明确提取真实 Revision，不以 panic 解包。`UploadCommit.revision_id` 改 optional；`commit_upload` 返回 `StoredUploadResult`，`UploadRequest.result` 改为 `Option<StoredUploadResult>`，get_upload/codec/core 三层传递完整 envelope（schema/0005 §3.3）。raw shadow + TryFrom 校验 profile/receipt/version，FFI 再投影公开 UploadCommit，不能在 adapter 解码时提前丢掉 Node 快照；旧 full JSON 形状不变。
- 一致性测试扩展：entries↔descriptor 两态核对；保存修改前 full canonical JSON/hash 的固定 golden（不能调用新代码生成 expected）；缺省/显式 full 相等；current_only/version 2 hash 互异；serde 正反例覆盖全部 profile/version 组合、错误表集和未知键。

退出判据：`cargo test -p holtfs-core -p holtfs-schema` 绿；非法两态组合在反序列化/校验期全部结构化拒绝。

## 3. Phase 2 — D-007 fail-fast + manifest 档位接口（`holtfs-db` / `holtfs-schema`）

- D-007（D-impl-4）：构造检查与每次逻辑列解析均返回 Result；全量/部分 projection 与 usage 注册统一复用已校验列解析。负例包括缺映射、完整映射下请求 `unknown_column`、current_only nodes 误用 `storage`/`status`；managed/bound 都必须在执行 SQL 前返回 `internal`，扫描确认无 fallback。
- `grant_manifest` 接口接收 profile，保留 full 的 compiled-plan usage 机械核对；本阶段只验证 current_only descriptor 形状，不提前要求尚未编译的 current_only SQL 完成 manifest 核对。
- 9000 更新：D-007 在通用查列错误传播与负例通过后关闭；D-006 保持待实施，Phase 3 核对真实语句 usage、Phase 5 最小授权矩阵通过后再关闭。文档修订阶段两者均不提前标记已解决。

退出判据：`cargo build && cargo test` 绿；`make test-contract` 既有九组合通过。允许为两态返回值做机械类型适配，不得降低原 full 行为断言或删除场景。

## 4. Phase 3 — plan/adapter 读写分形（`holtfs-db`，本轮最大单点）

- `plan.rs` 档位感知：current_only 为文件编译树+内容的完整 INSERT、为目录编译 NULL 内容 INSERT、为覆写编译完整内容 UPDATE（含互斥列清空、hash/size/MIME/actor/provenance 与 modified_at）；read_current/grep 读取 nodes 内容投影。`rev_insert`/`meta_insert`/`nodes_set_current` 三连在 current_only 不编译，禁止先 INSERT 空文件再 UPDATE。
- GC seg1 的 EXISTS 改查**全部持久 file 节点**的 `content_key`，含 deleted_at 非空的 tombstone，不得复用 list 的 live 过滤器；其余 staged/upload/lease 保护保留，borrowed 不进删除候选。
- adapter 的 `write_content`/`create_node` 按 D-impl-5/10 产生真实结果并原子存回执。current_only `read_revision`、带 base 的写入、undo 操作直接调用 adapter 也返回 `unsupported`；full Revision 路径不退化。
- D-006（D-impl-9）：真实 current_only SQL 编译后，compiled-plan usage 与 descriptor manifest 机械核对扩为两态，必须包括内容 INSERT/UPDATE、回执读写及 tombstone 引用扫描的权限；Phase 5 再以恰好授权的角色运行行为矩阵证明可执行。
- 为 current_only 的路径无关重放增加具体、object-safe 的 port `lookup_write_result(workspace, key, fingerprint, read_ctx) -> Result<Option<Node>, FsError>`：在同 workspace 检查键和指纹并读取已提交回执，缺键表示继续正常写；缺/坏回执为 internal。L1 在解析目标路径或写对象前调用；adapter 实际写事务仍执行原子幂等检查，不能把预查当成并发仲裁。该方法只由 current_only 文件写/adopt 调用，full 分支直接拒绝此 profile 专用方法并保持既有重放路径。
- `crates/db/src/staging.rs` 共享 apply_write 改为 `(node_id, Option<revision_id>)`，新建/覆写都不依赖必有 revision。commit marker/session result 的 write 项为 null revision；upload result envelope 存首次 Node，current_only 的 `publish_verified_upload` / `upload_result_node` / `recover_upload_race` 统一返回快照，禁止从当前节点重新组装结果。
- SQLite 恒 managed/full（0014 D2 不变）：适配共享 port 返回类型及必要 trait 方法，但 SQL、持久数据和行为保持原样；契约矩阵钉回归。

退出判据：`cargo clippy -- -D warnings` + `cargo +nightly fmt` 绿；`make test-contract` 九组合 full 回归通过。current_only plan 与回执编解码的定向测试先行，完整真实后端验收由 Phase 5 收口；不将本阶段通过等同于 current_only 已完成。

## 5. Phase 4 — L1 降级 + capabilities 接线（`holtfs-core` / `holtfs-facade`）

- facade `open_inner`：`ValidatedLayout` → `Capabilities` 合成 → `WorkspaceFs::new` 传入（D-impl-6）。
- L1 入口门禁：current_only 下 write/edit/adopt/staged write/edit/request_upload 的显式 base 在副作用前返回 `unsupported`（upload 不插 pending row、不签 URL）；undo/undo_to/savepoint 同样拒绝。hint 指向档位与 capabilities；adapter 在 commit/finalize 重新校验持久 payload 的 base，不能因复用协调表漏检。
- `prepare_edit`、Rust shell append、Node just-bash adapter append 按能力分流：full 原有 revision pin/CAS 不变；current_only 不要求 stat 有 revision、不自动注入 base。其语义为读当前快照后整体覆写，允许并发 last-writer-wins，**不承诺原子读改写或防丢更新**；staged edit 在追加时计算内容，commit 原子应用覆写。不能用 content_hash/modified_at 伪造 CAS。
- `ScopedFs` 共用分流与宿主事务连接，遵守宿主隔离级别，不增加文件锁。shell 仍经 registry 分发；capabilities 由既有文件系统抽象传递，不绕层读取 adapter。
- `ops::stat` 与 `apply_write_target` 分别处理 CurrentContent/ContentWriteResult，current_only 的 Node/NodeStat revision 字段都为 None；write/adopt 在任何目标路径解析前完成有键请求的回执预查（D-impl-10）。

退出判据：core 单测覆盖降级矩阵每行（含 hint），并明确测试普通/Scoped/staged edit 和 append 不注入 base；显式 base 拒绝后 DB、op_log、上传授权无新增副作用。facade 集成测试断言 capabilities 值及真实 optional revision。

## 6. Phase 5 — 门禁收窄 + fixture + 契约矩阵（12 组合）

- `crates/schema/src/bound.rs`：硬编码三表枚举改按档位构表集；current_only 约束按 schema/0005 §2 验目录全空、file 必填/XOR/值域、空 current 指针，parent FK/sibling/name/kind 不降级。fingerprint 的序列化按版本选择，但 match/mismatch 裁决与 RLS/trigger/relkind/越权的拒绝规则无档位豁免。
- `crates/schema/src/fixture.rs`：新增并列的 `emit_current_only_fixture`（单表 renamed + 内容列 + 收窄 GRANT；不改 `emit_file_graph_fixture` 签名，保既有 4 调用点）。
- 契约矩阵：`DbKind::PostgresBoundCurrentOnly` 第四臂（`support.rs:42-48` + `open_db` :468-544 模板）；`run_case`（main.rs:40-74）按档位分流——full 系套件（`db_revision_contract` CAS、`undo_contract` 六子测、`shell_write_history_contract` 的 undo）在 current_only 断言结构化 `unsupported`，`l1_version_contract` 条件化而非整链跳过；树/审计/软删除/staging/adopt/upload/GC 套件照常跑通；`host_tx.rs`、`db_p1.rs` 等全部 `match DbKind` 穷尽臂表态。
- `layout_gates.rs` 增补 current_only 门禁负例（current_only 带 revisions 绑定 → 拒；缺内容列 → 拒；越权 → 拒）。
- R1/R2/R3/R4/R6 定向证据纳入同一矩阵：目录及 inline/external 创建；互斥内容切换；缺 CHECK、目录带内容、file 必填 NULL；remove→GC→restore；write 后再覆写/移动/删除再重试得到首次回执、不同指纹冲突且 op_log 数量不增；session 重连/重启后的 commit 和 upload finalize 重放；外层事务回滚无残留回执；坏/未知版本载荷 internal；旧 full 固定 claim 直接 open。presign upload 在支持该能力的 storage 执行，不支持者仍按既有 StorageCaps 断言，不能因 profile 跳过生命周期套件。

退出判据：`make test-contract` **12 组合**全绿（红线 5）；最小授权证明同 0018（多授一个未映射列权限 doctor 检出、少授一个 manifest 必需权限套件红）。映射列多余权限按 D-006 的已知边界处理，不伪称 exactness。

上述真实最小授权证据与 Phase 3 的 manifest 核对齐备后，才关闭 9000 的 D-006。

## 7. Phase 6 — doctor current_only 分支（`holtfs-cli`）

- `check_database` 的 bound 编排按档位收窄为单表；约束与数据扫描按 schema/0005 替换 revision 链检查，保留 sibling collision，并检查目录/文件内容形状和空 current 指针；`privilege_provenance` 单表，trgm 探查挂 nodes 内容列。write probes 保留回滚策略，扩充 directory、首次 inline/external 写及覆写互斥列场景，不以 catalog PASS 代替实际可写证据。
- `doctor_contract.rs` 增补：current_only fixture 全 PASS 基线 + 每门一负例。

退出判据：`make test-contract`（含 doctor_contract）全绿；doctor 输出无秘密与业务列值（照旧）。

## 8. Phase 7 — FFI + 三 SDK capabilities + D-004（同一 breaking 窗口）

- `crates/sdk-ffi`：`capabilities` 方法按 `savepoint` 同型范式（`run_operation` → `FfiJsonOutcome` JSON 透传，类型本体在 core，FFI 不重建）。
- Go（`types.go` + 新方法，Savepoint/UndoReport 范式）、Node（`types.ts`/`client.ts`/`native.ts`/`index.ts` 四处）、Python（`types.py` TypedDict + `client.py` + `_native.pyi` + native json_future）各自落 `capabilities()`。
- 四端 layout 配置类型、转换、验证与序列化同步两态：current_only 单表 + 显式 contract_version 2，full 缺省继续 version 1；不能只增加 capabilities 查询而保留三表必填配置。UploadCommit 的 nullable revision 与所有公开 Node/NodeStat、StagedOpResult 的 null 语义贯穿四端，内部 upload result envelope 在 FFI 之前解包，不泄露到 SDK 公开 DTO。
- parity：`sdk-contract/fixture-v1.json` additive 加 `capabilities_revision_chain`（D-impl-8），四端同 PR 加解码与断言（挂在既有 facade parity 测试 write/read 之后）。
- 新增 current_only 的共享 parity 场景并接入既有 SDK 契约测试入口，使用真实 PG 单表 fixture（upload 用具 presign 能力的 storage）：配置/open、capabilities、无 base 编辑/追加、null revision、首次回执重放、staging/finalize；固定旧 full JSON/配置解码回归。不能用只断言 full 的新增字段代替 current_only 跨语言验收。
- D-004（D-impl-7）：napi `operation_id` u32→i64、`remove()` 返回 `i64`；TS `#allocateOperationId` 放宽；`native.ts`/注释同步。
- 版本：`Makefile SDK_VERSION` 0.1.0 → 0.2.0，`sdk-version-check` 覆盖的四处（workspace Cargo.toml / package.json / pyproject.toml / CHANGELOG）同批。

退出判据：`make test-sdk` 全绿（含 Go race），以及相应真实 PG SDK 契约目标/current_only parity 全绿；`sdk-version-check` 绿；CHANGELOG 记录 breaking（core port 类型/重命名与构造签名、layout 两态、nullable DTO、D-004 ABI）。

## 9. Phase 8 — 文档与 skill 同步收口

- `docs/errors.md`：`unsupported` 在 current_only 场景的语义段落（错误码本身复用，不新增 variant——若实施中确需新码，走 `ALL_CODES` + 双登记机械测试）。
- `skills/holtfs/`：`errors.md`（current_only 的 unsupported 自愈指引）、`recipes.md`（current_only 语义：无历史/undo 不可用/staging 仍可用）、`commands.md`（`undo`/`log` 在 current_only 的行为差异）。
- 同步 `skills/holtfs/SKILL.md` 的配置/能力发现决策表、edit/append 的 last-writer-wins 取舍；更新 anchor 的 port/API 示意及 schema/0001、0002、0004 的 profile 范围和版本化引用。schema/0005 是 bound 形状及结果 JSON 的 SSOT，不改写旧 full DDL 或 Accepted ADR 历史。更新升级指南：full 无需 re-claim；切档须排空旧进程、宿主准备数据后显式 claim，回滚不能自动迁移。
- 所有退出判据完成后，0019、schema/0005 与本 spec 状态 → Implemented；specs/README、docs/index 同步。仅完成本次方案补充时继续保持 Draft。
- 9000 终态更新（D-004/D-006/D-007 关闭）。

退出判据：文本检查（`git diff --check`/链接）绿；registry/errors 一致性测试绿。

## 10. 全程验证与红线自查

- Rust 实施时沿用仓库验证纪律：`cargo build`、`cargo test`、`cargo clippy -- -D warnings`、`cargo +nightly fmt`；adapter 改动跑 `make test-contract`，新增 fixture 自 Phase 5 起覆盖 12 组合。既有 full 的行为断言不可放宽；只允许共享类型变化的机械适配。本次仅设计文档修订按 AGENTS.md 做文本/链接/契约一致性检查，不运行 Rust 验证。
- 红线：#2 分层（领域类型在 core；schema/db/cli 消费）；#3 全异步；#4 managed DDL 不变、SCHEMA_VERSION 仍4，但 layout v2/JSON 语义由 schema/0005 成文；#5 契约矩阵全组合；#7 字段级所有权与 fail-closed 裁决不变；#8 port 保持具体返回类型与无泛型，继续编译 `Arc<dyn DbAdapter>` 断言。
- skill 同步义务随 Phase 8 同 PR（AGENTS.md）。

## 11. Follow-up（下轮）

- 0021 实施线（adopt scan/verify + adoption skill；verify 的 current_only 分支本轮后解锁）；
- 0023（0015 OSS impl-plan）；
- 0012 Phase C G1 金丝雀注入（独立排期）。
