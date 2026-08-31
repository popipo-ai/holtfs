# 0021-agent-command-discovery-design —— Agent 命令发现与 L2 命令目录

Status: Implemented · Owner: HoltFS maintainers · Last updated: 2026-08-31

Depends on: [0001-holtfs-design](./0001-holtfs-design.md)、[0005-p3-shell-impl-plan](./0005-p3-shell-impl-plan.md)、[ADR-0004](../../docs/adr/0004-shell-layer-reuse-strategy.md)、[ADR-0006](../../docs/adr/0006-layered-api-restricted-writes.md)

## 0. 结论

Agent 不应靠模型记忆、静态 prompt 或猜测获知 HoltFS 有哪些命令。Rust L2 shell 应提供一个**声明式、可枚举、可版本化、可机器读取**的命令目录，并让以下表面共享同一份事实源：

1. `CommandRegistry` 的注册与分发；
2. shell 内建 `help` / `help --json`；
3. Rust、Go、Node、Python SDK 的命令目录 API；
4. CLI 补全与 unknown-command hint；
5. `skills/holtfs/commands.md` 的命令参考部分。

每个 `CommandHandler` 必须同时提供一个 `CommandSpec`。registry 从 spec 取得命令名，禁止继续维护独立的 `registry.add("name", handler)` 名字清单。目录描述**静态命令契约**；后端、layout 与 workspace 的**动态能力**继续由独立的 `capabilities()` 契约表达，两者不得合并。

本 spec 不增加更丰富的管道，不扩大写语义，也不把 shell 变成通用 Bash。它先解决「agent 如何诚实获知现有能力」这一前置问题。

## 1. 现状审计

### 1.1 当前发现与执行路径

```text
skills/holtfs/SKILL.md
        │ 选择 shell 直通或语义工具
        ▼
skills/holtfs/commands.md ──人工列出语法、flags、行为──► agent prompt
        │
        │ agent 生成命令字符串
        ▼
Shell::exec → parser → CommandRegistry(name → handler) → WorkspaceFs
                              │
                              └─ commands() 仅返回命令名
```

运行路径满足 `shell → core` 与 registry-only dispatch 约束，但**发现路径与执行路径没有共享完整契约**。

### 1.2 发现（按优先级）

| ID | 严重度 | 现状 | 后果 |
|---|---|---|---|
| D1 | 高 | `commands.md` 人工维护 flags、stdin、输出和副作用；handler 另行实现 | 文档可写出实现不存在的 flag，也可漏掉实现已接受的行为；现有测试发现不了 |
| D2 | 高 | runtime 只提供 `CommandRegistry::commands()` 的名字列表，没有机器可读语法目录 | 未预装 skill 的 agent 无法自发现；宿主只能复制静态 prompt |
| D3 | 中 | `commands_doc_covers_the_registry` 只检查反引号命令名双向出现 | 测试名看似覆盖文档一致性，实际没有验证 usage、flags、输出、effect 或示例 |
| D4 | 中 | Node 同时存在 Rust L2 `Client.exec()` 与 just-bash `createRestrictedBash().exec()` | 若目录不带 surface identity，agent 会把两套允许漂移的语义误认为同一命令集 |
| D5 | 中 | 静态命令注册与动态后端能力没有统一的公开解释 | 看到 `url` 已注册，可能被误解为当前 storage 一定支持 presign |
| D6 | 低 | duplicate registration 由 `BTreeMap::insert` 静默覆盖；unknown hint 拼接整份名字列表 | 编程错误不能 fail early；错误恢复文本随命令数线性增长且不是结构化目录 |

### 1.3 已经成立、应保留的部分

- registry 使用 `BTreeMap`，命令名顺序稳定；
- CLI completion 只读取 registry，不扫描宿主 `PATH`；
- 所有命令都经 registry 分发，没有外部进程 fallback；
- skill 已把 shell 直通与宿主映射的语义工具区分开；
- SDK 的 `exec()` 可让四语言共享 Rust L2 行为面；
- `FsError` 已提供结构化 code/hint，可承载发现失败后的恢复指引。

## 2. 范围与非目标

### 2.1 本次设计覆盖

- Rust `holtfs-shell` 的内建命令与受支持 shell grammar；
- 经 CLI、Rust、Go、Node、Python `exec()` 暴露的同一 Rust L2 surface；
- 人读 `help`、机读 `help --json`、无 workspace I/O 的 SDK 静态目录 API；
- command reference 的生成与一致性门禁；
- 为未来可信自定义命令预留「handler + spec 原子注册」约束。

