# 0015 — 原生 OSS adapter 与 typed ObjectLocator（设计）

> 状态：Implemented（2026-08-25：locator port、OssAdapter、配置贯穿、矩阵 oss 列全部落地并通过验证）
> 上游：[0001-holtfs-design](./0001-holtfs-design.md) §12 P6（「原生 OSS adapter 与 typed object locator」）
> 依据调研：[docs/research/study-legacy-workspace-native-oss-integration.md](../../docs/research/study-legacy-workspace-native-oss-integration.md) §8（本 spec 把其中的建议固化为决策；下文简称 study）
> 同族决策：[ADR-0010](../../docs/adr/0010-logical-contract-physical-layout.md) / [ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)——0014 绑定的是 DB 侧物理命名，本 spec 绑定的是对象存储侧物理命名。

## 0. TL;DR

- storage port 的对象 key 从裸 `&str` 收紧为 **`&ObjectLocator`**（`Managed` / `Borrowed` 二分；core 由 revision 行的 `content_ownership` 重建，**禁止按字符串前缀猜所有权**）。这是 `StorageAdapter` 的 breaking 变更，0.x 阶段接受，不走过渡期。
- 新增原生 **`OssAdapter`**（阿里云 OSS），基于 OpenDAL `services-oss`（pin `0.58.2`）：双 endpoint（内网 server 请求 / 公网 presign）、virtual-hosted addressing、可选 STS `security_token`。**不再把 OSS 当 S3**——S3 adapter 不引入任何 OSS 兼容开关。
- `StorageBackend::Oss(OssConfig)` 贯穿 facade / CLI YAML / FFI / Go / Node / Python，secret、token、presigned query 全程脱敏。
- 兼容修复：S3 adapter 的 `Borrowed` locator 不再叠加 `prefix`（此前 borrowed adopt + 非空 prefix 的读取必然错位——bug 修复，非沉默语义变更）。
- 契约矩阵 storage 维扩为 `{memory, local, s3, oss}`；OSS 列用**真实凭证**（CI secret），无凭证环境显式跳过，locator 映射与错误分类由单测兜底。

## 1. 背景与问题

### 1.1 为什么不能继续把 OSS 当 S3（study §8.1 结论固化）

现有 S3 adapter 基于 `object_store::aws`，全局套用 SigV4、region、path-style 假设。阿里云官方兼容表明确记录了请求风格（OSS 原生要求 virtual-hosted 域名）、ACL、ETag、restore 等差异。继续加兼容开关会让 OSS policy 渗入 S3 adapter 的签名路径，且无法自然表达「内网 endpoint 走服务端请求、公网 endpoint 生成 presign」这一宿主真实诉求（BFF 在 VPC 内读写、浏览器经公网直传）。决策：**S3 adapter 保持服务 AWS / R2 / MinIO / Supabase Storage；新增独立 OSS adapter**。二者只共享 `StorageAdapter` port，不共享签名 policy。

### 1.2 裸字符串 key 的三个已证实问题

1. **borrowed 错位（今天是坏的）**：`S3Adapter::full_key` 对**所有** key 无条件叠加配置 `prefix`。borrowed adopt 的既有对象位于 prefix 之外，读取被解析为 `<prefix>/<borrowed_key>`——必然 404 或读到错误对象。
2. **所有权靠猜**：`content/` 前缀既是内容寻址约定又被当作 ownership 判别。presign / delete / copy 边界没有任何类型保证阻止「对 borrowed 对象签发 delete」——目前只靠 core 自觉。
3. **managed_prefix 无法表达**：OSS 需要「新写入落在 HoltFS 专用 prefix、存量对象留在原 prefix」的双区模型；裸字符串 + 单 prefix 的配置形状表达不了，operator `root` 设为 managed prefix 又会让 borrowed 对象不可读（study §8.3）。

## 2. 设计

### 2.1 `ObjectLocator`（core 领域类型）

```rust
/// 对象在存储后端的定位符。core 由 revision 的 content_ownership 重建，
/// 调用方与 adapter 都不得按字符串前缀猜测所有权。
pub enum ObjectLocator {
    /// HoltFS 管理的逻辑 key（`content/<sha256>` 或 `staging/<ws>/<upload-id>`）；
    /// adapter 负责叠加后端前缀。
    Managed { logical_key: String },
    /// 宿主 bucket 内既有对象的原始 key（borrowed adopt）；adapter 永不叠加前缀，
    /// 永不 delete（见 §2.4）。
    Borrowed { object_key: String },
}
```

