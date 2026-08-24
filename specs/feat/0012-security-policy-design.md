# 0012-security-policy-design —— 安全策略体系：威胁模型、脱敏契约与机械门禁

Status: Draft · Owner: holtfs 团队 · Last updated: 2026-08-22
Depends on: [0001-holtfs-design](./0001-holtfs-design.md)（anchor §10、附录 A）、[0009-agent-output-integrity-design](./0009-agent-output-integrity-design.md)、[spike-http-server-evaluation](../../docs/research/spike-http-server-evaluation.md)（S4 接缝）

## 1. Purpose

HoltFS 的安全现状是「**防护存在且经过验证，但散落**」：路径拒绝、参数化 SQL、受限写、shell AST 拒绝面、presign 门控、错误脱敏等机制分散在六个 crate 与数十个测试里，没有一份成文契约回答「防谁、防什么、凭什么防得住、哪条测试钉死哪道防线」。

**框架第一天确立，实现随业务补足**——本 spec 自身的完成定义只到框架（见 §7）：框架落地即**对新代码有约束力**（新代码不得违反 R1..R10，无论对应门禁是否已建成），门禁/测试基建各自独立排期、渐进落地，不阻塞框架生效。三个发布物：

1. **`THREAT_MODEL.md`**（仓库根目录，0.1 起随版本发布）：威胁行为者、信任边界、攻击面清单与每道防线的证据映射——第三方评估 HoltFS 时读这一份文件即可；
2. **安全契约**：R1..R10 规范条款 + 三层严格度哲学，成文即生效；
3. **渐进实施路线图**（§5）：门禁矩阵与新增基建（G1/G2/G5 等）按优先级分期，各自有独立退出判据。

**严格度哲学（本 spec 的最高指导原则）**：HoltFS 是 for agent 的 **fs**，不是合规框架。安全边界必须**薄而硬**——只守「接受了就破坏产品承诺」的少数红线，其余一切交给 agent 判断。为此所有约束分三层：

- **Tier 0 · 红线（硬拒绝，不可配置，不可关闭）**：接受了就会出安全/完整性事故的值——workspace 逃逸、NUL、用户代码执行、业务表访问、部分写/随机写、伪造能力。特征：agent 的正常文件操作**永远碰不到**它们；被拒绝的输入只可能来自攻击或 bug。
- **Tier 1 · 策略拒绝（拒绝，但必须教会）**：agent 可能无意撞上的策略边界（限额、能力缺失、退化参数）。拒绝时错误必须**自描述**——code 能区分「你的输入问题 / 撞了哪个限额 / 后端不支持 / 状态冲突重试」，`hint` 必须给出可执行的纠正动作（撞了哪个限额、调哪个配置、正确写法是什么）。**策略拒绝永远不允许显得像「误报」**——它必须指名被违反的规则与补救路径。
- **Tier 2 · 宽容区（接受并做合理的事）**：有唯一合理语义、拒绝纯属学究的输入。典型如 vacuous 成功（GNU 语义）。哪些行为属于本层由 spec 显式登记（见 §3.1），不允许实现里静默新增。

**明确不做**：不新增运行时功能；不引入鉴权（§3「不接管授权判定」不变）；不评估网络面（HTTP server 已按 [spike-http-server-evaluation](../../docs/research/spike-http-server-evaluation.md) 推迟，本 spec 只在 THREAT_MODEL 留占位节）；不重复造轮子——已存在且有测试的防线只登记证据，不改实现。

## 2. 威胁模型

### 2.1 威胁行为者

| 行为者 | 说明 | 现实性 |
|---|---|---|
| **被注入的 agent** | prompt injection 驱使 agent 发出恶意但「语法合法」的操作（`rm -rf /`、探测路径、塞爆配额） | 主要威胁，日日发生 |
| **恶意内容** | workspace 内的文件名/文件内容携带控制字符、伪造行、终端转义序列，诱导 agent 或人类读出假结论 | INV 批次已部分覆盖（0009） |
| **恶意输入串** | 直接投向 L2 shell 的字符串（宿主转发用户输入时）、投向 L1 的路径/glob/pattern | 库被任意宿主调用时的常态 |
| **误配宿主** | 给 HoltFS 的 DB 角色授权过大、把 presign URL 外发、日志里打印了未脱敏的配置 | 部署事故的主要来源 |
| **供应链** | 依赖投毒、生成物被替换、发布制品被篡改 | OSS 发布物的标准威胁 |

