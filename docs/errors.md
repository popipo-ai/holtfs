# 错误码对照表（Error Codes）

HoltFS 的每个错误都带一个稳定的 `code`。这张表告诉你：**这个 code 是什么意思、是真故障还是策略拒绝、接下来怎么办**。

读法说明：
- **性质**一栏只有四种——「事实」（命名空间的真实状态）、「你的输入」（参数需要改）、「策略拒绝」（撞了规则/限额/能力边界，按提示调整即可，不是故障）、「状态冲突」（别人先动了，重读后重试）、「系统问题」（后端或内部故障，已脱敏，运维侧排查）。
- 每个错误还带 `hint` 字段：一句话告诉你具体的纠正动作。策略类拒绝必然带 hint。
- 新增错误码必须先登记本表（有一致性测试把关）。
- 字段全集：`code` / `message` / `hint` / `path` / `constraint` / `retryable`，见 `crates/core/src/error.rs`。

| code | 含义 | 性质 | 怎么办 | SQLSTATE |
|---|---|---|---|---|
| `not_found` | 路径或节点不存在 | 事实 | 确认路径；或先 `ls`/list 父目录看看有什么 | `P0101` |
| `already_exists` | 同名同级节点已存在 | 事实 | 换个名字；或先删除/恢复已有条目 | `P0102` |
| `conflict` | 你基于的版本已被别人改过（CAS 冲突） | 状态冲突 | 重读当前 revision，用新的 `base_revision_id` 重试 | `P0103` |
| `idempotency_conflict` | 同一个幂等键提交了不同内容的请求 | 你的输入 | 想重放就发一模一样的请求；想发新请求就换新幂等键 | `P0104` |
| `dialect_mismatch` | 传入的宿主事务句柄与 adapter 方言不符（PG/SQLite 混用） | 你的输入 | 传与该 adapter 匹配的、解引用后的连接（`&mut *tx`） | `P0115` |
| `unsupported` | 这个后端没有该能力（如 memory/local 不支持 presign） | 策略拒绝 | 先查 `capabilities()`；换支持的后端或换操作 | `P0105` |
| `unsupported_syntax` | shell 语法超出受限子集（如命令替换、后台执行） | 策略拒绝 | 按 hint 改用支持的写法；完整语法见 README「Restricted shell surface」 | `P0106` |
| `invalid_path` | 路径非法（相对路径、`..`、`.`、NUL、控制字符、超长段） | 你的输入 | 用规范绝对路径；不要尝试逃逸工作区 | `P0108` |
| `invalid_input` | 其他非法参数（非法 glob、空搜索词、超限数值等） | 你的输入 | 按 hint 修正参数；空 grep pattern 请传非空 pattern | `P0107` |
| `wrong_kind` | 操作对象类型错了（对目录读文件操作，或反之） | 事实 | 先 `stat` 确认是文件还是目录 | `P0109` |
| `not_empty` | 删除非空目录但没给递归标志 | 事实 | 确认后用 `rm -r`（recursive=true） | `P0110` |
| `is_directory` | 读取目标是目录 | 事实 | 用 `ls`/list 代替读文件 | `P0112` |
| `quota_exceeded` | 撞了某个配额上限（文件大小/节点数/结果数/输出预算…） | 策略拒绝 | `constraint` 字段写明是哪个配额；缩小操作或调大对应 `Limits` 配置 | `P0111` |
| `timeout` | 超过配置的操作时限 | 系统问题（可重试） | 缩小范围重试；或调大对应 timeout 配置 | `P0113` |
| `backend` | 数据库/对象存储的瞬态故障（消息已脱敏） | 系统问题（可重试） | 直接重试；持续失败用 `holtfs doctor` 体检 | `P0114` |
| `schema_missing` | 数据库里还没有 HoltFS 的表 | 系统问题 | 跑 `holtfs migrate up`，或按契约自行建表 | `P0116` |
| `schema_version_too_old` | 表结构版本低于当前运行时要求 | 系统问题 | 跑 `holtfs migrate up` 升级 | `P0117` |
| `layout_invalid` | DbLayout 配置非法（mode/闭包缺表/identifier 不合法/SQLite 配 bound） | 你的输入 | `constraint` 指明出错配置路径；按它修正 layout YAML | `P0118` |
| `layout_contract_violation` | bound 表的形状/约束/权限/fingerprint 不符合逻辑契约 | 状态冲突 | 跑 `holtfs doctor` 定位到 table/column；布局变更则携带目标配置重跑 `holtfs migrate up` 重新 claim | `P0119` |
| `internal` | 未预期的内部错误（已脱敏） | 系统问题 | 重试一次；仍失败请带上操作上下文上报 | `P0120` |

