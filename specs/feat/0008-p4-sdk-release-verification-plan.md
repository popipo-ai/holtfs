# P4 验证计划 —— SDK parity、取消生命周期与发布制品

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-08-21

## 1. Shared facade parity

同一份版本化 fixture 由 Rust、Go、Node、Python runner 消费；runner 只做语言映射，不各自重写预期语义。

| ID | 场景 | 跨语言断言 |
|---|---|---|
| SDK-01 | open/close | schema v2 校验；close 幂等；close 后调用稳定失败；凭证不出现在 Debug/error |
| SDK-02 | mkdir/write/read | 父目录、二进制 bytes、mime、inline/external 分流与 owned buffer 准确 |
| SDK-03 | path/input rejection | relative、`..`、NUL、trailing slash、超限输入在副作用前失败 |
| SDK-04 | structured error | not-found/conflict/quota/backend 的六字段逐字段一致，语言原生 type assertion 成功 |
| SDK-05 | tree/search/history | list/find/grep/stat/log/undo 的排序、UUID、时间与数量 limit 一致 |
| SDK-06 | restricted writes | whole write、checked append、move、soft delete/restore；无 partial/random write surface |
| SDK-07 | shell | 同一 source 的 status/stdout bytes/stderr；未知/禁止语法为结构化错误 |
| SDK-08 | staging/upload | stage/commit/abort、request/finalize、幂等 replay 与失败窗口一致 |
| SDK-09 | adopt/GC | ownership/integrity、managed prefix 拒绝、lease/grace 与失败报告一致 |

vertical gate 只要求 SDK-01..SDK-04、SDK-07；Phase 4.2–4.4 关闭全部 SDK-01..SDK-09。

## 2. FFI memory, panic and ABI boundary

| ID | 场景 | 断言 |
|---|---|---|
| FFI-01 | binary round trip | `0x00`、无效 UTF-8、大/空 buffer 无损；返回 buffer 与输入后续修改互不影响 |
| FFI-02 | repeated allocation | 高次数 owned-buffer/read/write/error 通过 Go race 与三语言并发测试；operation registry 回到空集，无 double free/use-after-free |
| FFI-03 | opaque object lifecycle | 显式/重复/并发 close、open 失败都释放 operation 与每-client runtime；finalizer 仅是遗忘 close 的 best-effort fallback |
| FFI-04 | panic isolation | 测试专用内部 fault 在 scaffolding 边界变 `internal`，不 unwind/abort 外语进程；release API 无 fault 注入口 |
| FFI-05 | ABI checksum | binding/header/native library 来自同一构建；UniFFI 生成的 contract version/逐方法 checksum 与零 diff 生成门禁共同拒绝错配 |
| FFI-06 | secret redaction | DB/S3 secret、SQL 与底层 driver error 不跨 FFI；只返回稳定 public message |
| FFI-07 | unsafe audit | 除 ADR-0009 唯一 napi-rs 宏例外外 crate 根全部 forbid unsafe；仓库无手写 C ABI/unsafe block，生成物来源可追溯 |

## 3. Cancellation and concurrent close

| ID | 场景 | 断言 |
|---|---|---|
| LIFE-01 | pre-cancelled context/signal/task | 不启动 backend op 或立即取消并完整回收 token/task/handle |
| LIFE-02 | cancel while native await | facade future 被唤醒并收敛；调用返回后无后台写入、goroutine/task 泄漏 |
| LIFE-03 | cancel whole-file I/O | 大字节写 future 收敛且目标无部分可见 revision；外部 orphan 仍受既有 lease/GC 规则管理 |
| LIFE-04 | deadline/completion race | exactly-once completion/free，无死锁、double callback 或丢失结果 |
| LIFE-05 | concurrent close | 多调用者只触发一次 native close，active op 被取消并全部 join，新 op 被拒绝 |
| LIFE-06 | cancellation storm | 高并发 register/cancel/complete 后 registry 为空，runtime 可关闭，计数回基线 |

Go 额外运行 `go test -race`；Node 使用 event-loop heartbeat 与 AbortSignal 中途取消；Python 开启 asyncio debug 并检查 pending task。共享 bridge 用明确的 operation registry 与 runtime 释放断言，不以单次全局线程数快照代替。