**显式不防**：已攻破宿主进程本身的攻击者（库无法防御自己的进程）；侧信道（时序、缓存）；多 agent 并发互踩的业务语义（那是 CAS 与 staging 的语义问题，不是安全边界）。

### 2.2 信任边界与强制点

```text
agent/宿主调用方
  │  (B1) shell 字符串 / 路径 / pattern —— 拒绝式校验（reject, don't sanitize）
  ▼
L2 shell（holtfs-shell）            ← 受限语法、注册表分发、`--` 分隔、输出预算
  │  (B2) 仅 L1 方法调用
  ▼
L1/L0（holtfs-core）                ← WorkspacePath 验证、INV-1/2/3、Limits、CAS/幂等
  │  (B3) port trait（全参数化、对象安全、无裸 SQL 通道）
  ▼
adapters（holtfs-db / holtfs-storage）← 参数绑定、key 契约、symlink 拒绝、presign 门控
  │  (B4) 最小权限 DB 角色 / 对象存储凭证
  ▼
PostgreSQL/SQLite · S3/local/memory
```

跨语言/FFI 边界（napi/PyO3/cgo）视同 B1：进入 Rust 前一律经 `WorkspacePath` 严格拒绝。

### 2.3 攻击面清单（公开 surface 全枚举）

| 面 | 输入 | 现状防线 |
|---|---|---|
| L2 shell source | 任意字符串 | brush AST 穷尽拒绝（37 变体语料）、source/command/pipeline 计数限额、输出预算 |
| L1 路径参数 | 任意字符串 | `WorkspacePath::new` 拒绝 `..`/`.`/NUL/空段/控制字符/超长段 |
| L1 glob/pattern | 任意字符串 | `*`/`?`/字面量子串语义，无正则无 LIKE 通配（无 ReDoS 面） |
| L1 内容字节 | 任意 bytes | `max_file_size` 预检、流式 checked 累加、hash 先行 |
| L0 port 调用 | 领域类型 | 与 L1 同边界；幂等指纹 + CAS |
| storage key | adapter 内部生成 | 禁空段/`.`/`..`/NUL；local-fs 逐段拒 symlink 逃逸 |
| presign | ttl + key | 能力门控；memory/local 恒结构化 `unsupported`，不伪装 `file://` |
| DB 连接 | 连接串/配置 | 最小权限角色；schema 名标识符校验；runtime 永不执行 DDL |
| FFI（三 SDK） | 全部 L1 面 | 同 B1；panic 在 scaffolding 边界转结构化 `internal`；字节即时复制 |
| CLI/CI 发布物 | 制品 | 符号/路径/secret/test-hook 扫描（sdk-artifact-audit）、SBOM、provenance |

## 3. 安全契约（规范条款）

以下条款是**规范性的**（normative）；每条在 §4 有强制点与证据。编号稳定，后续 spec 引用编号。