### 2.2 明确不覆盖

- 不新增 filter、管道操作符、重定向形态或命令；唯一新增命令是发现机制自身的 `help`；
- 不执行外部程序、用户代码、脚本函数或宿主命令；
- 不改变整体覆写、追加、软删除、移动这组受限写语义；
- 不为宿主映射的 semantic tools 发明统一目录。它们的发现面是宿主工具 schema，而不是 L2 command catalog；
- 不声称 just-bash 与 Rust L2 parity。ADR-0004 允许二者漂移，本 spec 不推翻该决定；
- 不在本 spec 重新定义 [0019](./0019-bound-capability-profiles-design.md) 的 workspace capability schema。

## 3. 设计不变量

| ID | 不变量 |
|---|---|
| CD-1 | registry 中每个 handler 恰有一个 spec；不存在无 spec 的 handler，也不存在无 handler 的已发布 command spec |
| CD-2 | handler 名只来自 `handler.spec().name`；注册 API 不再接收第二份命令名 |
| CD-3 | 相同 build、相同注册集合生成字节稳定且词法排序的 JSON 目录与 fingerprint |
| CD-4 | `help` 必须和其他命令一样经 `CommandRegistry` 分发；executor 不得特判或绕过 registry |
| CD-5 | catalog 表示「命令已注册」，不等价于「当前 backend/layout 支持其所有调用」 |
| CD-6 | Rust L2 与 just-bash 必须使用不同的 `surface_id`；任何 API 不得拿一方目录冒充另一方 |
| CD-7 | 目录构造和查询不得访问 DB、storage、环境凭据或 workspace 内容，不得产生 op log |
| CD-8 | skill 命令参考、CLI completion、unknown-command hint 与 SDK 目录都从 catalog 派生或接受 exactness 检查 |
| CD-9 | 未被 catalog 声明的语法与命令继续 fail closed；catalog 不能成为外部命令 fallback |

## 4. 单一事实源

### 4.1 Handler 自描述

保持 `CommandHandler` object-safe，不引入泛型：

```rust
#[async_trait]
trait CommandHandler: Send + Sync {
    fn spec(&self) -> &'static CommandSpec;

    async fn execute(
        &self,
        context: CommandContext<'_>,
    ) -> Result<CommandOutput, FsError>;
}
```

每个命令在自己的 handler 模块旁定义 `static SPEC`。`commands::register` 只提交 handler：

```rust
registry.try_add(read::Cat)?;
registry.try_add(write::Copy)?;
```

`try_add` 从 `handler.spec().name` 取 key，并在重复名、非法名、非法 spec 时返回结构化 internal build error，禁止 `BTreeMap::insert` 静默覆盖。registry 构造因此改为可失败；错误沿 `Shell` 构造/装配路径传播，库代码不得用 `unwrap()`、`expect()` 或 runtime panic 消化这个不变量。

未来若开放自定义命令，公开注册入口也必须一次接收「可信 handler + spec」，不能先注册名字、再另处补文档。来自 workspace 文件、prompt 或用户输入的 descriptor 永远不能注册为可执行命令。

### 4.2 `CommandSpec`

spec 是**发现契约的事实源**，不是再造一套 shell AST 或通用参数 DSL：

```rust
#[derive(Clone, Copy, Debug, Serialize)]
#[non_exhaustive]
pub struct CommandSpec {
    pub name: &'static str,
    pub usage: &'static str,
    pub summary: &'static str,
    pub category: CommandCategory,
    pub stdin: StdinBehavior,
    pub stdout: OutputKind,
    pub mutation: MutationSpec,
    pub options: &'static [OptionSpec],
    pub statuses: &'static [ExitStatusSpec],
    pub runtime_requirements: &'static [&'static str],
    pub examples: &'static [ExampleSpec],
}
```

字段语义：