## 4. Go vertical and release matrix

| ID | 场景 | 断言 |
|---|---|---|
| GO-01 | generated package privacy | 外部 consumer 无法 import `internal/bindings`；公开签名无 UniFFI 类型 |
| GO-02 | context/error idioms | 所有 I/O 接收 `context.Context`；`errors.As(*FsError)` 与 `errors.Is(context.*)` 正确 |
| GO-03 | generator reproducibility | 固定 tag/toolchain 重生成零 diff；生成文件带来源/version header |
| GO-04 | glibc | Linux x86-64 consumer `go test -race`、链接与运行通过 |
| GO-05 | musl | Alpine builder 静态链接，`file`/`ldd` 证明静态，最终 ELF 在 `scratch` 运行 |
| GO-06 | unsupported target | `CGO_ENABLED=0`、非 linux/amd64、libc 选错均在编译期给出可执行修复提示 |
| GO-07 | native asset integrity | `.a`/header/binding checksum、SBOM、license 与 commit/version metadata 一致 |

Phase 4.1 退出还必须在 SQLite + memory 完成真实 facade vertical flow，并在 PG17 + MinIO 完成至少 mkdir/write/read/error/shell/close 代表流程。

## 5. Node and just-bash matrix

| ID | 场景 | 断言 |
|---|---|---|
| NODE-01 | addon/public split | `.node`/napi DTO 不泄漏进 TypeScript public API；ESM/CJS 声明与实际 exports 一致 |
| NODE-02 | async/non-blocking | I/O 返回 Promise；event-loop heartbeat 在 DB/storage wait 中继续推进 |
| NODE-03 | AbortSignal | pre-abort、mid-flight、completion race 与 close 全部收敛，无 active native op |
| NODE-04 | IFileSystem conformance | `satisfies IFileSystem`；必需方法 happy/unsupported path 完整；版本精确为 3.4.1 |
| NODE-05 | byte semantics | `readFileBuffer`、binary pipeline、invalid UTF-8 与 append 无损且受限 |
| NODE-06 | prohibited POSIX surface | chmod/link/symlink/utimes 与相关 command 稳定 `ENOSYS`；core/schema 无新增伪语义 |
| NODE-07 | sandbox boundary | 默认无 network/JS/Python execution，不 patch 全局 `node:fs`/loader/process |
| NODE-08 | package install | 声明平台的干净 Node consumer 安装、require/import、typecheck 与 end-to-end 通过；产物最高 glibc symbol version 固定为 `GLIBC_2.30` |

不运行 `@platformatic/vfs` conformance，也不把它列为 package dependency；Node provider 决策由独立 spike 固化。

## 6. Python and wheel matrix

| ID | 场景 | 断言 |
|---|---|---|
| PY-01 | asyncio integration | async methods 不阻塞 event loop/GIL；取消与 Rust task 双向收敛 |
| PY-02 | context manager | `async with` 正常/异常退出都 close；重复 close、遗忘 close 的 fallback 安全 |
| PY-03 | exception contract | `isinstance(HoltFsError)`，六字段与 dict 序列化准确，secret redacted |
| PY-04 | bytes/types | `bytes` owned round trip、类型提示与 runtime signature 一致 |
| PY-05 | abi3 matrix | Python 3.10–3.14 干净环境安装同一 abi3 wheel 并跑 parity smoke |
| PY-06 | musl/glibc | manylinux/musllinux x86-64 wheel audit、install 与 import 无外部未声明 shared lib |
| PY-07 | package metadata | wheel/sdist license、README、typing marker、version 与 native checksum/provenance 完整 |

## 7. Adapter and real endpoint coverage

Rust adapter 行为仍由 db{sqlite,pg} × storage{memory,local,s3} 六组合 SSOT 全跑；任何 adapter 改动都必须重新执行完整矩阵。SDK runner 不跳过 Rust matrix，也不复制六套 backend implementation。

真实端点至少覆盖：