- **R1 错误脱敏**：agent 面向的错误（`FsError` 六字段及其全部下游：shell stderr JSON、CLI 输出、三语言 SDK 异常）**永不包含**连接串 userinfo、S3 secret、endpoint/bucket、宿主绝对路径、SQL 原文、驱动原始报错体。完整 cause 只允许出现在宿主侧日志通道。
- **R2 输入分层处理**：Tier 0 值（逃逸、NUL 等）在解析期硬拒绝，不清洗、不截断、不规整后继续，且不可配置；Tier 1 策略边界拒绝时必须满足 R10 的教学要求；Tier 2 输入接受并按登记的合理语义执行。任何行为不得在未修订本 spec 的情况下跨层迁移。
- **R3 受限写**：写路径恒为整体覆写/追加/软删除/移动；不存在部分写、随机写、文件锁的任何入口（含 FFI 与 shell）。
- **R4 不执行**：不 fork、不执行用户代码、不读宿主 PATH、不 patch 宿主运行时；shell 只分发注册表内命令。
- **R5 表所有权（字段级）**：能读写的表与列由 `DbLayout` 声明写死——`managed` 布局限于可配 `holtfs` schema 内的自有规范表；`bound` 布局（仅 PostgreSQL）只读写逐列点名的映射列，未映射的宿主扩展列零授权（列级 GRANT 权限系统强制，不靠自律）。两种布局下均**无访问业务表的 API、永不 join 业务表、无裸 SQL 逃生舱（含 SDK）**。bound 的表形状 / 约束 / 列级权限 / 布局指纹四项门禁 fail-closed：任一不符即拒绝打开，不降级运行。边界是字段级而非 schema 级，见 [ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)（§Decision 3 越权硬门禁、§Decision 6 承接列级 GRANT 强制）。
- **R6 能力诚实**：后端无能力时返回结构化 `unsupported`；不伪造 URL、不伪造同步语义、不静默降级。
- **R7 输出完整**：agent 不得从成功响应得出假结论——元数据不携带控制字符（INV-1）、有界结果不静默截断（INV-2）、退化参数显式拒绝（INV-3）。引用 0009，不重复定义。
- **R8 有界执行**：文件/节点/检索/输出/超时/生命周期限额全部非零可配，`orphan_grace > operation_timeout`；超限恒为结构化 `quota_exceeded`/`timeout`。
- **R9 内存与并发安全**：`#![forbid(unsafe_code)]`（sdk-node 按 ADR-0009 为 `deny`）；无 `block_on`；生产路径无 `unwrap`/`expect`/可及 panic；外部值参与运算一律 checked。
- **R10 错误可辨识**：每个 agent/集成商面向的拒绝必须自证身份——是真实故障还是策略拒绝，一看便知：
  1. `code` 语义稳定可分类：`invalid_input`/`invalid_path`（输入问题）、`quota_exceeded`/`timeout`（限额/预算）、`unsupported`/`unsupported_syntax`（能力）、`conflict`/`idempotency_conflict`/`already_exists`（状态，可重试）、`not_found`/`wrong_kind` 等（命名空间事实）；
  2. 策略类拒绝（Tier 1）**必须携带 `hint`**，且 hint 必须指名被违反的具体规则与纠正动作（哪个限额、哪个配置项、正确写法），不允许只有事实陈述；
  3. 公开文档维护一张 code →「真错误/策略拒绝 + 怎么办」对照表（docs/errors 参考，shell `errors.md` 素材的 v1.1 前身）；
  4. 「这条拒绝是故意的」永远不需要靠猜测或读源码确认。

### 3.1 Tier 2 宽容区登记与灰区复审

首批灰区行为已经 owner 复审拍板（2026-08-22）：

| 行为 | 层归属 | 语义 | 落地路径 |
|---|---|---|---|
| `head`/`tail -n 0` | **Tier 2（放宽）** | GNU 语义：空输出、退出 0（vacuous 成功） | 修订 0009 INV-3 相应条款后实施 |
| 空 grep pattern | **Tier 1（保持拒绝）** | `invalid_input` + hint 教学：「GNU 空 pattern 匹配所有行；HoltFS 视为可能的插值 bug——传非空 pattern」 | hint 质量由 G5 门禁覆盖 |
| 路径尾部斜杠 `/notes/` | **Tier 2（v1.1 放宽）** | 目录语义明确时规范化为 `/notes` 接受 | 需修订 0001/0009 的 `WorkspacePath` 边界与四 SDK parity fixture，单独实施项 |

后续行为跨层迁移一律先修订本表与相关 spec，不允许实现里静默漂移。

## 4. 强制点与证据矩阵

「证据」列必须是可重放的自动化断言；**缺口**列是本 spec 的新增工作（§5）。

| 条款 | 强制点 | 现有证据 | 缺口 |
|---|---|---|---|
| R1 | 各层错误构造点（db/storage/facade/shell/CLI/FFI） | `executor.rs` backend/internal 脱敏测试、`cli` 顶层单行脱敏测试、sdk-ffi `debug_redacts_*` 与 `backend message body must stay redacted`、`DbConfig`/`S3Config` Debug 脱敏测试、storage 后端错误归类映射（s3 `s3_error_kind`、local-fs 逻辑 key） | **G1/G2**（无系统性注入测试与源码门禁） |
| R2 | `WorkspacePath`/glob/pattern/Actor/配置校验 | core path 拒绝用例 + proptest（接受⇒规范不变量、serde 往返）、INV-1 控制字符语料、shell parser 37 变体语料、CLI 配置非法值早失败测试 | 无 |
| R3 | L1 write/edit、staging、shell `>`/`>>`、FFI 写面 | 契约矩阵写路径用例、shell append=read+CAS 写测试、Node ENOSYS 面测试 | 无 |
| R4 | shell registry、executor、SDK | 无 `std::process`（clippy.toml 禁）、just-bash adapter 禁 network/JS/Python 测试、completion 不扫宿主 PATH 测试 | 无 |
| R5 | db adapter SQL、facade、bound 打开门禁 | 全参数化绑定、布局驱动的 identifier 投影（SQL 不引用未映射列）、doctor 越权表/列告警与 bound 分支契约用例（`doctor_contract`）、bound 门禁 13 个注入负例（`layout_gates`，真实 PG 上逐项破坏后断言拒绝打开） | 无 |
| R6 | storage `capabilities()`、L1 `read_url`、SDK | 三后端 presign 门控契约用例（s3 真 URL / memory·local structured unsupported） | 无 |
| R7 | core/fs、shell 输出 | 0011 验证矩阵（INV-1/2/3 不变量→证据映射） | 无 |
| R8 | `Limits::validate`、core/fs 超时层、adapter 配额检查 | 配置验证单测、六组合限额契约用例（`l1_file_and_direct_node_limits` 等）、并发节点上限竞态用例 | 无 |
| R9 | crate 根 lint、`sdk-native-safety` 门禁 | forbid/deny 扫描、无 `block_on`/生产 `unwrap` 扫描（review 批次固化）、clippy-strict（`unwrap_used`/`expect_used`/`indexing_slicing`/`panic` 升级 deny） | 无 |
| R10 | 错误构造点 + 文档 | 现有 hint 覆盖为惯例但无契约 | **G5**（hint 质量门禁 + code 对照表） |

