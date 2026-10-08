# 0023-p8-native-oss-impl-plan —— 原生 OSS adapter 与 typed `ObjectLocator` 实施计划

Status: Implemented · Owner: holtfs 团队 · Created: 2026-09-30 · Implemented: 2026-10（Phase 1 locator + S3 修复 → Phase 2 OssAdapter → Phase 3 配置贯穿四端 + parity → Phase 4 16 组合矩阵 + CI 凭证接线 + doctor/RAM policy → Phase 5 文档收口；Phase 1–4 判据已验收——本地 16 组合 = 12 实跑 + 4 显式跳过、`HOLTFS_REQUIRE_OSS` fail-closed 两态实测；真实凭证 smoke 与 CI 首跑随仓库 `HOLTFS_TEST_OSS_*` secrets 配置后收口）
Depends on: [0015-native-oss-design](./0015-native-oss-design.md)（设计 SSOT——本计划只排期与定工程纪律，不重新设计）、[0022-p7-current-only-impl-plan](./0022-p7-current-only-impl-plan.md)（端口两态、capabilities、parity additive 与矩阵第四臂的先例）

## 1. 范围与顺序

落地 0015：`ObjectLocator` 进 `StorageAdapter` port（breaking，0015 D1）→ 三既有 adapter 物理映射 + S3 borrowed prefix 修复 → `OssAdapter`（OpenDAL services-oss）→ `StorageBackend::Oss` 配置贯穿（facade / CLI YAML / FFI / Go / Node / Python + parity）→ 契约矩阵加 oss 维、CI 凭证接线、真实凭证 smoke、doctor 覆盖与 RAM policy 文档 → 文档/skill 收口。按序执行，每 Phase 有独立退出判据。

**本轮不做**（0015 §5 照录，不扩张）：0016 integration APIs；S3 adapter 除 0015 §2.5 修复外的任何行为变更；OSS bucket 的 versioning / SSE / 生命周期策略管理（`OssConfig` 不暴露这些面，OpenDAL builder 对应字段仅作保留 seam）；GCS / ABS 等多厂商后端（locator 机制对其同样适用，新增后端另立 spec）；SDK 的真实 OSS 后端契约 lane（SDK 只验收配置编码 parity，不起真实 OSS 环境）。

**计划级决策记录**：