1. PostgreSQL 17 schema migration/status/verify 与 SDK open；
2. MinIO external write/read/presign、staging finalize、adopt 与 GC 代表流程；
3. 0.1 的发布资格 endpoint 是 CI 中的 MinIO；其他托管 S3-compatible 服务必须在部署方凭证可用时用相同最小权限流程另行 qualification，未验证前不得写入支持矩阵；
4. credential 故障、超时和错误 endpoint 的 public error 保持脱敏且 retryable 准确。

## 8. Generated artifacts and release supply chain

| ID | 场景 | 断言 |
|---|---|---|
| REL-01 | clean generation | 干净 checkout 只用 Makefile target 重建全部 committed generated files，零 diff |
| REL-02 | artifact inventory | npm/wheel/sdist/Go native/CLI 全部进入 SHA-256 与体积清单；release 同时附聚合 SPDX SBOM、license inventory，并逐制品 attestation |
| REL-03 | version coherence | Cargo/npm/Python/Go tag、native metadata 与 changelog 使用同一 semver/commit |
| REL-04 | clean consumer | 各语言从打包制品而非 workspace path 安装并完成 quickstart |
| REL-05 | offline runtime | 安装后的运行不联网下载 native library，不依赖 bindgen/build tool |
| REL-06 | size/symbol audit | 记录压缩/归档体积；Go 只要求 UniFFI ABI，Python 只导出模块初始化，Node 只允许 Node-API 注册与固定依赖的 CRC ABI；无 Debug path/secret/test hook |
| REL-07 | rollback | 同版本 artifact 不可重写；失败 release 可撤销渠道指针但保留可审计制品 |

## 9. Final acceptance

Rust 基线：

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

SDK 与发布：

```text
make sdk-check-generated
make test-sdk-go
make test-sdk-node
make test-sdk-python
make test-sdk
make package-sdk
make test-package-sdk
```

额外执行文档链接、独立发布词、`git diff --check`、crate dependency direction、无默认 feature build、锁文件与许可证审计。任何 Docker/目标 endpoint 缺失必须明确失败，不能把 release-blocking gate 静默 skip 为绿色。

## 10. Exit criteria

- SDK-01..09、FFI-01..07、LIFE-01..06、GO/NODE/PY/REL 全部有自动化证据；
- Go vertical gate 在扩 API 前单独全绿并保留 CI job；
- 六组合、PG17+MinIO（0.1 qualification endpoint）与 clean consumer smoke 全绿；
- 公开文档只声明实际构建和测试过的平台/版本；
- 无高优先级 review finding、未处理泄漏、生成 diff、unsafe/block_on 或架构反向依赖；
- `0007-p4-sdk-release-impl-plan.md` 与本文件、anchor P4 同步转 Implemented。

## 11. Implementation evidence（2026-08-21）

实现证据全部由仓库 target 重放，不依赖手工安装的生成器：

- Rust baseline：`make build check test fmt-check clippy clippy-strict doc audit deny typos`；
- adapter/real endpoint：`make test-contract` 全跑 db{sqlite,pg} × storage{memory,local,s3}，`make test-sdk-go-contract` 在 PostgreSQL 17 + MinIO 跑公开 Go facade、presign GET/PUT、finalize、adopt 与 GC；
- SDK：`make sdk-check-generated test-sdk test-sdk-go-musl`，其中 Go 使用 race detector，musl 产出 static ELF 并在 scratch 运行，Node/Python 覆盖取消、并发 close、event-loop/pending-task 与完整 L1 mapping；
- release：`make test-package-sdk` 从实际 CLI/Go archives、npm tgz、manylinux/musllinux wheels 与 sdist 建立干净 consumer；`sdk-artifact-audit` 校验 license、体积、符号、路径/secret/test-hook；
- CI：Go 1.23–1.25、Node 20/22/24、Python 3.10–3.14 分别从上传的 package artifact 安装；tag workflow 重跑全部 release-blocking gates，生成 SPDX/license/checksum/provenance，并禁止覆盖同名 release asset。

## Cross-references

- ← [`0001-holtfs-design`](./0001-holtfs-design.md)
- ↔ [`0007-p4-sdk-release-impl-plan`](./0007-p4-sdk-release-impl-plan.md)
- ↔ [Go SDK FFI spike](../../docs/research/spike-go-sdk-ffi.md)
- ↔ [Node VFS provider spike](../../docs/research/spike-platformatic-vfs-provider.md)