## 5. 渐进实施路线图

框架（§1 的发布物一、之二）落地即生效；以下基建项**独立排期、各自收口**，顺序即优先级。每项有自己的退出判据，完成一项登记一项——不以全部完成作为框架生效的前提。

### Phase A · 框架落地（本 spec 的实施范围，随 0.1）

- **G3 · `THREAT_MODEL.md` 成文**：仓库根目录，结构按 §2/§3/§4 定稿（威胁行为者 → 信任边界图 → 攻击面清单 → R1..R10 契约 → 证据矩阵 → 明确的「不防」清单 → 网络面占位节 ← spike S4）。README「安全模型」一节链接它；docs/sdk.md 的最小权限 SQL 模板原地保留，THREAT_MODEL 引用不复制。
- **G4 · 发布物接线（最小集）**：`THREAT_MODEL.md` 加入各打包目标（与 LICENSE 并列）；`sdk-artifact-audit` 增加对应断言。

**Phase A 退出判据**：THREAT_MODEL 与 §2/§3/§4 逐节对应、证据矩阵引用全部真实存在；打包断言通过；README/docs 索引同步。自此**新代码必须遵守 R1..R10**，review 以契约为据。

### Phase B · 低成本防回归门禁（紧随 Phase A）

- **G2 · 源码级脱敏 lint**：禁止把原始后端错误直接插值进 `FsError` 消息——匹配 `FsError::new(` 附近出现 `{e}`/`{error}`/`{err}` 且错误源为 `sqlx::Error`/`object_store::Error`/`reqwest::Error`/`std::io::Error` 的模式；合法路径（`map_db_err`、`s3_error_kind` 等归类映射器）显式豁免并注释理由。grep 级模式即可，误报走豁免清单；不做 AST 级分析（收益/成本不匹配）。
- **G5 · 错误可辨识门禁**（R10 的机械保障）：
  - hint 质量测试：core 覆盖全部策略类 `ErrorCode` 的构造点，断言面向 agent 的产出携带非空、非空话的 `hint`；
  - docs 错误参考页（每 code：含义 / 真错误还是策略拒绝 / 怎么办），CI 加「`ErrorCode::as_str()` 全集 ⊆ 对照表」一致性测试——新增 code 不写文档即失败。

**Phase B 退出判据**：lint 对一次人工植入的 `{e}` 泄漏必须拦截（验证后回滚）；hint 断言与对照表一致性测试绿。

### Phase C · 注入式验证（随业务演进排期，不阻塞发布）

- **G1 · 脱敏金丝雀注入测试**：契约矩阵新增 `error_redaction_contract`（双方言 × 三存储后端）：用携带金丝雀秘密（伪连接串密码/S3 secret/bucket/endpoint/宿主路径/伪 SQL 原文）的故障后端驱动每个 agent 面向出口（FsError 六字段、shell stderr JSON、CLI `--json`、四语言 runner 各加一例），断言金丝雀零泄漏。
- **G4 完整化**（如 Phase A 只做了最小接线）：制品断言与发布检查单的完整接线。

**Phase C 退出判据**：G1 在六组合矩阵与四语言 runner 全绿，金丝雀出现在任一出口即失败。