- **D-impl-1 · locator 迁移次序：core 类型 → port 签名 → adapter → core 调用点，同一 PR 收敛。** 先在 core 落 `ObjectLocator`（构造即校验的验证型构造器；runtime 派生类型，不进 serde/持久载荷/FFI），再整体切换 `StorageAdapter` 七个方法的签名（`list`/`list_stream` 保持 `&str` 不变，0015 D4），然后机械适配三既有 adapter 与全部实现方，最后把 core 调用点改为按 `content_ownership` 重建 locator。port 是 breaking 变更，中间状态不编译——由编译器驱动穷尽全部实现方：`S3Adapter` / `LocalFsAdapter` / `MemoryAdapter` + 测试包装 `DeleteFailureStorage`（contract_matrix/support.rs:103）、`CorruptGetStorage`（cli/tests/doctor_contract.rs:281）、`InlineStorage`（shell/tests/append_current_only.rs:399）、`FakeStorage`（core/tests/current_only.rs:44）。不留双签名并存或 feature flag（0015 D1：0.x 接受 breaking，不做过渡期）。
- **D-impl-2 · S3 borrowed-prefix 修复与 locator 同 PR 落地。** 字符串 key 的 port 无法表达所有权，修复只有在 locator 落地后才可写（0015 §2.5），不存在「先修 bug 后换 port」的独立前置 PR。CHANGELOG 与 release note 记为 bug fix；契约矩阵新增「S3 prefix 非空 + borrowed adopt 读回」回归用例钉死（0015 §3）。
- **D-impl-3 · §2.4 防线在 adapter 入口复检，不只靠构造器。** Rust enum 变体字段随类型同可见性，`ObjectLocator::Managed { logical_key }` 可被绕过构造器直接字面量构造；因此四个 adapter 的映射函数入口统一复检：Managed 必须落在保留前缀（`content/` / `staging/`）、Borrowed 禁止保留前缀、key 语法复用共享校验。保留前缀判定当前散在 `types.rs:583-595`（`NewRevision::validate_committed`）与 `lifecycle.rs:915`（`reject_reserved_borrowed_key`）两处——本轮收敛为 core 单一事实源函数供 locator 构造器与 adapter 复检共用（storage 依赖 core，方向合法）。构造器校验是 DX 层（早失败、好错误消息），adapter 复检是安全层（不依赖调用方自觉，0015 D5）。
- **D-impl-4 · borrowed 种子一律带外播种，不经 port。** `put(Borrowed)` 被 §2.4 拒绝后，测试播种必须绕过 port：memory 用 `#[doc(hidden)]` inherent 播种方法（contract matrix 与 storage 零依赖测试共享）；local 直接写 root 下文件；s3 用空 prefix 的第二实例（或裸 `object_store` 客户端）；oss 用裸 OpenDAL `Operator`。同时把「borrowed 对象位于 managed prefix 之外」从隐式约定升级为显式断言——这正是 D-impl-2 回归用例能证明修复的前提。
- **D-impl-5 · doctor 探针 key 迁入 `staging/doctor/<uuid>/`。** `presign_put` 只签 `staging/` 逻辑 key（0015 §2.4）、`Managed` 构造要求保留前缀（§2.1），现有 `doctor/{suffix}/...` 探针 key（doctor.rs:1300 一线）两者都不满足；迁入 staging 命名空间后探针即用即删，异常残留由孤儿 GC 兜底收敛。
- **D-impl-6 · OpenDAL 按语义负载依赖惯例 exact pin。** `opendal = { version = "=0.58.2", default-features = false, features = ["services-oss"] }`——0015 D2 的「pin 0.58.2」落为 exact pin（与 brush-parser/uniffi 同纪律：签名与错误语义深入 adapter 行为，升级 = 显式 bump + 契约矩阵 + 真实凭证 smoke）。引入同 PR 必须 `make deny` + `make audit` 绿：许可证只允许 `deny.toml` allowlist 内条目（OpenDAL 本体 Apache-2.0；传递依赖逐一核对，`multiple-versions = "warn"` 下与 object_store/reqwest 的共享版本要对齐说明）； advisory 零容忍，新增 `ignore` 条目必须带论证注释。OpenDAL 类型不出 `holtfs-storage`（红线 2，与其他 adapter 同纪律：port 只讲 core 类型）。
- **D-impl-7 · OpenDAL operator 固定 root 为 bucket 根，`managed_prefix` 只在自有映射函数叠加。** OpenDAL 的单一 `root` 表达不了「managed 对象加前缀、borrowed 对象原样」的双区模型（0015 §1.2/§2.2）；`OssAdapter` 内唯一 key 组装点是 locator→物理 key 映射函数，`list` 返回时反向剥离 `managed_prefix`，两处成对并有单测（与 s3.rs `full_key`/`logical_s3_key` 同构）。
- **D-impl-8 · OSS 列 CI 凭证约定与 fail-closed 开关。** secrets/env 命名沿用 `HOLTFS_TEST_S3_*` 先例：`HOLTFS_TEST_OSS_ENDPOINT` / `_PRESIGN_ENDPOINT` / `_BUCKET` / `_ACCESS_KEY_ID` / `_ACCESS_KEY_SECRET`（长期 AK/SK 组）+ `HOLTFS_TEST_OSS_STS_ACCESS_KEY_ID` / `_STS_ACCESS_KEY_SECRET` / `_STS_SECURITY_TOKEN`（STS 组）+ `HOLTFS_TEST_OSS_BORROWED_PREFIX`（borrowed fixture 的只读前缀）。无凭证环境 oss 列显式跳过并打日志（0015 D6；fork PR 天然无 secrets，自动走此路径）；主仓库 push(main) 与仓库内 PR 由 CI 置 `HOLTFS_REQUIRE_OSS=1`，凭证缺失从跳过升级为失败，防 secret 被删/过期后矩阵静默降级。harness 只断言凭证存在性，任何日志不回显值。
- **D-impl-9 · parity fixture additive 加 oss 配置变体，不 bump 版本**（0022 D-impl-8 先例）。`fixture-v1.json` 加 `oss_config` 块（公开字段用占位值 + 期望的 FFI 传输投影），Rust/Go/Node/Python 四端同 PR 解码并断言各自编码结果一致；`version == 1` 硬断言不动，`deny_unknown_fields`（sdk_parity.rs:14）强制四端同步落地。
- **D-impl-10 · FfiConfig 增平铺 `oss_*` 字段，serde default 兼容旧 payload，Go 绑定同 PR 再生成。** 沿用既有平铺 `s3_*` 形状（lib.rs:54-71），不为 OSS 引入嵌套（嵌套会改 UniFFI Record 形状与全部 SDK 编码路径）。新字段带 `#[serde(default)]` 保持旧 JSON 可解码；`security_token` / `presign_endpoint` / `presign_addressing_style` 为 `Option`。Go 走 typed Record 必须 `make sdk-go-generate` 再生成，`sdk-go-check-generated` 零 diff 门禁兜底；Node/Python 的 JSON 通道为 additive 键。