- **构造即校验**（reject, don't sanitize）：`Managed` 的逻辑 key 必须以保留前缀 `content/` 或 `staging/` 开头；`Borrowed` 的 key 禁止保留前缀（与 adopt 既有校验同一规则，types.rs 已钉）。两类 key 都复用既有 `validate_object_key` 的路径字符规则。
- **port 签名**：`put` / `get` / `head` / `get_stream` / `delete` / `presign_get` / `presign_put` 改收 `&ObjectLocator`；`copy(from: &ObjectLocator, to: &ObjectLocator)`。全部无泛型——object-safety 不变量（红线 8）不受影响，既有编译期断言继续钉死。
- **`list` / `list_stream` 不扩 locator**：列举语义定义为「managed 命名空间内、逻辑前缀」——唯一消费者是孤儿 GC，borrowed 对象永不被列举。`ObjectInfo.key` 返回**逻辑 key**（剥离后端前缀，不泄漏物理前缀；S3 已有 `logical_s3_key` 先行例）。
- core 调用点重建规则：`content_ownership == Managed → Managed(content_key)`；`Borrowed → Borrowed(content_key)`。`content_ownership` 随每次 revision 读取返回（`Revision.content_ownership`），无需新增查询。inline revision 不触 storage，无 locator。

### 2.2 物理 key 映射（各 adapter）

| adapter | `Managed(content/abc)` | `Borrowed(prod/a.png)` |
|---|---|---|
| S3 | `<prefix>/content/abc`（prefix 空则原样） | `prod/a.png`（**修复点**） |
| LocalFs | `<root>/content/abc` | `<root>/prod/a.png`（borrowed 不得逃逸 root，既有路径校验） |
| Memory | `content/abc`（单命名空间） | `prod/a.png` |
| OSS | `<managed_prefix>/content/abc` | `prod/a.png` |

LocalFs / Memory 没有独立 managed prefix 概念：root 即命名空间，borrowed adopt 的对象本来就必须在 root 内。映射函数是各 adapter 内唯一的 key 组装点，`list` 返回时反向剥离，两处成对出现并有单测。

### 2.3 `OssAdapter`（OpenDAL `services-oss`）

**依赖**：`opendal = { version = "0.58.2", default-features = false, features = ["services-oss"] }`。0.58 起 services 拆分为独立 crate（facade feature 引用等效）；MSRV 1.91 ≤ 本仓库 pin 的 1.95.0。OpenDAL 类型**不泄漏**出 `holtfs-storage`（与其他 adapter 同一纪律：port 只讲 core 类型）。

**配置**（`OssConfig`，`#[non_exhaustive]` + TypedBuilder + serde，与 `S3Config` 同形）：

| 字段 | 说明 |
|---|---|
| `endpoint` | 服务端请求 endpoint（宿主 BFF 在内网时给 internal endpoint） |
| `presign_endpoint` | 生成 presign URL 的 endpoint（浏览器可达公网）；缺省回落 `endpoint` |
| `bucket` | bucket 名 |
| `access_key_id` / `access_key_secret` | 长期 AK/SK（secret 的 `Debug` 脱敏） |
| `security_token` | 可选 STS 临时 token（`Debug` 脱敏）。长驻进程推荐改用环境变量 / `role_arn` / OIDC 由 OpenDAL 内建刷新——**不要把即将过期的 token 固化进 client 生命周期**（文档写明） |
| `managed_prefix` | managed 对象的物理前缀，默认 `holtfs` |
| `addressing_style` | `virtual`（默认，OSS 原生要求）/ `path` / `cname` |
| `presign_addressing_style` | 同上，缺省回落 `addressing_style` |

**port 方法映射**（study §8.4 收敛版）：

