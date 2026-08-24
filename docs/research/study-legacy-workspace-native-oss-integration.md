# Study: 既有 workspace 产品接入 HoltFS：物理 DbLayout 与原生 OSS

Status: Done · Owner: holtfs 团队 · Date: 2026-08-23 · Scope: 架构调研与迁移结论，不是已实现能力声明

> 本文来自一个既有 BFF + PostgreSQL/Supabase + 阿里云 OSS workspace 产品的接入调研。为保持
> HoltFS 独立发布，文中只保留可复用的系统形态、证据和结论，不包含宿主代号、私有仓库路径、
> 环境地址或业务密钥。涉及 HoltFS 公共契约的建议，实施前仍须进入 `specs/feat/` 或
> `specs/schema/`，不能仅凭本 memo 改变现有行为。

## 1. 研究问题

这次调研要同时回答七个问题：

1. 一个已经有文件表、revision、Agent 工具、Asset 和 Canvas 投影的产品，如何让 HoltFS 成为文件
   唯一真相源，而不是再造一套同步副本？
2. 文件字节实际位于阿里云 OSS 时，HoltFS 是否应该继续走 S3 兼容层？
3. Asset 是否能像普通文件一样被 `ls`、`mv`、rename、delete 和 restore？
4. Asset 的业务名称、文件名、路径和稳定身份分别由谁拥有？
5. HoltFS 是否应该要求固定的 schema/table/column 名，还是可以把逻辑契约绑定到宿主既有表？
6. 宿主业务表如何直接引用文件节点，是否需要额外的 file binding 表？
7. 如何原地接管存量文件表并 no-copy 使用 OSS 对象，同时保持故障可恢复、可审计？

## 2. 结论速览

| 议题 | 结论 |
|---|---|
| 文件真相源 | 接管后由 HoltFS 的 node/revision/op-log **逻辑契约**唯一承载；物理上可继续使用宿主既有表，不要求复制到固定表名 |
| DB 布局 | HoltFS 提供 `managed` 与 `bound` 两种 layout：前者使用规范 DDL，后者把逻辑表/列映射到宿主已有的合约兼容表 |
| 字节存储 | Asset/媒体字节放阿里云 OSS；不使用 Supabase Storage；PostgreSQL 只保存元数据与可选的小文本 inline revision |
| OSS 接入 | 新增原生 `StorageBackend::Oss`，使用 OSS 原生签名与 endpoint 语义，不把 OSS 当成 S3 |
| Asset 文件语义 | Asset 对应一个普通 HoltFS file node，因而天然支持 `ls`、`mv`、rename、delete、restore |
| Asset 业务语义 | `Asset.name` 是独立业务名称，允许重名；HoltFS `nodes.name` 是文件 basename；两者不自动同步 |
| 稳定身份 | 文件只用 `node_id`（BFF 对外可继续称 `workspace_file_id`）作稳定身份；路径和 basename 可变 |
| 绑定关系 | 不新增 `workspace_file_bindings`；业务表直接外键引用 `DbLayout` 所绑定的 node/revision 物理表 |
| 同名文件 | 同一目录先尝试原文件名；冲突时才追加由预生成 Asset ID 派生的稳定短 suffix，suffix 只消歧，不是身份 |
| 存量 DB | 默认原地补齐树字段、revision provenance 与约束，保留原 file/revision UUID；不复制既有文件和 revision 行 |
| 存量路径 | 接管时原样保留，包括历史 UUID basename；不要在切换真相源时同时做批量 rename |
| 存量 OSS 对象 | 以 `borrowed` 方式 no-copy adopt；HoltFS GC 永不删除；新写入使用 managed 内容寻址 key |
| BFF 边界 | 文件行为通过 HoltFS SDK；宿主可对绑定表做 FK/只读业务 join，但不能绕过 HoltFS 修改映射字段 |
| 跨边界一致性 | Go SDK 无法共享宿主数据库连接，Asset 与文件创建/删除用持久 operation journal + 幂等补偿，不伪装成原子事务 |
| 上线方式 | 按 workspace 执行 inventory → additive conformance/backfill → bound-layout shadow read → write fence → final validate → flip，不做行复制或长期双写 |

这套设计遵循一个核心拆分：

```text
HoltFS logical contract      = 文件事实、版本、路径和审计
Host physical tables         = 该契约的可配置持久化布局
Aliyun OSS object            = 外部字节，不表达目录和提交状态
Business Asset               = 名称、类型、来源、标签、任务血缘等业务事实
BFF                          = 鉴权、策略、编排、投影和补偿
```

## 3. 调研方法与证据

### 3.1 阅读范围

调研没有只看接口名，而是追踪了五条代表性路径：

1. multipart 上传 → OSS 写入 → 创建文件 revision → 创建 Asset → Canvas 投影；
2. Agent workspace list/read → 语义路径投影 → 内容引用转换 → 当前 turn staged read；
3. batch mutation → revision CAS → rename/delete/restore → change feed；
4. HoltFS Go SDK → FFI → core → PostgreSQL adapter / storage adapter；
5. 存量对象 adopt → ownership 标记 → read URL → orphan GC。

同时核对了以下 HoltFS 事实源：

- [`specs/feat/0001-holtfs-design.md`](../../specs/feat/0001-holtfs-design.md)：文件系统边界、稳定
  `node_id`、revision/CAS、staging 与对象存储模型；
- [`docs/adr/0002-direct-use-not-sync.md`](../adr/0002-direct-use-not-sync.md)：接管命名空间后禁止双真相源；
- [`docs/adr/0003-table-ownership-boundary.md`](../adr/0003-table-ownership-boundary.md)：当前 Accepted 决策固定了
  HoltFS schema 的表所有权；本文提出的 bound layout 会改变该边界，实施前必须用新 ADR supersede，而不能
  静默改写旧 ADR；
- [`docs/adr/0007-db-authority-external-bytes.md`](../adr/0007-db-authority-external-bytes.md)：数据库元数据权威、
  对象存储只承载字节；
- [`specs/schema/0001-contract.md`](../../specs/schema/0001-contract.md)：`nodes`、`revisions`、`op_log`
  的实际 schema 契约；
- `SchemaTables`、PostgreSQL adapter/row decoder、schema doctor：当前只允许替换 schema prefix，物理
  table/column 与 constraint name 仍写死；
- `StorageAdapter`、S3 adapter、lifecycle、PostgreSQL staging 实现以及 Go SDK 当前公开面。

### 3.2 外部资料核验