## 2. Phase 1 — `ObjectLocator` + port 签名 + 三 adapter 映射 + S3 修复（单 PR，breaking）

- `crates/core/src/types/objects.rs`（与 `ContentOwnership`/`ObjectInfo` 同模块）：`ObjectLocator { Managed{logical_key} | Borrowed{object_key} }` + 验证型构造器 `managed()`/`borrowed()`（0015 §2.1：Managed 必须 `content/` 或 `staging/` 前缀，Borrowed 禁止保留前缀，字符规则与 storage 的 `validate_object_key` 同源——D-impl-3 收敛后由 core 导出）；`for_revision_content(content_key, content_ownership)` 重建入口（core 调用点唯一规则：`Managed → Managed(content_key)`，`Borrowed → Borrowed(content_key)`；inline 不触 storage 无 locator）；逻辑 key 访问器供错误消息使用（`not_found` 等消息只带逻辑 key，不带物理前缀）。
- `crates/core/src/ports.rs`：`put`/`get`/`head`/`get_stream`/`delete`/`presign_get`/`presign_put` 改收 `&ObjectLocator`，`copy(from: &ObjectLocator, to: &ObjectLocator)`；`list`/`list_stream` 保持 `&str`（managed 命名空间的逻辑前缀，0015 D4）；trait 文档写 locator 纪律（adapter 不得按字符串前缀猜所有权）；无泛型——`ports.rs:434-443` 的 object-safety 编译期断言不动（红线 8）。
- `crates/storage/`：三 adapter 各设唯一 locator→物理映射函数（S3：Managed 叠加 `prefix`、**Borrowed 不叠加——0015 §2.5 修复点**；LocalFs：`root.join(key)` 两种 locator 同一映射，borrowed 不得逃逸 root 由既有 `reject_symlink_path` 承担；Memory：恒等）。§2.4 防线表在三 adapter 各自实现（D-impl-3）：`delete`/`copy` 任一侧/`put`/`presign_put` 对 `Borrowed` → `invalid_input` + `constraint=borrowed_object_immutable`；`presign_put` 仅 `staging/` 逻辑 key；`presign_get` 两态允许。`list` 返回逻辑 key 的反向剥离保持（`logical_s3_key` 先例）。
- core 调用点重建（全部经 `for_revision_content` 或直接构造 Managed staging/content locator）：`ops.rs:316`（read_content 的 get）、`ops.rs:359`（read_url 的 presign_get——`CurrentContent` 两态都携带 `content_ownership`，无需新增查询，0015 §2.1）、`ops.rs:443`（write 的 managed content put）；`lifecycle.rs:209`（staging append put）、`:442`（presign_put staging key）、`:491`/`:502`（upload verify head/get_stream）、`:541`（finalize copy managed→managed）、`:570`（staging cleanup delete）、`:610`/`:631`（adopt 的 head/get_stream——Borrowed）、`:779`（GC delete——key 来自 managed listing，构造必成功仍走 `Result`）；`lifecycle.rs:715` 的 `list_stream(prefix)` 与 GC 列举不变（D4）。
- `crates/cli/src/doctor.rs`：探针 key 迁 `staging/doctor/<uuid>/{source,copy,presigned}`（D-impl-5），探针流程与 PASS/FAIL 判定不变。
- 测试适配：四个测试实现方机械适配签名（D-impl-1 清单）；`contract_matrix/storage.rs` 套件写路径 key 迁 `staging/contract/<uuid>/...`，新增 §2.4 拒绝用例参数化三 adapter（borrowed 的 delete/copy/put/presign_put → `borrowed_object_immutable`；presign_get 按 capability 断言）；`l1_p2.rs:246` 的 borrowed 播种改带外通道（D-impl-4），`:712` 的 GC 后 borrowed head 改 Borrowed locator；`storage/tests/contract.rs` 同步；新增回归「S3 prefix 非空 + borrowed adopt 读回」（D-impl-2）。
- 单测：locator 构造/校验（保留前缀边界、非法字符、空 key、字面量构造绕过 → adapter 复检拒绝）、各 adapter 映射（prefix 空/非空 × Managed/Borrowed 全组合）、list 逻辑剥离、§2.4 拒绝表逐行、S3 修复前后物理 key 对照。