## `unsupported` 与 current_only 档位（0022）

`unsupported` 除了「storage 后端没有 presign」这类能力缺失，还有第二个来源：workspace 的 bound layout 是 `revision_chain: current_only`（内容直接挂在文件行上，没有 revision 链——契约见 `specs/schema/0005`）。此时这些调用在**任何副作用前**返回结构化 `unsupported`：

- 携带显式 `base_revision_id` 的 `write` / `edit` / `adopt` / `request_upload` 与 staged session 的 `write` / `edit`（CAS 在无历史时不存在，不伪造版本语义）；
- `undo` / `savepoint` / `undo_to`（无历史可读、无版本可回）。

怎么办（hint 同款动作）：

1. 先查 `capabilities()`（0019 §6）确认档位——`revision_chain == "current_only"` 时按当前内容工作；
2. 写入去掉 `base_revision_id`：edit/append 是「读当前快照 → 整体覆写」，并发语义是 last-writer-wins（不提供丢失更新保护；需要 CAS 就选 full 档）；
3. 需要历史/undo 的工作负载不要落在 current_only workspace；其余能力（树操作、软删除/恢复、staging、adopt、GC、审计 `log`）照常可用。

`current_only` 的写重放语义：带幂等键的首次写入把首个 `Node` 快照存进 op_log（`current_only_result` 载荷）——之后同键同指纹的重试（哪怕文件已被覆写/移动/软删除）仍返回这份首次回执，不多记一条 op；同键异指纹报 `idempotency_conflict`。

## `op_edit_text`（单 RTT 文本编辑）

内核的 `op_edit_text` 把「读当前 → 唯一替换 → 重算 sha256/size → 写回」压成一次往返：

- **零匹配** → `not_found`（`constraint: edit_pattern`），hint 要求重读文件；
- **多处匹配** → `conflict`（`constraint: edit_pattern`），提示补充上下文消歧；
- **空 pattern** → `invalid_input`；
- **external 内容** → `unsupported`（`constraint: content_storage`）：对象存储里的字节必须走 `write` 整体覆写；
- **current_only** → 禁止携带显式 `base_revision_id`（`unsupported`，无历史可 CAS）；
- 成功后 full 档追加 revision，current_only 档整体覆写当前行（last-writer-wins）。

## 零 FFI 客户端的错误解包纪律（`@holtfs/pg`）

`SQLSTATE` 列即内核与薄客户端之间的稳定错误通道。客户端解包只允许：

1. `SQLSTATE` 命中 `P0101..P0120` → 只读取 `DETAIL` 的固定 6 键 JSON 还原 `FsError`；
2. `57014`（statement timeout / query canceled）→ 可重试 `timeout`；
3. 其余原生 PG 错误（`42501` 权限拒绝、`08xxx` 连接错误、`40001` 序列化失败等）→ 固定分类短语脱敏为可重试 `backend`，原始驱动错误只进宿主日志（JS `cause`）。

**严禁读取或转述 `CONTEXT`**：它会带出服务端函数名、行号与 SQL 片段，把内部实现泄漏给 agent。`DETAIL` 缺失或非法时回落为同码脱敏错误，绝不重新执行。

## 给集成者的三条口诀

1. **策略拒绝不是故障**：`invalid_*` / `quota_exceeded` / `unsupported*` 都是在说「按文档调整你的请求」，不要当系统故障告警或无脑重试。
2. **重试只看 `retryable`**：`true`（backend/timeout）才可安全重试；其余先按 hint 处理。
3. **排障顺序**：agent 看 `hint`；人看这张表；运维看 `holtfs doctor`。