| 字段 | 契约 |
|---|---|
| `name` | ASCII 小写命令名；registry key 的唯一来源 |
| `usage` | 单行 canonical synopsis，包含 positional cardinality 与 `--` 位置 |
| `summary` | 一句话说明，不重复安全模型长文 |
| `category` | browse/read/search/write/history/discovery；只用于展示分组，不参与授权 |
| `stdin` | 描述 pipeline stdin 是 ignored、path-absent fallback 还是 consumed；第一版只描述现状，不驱动 executor 改语义 |
| `stdout` | bytes、UTF-8 text 或 form-dependent；避免把 binary `cat` 错标成文本 |
| `mutation` | `MutationSpec { behavior, forms }`；behavior 为 never、always 或 syntax-dependent，后者必须列明会写的 form（例如 `echo >` / `echo >>`） |
| `options` | 已公开 short/long spelling、是否带值、值占位名与说明；`--` terminator 单独由 grammar contract 描述 |
| `statuses` | 列出成功状态 0 及非零但非错误的状态（例如 no-match），并与结构化错误通道区分 |
| `runtime_requirements` | 静态 requirement 标签，例如 presign；它只解释潜在前置能力，不读取当前 backend |
| `examples` | 可执行语法示例；CI 至少验证能被 parser 接受，具备 fixture 的示例再验证结果 |

实现仍由每个 handler 的 typed argument decoder 承担。第一版**不**用 spec 自动生成完整参数 parser：位置参数、bundled short flags、stdin fallback 与重定向存在交叉约束，过早做通用 DSL 会制造第二门 shell 语言。代价是「实现是否接受未声明 flag」不能只靠类型系统证明，因此 §9 要求 handler contract tests 双向取证。

### 4.3 Shell grammar 也进入目录

只列命令不足以让 agent 正确组合命令。catalog 顶层同时包含 `ShellGrammarSpec`，声明：

- quotes 与 backslash escape；
- sequence、AND/OR、pipeline 的受支持操作符；
- 只允许 `echo` 使用的 `>` / `>>`；
- `--` option terminator；
- default-deny 原则及结构化 `unsupported_syntax`；
- source/command/pipeline/output limit 的**名字**，不复制某个 workspace 的动态数值。

grammar spec 只描述 parser 已实现的白名单。拒绝列表可以在人读文档中展开，但机器契约以「未声明即不支持」为准，避免每增加一种 Bash 构造都修改负面枚举。

## 5. Catalog envelope 与版本

### 5.1 Canonical JSON

机读输出使用如下 envelope（字段示意，不代表本 spec 已实现）：

```json
{
  "schema_version": 1,
  "surface_id": "holtfs.shell.rust-l2",
  "surface_version": "1.0",
  "implementation_version": "0.1.0",
  "fingerprint": "sha256:0123456789abcdef...",
  "grammar": {},
  "commands": []
}
```

- `schema_version`：JSON shape 的整数版本；字段删除、改名或语义不兼容时递增；
- `surface_id`：语义实现身份。四语言 Rust L2 `exec()` 必须相同；just-bash 不得使用此值；
- `surface_version`：命令/grammar 行为契约的 semver；删除、改名或收紧既有合法调用时升 major；
- `implementation_version`：构建时 crate/package 版本，只用于诊断，不替代契约版本；
- `fingerprint`：对 `schema_version`、surface contract、grammar 与 commands 组成的 canonical compact JSON 做 SHA-256；排除自身和只用于诊断的 `implementation_version`，任意契约内容变化都会改变；
- `commands`：按 `name` 词法排序；options/examples 保持 spec 声明顺序。

canonical serializer 固定结构字段顺序、UTF-8 编码与 compact JSON 表示。消费者不得依赖普通 JSON 字段顺序；字段顺序只服务于 fingerprint 可复现。SDK decoder 必须忽略未知对象字段，并对未知 enum/string 值 fail closed 或显式保留，不能静默映射成错误的已知语义。

### 5.2 兼容性规则

| 变化 | 兼容性处理 |
|---|---|
| 新增命令、新增 optional flag | additive；fingerprint 必变，`surface_version` 升 minor |
| 修正文案且不改行为 | fingerprint 必变，`surface_version` 可升 patch |
| 删除/重命名命令或 flag | breaking；`surface_version` 升 major，先修 anchor/spec/skill |
| 改 stdin、stdout、mutation、exit status 语义 | 按行为 breaking 评估，不能只当文案改动 |
| 改 JSON 字段 shape/含义 | `schema_version` 递增；必要时并存旧 decoder |
| backend/layout 能力变化 | 不改变静态注册目录；由 `capabilities()` 与运行时 `unsupported` 表达 |

人读 `help` 的排版不是稳定解析 API；`help --json` 才是。人读内容仍需 snapshot，以保证可用性和避免意外大改。

## 6. 发现 API

### 6.1 Rust 与 shell

提供两个互补入口：