| `StorageAdapter` | OpenDAL | 约束 |
|---|---|---|
| `put` | `write_with(..).content_type(mime)` | 覆盖语义与其他 adapter 一致 |
| `get` | `read_with(..).range(..)` | 先按 size/range 上界 bound，不超限聚合（port 既有契约） |
| `head` | `stat` | 不下载正文 |
| `get_stream` | streaming reader | chunk 错误映射为结构化 backend 错误 |
| `list_stream` | lister | 流式分页；返回逻辑 key，剥离 `managed_prefix` |
| `copy` | `copy` | 只用于 finalize（managed staging → managed content），见 §2.4 |
| `presign_get` | `presign_read` | 经 `presign_endpoint`；TTL 上限校验在 core 既有 |
| `presign_put` | `presign_write` | 只授权单个 managed staging key |
| `delete` | `delete` | `Borrowed` 一律拒绝（§2.4） |

**不用 rename**：对象存储 rename 本质是 copy+delete；HoltFS 的目录与 basename 是 DB 元数据，文件 `mv` 只改库不碰对象（study 红线重述）。

**错误映射**：`opendal::ErrorKind` → 稳定粗粒度文案（`NotFound` → `not_found`；其余 → `backend` + 固定分类短语）。原始 `Display` 可能携带 endpoint / bucket / 签名 query，**不得进入 agent 面向消息**——与 `s3_error_kind` 同一纪律，过 error-redaction-lint。403 / 404 / 签名错误 / 过期 URL / 网络超时分别落到既有 `FsError` 分类（`backend` / `not_found` / `backend`，retryable 标注沿用既有后端错误约定）。

### 2.4 locator 约束（端口防线，defense in depth）

core 已经只做正确的事（GC 只列 managed、finalize 只 copy managed、request_upload 只签发 staging key），但 adapter 层再钉一道，**不依赖调用方自觉**：

| 方法 | `Managed` | `Borrowed` |
|---|---|---|
| `delete` | 允许 | **结构化 `invalid_input`**（constraint=`borrowed_object_immutable`） |
| `copy` | 仅 `Managed → Managed` | 任一侧为 `Borrowed` → `invalid_input` |
| `presign_put` | 仅 `staging/` 逻辑 key | `invalid_input` |
| `presign_get` | 允许 | 允许（borrowed 读是 adopt 的正当路径） |
| `put` / `get` / `head` / `get_stream` | 允许 | 只读操作允许；`put(Borrowed)` → `invalid_input` |

约束在四个 adapter 各自实现（不靠 core 单方面），契约矩阵行为套件新增对应用例。

### 2.5 兼容策略（study 要求的显式定义）

- **唯一行为变化**：`StorageBackend::S3` 下 `Borrowed` key 不再叠加 `prefix`。此前 borrowed adopt + 非空 prefix 的读取必然错位（bug），不存在「依赖错位行为」的合法用法；CHANGELOG 与 release note 写明为 bug fix。
- `Managed` 映射不变 → 存量 managed 数据零迁移。
- `StorageBackend::S3` 文档覆盖面改为「AWS / R2 / MinIO / Supabase Storage」，不再列 OSS；已用 S3 兼容层接 OSS 的配置**继续工作**（S3 adapter 不删任何行为），新文档引导迁 `kind: "oss"`。
- SDK 配置 schema 新增 `kind: "oss"` 变体；既有配置无需变更。

### 2.6 配置贯穿与脱敏

- 链路：`StorageBackend::Oss` → facade `open` → CLI `holtfs.yaml` → FFI JSON config → Go / Node / Python DTO（parity fixture 加 oss 变体序列化往返）。
- 脱敏：`access_key_secret`、`security_token` 的 `Debug` 红acted；presign URL 不进 `Debug` / 日志 / 错误消息（既有纪律延伸）。
- `holtfs doctor` storage probe 覆盖 oss（head / list / presign 能力经 locator 路径，managed staging 探针对象即用即删）。
- RAM policy 文档（doctor 输出与 skill 文档引用）：managed prefix 全动词（GET/HEAD/PUT/LIST/DELETE/COPY）；borrowed prefixes 只读（GET/HEAD/LIST），**默认无 DELETE**——与 §2.4 adapter 防线互证（任何一层失守都不致删除宿主对象）。

## 3. 验证要点