**降级规则**：若某项被证明成本超过收益（如 G1 的全矩阵注入在个别后端不可注入），允许缩减为「核心出口（Rust facade + shell + CLI）全覆盖、SDK 出口单例覆盖」——缩减必须修订本节并说明理由，不允许静默缩小范围。

## 6. Interface deltas

- 无公开 API 变更、无 schema 变更、无配置项新增。
- 新增：`THREAT_MODEL.md`（文档）、`error_redaction_contract`（契约矩阵用例）、脱敏源码门禁（Makefile + CI job）、发布物内容 +1 文件、docs 错误参考页（code 对照表）。
- 文档接线：README 增加 Security 一节（链接 THREAT_MODEL 与 docs/sdk.md 最小权限模板）；docs/index.md 登记。

## 7. Exit gate（仅框架部分；基建项按 §5 各 Phase 判据各自收口）

1. `THREAT_MODEL.md` 与本 spec §2/§3/§4 逐节对应，证据矩阵中每条引用真实存在；
2. G4 最小接线完成（制品含 THREAT_MODEL.md 的断言通过）；
3. README/docs 索引同步；
4. 本 spec 转 Implemented，且自该时刻起新代码必须遵守 R1..R10——Phase B/C 的门禁未建成前由 review 强制，建成后由 CI 强制。

## 8. 决策记录

- **D1 · THREAT_MODEL.md 放仓库根**：它是发布物与用户评估入口，不是内部文档（just-bash 同位置）。`SECURITY.md`（漏洞上报通道）不在本 spec 范围——0.1 用 GitHub Security Advisories 默认通道即可，需要时单独一行文件。
- **D2 · 脱敏用「注入测试 + 源码 lint」双层而非类型层**：曾评估用 newtype 把「已脱敏消息」编码进类型系统（`SanitizedMessage`），结论是不做——`FsError::new` 的调用点遍布六个 crate，类型改造收益小于侵入；注入测试（G1）直接验证行为，lint（G2）覆盖增量代码路径。
- **D3 · 不定义网络面威胁**：HTTP server 已 DEFER（spike-http-server-evaluation）；THREAT_MODEL 只留占位节，届时按该 memo 的 GO 触发条件重启评估。
- **D4 · 不做形式化/外部审计承诺**：本体系是自证契约 + 机械门禁；第三方安全审计是发布渠道成熟后的运维动作，不写进代码承诺。
- **D6 · 框架先行、实现渐进（owner 复审 2026-08-22）**：安全策略的框架（威胁模型 + R1..R10 + 分层哲学）必须在第一天成文并对新代码有约束力；门禁与测试基建按 §5 的 Phase 独立排期、随业务补足。本 spec 的完成定义只到框架——防止「等所有门禁建好才算有安全策略」的把框架无限后移。
- **D5 · 严格度三层哲学（owner 复审 2026-08-22 已拍板）**：安全边界「薄而硬」——Tier 0 红线硬拒绝且 agent 正常工作永不触碰；Tier 1 策略拒绝必须满足 R10 教学要求；Tier 2 宽容区登记制。灰区复审结论：`head/tail -n 0` 与路径尾部斜杠放宽入 Tier 2（前者修订 0009 INV-3、后者修订 0001/0009 路径边界与 parity fixture，均为独立实施项）；空 grep pattern 保持 Tier 1 拒绝但 hint 必须教学（GNU 语义对照 + 纠正动作）。本 spec 不回写历史 spec 结论，只登记决定与落地路径。

## 9. Cross-references

- ← [0001-holtfs-design](./0001-holtfs-design.md) §10（最小权限、安全模型承诺）与附录 A（本体系出处）
- ← [0009-agent-output-integrity-design](./0009-agent-output-integrity-design.md)（R7 的完整定义）、[0011 验证计划](./0011-agent-output-integrity-verification-plan.md)
- ← [spike-http-server-evaluation](../../docs/research/spike-http-server-evaluation.md)（S4：网络面占位）
- ← [ADR-0001](../../docs/adr/0001-library-not-mount.md)（能力沙箱定位）、[ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)（R5 的字段级边界与 fail-closed 门禁；现行决策，承接并收紧 [ADR-0010](../../docs/adr/0010-logical-contract-physical-layout.md)，后者 supersede 了 schema 级的 [ADR-0003](../../docs/adr/0003-table-ownership-boundary.md)）、[ADR-0009](../../docs/adr/0009-native-binding-generated-unsafe-boundary.md)（R9 的例外边界）
- ← [9000 backlog](./9000-deferred-findings-review.md)（D-005/D-009 等「已知例外」是本契约的登记先例）