1. `builtin_command_catalog() -> Result<CommandCatalog, CatalogError>`：纯函数/静态查询，不要求 open workspace，不访问 adapter；适合宿主在注册工具描述时读取；catalog 自校验失败显式返回错误，不能因为它来自编译期常量就 panic；
2. `Shell::command_catalog()`：返回该 shell 实例的目录；当前等于 builtins，未来可信扩展命令开放后可包含实例扩展。

新增正常注册的 discovery handler：

```text
help                       # 人读摘要与命令名
help <command>             # 单命令完整说明
help --json                # 完整 canonical catalog JSON
help --json <command>      # 单命令 JSON descriptor
```

`help` 的 handler 只能得到只读 `&CommandCatalog`，不能得到可递归 dispatch 的 registry。它不读取 `WorkspaceFs`，但 stdout 仍服从现有 `max_output_bytes` 契约：超限返回诚实的 `quota_exceeded`，hint 引导改用 `help --json <command>` 或 SDK 静态目录 API，不静默截断。

unknown-command 错误不再把所有名字拼进 hint；统一指向 `help --json`。第一版不做 edit-distance 猜测，避免把启发式建议混入基础契约；若以后有真实交互数据证明需要，再单独增加有界建议。

### 6.2 SDK parity

四语言 SDK 均暴露**无 workspace I/O**的静态目录查询：

| SDK | 公开 surface |
|---|---|
| Rust | `builtin_command_catalog()` / `builtin_command_catalog_json()`，返回 `Result` |
| Go | `BuiltinCommandCatalog() (CommandCatalog, error)` |
| Node | `builtinCommandCatalog()`，失败时 throw；明确只对应 `Client.exec()` |
| Python | `builtin_command_catalog()`，失败时抛出 SDK error |

FFI 边界传递 canonical JSON，而不是在 UniFFI/N-API/PyO3 各维护一套字段 DTO；语言 wrapper 可再解析为本语言的只读 typed model，并保留 raw JSON/fingerprint。这样 JSON shape 只有 Rust 一份序列化实现，四端 parity 可做字节级断言。

这些名称按各语言现有风格固定；若 reviewer 发现与现有导出命名冲突，应在本 spec 合入前修订，而不是留给实现阶段漂移。以下语义同样不可变：无连接、无 adapter I/O、同一 `surface_id`、同一 fingerprint、同一 command/grammar 内容。

### 6.3 Surface identity

| 调用入口 | 命令发现来源 | `surface_id` |
|---|---|---|
| Rust `Shell::exec`、CLI `sh`、Go/Node/Python `exec` | 本 spec 的 catalog | `holtfs.shell.rust-l2` |
| Node `createRestrictedBash().exec()` | just-bash 自身 API/文档 | 独立的 just-bash identity，不得返回 Rust L2 catalog |
| 宿主 semantic tools | 宿主注册的 tool schemas | 不属于 shell catalog |

skill 的选择表继续负责先区分入口；catalog 只回答选定 Rust L2 以后「准确有哪些命令、如何调用」。

## 7. 静态目录与动态 capabilities 的边界

命令被注册并不保证每个 workspace 都能完成所有 form。例如 `url` 可以始终在 catalog 中，但 memory/local storage 不提供 presign；未来 `current_only` layout 下，history 相关能力也可能降档。

因此发现流程是：

```text
tool schema / skill 选择 surface
              ↓
command catalog 发现静态语法、I/O、effect、requirement 标签
              ↓
capabilities() 查询当前 workspace 的动态能力
              ↓
exec；竞态或未预见差异仍以结构化 unsupported/error 为最终真相
```

边界规则：

- catalog 构造时不得调用 `StorageAdapter::capabilities()` 或读取 layout；
- `capabilities()` 不复制 usage、flags 或帮助文本；
- catalog 不动态删除命令。动态删除会让同一 SDK build 的目录随连接状态漂移，也会掩盖「命令存在但后端不支持」这一有用事实；
- `runtime_requirements` 只能使用已成文的稳定标签。v1 词表先复用现有 storage port 的 `storage.presign_get`（用于 `url`）；layout/profile 标签必须等 [0019](./0019-bound-capability-profiles-design.md) 的 capability schema 落地后再加入，不能在本 spec 私自定义另一套 profile；
- 即使 agent 先查 capability，实际执行仍必须 fail closed，不能把 capability 查询当授权或一致性保证。

## 8. 文档与生成策略

### 8.1 哪些内容生成

`skills/holtfs/commands.md` 中以下部分由 catalog 生成：