退出判据：`cargo build && cargo test` 绿；`make test-contract` 既有 **12 组合**（db 四臂 × storage 三后端，storage 维本轮不变）零断言放宽通过；`cargo clippy -- -D warnings` + `cargo +nightly fmt` + `make doc` 绿；`make error-redaction-lint` 绿（oss.rs 尚不存在，豁免清单不变）。

## 3. Phase 2 — `OssAdapter`（OpenDAL services-oss，pin `=0.58.2`）

- 依赖（D-impl-6）：workspace `[workspace.dependencies]` 加 `opendal = { version = "=0.58.2", default-features = false, features = ["services-oss"] }`；`holtfs-storage` 引用。`make deny && make audit` 绿是合并前提。
- `crates/core/src/config.rs`：`OssConfig` 类型本体（`#[non_exhaustive]` + TypedBuilder + serde，与 `S3Config` 同形）：`endpoint` / `presign_endpoint`（缺省回落 endpoint）/ `bucket` / `access_key_id` / `access_key_secret` / `security_token`（Option STS）/ `managed_prefix`（默认 `holtfs`）/ `addressing_style`（`virtual` 默认 / `path` / `cname`）/ `presign_addressing_style`（缺省回落）。`access_key_secret` 与 `security_token` 手写 `Debug` 脱敏（`S3Config` 先例）。`StorageBackend::Oss` 变体属 Phase 3。
- `crates/storage/src/oss.rs`：`OssAdapter::new(&OssConfig)`——OpenDAL operator 固定 root 为 bucket 根（D-impl-7），双 operator 或 per-call 注入 presign endpoint 以 OpenDAL 0.58.2 实际 API 为准（设计面 0015 §2.3 已钉双 endpoint 语义，实现选型不进 port）。`capabilities()` = `StorageCaps::full()`。port 方法映射按 0015 §2.3 表：`write_with(..).content_type(mime)`、`read_with(..).range(..)`（复用共享 `bounded_read_range` 上界 bound）、`stat`、streaming reader（chunk 错误映射结构化 backend）、lister 流式分页 + `managed_prefix` 剥离、copy 仅 managed→managed、`presign_read`/`presign_write` 经 presign endpoint、delete 对 Borrowed 拒绝。§2.4 防线与三既有 adapter 同表实现。
- 错误映射：`opendal::ErrorKind` → 稳定粗粒度文案（`NotFound` → `not_found`；其余 → `backend` + 固定分类短语），原始 `Display`（可能携带 endpoint/bucket/签名 query）不进 agent 面向消息——与 `s3_error_kind` 同一纪律。`make error-redaction-lint` 的正则扩 `opendal::Error` 并把 `crates/storage/src/oss.rs` 作为「映射器本体」加入 `REDACTION_LINT_ALLOW`（Makefile 注释同步给理由）。
- 单测（零凭证，0015 D6 的兜底面）：映射表 prefix 空/非空 × Managed/Borrowed 全组合 + list 剥离；错误分类逐 kind（code 与文案稳定、不含 endpoint/bucket/token/签名串）；`Debug` 脱敏；§2.4 拒绝；STS 字段进 builder 的接线（不联网）。

