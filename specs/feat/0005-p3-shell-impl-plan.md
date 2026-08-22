# P3 实施计划 —— 受限 shell、命令注册表与交互 CLI

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-08-20

## 0. Readiness and fixed decisions

P0–P2 已关闭。P3 只实现能力受限的库内命令层，不执行外部进程、不提供 POSIX 随机写/锁/部分写，也不把完整 bash 语义伪装成可用。解析策略受 [ADR-0004](../../docs/adr/0004-shell-layer-reuse-strategy.md) 约束：Rust 精确锁定当前最新的 `brush-parser 0.4.0` 只取 parser，自研穷尽拒绝的执行器；`holtfs sh` 使用当前最新的 `rustyline 18.0.1` 最小 feature，并把阻塞终端读取隔离到被 await 的 blocking task。

依赖方向保持 `holtfs-shell → holtfs-core ← db/storage`。`holtfs-shell` 不装配 adapter、不执行迁移，CLI 经 facade `open` 装配后把 `WorkspaceFs` 注入 shell。所有命令只能通过 `CommandRegistry` 查找和分发，不存在绕过 registry 的命令 switch。

## 1. Public contract

```text
Shell::new(WorkspaceFs) -> Shell
Shell::commands() -> sorted command names
Shell::exec(source: &str) -> ShellExecution

ShellExecution {
  status: u8,
  stdout: bytes,
  stderr: empty or one FsError JSON line
}
```

语法/运行错误在 `stderr` 返回单行结构化错误并使用非零 status；不会把连接串、对象端点、底层 SQL 或 parser Debug dump 暴露给调用方。`stdout` 可为任意字节（`cat` 支持二进制），但任何单命令/整条 pipeline/完整 source 的累计 stdout 都不得超过 `Limits.max_output_bytes`。

`Limits` 在同一结构内新增 `max_source_bytes`、`max_pipe_stages`、`max_command_count`，全部非零并进入 YAML/env/flag 配置。`WorkspaceFs` 提供只读 limits accessor，shell 不维护平行默认值。

## 2. Supported grammar

- 支持：simple command、单/双引号与反斜杠转义、`;`、`&&`、`||`、`|`，以及单个 stdout `>` / `>>`。
- `>` / `>>` 只允许用于 `echo`，分别映射整体覆写与受限 append；目标必须是 workspace 绝对路径。
- 明确拒绝：后台 `&`、`!`、`time`、compound/function/extended-test、assignment、process substitution、command/backquote/parameter/arithmetic/tilde/brace expansion、ANSI-C/gettext quote、here-doc/here-string、stdin/fd/both-stream/clobber 重定向。
- parser 必须对 brush AST 做无通配符穷尽 match；上游新增 enum 变体时编译失败，不能静默放行。
- 每个拒绝点返回 `unsupported_syntax` + 面向 agent 的具体 hint；语法损坏返回 `invalid_input`。

执行器先在纯转换阶段把 brush AST 降为内部 `Program → Chain → Pipeline → Invocation`，同时计数并验证 source bytes、command count、pipeline stages；验证完成前零 L1 调用。

## 3. Command surface

| 类别 | 命令与受支持 flags | L1 映射/输出 |
|---|---|---|
| 浏览 | `ls [-l] [-R] [--] [path]`、`tree [--] [path]`、`stat -- path` | list/find/stat；稳定排序；long 输出为 type/size/RFC3339/path 四列 |
| 读取 | `cat -- path...`、`head [-n N] [--] [path]`、`tail [-n N] [--] [path]`、`wc [-c|-l|-w] [--] [path]`、`url [--ttl SEC] -- path` | read/read_url；head/tail/wc 有 pipeline stdin 时不再读 path；`-n 0` 拒绝（[`0009`](./0009-agent-output-integrity-design.md) INV-3） |
| 检索 | `find [path] [-name glob] [-type f|d]`、`grep [-rni] [--] pattern [path]` | 无 pipeline 时下推 find/grep；pipeline grep 在有界内存中处理；空/含控制字符的 pattern 拒绝；超上限返回 `quota_exceeded` 而非截断（[`0009`](./0009-agent-output-integrity-design.md) INV-2/INV-3） |