- 支持的 grammar 白名单；
- 命令分组、usage、options、stdin/stdout、mutation、exit status；
- catalog 中的示例；
- 当前命令总数（若仍展示）。

安全解释、恢复建议和跨命令 recipes 仍手写，分别留在 `SKILL.md`、`errors.md`、`recipes.md`。生成区使用明确的 Markdown marker，禁止人工修改。`SKILL.md` 不再硬编码“18 个命令”，改为指向运行时 catalog 与生成的 reference。

同时生成并提交 `sdk-contract/command-catalog-v1.json` golden，作为跨 SDK parity fixture 与 release gate 输入。它是 source catalog 的生成物，不是第二事实源，也不是要求消费者在运行时读取的旁路目录。

### 8.2 自动化入口

实现 PR 增加 discoverable Make targets，不创建散落 shell script：

```text
make command-catalog-generate   # 从 Rust specs 刷新 Markdown 生成区与 JSON golden
make command-catalog-check      # 生成到临时位置并 exact compare，禁止 drift
```

生成器应是 workspace 内 `publish = false` 的小型 Rust dev tool，并直接依赖 `holtfs-shell` 的 catalog API；不得重复解析 Rust 源码或维护另一份 YAML/JSON 输入。CI、`make check` 与发布前门禁接入 `command-catalog-check`。

## 9. 验证矩阵

### 9.1 Registry 与 catalog

- 每个注册 handler 有合法 spec，spec name 唯一、词法排序；
- duplicate name 构造返回错误，原 handler 不被覆盖；
- `CommandRegistry::commands()` 等于 catalog names，不再保留硬编码 18 项数组；
- catalog 同进程重复生成与跨语言获取具有完全相同的 canonical bytes/fingerprint；
- catalog 构造使用 spy adapter 验证 DB/storage 零调用、op log 零变化；
- spec 文本拒绝 NUL/control characters，防止 help/JSON 注入终端控制序列。

### 9.2 Handler 契约

每个公开命令至少增加：

- catalog example 可被 parser 接受；
- 每个声明 option 的一个最小 happy path；
- 一个未声明 option 的 error path，错误 constraint 指向该命令参数；
- stdin、stdout、mutation 与 status 的代表性行为断言；
- syntax-dependent mutation 的只读 form 与写 form 各一例。

这不是声称自动证明 handler 与描述完全等价，而是把目前只核名字的弱检查提升为可审查的双向行为证据。后续若重复模式稳定，再单独设计 declarative argument decoder；不能在本实现中边做目录边重写全部命令 parser。

### 9.3 Help、docs 与 SDK

- `help` / `help <command>` human golden；
- `help --json` 反序列化、schema/surface/version/fingerprint exactness；
- `help --json <command>` 与完整 catalog 中同名 descriptor 相等；
- unknown command hint 指向 help，不泄露 workspace/backend/config；
- `command-catalog-check` 对一字节 drift 失败；
- Rust/Go/Node/Python 的 command names、grammar、fingerprint 完全一致；
- Node 测试明确断言 `builtinCommandCatalog()` 对应 `Client.exec()`，不对 `createRestrictedBash()` 作 parity 声明；
- shell 行为套件在 db × storage 全矩阵执行 `help` 与 unknown-command 路径，证明发现命令不因 adapter 组合漂移。

## 10. 实施顺序

| Phase | 内容 | 退出判据 |
|---|---|---|
| 1 | `CommandSpec` / grammar / catalog model；handler 自描述；fallible registry registration | 现有 18 个 handler 全部有 spec，`commands()` 完全派生，旧行为测试不变 |
| 2 | 注册 `help`；human/JSON 输出；unknown hint 与 CLI completion 改读 catalog | 19 个命令均经 registry，executor 无 help 特判，output limit 语义有测试 |
| 3 | canonical serializer、fingerprint、四语言静态 API | 四端 byte/fingerprint parity；查询不要求 workspace open |
| 4 | Rust dev tool、Make targets、skill generated region、SDK golden | 本地与 CI drift gate 生效；skill 不再手工复制命令表 |
| 5 | 全矩阵、SDK、文档与安全收口 | §9 全绿；anchor、本 spec、SDK/安全文档与 skill 同 PR 同步后再转 Implemented；本 spec 的 §9/§10 同时充当验证与实施计划 |

可以拆 commit，但不能合并一个「handler 已变、skill 尚未同步」或「skill 已宣称 help、实现尚不存在」的中间 PR。

## 11. 风险与取舍