退出判据：`cargo build/test/clippy -D warnings/+nightly fmt` + `make doc` 绿；`make deny && make audit` 绿；`make error-redaction-lint` 绿；`make test-contract` 12 组合回归（OssAdapter 未进矩阵，既有行为零变化）。真实签名与双 endpoint 行为属 Phase 4，本阶段不得以单测冒充。

## 4. Phase 3 — `StorageBackend::Oss` 配置贯穿 + parity（facade / CLI / FFI / Go / Node / Python）

- `crates/core/src/config.rs`：`StorageBackend::Oss(OssConfig)` 变体（serde tag `kind: "oss"`，snake_case 字段）。
- `crates/facade/src/lib.rs`：`build_storage` 加 Oss arm（构造失败信息沿用「invalid … storage configuration」形状，不回显配置值）；re-export `OssAdapter`。
- `crates/cli/src/config.rs`：`StorageKindArg::Oss` + `OssArgs`（`--oss-endpoint` / `--oss-presign-endpoint` / `--oss-bucket` / `--oss-access-key-id` / `--oss-access-key-secret` / `--oss-security-token` / `--oss-managed-prefix` / `--oss-addressing-style` / `--oss-presign-addressing-style`）+ `HOLTFS_OSS_*` env 组 + YAML `storage.backend.kind: oss` 嵌套合并；`parse_storage_kind` 错误文案同步。
- `crates/sdk-ffi/src/lib.rs`（D-impl-10）：FfiConfig 平铺 `oss_*` 九字段（`serde(default)`；secret 字段 `Option` + Debug 脱敏）；`to_fs_config` 加 `"oss"` arm（必填缺失 → `invalid_input` + `constraint=oss_*`）；`storage_kind` 错误文案同步。
- Go（`sdk-golang/config.go`）：`StorageOss StorageKind = "oss"` + `OssConfig` struct（`String`/`GoString` 脱敏）+ `StorageConfig.Oss *OssConfig` + `toFfiConfig` 分支；生成绑定同 PR 再生成（`sdk-go-check-generated` 零 diff）。
- Node（`sdk-node/src/config.ts`）：`StorageConfig` union 加 `{ kind: "oss"; … }` 变体（camelCase 公开字段）+ `NativeConfig` oss 字段 + `encodeConfig` 分支（必填校验 constraint=`oss_*`）；`index.ts` 导出类型。
- Python（`sdk-python/holtfs/config.py`）：`OssStorage` dataclass（`repr=False` + 手写 `__repr__` 脱敏）+ `StorageConfig` union 扩员 + payload 分支。
- parity（D-impl-9）：`sdk-contract/fixture-v1.json` additive `oss_config` 块；`crates/facade/tests/sdk_parity.rs` 的 `ContractFixture` 加字段并断言 `FfiConfig → FsConfig` 投影；Go/Node/Python 各自断言编码输出与 fixture 期望逐键相等。
- 各端单测：必填缺失的结构化拒绝、脱敏（Go `String`、Python `__repr__`、FFI `Debug` 三处既有测试形态照抄）、旧 payload（无 oss 键）可解码。

退出判据：`make test-sdk` 全绿（含 Go race、`sdk-go-check-generated`、Node typecheck、Python pyright）；parity 四端一致；`cargo build/test/clippy/+nightly fmt` + `make doc` 绿；`make test-contract` 12 组合回归。