- 阿里云官方文档明确列出 OSS 与 S3 的兼容差异，包括仅支持 virtual-hosted 访问、ACL、ETag、
  restore 和处理参数差异，不能把“有部分 S3 API”理解为“语义等同 S3”：
  [OSS 与 S3 的兼容差异](https://help.aliyun.com/zh/oss/developer-reference/compatibility-with-amazon-s3)。
- OSS 原生 REST 文档明确 server request 使用 bucket virtual-hosted 域名，签名 URL 支持 GET/PUT：
  [OSS REST request style](https://help.aliyun.com/en/oss/developer-reference/overview-24)。
- 调研时 OpenDAL latest 文档为 0.58.1；其原生 OSS service 声明支持
  stat/read/write/delete/list/copy/rename/presign，
  支持 `security_token`，并能为服务端请求与浏览器 presign 分别配置 internal/public endpoint：
  [OpenDAL OSS service](https://opendal.apache.org/docs/rust/opendal_service_oss/struct.Oss.html)。
- Supabase 的 schema/Data API 暴露与 RLS 是两个独立边界；bound layout 使用既有 exposed table 时，宿主
  必须继续显式管理 schema exposure、GRANT 和 row policy：
  [Securing your Data API](https://supabase.com/docs/guides/api/securing-your-api)。

结论是：HoltFS 的 storage port 形状已经足够表达 OSS，缺的是一个原生 adapter 和正确的 key/凭证
表示，不需要在 core 中加入阿里云业务逻辑。

## 4. 现状画像

### 4.1 已有系统不是“只有一个上传接口”

现有宿主已经形成四层事实：

- legacy file/revision/change 表保存 path、当前 revision、正文或 OSS key；
- Asset 表保存媒体类型、业务名称、来源、血缘和 Canvas 关系；
- BFF 负责 OSS 上传、鉴权、Asset 创建和 workspace mutation；
- Agent 看到的是 BFF 生成的 semantic path，不一定等于内部 canonical path。

所以接入不是把 `PutObject` 替换成 HoltFS `Write`。真正的切换面包含：稳定 ID、历史 revision、
Agent 路径、staging 可见性、Canvas 引用、change feed cursor、删除补偿和存量对象生命周期。

### 4.2 现有语义中应保留的部分

- 文件引用以 UUID 为主，path 只作定位和展示；
- 写入支持 `base_revision_id`，冲突必须显式返回；
- 一组 mutation 要么全部提交，要么全部失败；
- Agent 当前 turn 的 staged 文本可读，正式提交前不应对其他会话可见；
- 上传和生成的 Asset 位于普通 `files/uploads/`、`files/generated/` 树中；
- Asset 有自己的业务名称，Canvas 只投影 Asset，不应成为文件事实源；
- Agent 对二进制资源拿 `asset_ref` 或短期读取能力，不把永久 OSS URL 当身份。

### 4.3 当前试接代码暴露的结构性问题

| 现状 | 后果 | 结论 |
|---|---|---|
| storage 配置固定为 S3 | OSS 被迫走兼容签名和 addressing workaround | 增加原生 OSS backend |
| PostgreSQL adapter 只允许替换 schema 前缀，表名、列名和 row parser 仍固定 | 已有合约兼容表也被迫 rename、copy 或套脆弱 view | 增加逻辑契约到物理表列的声明式 `DbLayout` |
| BFF 直接读取 HoltFS `nodes/revisions/op_log/staging` | SDK 和 schema 私有实现同时成为 BFF 依赖 | 补 SDK，再删除 direct SQL |
| list 用根目录 `Find("*")` 拉全树、内存过滤和分页 | 大 workspace 延迟、内存和完整性语义不可控；目录也丢失 | direct-child `List` + paginated walk |
| HoltFS 分支早于宿主 Agent staging 分支 | 当前 turn read-your-writes 语义消失 | HoltFS 提供 session view，或切换前保留等价 overlay |
| external revision 的历史读取绕过 storage adapter | 配置 prefix、原生 OSS、borrowed key 都可能被错误解析 | 任意 revision read 必须是 SDK 能力 |
| Asset 创建先写文件、后插业务行 | 第二步失败留下不可解释文件 | 持久 operation journal + reconciler |
| Asset 删除先删文件、后删业务行 | 第二步失败留下“已删除 Asset 指向已删文件” | 同一 journal 状态机补偿 |
| HoltFS mutation 后再 best-effort 写业务 change feed | 文件已成功但客户端收到失败，重试可能重复副作用 | `op_log` 为事实，feed 是幂等可重建投影 |
| move/delete/restore staging op 不携带 expected revision | 低于旧写路径的 CAS 保证 | 为结构操作增加显式 precondition |
| Go SDK 上传/读取 helper 仍聚合完整字节 | 大媒体会重复占用 BFF 内存 | presign upload/finalize；下载走 read URL/stream |
| 只有 current object 的 adopt，没有既有表 bound layout | 同库迁移也被误导为复制 node/revision 行 | 同库默认原地绑定；bulk importer 只作跨库 fallback |

## 5. 目标架构与所有权

### 5.1 依赖方向

```text
Frontend / Agent tools
          |
          v
        BFF  ---------------------> business PostgreSQL tables
         |                           (Asset / Canvas / Task / delivery feed)
         |
         +---- HoltFS Go SDK -----> HoltFS DB adapter -----> DbLayout
                    |                                      |
                    |                                      +--> host physical tables
                    +-------------> native OSS adapter --------> Aliyun OSS

logical op_log -- host-owned projector --> business delivery feed
```

规则如下：

1. BFF 是 composition root：先做 workspace/user 授权，再构造绑定 workspace 与 actor 的 HoltFS client。
2. HoltFS 只读取 `DbLayout` 声明的逻辑字段；即使物理表还有 Asset、owner 等扩展列，也不读取或修改。
3. BFF 可以让业务表直接引用 layout 绑定的 node ID，也可以做只读业务 join，但文件 mutation 必须走 SDK。
4. OSS object key 不进入公开文件路径；路径来自 `nodes.parent_id + nodes.name`。
5. `op_log` 是文件操作的 durable fact，业务 change feed 只是可重建 delivery projection。

### 5.2 逻辑契约与物理布局必须分离

HoltFS 应固定 node/revision/op-log 的**逻辑字段、关系和值语义**，而不是固定 PostgreSQL 的 schema、表名
和列名。默认规范 DDL 仍有价值，但它只是开箱即用的 managed profile，不应成为使用 HoltFS 的必要条件。

建议支持两种模式：

```text
managed layout
  HoltFS 以规范名称创建、迁移和验证自己的表

bound layout
  宿主管理物理 DDL
  HoltFS 把逻辑表/字段绑定到已有表/列并验证契约
```

一个 bound layout 可以表示为版本化、强类型配置：

```yaml
database:
  layout:
    mode: bound
    contract_version: 1
    nodes:
      table: public.workspace_files
      columns:
        id: id
        workspace_id: workspace_id
        parent_id: parent_file_id
        name: basename
        kind: node_kind
        current_revision_id: current_revision_id
        deleted_at: deleted_at
        created_at: created_at
        modified_at: updated_at
    revisions:
      table: public.workspace_revisions
      columns:
        id: id
        node_id: file_id
        base_revision_id: base_revision_id
        storage: storage
        content_text: content
        content_key: object_key
        content_hash: content_hash
        size_bytes: size
        mime_type: mime
        status: commit_status
        actor: actor
        created_at: created_at
```

adapter 的 SELECT 必须显式投影并 alias 回 canonical label，例如
`physical.file_id AS node_id`；INSERT/UPDATE 则使用物理列名。core、row decoder、CAS、staging 和 SDK
只看 canonical model。不能继续使用 `SELECT *` 后要求物理列恰好叫 canonical 名称。

binding 的边界必须严格：

- 只允许 schema/table/column **identifier mapping**，所有 identifier 在打开连接前校验并安全 quote；
- 不接受任意 SQL、read expression、write expression 或宿主回调，否则会变成不可验证的 SQL DSL；
- 类型、nullability、FK、同级唯一性、revision immutable、CAS、soft delete、ownership 和 op-log 幂等语义
  仍由逻辑契约固定；名字可变，含义不能变；
- 物理表可以有额外列，但 HoltFS 创建行时未提供的额外列必须 nullable、具有 default/generated 值，或由
  宿主明确的数据库机制填充；不能让隐藏的 `NOT NULL` 列在运行时才使 create 失败；
- `doctor` 按映射后的表/列和约束定义验证，不依赖固定 constraint/index 名；运行时还要检查存量行的
  sibling collision、断裂 revision、current pointer 和缺失 provenance；
- bound layout 的 DDL 与迁移记账由宿主负责；open 依据 layout contract version + catalog/semantic
  validation，不要求宿主伪造 HoltFS `schema_migrations`。managed layout 继续使用 HoltFS 自身 migrations；
- 没有既有宿主表对应的 staging、upload、lease 等协调表可以继续使用 managed 物理表，layout 允许逐表绑定，
  但一次 operation 中涉及的表必须仍处于同一数据库事务域。

当前 [`ADR-0003`](../adr/0003-table-ownership-boundary.md) 要求 fs 表全部位于 HoltFS schema。实现 bound
layout 前必须新增 ADR 将其 supersede，并把边界重述为：**HoltFS 独占映射字段的 mutation authority；宿主
拥有物理 DDL 与未映射业务字段；双方都不能越过声明式 contract。** anchor spec、schema contract、doctor
和数据库契约测试必须在同一组变更中更新。

### 5.3 不变量

- 同一 namespace 的映射字段不允许 legacy RPC 与 HoltFS 同时接受写入；使用同一张物理表不等于允许双写；
- `node_id` 在 move、rename、内容更新、软删除和 restore 中不变；
- `revision_id` 不可变，current revision 只能指向 committed revision；
- 文件 `mv` 只改数据库树，不 copy/delete OSS object；
- managed object 由 HoltFS GC 管，borrowed object 永不由 HoltFS 删除；
- Asset 业务名称不从路径反推，路径也不从 Asset 名称动态重算；
- 成功响应不能隐瞒截断、投影失败或未完成的跨边界步骤。

## 6. 数据模型

### 6.1 不新增 `workspace_file_bindings`

额外 binding 表会复制一个已经存在的 1:1 事实：业务对象持有哪个 HoltFS node。它还会新增绑定行与
Asset 行不同步、绑定行与 node workspace 不一致、删除顺序复杂三种非法状态。因此不采用。

同一个 PostgreSQL 实例中，宿主 migration 直接对 `DbLayout.nodes.table` 指向的物理表建立外键。bound
layout 下这通常就是已经存在的文件表，不需要改表名或先复制到 HoltFS schema：

```sql
-- 伪 SQL：实际目标由 DbLayout 决定。
ALTER TABLE business.assets
  ADD COLUMN workspace_file_id uuid,
  ADD CONSTRAINT assets_workspace_file_fk
    FOREIGN KEY (workspace_file_id)
    REFERENCES public.workspace_files(id)
    ON DELETE SET NULL;
```

如果需要数据库强制“引用的 node 必须属于同一 workspace”，在 bound node table 增加可被引用的复合
唯一键 `(workspace_id, id)`，宿主使用：

```sql
FOREIGN KEY (workspace_id, workspace_file_id)
REFERENCES public.workspace_files(workspace_id, id)
```

这不要求 HoltFS 查询 Asset 等业务字段。node 必须为 `kind='file'` 且未软删除的动态条件
不能由普通 FK 表达，由 BFF 在激活业务记录前校验，并由周期 integrity audit 复核。物理删除不是正常
文件删除路径，所以 `ON DELETE` 只处理运维异常；日常 delete/restore 读取 `nodes.deleted_at`。

同理，Canvas、默认文档、runtime snapshot 等需要持有文件或版本的业务表，应直接引用：

```text
business_record.workspace_file_id  -> DbLayout.nodes.table / logical id
business_record.revision_id        -> DbLayout.revisions.table / logical id
```

既有 file/revision 表就是 bound layout 的物理目标，不再存在“旧表 FK 与新表 FK”两套关系。原 UUID、原
外键和原 revision DAG 都保留；只对同一行原地补齐逻辑字段和约束。只有跨数据库或原表无法满足逻辑契约
时，才退回到保留 UUID 的 bulk import。

Asset 与 file node 的目标关系是 1:1；宿主 schema 应保留部分唯一约束，例如
`UNIQUE (workspace_id, workspace_file_id) WHERE workspace_file_id IS NOT NULL`。迁移中的 legacy Asset
可以暂时为 `NULL`，进入 HoltFS authoritative 状态前必须完成绑定。

### 6.2 Asset、文件名与路径是三个事实

| 字段 | 所有者 | 语义 | 是否随 `mv` 改变 |
|---|---|---|---|
| `Asset.id` | 业务表 | 业务 Asset 身份 | 否 |
| `Asset.name` | 业务表 | 用户可见业务名称/标题，允许重名 | 否 |
| `workspace_file_id` | 业务表 → HoltFS | Asset 对应的稳定 file node | 否 |
| `nodes.name` | HoltFS | 当前文件 basename，目录内唯一 | rename 时改变 |
| `parent_id` | HoltFS | 当前目录位置 | move 时改变 |
| resolved path | HoltFS 计算 | 可浏览地址，不作外键 | move/rename 时改变 |

`Asset.name` 应从 nullable 兼容字段收敛为非空一等列：先按原名称、原 filename 或受控默认值回填，
再增加 `NOT NULL` 与 `CHECK (btrim(name) <> '')`。名称允许重复，不藏在 metadata，也不承担文件唯一性。

例如：

```text
Asset.id        = 8a41c2d9-...
Asset.name      = 首页封面
node.id         = 52a7b6ee-...
node path       = /files/uploads/cover.png
```

执行 `mv /files/uploads/cover.png /files/archive/cover-final.png` 后：

```text
Asset.id        = 8a41c2d9-...       # 不变
Asset.name      = 首页封面            # 不变
node.id         = 52a7b6ee-...       # 不变
node path       = /files/archive/cover-final.png
revision/object = 不变                # 没有 OSS copy
```

因此：

- `PATCH Asset.name` 只改业务名称，不隐式 rename 文件；
- 文件 rename 走 HoltFS `Move`，不隐式修改 `Asset.name`；
- 若 UI 需要“一次同时改标题和文件名”，BFF 明确编排两个动作，并用 operation journal 报告各自状态；
- API 返回中的 `filename` 和 `workspace_path` 应从 HoltFS 即时派生，不在 Asset metadata 中作为第二真相源。

### 6.3 同名冲突的准确规则

“suffix”只解决同一目录不能有两个同名文件，不承担身份作用。BFF 在创建 Asset 前已经预生成
`Asset.id`，所以重试可以得到同一个候选名：

```text
第一次上传 cover.png
  -> /files/uploads/cover.png

第二个不同 Asset 也叫 cover.png，且同目录冲突
  -> /files/uploads/cover__8a41c2d9.png
```

规则应固定为：

1. 清洗后的原 basename 无冲突就原样使用；
2. 冲突才插入 `__<asset_id 前 8 hex>`，保留扩展名；
3. 极端碰撞按 12、16 hex 递增；
4. operation journal 保存最终 path，重试不得重新选号；
5. 稳定身份仍是 `node_id`，不能用 suffix 反查文件。

存量 canonical path 在首次接管中原样保留，包括历史上恒定携带 Asset UUID 的 basename。Agent semantic
path 可以继续在兼容期隐藏旧前缀。等 HoltFS 已成为唯一真相源后，如确有产品价值，再通过普通 rename
逐个清理；不能把路径重写和真相源切换绑成一次迁移。

## 7. Asset 的文件系统行为

### 7.1 `ls`

Asset 是 `kind=file` 的普通 node，不需要专用 `assets ls`。推荐命名空间保持：

```text
/files/uploads/       用户上传
/files/generated/     模型或工具生成
```

`List(path)` 返回目录的直接子节点，包含 directory 和 file；BFF 再按返回的 file `node_id` 批量 overlay
Asset 摘要，例如 `asset_id`、`asset_name`、media type。没有 Asset 绑定的普通文件照常返回。

面向 Agent 的 `workspace_list` 若需要递归结果，不应调用 `Find("*")` 后全量加载。HoltFS 需提供
`WalkPage(path, cursor, limit)`，保证：

- 稳定排序键至少包含 path 与 node ID；
- cursor 明确绑定 workspace、root 和过滤条件；
- 达到限制时返回 `next_cursor`，不能伪装成完整成功；
- list/stat 只读元数据，不读取 OSS 正文。

### 7.2 `mv` 与 rename

- 移动文件：更新目标 node 的 `parent_id` / `name`；
- 移动目录：只更新目录 node，后代 path 在读取时由邻接树解析，不批量更新每个后代；
- `node_id`、current revision、Asset ID 和 content key 均不变；
- `op_log.detail` 必须包含 move 前后的 parent/name 或完整 before/after path，供 change feed、审计和 undo；
- 业务侧若仍保存 path cache，只能把它当可丢弃投影，并按 `node_id` 幂等刷新整个受影响子树。

### 7.3 delete 与 restore

HoltFS soft-delete node；Asset 删除是业务生命周期动作，两者不应互相假装原子：

- “从文件系统删除 Asset 文件”先产生 HoltFS tombstone；业务 Asset 可进入 deleted/deleting 视图；
- “删除 Asset”由 BFF journal 驱动 HoltFS remove，再完成业务 tombstone；
- 普通文件 `rm` 不物理删除 Asset 行；默认 Asset list 隐藏绑定到 deleted node 的记录，`restore` 后自动重现；
- 显式“删除 Asset”可以同时 tombstone 业务行；是否连同业务行 restore 由显式产品动作决定；
- managed 字节只有在不再被任何 live revision、lease、staging/upload 引用且超过 grace period 后才由 GC 删除；
- borrowed 字节始终由宿主保留策略管理。

## 8. HoltFS 原生 OSS adapter

### 8.1 为什么不能继续把 OSS 当 S3

当前 S3 adapter 基于 `object_store::aws`，全局应用 S3 endpoint、region、path-style 和 SigV4 假设。
阿里云官方兼容表明确记录了请求风格、ACL、ETag、restore 和处理能力差异，而 OSS 原生访问要求
virtual-hosted 域名。继续加兼容开关会让 OSS policy 渗入 S3 adapter，且无法自然表达 internal endpoint
与 public presign endpoint 分离。

决策：保留现有 S3 adapter 服务 AWS/R2/MinIO/Supabase Storage；新增独立 OSS adapter。二者只实现
同一个 `StorageAdapter` port，不共享签名 policy。

### 8.2 建议配置

```rust
pub struct OssConfig {
    pub endpoint: String,             // BFF 内网访问 endpoint
    pub presign_endpoint: String,     // 浏览器可达的公网 endpoint
    pub bucket: String,
    pub access_key_id: String,
    pub access_key_secret: SecretString,
    pub security_token: Option<SecretString>,
    pub managed_prefix: String,       // 例如 holtfs/
    pub addressing_style: OssAddressingStyle,
    pub presign_addressing_style: OssAddressingStyle,
}

pub enum StorageBackend {
    S3(S3Config),
    Oss(OssConfig),
    LocalFs { root: String },
    Memory,
}
```

配置需贯穿 facade、CLI YAML、FFI 和各 SDK，所有 `Debug` / error / doctor 输出都要脱敏 secret、token 和
presigned query。`security_token` 用于 STS 临时凭证；长期运行进程更适合由标准 credential loader 或
RAM role 刷新，而不是把即将过期的 token 固化在 client 生命周期内。

OpenDAL 原生 OSS service 能直接提供 read/write/stat/list/copy/delete/presign，并支持 separate
`presign_endpoint`。实现时固定并审查当前稳定版本，不让 BFF 直接依赖 OpenDAL 类型。

### 8.3 managed 与 borrowed key 不能靠字符串猜

存量对象通常位于既有 bucket prefix，新 managed object 应位于 HoltFS 专用 prefix。不能把 OpenDAL
operator 的 `root` 直接设为 managed prefix，否则 no-copy adopt 无法读取 prefix 外的旧对象。

建议把 storage port 的 key 从裸字符串收紧成内部 typed locator：

```rust
pub enum ObjectLocator {
    Managed { logical_key: String },  // content/... 或 staging/...
    Borrowed { object_key: String },  // bucket 内既有原始 key
}
```

原生 OSS adapter 使用 bucket-root operator，并进行如下映射：

| locator | OSS physical key |
|---|---|
| `Managed(content/abc)` | `<managed_prefix>/content/abc` |
| `Managed(staging/u1)` | `<managed_prefix>/staging/u1` |
| `Borrowed(prod/user/a.png)` | `prod/user/a.png` |

`content_ownership` 已存在于 revision metadata，core 能无歧义重建 locator。不要用“是否以 `content/`
开头”猜 ownership，也不要让调用方传绝对 URL。这个类型化边界同时解决当前 S3 prefix 与 borrowed adopt
组合时可能读错 key 的问题；对既有 S3 配置的兼容策略必须在正式 spec 中单独定义。

### 8.4 port 方法映射

| `StorageAdapter` | OpenDAL OSS | 约束 |
|---|---|---|
| `put` | write | 设置 Content-Type；覆盖语义与其他 adapter 一致 |
| `get` | read with range | 先做 size/range bound，不超限聚合 |
| `head` | stat | 不下载正文 |
| `get_stream` | streaming reader | chunk error 映射为结构化 backend error |
| `list_stream` | lister | 流式分页；返回逻辑 locator，不泄漏 managed physical prefix |
| `copy` | copy | 只用于 finalize managed staging，不用于文件 `mv` |
| `presign_get` | presign read | URL 使用 public endpoint，TTL 有上限 |
| `presign_put` | presign write | 只授权单个 managed staging key |
| `delete` | delete | borrowed locator 一律拒绝，managed 才允许 |

原生 service 即使声明 rename 能力，HoltFS 也不应使用它实现文件 rename。对象存储 rename 本质上可能是
copy + delete，而 HoltFS 的目录和 basename 都是数据库元数据。

### 8.5 权限与测试

RAM policy 分两块：

- managed prefix：GET/HEAD/PUT/LIST/DELETE/COPY；
- legacy borrowed prefixes：GET/HEAD/LIST，默认无 DELETE。

adapter contract matrix 扩展为 `db{sqlite,postgres} × storage{memory,local,s3,oss}`。OSS 至少覆盖：

- put/get/head/range/stream/list/copy/delete；
- internal endpoint 服务端请求 + public endpoint presign GET/PUT；
- permanent AK/SK 与 STS security token；
- virtual-hosted addressing；
- borrowed key 不加 managed prefix且 GC 不删；
- managed key 不泄漏 physical prefix；
- 403、404、签名错误、过期 URL 和网络超时映射到稳定 `FsError`；
- 凭证化真实 OSS smoke test。无凭证的单元测试不能替代真实签名回归。

## 9. HoltFS 与 SDK 必须补齐的能力

接入不应靠 BFF 硬编码某套 HoltFS 物理表填洞。以下是切流前置能力：

| 能力 | 用途 | 当前替代为什么不可接受 |
|---|---|---|
| versioned `DbLayout` | 把 canonical table/field role 绑定到宿主物理 identifier | 当前只替换 schema prefix，仍固定表列名 |
| bound-layout doctor | 验证映射、类型、约束、extra-column insertability 与存量行不变量 | 只检查固定名称会把错误推迟到线上 DML |
| `GetNode(node_id, include_deleted)` | 业务表持有稳定 ID 后反查文件 | BFF direct SQL 绑定私有 schema |
| `ReadRevision(node_id, revision_id)` | history/diff/Canvas 固定版本 | 绕过 adapter 直接读 content key 会破坏 prefix/OSS 抽象 |
| `HistoryPage(node_id, cursor, limit)` | 历史版本 API | 全量读取不适合长期 revision 链 |
| `WalkPage(path, cursor, limit)` | workspace 递归列表与 snapshot | `Find("*")` 会超限或全量占内存，且不返回目录 |
| mutation receipt | 返回 `log_id/node_id/revision_id/before/after/replayed` | 按时间戳和 actor 回查 op_log 会串并发或漏事件 |
| structure precondition | move/delete/restore 检查 expected current revision | 不能静默弱化旧 API 的 CAS 语义 |
| staging session view | 同 session/turn read/list staged 内容 | 当前 HoltFS official tree 在 commit 前不可见 |
| bulk import manifest（fallback） | 跨数据库或无法原地合约化时保留 ID、DAG、时间与 ownership | 不应成为同库接管已有表的默认前置 |
| `StorageBackend::Oss` SDK parity | BFF 配置原生 OSS | Go SDK 当前只能选择 S3/local/memory |

这些能力的公共类型必须由 Rust core 单一事实源生成/映射到 SDK；不能在 Go wrapper 重写路径、CAS 或
ownership policy。`DbLayout` 配置同样必须贯穿 facade、CLI、FFI 与 SDK；默认 canonical mapping 保持现有
用户兼容，bound mapping 由宿主显式提供。

mutation receipt 可以是：

```text
operation_id / log_id
node_id
from_revision_id / to_revision_id
before_path / after_path
affected_nodes
replayed
```

shell `exec` 同样要返回本次命令产生的 receipts 或一个可精确关联的 operation scope。以
`started_at + actor` 扫描日志在并发请求下不成立。

## 10. BFF 接入设计

### 10.1 一个 gateway，按 workspace 路由

不要用“只要配置了 HoltFS，所有 workspace 都切换”的全局分支。BFF 维护宿主侧 migration state：

```text
legacy  -> shadow -> fenced -> holtfs
```

`WorkspaceFileGateway` 在鉴权后根据 workspace state 选择 backend。只有 `legacy` 可写旧文件表，只有
`holtfs` 可写 HoltFS；`shadow` 的影子数据只用于比对，不对用户生效。该状态不是 file binding。

### 10.2 文件行为禁止 hardcoded SQL 与 direct mutation

BFF runtime 不应：

- 用硬编码物理表名实现 list/read/history 或文件 mutation；
- 自己解释 `DbLayout`、拼 schema/table/column identifier；
- 直接更新 bound table 中由 HoltFS logical contract 管理的字段；
- 自己解释 external key、managed prefix 或 ownership；
- 在 HoltFS mutation 后手写一个“看起来相同”的 revision/change row。

BFF 可以：

- 通过业务 migration 建立指向 `DbLayout` 物理 node/revision 表的 FK；
- 对绑定表进行受控只读业务 join，例如按 node ID overlay Asset；
- 通过 SDK 读写文件；
- 读取自身的 Asset/Canvas/Task 表；
- 将 SDK receipt 幂等投影到业务 delivery feed。

这保留了“HoltFS 掌握文件 mutation 语义、宿主掌握业务语义”的边界，而不再把边界错误地等同于固定
schema 名。即使 node 物理表含宿主扩展列，HoltFS 也只能触及 layout 声明的 canonical fields。

### 10.3 list/read 的组合顺序

list：

1. BFF 校验 workspace 所有权；
2. SDK `List` 或 `WalkPage` 返回 node metadata；
3. BFF 以 `node_id` 有界批量查询 Asset；
4. 将 `asset_id`、`asset_name`、type 叠加到响应；
5. Agent audience 再执行 semantic/compatibility projection；
6. 返回明确 cursor/has_more。

read：

1. 用 node ID 或 Agent path index 唯一解析 node；
2. 有 session view 时先读 staged revision，否则读 committed/current 或指定 revision；
3. text 才执行持久引用 ↔ Agent 引用转换；
4. 二进制不做 `strings.ToValidUTF8`，返回 `asset_ref`、metadata 或短期 presigned URL；
5. 历史 external revision 也必须走 SDK storage adapter。

### 10.4 change feed 是投影，不是第二事实源

BFF projector 按 HoltFS `log_id` 水位读取 receipt/op log，将文件事件写入业务 delivery feed：

- `operation_id = holtfs.log_id` 唯一，重试 upsert/ignore；
- payload 使用 `node_id`、revision ID 和 before/after path；
- projector 水位持久化；
- 同步投影失败不回滚已经成功的 HoltFS mutation，也不能丢事件；
- API 响应返回文件 mutation 已提交，projection 状态可观测，后台继续收敛；
- 业务消费者不得把 delivery feed 当文件真相源反写 HoltFS。

## 11. Asset 工作流与故障恢复

### 11.1 为什么需要 operation journal，但不需要 binding 表

Go SDK 经 FFI 使用自己的 PostgreSQL 连接，无法加入 BFF 的业务 transaction。跨边界原子性不存在。
持久 operation journal 保存的是“工作进行到哪一步”，不是“Asset 绑定哪个文件”；最终绑定仍直接在
Asset 行的 `workspace_file_id`。

operation 至少包含：

```text
operation_id / idempotency_key
workspace_id / asset_id
kind: create | delete | rename_with_title
desired_path / node_id
state
last_error / attempts / next_retry_at
created_at / updated_at
```

推荐状态机为：

```text
pending -> fs_committed -> business_committed -> projected -> completed
             |                    |
             +---- retryable -----+

任一步发现不可修复的输入或权限错误 -> failed_terminal
```

`retryable` 必须保留最后一个成功 checkpoint，不回退已经权威提交的 HoltFS 事实。BFF 的公开 list/read
对尚未到 `business_committed` 的 create node 做 pending 过滤，对 delete operation 做 deleting 投影，避免
把短暂跨边界窗口误报成最终状态；维护接口仍能按 operation/node ID 检查真实进度。

### 11.2 新上传 Asset（managed）

```text
Tx A: 创建 create operation（预生成 asset_id、业务 name、最终候选 path）
  -> HoltFS RequestUpload(expected hash/size/mime)
  -> 浏览器或 BFF 流式 PUT 到 managed staging key
  -> HoltFS FinalizeUpload（校验后 copy 到 content-addressed key，提交 node/revision/op_log）
Tx B: 插入 Asset(workspace_file_id=node_id, name=业务名称)，operation=completed
  -> Canvas/outbox 投影
```

关键点：

- BFF 不应把大 multipart 同时完整读入内存两次；浏览器优先直传，服务端接收时可先 spool/hash 再上传；
- `FinalizeUpload` 的 DB commit 是文件对外可见点；
- Tx B 失败时 operation 保存 node ID，reconciler 重试业务插入，不重复创建文件；
- Canvas 投影失败进入 outbox 重试，不用 warn 后永久丢失。

### 11.3 已经位于 OSS 的生成结果或存量对象（borrowed）

```text
Tx A: create operation
  -> HoltFS Adopt(path, borrowed object locator, Verify 或 Declare)
Tx B: 插入/激活 Asset 直连 node_id，operation=completed
```

大规模迁移可以对可信 hash + size 使用 Declare，并异步抽样/全量 Verify；缺少可信 digest 时必须 Verify。
adopt 不 copy object。新生成流程若能从一开始经 HoltFS managed upload，则不要继续制造 borrowed 对象。

### 11.4 删除 Asset

```text
Tx A: 创建 delete operation；Asset 仍可被定位但标记 deleting
  -> HoltFS Remove(node_id, expected revision)
Tx B: 业务 Asset tombstone/delete；operation=completed
```

重试规则：已删除 node 和已删除 Asset 都按幂等成功处理。若 HoltFS 删除失败，Asset 仍保持可恢复状态；
若 Tx B 失败，reconciler 依据 operation 的 node ID 完成业务侧收尾。

### 11.5 rename / move

普通文件 rename 或目录 move 只有一个 HoltFS mutation，不需要 Asset journal，因为业务绑定和业务名称都
不变。只有 UI 明确要求同时更改 `Asset.name` 时，才使用两步 operation 并分别报告文件与业务状态。

## 12. 存量迁移

### 12.1 先区分两种迁移

```text
同一 PostgreSQL，既有表可补齐逻辑契约
  -> in-place schema adoption + bound layout（默认）

跨数据库、既有表不可修改或语义无法收敛
  -> manifest bulk import（fallback）
```

“不复制”也要区分两层：

- **DB no-copy**：既有 file/revision 行留在原物理表，保留 ID、FK、历史链和 created_at；
- **OSS no-copy**：external revision 继续引用原 bucket key，标记 borrowed，不执行 GET→PUT 或 CopyObject。

同库接管不能因为 HoltFS 当前固定表名，就默认创建第二套 nodes/revisions 再复制行。物理命名是 adapter
机制，node/revision 语义才是契约。

### 12.2 前置条件

在迁移任何 workspace 前，必须先交付：

1. 新 ADR、logical schema contract、`managed`/`bound DbLayout` 与 bound-layout doctor；
2. 原生 OSS adapter 及真实 OSS contract smoke；
3. Go SDK 的 layout/OSS 配置、ID/revision/page/receipt 能力；
4. BFF per-workspace backend state、operation journal、projector 和 reconciler；
5. 宿主 additive DDL/backfill、RLS/grant、extra-column insertability 与 FK 方案；
6. inventory、shadow comparator、write fence、final validator 与 cutover marker。

bulk importer 不是同库切流前置；只有命中 fallback 条件才要求。没有上述能力时继续完善 BFF hardcoded
SQL 试接只会扩大临时实现面。

### 12.3 原地合约化

宿主 migration 保留既有物理表与主键，按逻辑角色补齐结构：

| 逻辑对象 | 原地处理 |
|---|---|
| node | 原 file 行保留 `id/workspace_id/current_revision_id/deleted_at/created_at`；增加或绑定 `parent_id/name/kind/modified_at` |
| directory | 从 canonical flat path 生成缺失目录行；目录 ID 由 workspace + canonical path 确定性生成，保证重跑一致 |
| revision | 原 revision 行保留 `id/base_revision_id/created_at`；增加或绑定 storage/content/hash/size/mime/status/actor 字段 |
| revision provenance | 对每个 revision 补齐 integrity/ownership；可以使用宿主既有表，也可以绑定到新建的 managed sidecar |
| op log | 旧 change 表只有完全满足 append-only、幂等和 op 语义时才绑定；否则保留为历史并新建空 logical op log |
| staging/upload/lease | 没有合约兼容宿主表时使用 HoltFS managed tables，不要求业务系统预先拥有对应概念 |

实施顺序使用 additive-first：先加 nullable/defaulted 字段和索引，回填并验证，再收紧 `NOT NULL`、CHECK、
FK 和 sibling uniqueness。现有 flat `path` 可以在迁移窗口内保留为 legacy 读取字段，但 HoltFS 激活后只能
是可丢弃兼容投影，不能与 `parent_id + name` 同时成为权威。目录 move 不应靠批量重写所有后代 path。

物理表的业务扩展列不会自动成为 HoltFS API。若存在 HoltFS insert 不提供的额外 `NOT NULL` 列，宿主必须
在 flip 前把它们改为 nullable/default/generated，或提供可验证的数据库填充机制。`doctor` 应在 dry-run
阶段报告具体 table/column，而不是等第一次 create 才暴露错误。

### 12.4 存量 OSS revision 的 borrowed no-copy

bound migration 不对每个旧文件调用 `Adopt()`，因为 `Adopt()` 会新建 node/current revision，反而丢失原
ID 和历史关系。迁移只原地补足 revision 的逻辑字段：

```text
storage          = external
content_key      = 原 OSS bucket key（不是 URL，不改 key）
content_hash     = 原可信 digest
size_bytes       = 原 size
mime_type        = 原 mime
status           = committed
integrity_status = declared 或 verified
content_ownership= borrowed
```

可信 digest/size 可以先标记 `declared`，无需为迁移下载全部对象；缺少可信 digest 时才流式 Verify。后台可
按风险抽样或全量把 declared 提升为 verified。native OSS adapter 必须按 borrowed locator 读取 bucket 内
原始 key，不附加 managed prefix；HoltFS GC 和业务 cleaner 都不得删除 borrowed key。

inline 历史 revision 保持 inline；新写入一律按当前 managed policy 产生新 revision。以后若要把 borrowed
对象转为 managed，必须通过显式 promote 操作复制字节并创建新 revision，不能在初次接管中偷偷搬迁。

### 12.5 历史 change log

revision 历史已经留在原表，不存在“导入 revision 历史”这一步。旧 delivery/change rows 可以作为只读
历史归档保留，并在保留期内由 BFF 合并读；新写入只进入 bound 或 managed logical op log。不要为了迁移
而给 HoltFS op enum 塞一个含糊的 `sync`，也不要让旧 change writer 在 flip 后继续写映射字段。

若产品必须拥有一条连续 cursor，迁移工具生成明确 cutover marker，记录 legacy 最终 cursor 与 HoltFS
首个 log watermark；BFF cursor 编码版本后按 marker 路由，不能只比较两个独立时钟。

### 12.6 分阶段切换

全局 DDL additive 部分只执行一次，数据检查和切流按 workspace 执行：

1. **Inventory/dry-run**：统计 files/revisions/assets/object keys；检查非法 path、重复 active path、断裂
   FK、revision cycle、缺失 logical field 和不可填充的 extra NOT NULL column；
2. **Additive conformance**：增加物理字段、sidecar/协调表、索引和尚未 validate 的约束，不改主键和业务 FK；
3. **Initial backfill**：原地填充 basename/parent/kind、目录行、revision locator 和 provenance；不复制
   file/revision 行，不复制 OSS object；
4. **Bound shadow read**：HoltFS 用 `DbLayout` 读取同一批物理行，与 legacy path→ID、current revision、
   hash/size/mime、Asset→node 和抽样正文比较；迁移窗口需要追增量时使用短期、可删除的 transition
   projector，禁止演变为长期双写；
5. **Write fence**：短时拒绝该 workspace 的 legacy 新写，记录最终 cursor；
6. **Final reconcile/validate**：处理初次 backfill 后的增量，验证映射、parent/cycle/sibling、current pointer、
   provenance、RLS/grant、OSS locator 和所有约束；
7. **Flip**：backend state 原子改为 `holtfs`，解除 fence，同时禁用旧 mutation RPC/trigger；
8. **Observe**：监控 read/list mismatch、projection lag、journal backlog、OSS error、CAS conflict 和 layout drift；
9. **Retire**：保留期后移除 legacy path writer、废弃字段和 transition projector；原业务 FK 与 borrowed OSS
   对象继续保留。

### 12.7 bulk import fallback

只有跨数据库、原表不可修改或数据语义无法原地收敛时才使用版本化 manifest importer。它必须保留
file/revision ID、base DAG、created_at、current pointer 与 borrowed ownership，并以确定性目录 ID 保证
重跑幂等。单个 `Adopt()` 仍不能替代该 fallback importer。

### 12.8 回滚边界

- shadow 与 fenced 阶段尚未接受 HoltFS 新写，可以关闭 bound read，继续由 legacy writer 使用同一物理表；
- flip 后一旦 HoltFS 接受新写，旧 path 等兼容字段可能已不再同步，不能只切 flag 回 legacy；
- flip 后的恢复策略是向前修复，或先运行经过演练的 reverse projection/export 再切回；
- 因此首批 workspace 要小、可人工核验，且 layout doctor、final validate 与切流门禁必须自动化。

## 13. 一致性与故障矩阵

| 失败点 | 权威状态 | 恢复动作 |
|---|---|---|
| OSS staging PUT 失败 | upload request + operation pending | 续传/重试；过期 lease 后清理 |
| finalize 前校验失败 | official tree 未变化 | 标记失败，保留结构化 hash/size 原因 |
| finalize DB commit 失败 | managed content 可能孤儿，文件不可见 | grace + GC；operation 重试 |
| 文件创建成功、Asset Tx 失败 | HoltFS node/revision 已权威 | journal 以 node ID 重试业务插入 |
| Asset delete journal 成功、Remove 失败 | Asset 仍存在/deleting，文件仍可读 | 重试 HoltFS remove |
| Remove 成功、业务 delete 失败 | node tombstoned，Asset 操作未完成 | journal 完成业务 tombstone |
| change feed 投影失败 | logical op log 已保存事实 | projector 由 log watermark 重建 |
| BFF 超时但 HoltFS 已提交 | idempotency key 对应首次 receipt | 重试返回 replay receipt，不重复写 |
| borrowed object 丢失 | revision 仍存在但 read 失败 | integrity alert；HoltFS 不伪造空内容 |
| managed GC 部分 delete 失败 | DB 文件事实不受影响 | report 精确列失败 key，下轮重试 |

## 14. 安全、性能与可观测性

### 14.1 安全

- managed layout 默认放在不暴露给 Data API 的 schema；bound table 若位于 exposed schema，宿主继续负责
  RLS、GRANT 与 Data API 暴露策略，layout 配置本身不改变权限；
- BFF 先验证 user/workspace，再构造绑定 workspace 的 client；不能接受普通请求自选 layout、schema、表或列；
- 所有 layout identifier 严格校验并 quote，日志只记录 layout fingerprint，不回显数据库凭证；
- HoltFS 连接只获得映射字段所需权限，浏览器角色不得直接 mutation 这些字段；
- Asset 外键校验不能替代授权；`node_id` 是身份，不是 capability；
- OSS permanent key、STS token、internal endpoint 和 presigned query 全部脱敏；
- presigned URL TTL 有上限，PUT 只指向单个 staging key；
- path、glob、cursor 和 object key 在边界严格验证，不修复含糊输入；
- borrowed prefix 默认只读，managed prefix 最小权限写；
- 现有业务 OSS cleaner 必须理解 borrowed ownership，不能绕过 revision retention 删除对象。

### 14.2 性能

- `ls`/stat 不触碰 OSS；
- direct-child list 用 `parent_id` 索引，递归 walk 在 DB 分页；
- Asset overlay 以 page 内 node IDs 有界批量读取，避免超长 PostgREST `in.(...)` URL；
- 大媒体用 presign，不穿过 FFI 字节数组；
- file `mv` 是单 node metadata update，与媒体大小无关；
- `DbLayout` 在 client open 时解析并缓存；正常请求不重复查询 catalog，也不在热路径解释配置；
- 同库接管不复制 file/revision 行，迁移 I/O 只来自原地 backfill、目录行与 provenance sidecar；
- external grep 不应假装等价于 inline SQL grep；需要搜索索引时作为独立产品能力设计并测量；
- migration Declare/Verify 比例由可信 digest 覆盖率决定，不能默认下载全部 TB 对象后再切流。

### 14.3 可观测性

至少记录：

```text
workspace backend state
DB layout mode/fingerprint and last doctor result
HoltFS operation/log ID and replayed
operation journal state/age/attempts
projector watermark and lag
managed vs borrowed revision/object counts
OSS operation/error kind/latency（不含 URL/query）
list page size/has_more
migration compare mismatch by category
```

## 15. 实施顺序与退出门禁

### Phase A — HoltFS logical contract 与 DB layout

- 新 ADR supersede 固定 schema/table ownership 决策；
- 把 canonical schema contract 与 canonical managed DDL 分离；
- versioned typed `DbLayout`，覆盖 table/column mapping 与 managed/bound 组合；
- PostgreSQL SQL builder 使用显式 canonical projection，删除 `SELECT *` 和字段名硬编码；
- bound-layout doctor 按物理映射检查类型、约束、extra columns 和存量行；
- facade/CLI/FFI/SDK layout 配置 parity；
- canonical layout 与 renamed table/column layout 跑同一数据库契约套件。

退出门禁：同一组 create/read/write/list/move/delete/restore/staging/op-log 测试在 canonical 与 bound fixture
行为一致；非法 identifier、缺列、错类型、缺约束和不可填充 extra NOT NULL column 都在 open/doctor 阶段
结构化失败。

### Phase B — HoltFS storage 与表示

- `StorageBackend::Oss(OssConfig)`；
- typed managed/borrowed object locator；
- facade/CLI/FFI/Go/Node/Python 配置 parity；
- OSS adapter contract + credentialed smoke；
- doctor 检查 endpoint、bucket、权限、presign 与 prefix overlap。

退出门禁：真实 OSS 上 upload/finalize/read URL/adopt/GC 全链路通过，borrowed object 绝不被删除。

### Phase C — HoltFS integration APIs

- ID lookup、revision/history page、walk page；
- mutation/exec receipt；
- move/delete/restore precondition；
- staging session read/list view；
- fallback import manifest + dry-run/verify。

退出门禁：BFF 所需文件能力均可仅通过 Go SDK 完成，不需要 hardcoded physical SQL。

### Phase D — BFF policy 与原地合约化

- per-workspace gateway/state；
- 业务外键继续直接指向 `DbLayout` 绑定的既有 node/revision 物理表；
- Asset operation journal、projector、reconciler；
- list/read/semantic path/content codec 接入；
- additive DDL、deterministic directory backfill、revision provenance 与 extra-column conformance；
- inventory、bound shadow comparator、write fence、final validator、cutover marker；
- Asset create/delete/move/rename 行为契约测试；
- 仅为 fallback 准备 manifest exporter/bulk importer/reverse export。

退出门禁：注入每个跨边界失败点后都能自动收敛；代表性 workspace 的 node/revision/Asset/object hash
全量一致，原 file/revision ID 与 FK 不变，零 DB 行复制、零 OSS 对象复制；Asset business name 与 filename
独立性有测试钉死。

### Phase E — Rollout 与清理

- 小 workspace → 大 workspace 分批；
- 观察 layout drift、journal backlog、feed lag、OSS error、CAS conflict；
- legacy mutation RPC 和对映射字段的 direct writes 下线；
- 保留期后清理 legacy path writer、废弃字段和 transition projector。

退出门禁：线上映射字段只有 HoltFS 一个 mutation authority；BFF 文件行为无 hardcoded physical SQL；既有
bound table 持续承载文件事实，但 legacy writer 不再修改它。

## 16. 验证清单

### 文件与 Asset

- Asset 可从 `/files/uploads`、`/files/generated` 被 direct `ls` 与 recursive walk 看见；
- `mv` 单文件、rename basename、移动含 Asset 的目录后 node ID 与 Asset binding 不变；
- 文件 rename 不修改 `Asset.name`，`PATCH Asset.name` 不修改 path；
- 同名创建只在冲突时产生稳定 suffix，重试得到同一 path；
- delete/restore 不复制或移动 OSS object；
- legacy UUID basename 原样保留且 Agent compatibility path 可解析回同一 node。

### 版本与并发

- write/edit/rename/delete/restore 的 expected revision 冲突均结构化失败；
- staged batch 任一 op 失败时 official nodes/revisions/op_log 零部分提交；
- 同 session 能 read-your-writes，其他 session 看不到；
- historical external revision 经 native OSS adapter 正确读取；
- 同 idempotency key 同指纹 replay，不同指纹冲突。

### OSS 生命周期

- managed upload staging → finalize → content key；
- finalize 后 staging cleanup 失败可由 GC 收敛；
- bound legacy revision 无 byte copy 且 ownership=borrowed；单对象 `Adopt` 同样不 copy；
- GC dry-run/report 与实际删除一致，borrowed key 永不出现于 delete list；
- internal/public endpoint、STS、presign expiry 和 range read 真实回归。

### BFF 与迁移

- canonical layout 与绑定到不同 schema/table/column 名的 layout 通过同一行为契约；
- layout identifier 注入、缺字段、错类型、缺 sibling uniqueness、缺 revision provenance 在切流前失败；
- bound table 的额外 nullable/default/generated 列不受 HoltFS 影响，不可填充的 NOT NULL 列被 doctor 拒绝；
- 原 file/revision 主键、历史链和业务 FK 在接管前后完全相同，无 duplicate rows；
- Asset create/delete 每个步骤崩溃后 reconciler 收敛；
- receipt projector 重放不产生重复 feed；
- shadow compare 能检出 path、ID、revision、hash、binding 任一人为差异；
- fence 后无 legacy 新写，flip 后无 legacy 写；
- flip 前 rollback 和 flip 后 reverse export 分别演练；
- API/Agent/Canvas 不依赖永久 OSS URL 或 legacy path 作为身份。

## 17. 拒绝的方案

1. **长期双写 legacy writer 与 HoltFS 映射字段**：即使是同一物理表，revision、CAS 和审计也不再完整。
2. **增加 `workspace_file_bindings`**：复制 Asset→node 事实，增加无效状态，没有解决事务问题。
3. **要求固定 schema/table/column 名后复制旧表**：把物理命名误当逻辑契约，制造第二套 rows/FK 和迁移状态。
4. **允许 binding 配置任意 SQL 表达式或写回调**：无法静态验证读写对称、约束和注入边界，形成宿主 SQL DSL。
5. **让 BFF 用 hardcoded SQL 维护映射字段**：绕过 SDK invariant、CAS、receipt 和 adapter key mapping。
6. **把 Asset 塞进 HoltFS logical node metadata**：把业务模型反向注入文件系统，破坏模块边界。
7. **让 Asset.name 与 filename 永久双向同步**：一次目录 move/业务改名会产生意外副作用，两个概念无法独立演进。
8. **用 path 或 UUID basename 当身份**：rename 后引用失效，且向用户泄漏内部实现。
9. **用 OSS copy/delete 实现 `mv`**：媒体越大 rename 越慢，还制造非原子失败窗口。
10. **要求存量对象全部搬到 managed prefix**：成本与停机窗口不必要；borrowed no-copy 已能保持语义。
11. **继续使用 OSS S3 兼容模式**：兼容差异已经是已知约束，原生 adapter 的边界更小、更可测。
12. **把 change feed 与 HoltFS mutation 伪装成跨系统事务**：Go SDK 不共享连接，诚实的 durable projection 更可靠。

## 18. 最终判断

这次接入成立的前提不是“BFF 能调用 HoltFS”，而是五个边界同时收敛：

- HoltFS 固定逻辑 schema 与 mutation invariant，`DbLayout` 负责安全绑定宿主物理命名；
- 既有物理表原地承载文件树、版本和审计，映射字段只有 HoltFS 一个 mutation authority；
- OSS 只保存字节，且通过原生 adapter 隔离平台差异；
- Asset 保留自己的业务身份和名称，只用稳定 node ID 绑定文件；
- BFF 用 SDK、journal、receipt 和 projector 编排跨边界状态，不用 hardcoded physical SQL 或 best-effort 双写
  掩盖失败。

按此方案完成后，Asset 不是文件系统旁边的一套特殊资源：它是“带业务语义的普通 HoltFS file node”。
因此 `ls`、`mv`、rename、revision、CAS、delete/restore 和审计全部复用同一套文件机制；Asset 的名称、
血缘和 Canvas 关系仍留在正确的业务层。这是最小且能长期保持一致的接入形态。

对同库既有系统，最终结论是：**DB 采用 in-place schema adoption + bound layout，OSS 采用 borrowed
no-copy adoption。** bulk import 只保留为跨库或无法原地收敛时的迁移工具，而不是默认架构。