- locator 构造/校验单测：保留前缀边界、非法字符、`Borrowed` 拒绝 delete/copy/put/presign_put（四 adapter 参数化）。
- 各 adapter 物理映射单测：prefix 空/非空 × Managed/Borrowed 全组合；`list` 逻辑 key 剥离。
- **契约矩阵**（红线 5）：storage 维加 `oss` → `db{sqlite, pg(+bound)} × storage{memory, local, s3, oss}` 行为套件参数化全跑。OSS 列在无凭证环境显式跳过（log 说明），CI 以 secret 注入真实 OSS：internal + public endpoint 双通道、permanent AK/SK 与 STS 两组凭证各跑一遍。
- 新增回归用例（不依赖 OSS 凭证）：S3 prefix 非空 + borrowed adopt 读回（§2.5 修复钉死）。
- 真实 OSS smoke（凭证化清单）：put/get/range/stream/list/copy/delete；presign GET/PUT 经公网 endpoint 可达；borrowed key 不加 managed prefix 且 GC 不删；managed 列举不泄漏物理前缀；403/404/签名错误/过期 URL/超时 → 稳定 `FsError`。
- SDK parity：oss config 序列化往返四语言一致。

## 4. 决策记录

- **D1 · locator 进 port（breaking），不要字符串约定**：所有权是安全性质（borrowed 不可删），类型边界是唯一不可绕过的防线；「文档约定 core 会传对 key」在 adapter 第二实现者（OSS）出现时必然磨损。0.x 接受 breaking，不做 deprecation 过渡（AGENTS.md：不留 deprecated 代码）。
- **D2 · OpenDAL 而非自研签名、而非 S3 兼容开关**：签名 policy 不渗入 S3 adapter；不自持加密/签名实现面（自研 OSS 签名是纯负债）；OpenDAL 原生 OSS service 覆盖 port 全部方法含双 endpoint presign。版本 pin `0.58.2`，升级走 dependabot + 契约矩阵。**考虑过统一到 OpenDAL 单栈**（其 `services-s3` 成熟、presign/path-style 齐全，可替掉 object_store）：收益是单一错误分类与升级节奏，但 S3 adapter 当前全绿且有九组合矩阵钉着，重写对宿主零新增能力——留作后续独立 spike（先用 `services-s3` 对 MinIO 跑契约矩阵验证行为等价再谈替换）。locator 抽象使该替换变便宜：adapter 在 port 后面，换实现不动 core。
- **D3 · 双 endpoint 与 addressing style 是一等配置**：internal/public 分离是 OSS 宿主的常态部署形态（VPC 内网读写 + 公网直传），不是 workaround；配置模型直接表达，不留「给 endpoint 加注释说明哪个用于 presign」的缝隙。
- **D4 · list 不扩 locator**：列举的唯一消费者是 GC（managed 命名空间），borrowed 永不被列举；为无消费者的面扩类型是 speculative surface。
- **D5 · borrowed 防线钉在 adapter 层**：core 自觉 + adapter 强制双层；`delete` / `copy` / `put` / `presign_put` 对 `Borrowed` 一律结构化拒绝。
- **D6 · OSS 列用真实凭证，不用 emulator**：OSS 无官方 emulator，社区实现签名语义不可信；签名回归必须真实（study §8.5）。无凭证环境跳过该列并以单测覆盖映射/错误分类。

## 5. Non-goals

- integration APIs（`GetNode` / `ReadRevision` / `HistoryPage` / `WalkPage` / mutation receipt / 结构 op CAS 前置 / staging session view）——属 0016 序列，不在本 spec。
- S3 adapter 的任何行为变更（除 §2.5 的 borrowed prefix 修复）。
- OSS bucket 的 versioning / SSE / 生命周期策略管理——宿主 bucket 配置职责；OpenDAL 配置字段保留 seam，不在 `OssConfig` 暴露。
- 多厂商对象存储（GCS / ABS / OSS之外的 S3 兼容）——locator 机制对它们同样适用，但本 spec 只落 OSS；新增后端是后续独立 spec。
- 统一到 OpenDAL 单栈（替换 object_store 的 S3 实现）——见 D2，留后续独立 spike。

## 6. Cross-references

- ← [0001-holtfs-design](./0001-holtfs-design.md) §12 P6、§14 开放问题（adopt 已实现条目）
- ← [docs/research/study-legacy-workspace-native-oss-integration.md](../../docs/research/study-legacy-workspace-native-oss-integration.md) §8（本 spec 的调研底稿）
- ← [ADR-0010](../../docs/adr/0010-logical-contract-physical-layout.md) / [ADR-0011](../../docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)（逻辑契约固定、物理命名可绑的同族决策——DB 侧）
- → 0016（integration APIs，规划中）
