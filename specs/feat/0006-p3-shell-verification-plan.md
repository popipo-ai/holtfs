# P3 验证计划 —— parser 拒绝面、命令语义与交互 shell

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-08-20

## 1. Parser and safety boundary

| ID | 场景 | 断言 |
|---|---|---|
| PS-01 | 引号/转义/Unicode simple command | argv 精确，无引号残留或隐式 expansion |
| PS-02 | `;` / `&&` / `||` / pipeline | IR 顺序、短路关系与 stage 数准确 |
| PS-03 | `echo >` / `echo >>` | 只产生一个显式 stdout redirect；其他 redirect 早拒绝 |
| PS-04 | 37 个 AST 拒绝变体代表语料 | 每类 `unsupported_syntax` + 具体 hint，零 L1 调用 |
| PS-05 | brace expansion 二次解析 | `{a,b}` / `{1..3}` 被拒绝，普通大括号文本不误伤 |
| PS-06 | 畸形/空/NUL/超长 source | 无 panic/挂起；结构化 `invalid_input`/quota error |
| PS-07 | source/command/pipeline 边界值 | 等于上限成功，超一立即失败且零副作用 |
| PS-08 | filename flag injection | `--` 后按路径处理；缺 `--` 的未知 flag 早失败 |

## 2. Registry and execution

| ID | 场景 | 断言 |
|---|---|---|
| EX-01 | 全部内建命令枚举 | 名称唯一、排序稳定、全部经 registry 命中 |
| EX-02 | 未知命令 | `unsupported`，hint 列出合法命令；未执行任何 L1 op |
| EX-03 | pipeline | 前段 stdout 成为后段 stdin；中间输出仍受 budget；stderr 不混入 stdout |
| EX-04 | AND/OR/sequence | grep no-match status=1 驱动短路；`;` 总是继续 |
| EX-05 | output 正好/超过 budget | 正好成功；超一 `quota_exceeded`，constraint=`max_output_bytes` |
| EX-06 | command 结构化失败 | status 非零、stdout 为空、stderr 为且仅为一行 FsError JSON |
| EX-07 | 成功路径 | status=0、stderr 空；同一 Shell 后续调用继续可用 |

## 3. Built-in command matrix

| ID | 命令组 | 必测行为 |
|---|---|---|
| CMD-01 | ls/tree/stat | 默认根、long/recursive、稳定排序、文件/目录、missing/wrong-kind |
| CMD-02 | cat/head/tail/wc | 文本/二进制、空文件、末行无换行、stdin/path 互斥、行数参数错误 |
| CMD-03 | find/grep | name/type、递归、`-n/-i/-r`、下推与 pipeline 等价、no-match status |
| CMD-04 | echo redirect | create/overwrite/append、UTF-8、超限原子失败、非 echo redirect 拒绝 |
| CMD-05 | mkdir/mv/cp/rm/restore | parents、整体 copy、冲突、递归软删、恢复、跨 subtree 防环 |
| CMD-06 | url | external S3 成功；inline 与 memory/local 返回准确 structured error |
| CMD-07 | log/undo | last/path filter、UUID 解析、恢复旧 revision、op log 新记录 |

CMD-01..CMD-07 同一行为函数跑 db{sqlite,pg} × storage{memory,local,s3}；presign 成功只要求 S3，其他后端断言结构化不支持。

## 4. CLI and usability

| ID | 场景 | 断言 |
|---|---|---|
| CLI3-01 | help / parser | `sh`、workspace、`-c` 与 shell limit flags 可发现，无占位文案 |
| CLI3-02 | `sh -c` success/error | stdout/退出码正确；错误 stderr 单行 JSON；凭证与 SQL 不泄露 |
| CLI3-03 | interactive | blocking reader 与 async executor 走 bounded channel；EOF/exit/quit 正常；join panic 被处理 |
| CLI3-04 | completion | 只补 registry 命令，不读取宿主 PATH/文件系统 |
| CLI3-05 | demo | 零依赖 L1 + shell 场景可重复，摘要稳定 |
| CLI3-06 | config precedence | shell limits 仍为 flag > env > YAML，零/非法值早失败 |

## 5. Final acceptance

```text
make build
make check
make test
make fmt-check
make clippy
make clippy-strict
make doc
make test-contract
make audit
make deny
make typos
```

额外执行：

1. SQLite 文件库 migrate → `sh -c` 完整读写/管道/历史流程 → doctor；
2. PG17+MinIO `sh -c`：external write/read/url、grep、copy、soft delete/restore；
3. 交互 PTY smoke：completion、连续命令、Ctrl-D；
4. 文档链接、独立发布词、`git diff --check`、crate dependency direction、无默认 feature build；
5. brush parser 依赖升级时重跑全部 PS-04 corpus，任何 AST 新变体必须由编译期穷尽 match 先阻断。

## 6. Exit criteria

- PS/EX/CMD/CLI3 全部 ID 有自动化测试或明确 PTY/真实端点记录；
- 六组合与真实 endpoint 全绿，Docker 不可用时明确失败；
- anchor、impl plan、verification plan、README、CLI help 与 registry 命令列表一致；
- 无未处理 P0/P1/P2 回归或高优先级 review finding；
- `0005-p3-shell-impl-plan.md` 与本文件转 Implemented。

## 7. Verification evidence

- PS-01..PS-08：`holtfs-shell` parser corpus、边界/property tests 与 facade 零副作用测试；
- EX-01..EX-07、CMD-01..CMD-07：facade shell acceptance tests，并复用六组合 contract matrix；
- CLI3-01..CLI3-06：CLI help、`sh -c` subprocess、bounded-channel REPL、registry-only completion、demo 与配置优先级测试；
- 真实端点：同一 ignored contract 启动 PostgreSQL 17 + MinIO，执行 CLI migration、external shell workflow、presign 与 doctor；
- 最终门禁：Makefile 的 build/check/test/fmt/clippy/doc/contract/audit/deny/typos targets 全量执行。