## 5. Phase 4 — 契约矩阵加 oss 维 + CI secrets + 真实凭证 smoke + doctor + RAM policy + S3 注释除名

- `contract_matrix`：`StorageKind::Oss` 第四臂——`open_storage` 从 env 读 `HOLTFS_TEST_OSS_*`（D-impl-8），长期 AK/SK 组构建 adapter；borrowed fixture 由裸 OpenDAL operator 在 `HOLTFS_TEST_OSS_BORROWED_PREFIX` 下带外播种（D-impl-4）；凭证缺失 → 该列显式跳过并 `eprintln` 标记，`HOLTFS_REQUIRE_OSS=1` 时缺失即失败。`main.rs` 循环加 Oss → **16 组合**（db 四臂 × storage 四后端）；无凭证环境 12 实跑 + 4 跳过日志。
- 真实 OSS smoke（凭证化清单，0015 §3，凭证门控的定向测试）：put/get/range/stream/list/copy/delete；internal endpoint 服务端读写 + public endpoint presign GET/PUT 双通道（HTTP 回环验证 URL 可达且内容一致）；长期 AK/SK 与 STS 两组凭证各跑一遍；virtual-hosted addressing 断言（presign URL host 形态）；borrowed key 不加 `managed_prefix` 且 GC 不删；managed 列举不泄漏物理前缀；403/404/签名错误/过期 URL/超时 → 稳定 `FsError` 分类。该清单不得以任何 mock/emulator 替代（0015 D6）。
- CI（`.github/workflows/ci.yml` contract-matrix job）：env 注入八个 `HOLTFS_TEST_OSS_*` secret + `HOLTFS_TEST_OSS_BORROWED_PREFIX`；probe step 在凭证齐备时写 `HOLTFS_REQUIRE_OSS=1`（push(main) 与仓库内 PR 恒有 secrets；fork PR 无 secrets 自动走显式跳过）。job 名与注释更新为四后端。
- doctor：`check_storage_with` 经 `build_storage` 天然覆盖 oss（Phase 3 后无需分支）；验收 = 真实 OSS 配置下 `holtfs doctor` 全 PASS（含 `storage_presign` 双通道），作为 smoke 清单的一项执行并归档输出；`doctor_contract.rs` 的 testcontainers 形状（PG+MinIO）不变。
- RAM policy 文档（0015 §2.6）：`docs/sdk.md` 安全/最小权限章节加 OSS RAM policy 模板——managed prefix（`holtfs/*` 或配置值）全动词 GET/HEAD/PUT/LIST/DELETE/COPY，borrowed prefixes 只读 GET/HEAD/LIST、默认无 DELETE——与 §2.4 adapter 防线互证；附 STS token 轮换指引（不推荐把临时 token 固化进长驻进程配置，OpenDAL 的 `role_arn`/OIDC 刷新优先，0015 §2.3）；doctor 输出与 skill 文档引用它。
- 三处 S3 注释除名 OSS（0015 §2.5）：`crates/storage/src/s3.rs:3`、`crates/storage/src/lib.rs:4`、`crates/core/src/config.rs:168` 的覆盖面改为「AWS / R2 / MinIO / Supabase Storage」；CHANGELOG 写明「S3 兼容层接 OSS 的既有配置继续工作，新接入引导 `kind: "oss"`」。

退出判据：`make test-contract` 16 组合（有凭证）全绿 / 无凭证 12+4 显式跳过；CI contract-matrix 在 main 上 oss 列强制；smoke 清单全过且输出无秘密回显；`make error-redaction-lint` 绿；`make deny && make audit` 绿。

## 6. Phase 5 — 文档与 skill 同步收口