**`grep` 输出形态（[`0009`](./0009-agent-output-integrity-design.md) §3 方案 A）**：是否带路径前缀由**目标类型**决定，而非由 flag 决定——目标为目录（含根）时恒为 `path:text` / `path:line:text`，使多文件命中可归属；目标为单文件时为 `text` / `line:text`。`-r` 仍被接受（GNU 调用习惯兼容）但无语义作用：core 的 grep port 恒以子树为单位检索。
| 写入 | `echo [--] text...`（可接 `>`/`>>`）、`mkdir [-p] -- path...`、`mv -- src dst`、`cp -- src dst`、`rm [-r] -- path...`、`restore -- path...` | write/mkdir/move/read+write/remove/restore；`rm` 恒为软删除 |
| 历史 | `log [--last N] [--] [path]`、`undo -- path revision-id` | log/undo；稳定时间顺序与机器可读 UUID |

所有命令接受 `--` 终止 flag 解析；以 `-` 开头的文件参数没有 `--` 时作为未知 flag 早失败。未知命令返回 `unsupported` 并在 hint 中给出 registry 的命令列表。

## 4. Phases

### Phase 3.0 — contracts and limits ✅

1. 新增三项 shell limit 与 CLI 配置覆盖测试；`max_output_bytes` 从配置项升级为真实执行预算。
2. `GrepHit` 增加绝对 `path`；SQLite/PG 在 adapter 内构造路径，六组合契约同步断言。
3. 新增 `unsupported_syntax` 稳定错误码并更新 JSON snapshot。

### Phase 3.1 — parser boundary ✅

1. `parser.rs` 封装 brush parser、word 降级与 brace 二次检测。
2. `syntax.rs` 定义小型透明 IR；无 DB/storage 依赖。
3. 固化 spike 的支持/拒绝语料、畸形输入、Unicode/source limit、计数边界与无 panic property tests。

### Phase 3.2 — registry and executor ✅

1. `CommandRegistry` 保存命令名到 object-safe async command handler 的映射；内建命令按模块注册。
2. executor 实现 pipeline、sequence、AND/OR、退出状态与 bounded output；整条 source 在执行前完成语法/限额验证。
3. 错误只进 `stderr` JSON；成功 stderr 为空；pipeline 任一步结构化失败立即停止。

### Phase 3.3 — built-in commands ✅

按“读取/过滤 → 树浏览 → 写入 → 历史”顺序实现全部命令；每个公开命令至少 happy/error path，输出用 golden fixture 钉死。`cp` 只复制文件且为整体写；`echo >>` 只做完整 read + checked concat + write，不引入部分写。

### Phase 3.4 — `holtfs sh` and demo ✅

1. CLI 新增 `sh --workspace UUID [-c SOURCE]`；`-c` 单次执行，省略时进入 rustyline 交互。
2. 交互输入运行在专用 `spawn_blocking` task，经 bounded channel 与 async executor 往返；task 被 await，panic/通道关闭转结构化错误。
3. tab completion 只从 `CommandRegistry::commands()` 生成，不扫描宿主 PATH；`exit`/`quit` 只由 REPL 控制，不注册成可执行命令。
4. 零依赖 demo 增加可见的 shell 场景摘要。

### Phase 3.5 — matrix and docs closure ✅

1. shell 共用行为套件跑六组合；写命令仍触发 adapter 全矩阵。
2. README 增加 library/CLI shell quickstart、支持命令和明确拒绝面；anchor P3 勾选。
3. 本 spec 与验证计划转 Implemented，执行全部 Rust/安全/依赖/真实端点门禁后提交。

## 5. Definition of Done

- 全部 18 个内建命令经 registry 分发，无外部进程、无同步 adapter 调用、无 shell 到 facade/db/storage 的反向依赖；
- 支持语法与拒绝语法均有自动化证据，解析/限额失败前零副作用；
- stdout budget、source/command/pipeline limits、flag injection、二进制 cat、Unicode quoting 与错误脱敏均被钉死；
- `holtfs sh -c` 和交互模式可用，demo/README/help 与真实能力一致；
- zero-dependency、六组合、真实 PG17+MinIO、audit/deny/strict clippy/doc/typos 全绿。

## Cross-references

- ← [`0001-holtfs-design`](./0001-holtfs-design.md)
- ← [`0003-p2-staging-cli-impl-plan`](./0003-p2-staging-cli-impl-plan.md)
- ↔ [`0006-p3-shell-verification-plan`](./0006-p3-shell-verification-plan.md)
- ↔ [ADR-0004](../../docs/adr/0004-shell-layer-reuse-strategy.md)