| 风险 | 处置 |
|---|---|
| spec 演化成复杂参数 DSL，维护成本超过价值 | 第一版只描述公开契约；typed decoder 留在 handler，不生成完整 parser |
| catalog 让 agent 误以为所有命令当前都可用 | 静态注册与动态 capability 分层；保留 runtime requirement 与结构化 unsupported |
| JSON、SDK、skill 再次复制 | Rust canonical catalog 唯一生成，FFI 传 JSON，Make/CI exact check |
| just-bash 与 Rust L2 混淆 | 强制 `surface_id`；Node 文档和测试明确入口归属 |
| 自定义 descriptor 成为命令注入入口 | 只允许可信进程内代码原子注册 handler + spec；不从 workspace/prompt/config 加载命令 |
| help 输出随目录增长越过 quota | 继续遵守现有 output limit；提供单命令 JSON 与 SDK 静态查询，不截断假装成功 |
| fallible registry 构造扩大 API 改动 | 在 impl-plan 先列全调用点；宁可显式传播内部契约错误，也不保留静默覆盖或 library panic |

## 12. 交给 reviewer 的重点问题

以下是建议 reviewer 优先挑战的边界，而不是留给实现者临场决定的 TODO：

1. `CommandSpec` 的字段是否足以让 agent 安全选择命令，同时没有越界成为第二套 shell parser？
2. `mutation: syntax-dependent` 与 stdin/output 分类能否诚实覆盖 `echo`、`grep`、`head`、`tail`、`wc` 的实际 form？
3. `schema_version`、`surface_version`、`fingerprint` 三层版本信号是否各有必要且职责不重叠？
4. FFI 传 canonical JSON、wrapper 再提供 typed view，是否比四套 FFI DTO 更能守住 parity？
5. fallible registry 构造的 API 迁移成本是否已被 silent overwrite 风险合理化？若否，替代方案也必须同时满足 no panic 与 fail early。
6. 未来自定义命令开放时，instance catalog、fingerprint 与 `help` 是否仍能保持 CD-1/2/3？
7. 此设计是否严格保持 ADR-0004 的双 surface 边界，没有偷偷要求 just-bash 与 Rust L2 golden parity？
8. `commands.md` 生成区与人工安全/recipes 内容的切分是否清楚，能否避免实现尚未存在时文档先行？

## 13. 实现证据

- `crates/shell/src/catalog.rs` 定义 catalog、canonical JSON、fingerprint 与 fail-closed 校验；所有 19 个 handler 通过 `handler.spec()` 原子注册，duplicate/invalid spec 在 registry 构造期失败。
- `help` 作为普通 handler 经 registry 分发，human 与 JSON 输出均受 `max_output_bytes` 约束；unknown-command hint、CLI completion 和 `CommandRegistry::commands()` 均从 catalog/registry 同一注册集合派生。
- Rust facade、UniFFI、Node-API 与 PyO3 共用 Rust serializer；Go `BuiltinCommandCatalog()`、Node `builtinCommandCatalog()`、Python `builtin_command_catalog()` 都不要求 client/workspace 生命周期。
- `crates/devtools` 的 `command-catalog generate|check` 生成 `skills/holtfs/commands.md` 标记区与 `sdk-contract/command-catalog-v1.json`，`make check`、`make test` 和 SDK package gate 对 drift/parity 做 exact check。
- 人读 golden、每个 option 的 happy path、每个 handler 的 unknown-option error path、SDK canonical parity、安装后 package smoke，以及 db × storage 契约矩阵均已落地并通过。

## Cross-references

- ← [`0001-holtfs-design`](./0001-holtfs-design.md) §8 L2 shell、§9 agent 宿主集成
- ← [`0005-p3-shell-impl-plan`](./0005-p3-shell-impl-plan.md) registry、executor 与 command set
- ↔ [`0006-p3-shell-verification-plan`](./0006-p3-shell-verification-plan.md) parser/registry/pipeline 验证矩阵
- ↔ [`0019-bound-capability-profiles-design`](./0019-bound-capability-profiles-design.md) 动态 workspace capabilities（独立契约）
- ← [ADR-0004](../../docs/adr/0004-shell-layer-reuse-strategy.md) Rust L2 / just-bash 双 surface
- ← [ADR-0006](../../docs/adr/0006-layered-api-restricted-writes.md) registry-only dispatch 与受限写语义
- ↔ [`skills/holtfs/`](../../skills/holtfs/) agent 集成契约（只在实现 PR 中同步）