- `docs/errors.md` + `skills/holtfs/errors.md`：`borrowed_object_immutable`（`invalid_input` 的新 constraint，borrowed 对象的 delete/copy/put/presign_put 拒绝）语义段——不新增 `ErrorCode` variant（`ALL_CODES` 与一致性测试不动），两文件同一事实源同步。
- `skills/holtfs/recipes.md`：adopt/GC 配方补「borrowed 对象永不被 HoltFS 删除/覆写、presign PUT 仅 staging key」；`skills/holtfs/SKILL.md` 决策表补 `kind: "oss"` 配置形态与双 endpoint 取舍。
- `docs/sdk.md`：四端 OSS 配置示例（Rust facade / Go / Node / Python）、internal/public endpoint 部署形态说明。
- anchor spec 0001 §10（:368）S3 覆盖面除名 OSS、§12 P6 表格中 0015 状态更新——改 anchor spec 按红线 6 在 commit message 说明。
- 0015 与本 spec 状态 → Implemented（全部退出判据齐备后）；`specs/README.md` 索引与 `docs/index.md` 同步。
- CHANGELOG：`StorageAdapter` port breaking（locator）、S3 borrowed prefix bug fix、`StorageBackend::Oss` 新增、OpenDAL 依赖引入。

退出判据：文本检查（`git diff --check` / typos / 链接）绿；registry/errors 一致性测试绿；`make test-contract` 与 `make test-sdk` 终验绿。

## 7. 全程验证与红线自查

- 质量门（每 Phase）：`cargo build`、`cargo test`、`cargo clippy -- -D warnings`、`cargo +nightly fmt`、`make doc`；adapter 改动跑 `make test-contract` 全组合（红线 5）——Phase 1/2/3 为 12 组合（db 四臂 × storage{memory,local,s3}），Phase 4 起为 **16 组合**（× storage{memory,local,s3,oss}，0015 §3 的 `db{sqlite, pg(+bound)}` 写法已由 0022 的四臂现状取代）；`make test-sdk` 自 Phase 3 起。
- 红线：#2 分层——`ObjectLocator` 与 `OssConfig` 在 core，OpenDAL 类型不出 `holtfs-storage`，装配在 facade；#3 全异步——OpenDAL async API，任何实现不 `block_on`；#4 不触 DDL——`SCHEMA_VERSION` 恒 4，`content_ownership` 列已在契约内（schema/0002），本轮零迁移；#5 契约矩阵全组合；#8 port 无泛型、`Arc<dyn StorageAdapter>` 编译期断言继续钉死；#9 写语义不扩——OSS 不引入部分写/随机写/文件锁，rename 不用（0015 §2.3）。
- secret 脱敏：`access_key_secret`/`security_token` 的 `Debug` 在五处各有测试（core `OssConfig`、FFI `FfiConfig`、Go `String`、Python `__repr__`、adapter 自身）；presign URL 不进 `Debug`/日志/错误消息（既有纪律延伸）；`opendal::Error` 原始 Display 不进 agent 面向消息（error-redaction-lint + 映射单测）；CI/harness 日志不回显凭证值。
- skill 同步义务随 Phase 5 同 PR（AGENTS.md）；反向一致性——skill 写了而实现没有的行为视为 bug。

## 8. Follow-up（下轮）

- 0016 integration APIs（与本轮正交，不受阻塞）。
- 真实 OSS 凭证的周期性回归（如 nightly lane）——`HOLTFS_REQUIRE_OSS` 只覆盖 push/PR，secret 自然过期的发现靠周期跑。
- 多厂商对象存储（GCS/ABS 等）接入另立 spec，复用 locator 机制与本矩阵的凭证门控形状。

## 9. Cross-references

- ← [0015-native-oss-design](./0015-native-oss-design.md)（设计 SSOT：locator 语义、OssConfig 字段、§2.4 防线表、D1–D6）
- ← [docs/research/study-legacy-workspace-native-oss-integration.md](../../docs/research/study-legacy-workspace-native-oss-integration.md) §8（调研底稿与 smoke 清单来源）
- ← [0022-p7-current-only-impl-plan](./0022-p7-current-only-impl-plan.md)（端口两态、capabilities open 期合成、parity additive、矩阵第四臂的机制先例）
- ← [docs/research/spike-object-store-presign](../../docs/research/spike-object-store-presign.md)（S3 presign 的既有验证先例；OSS 不适用该层，0015 §1.1）
- → 0016（integration APIs，规划中，与本轮正交）
