# P4 实施计划 —— 三语言 SDK、私有 FFI 桥与发布制品

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-08-21

## 0. Readiness and fixed decisions

P0–P3 已关闭，Rust facade/core/adapters/shell 是唯一领域语义实现。P4 只增加语言边界、惯用 wrapper、打包与发布，不在 SDK 重写 revision、CAS、staging、审计或 shell 命令语义。

固定调用方向：

```text
Node public TypeScript → napi-rs ┐
Python public package → PyO3    ├→ holtfs facade → core ports → db/storage adapters
Go public API → internal UniFFI ┘
```

生成代码、napi/PyO3/UniFFI DTO 与 native handle 都是私有机制，不得进入公开签名。三种 SDK 均不能接收宿主 DB transaction/client 或 storage client；它们使用自己的最小权限 DB URL 与 S3-compatible 配置，跨宿主业务表的流程继续使用 staging/saga。

Node L2 受 [ADR-0004](../../docs/adr/0004-shell-layer-reuse-strategy.md) 约束：实现 just-bash 的 async `IFileSystem` 作为主要集成面；另提供 `Client.exec()` 经 FFI 调用 Rust L2，仅用于跨 SDK parity fixture（与 Python/Go 对齐）。根据 [VFS provider spike](../../docs/research/spike-platformatic-vfs-provider.md)，v1 不实现 `@platformatic/vfs` provider，也不提供同步 `node:fs`、fd、随机/部分写或 mount 形态。

## 1. Toolchain and dependency pins

2026-08-20 通过 crates.io、npm registry、PyPI/本机工具与上游仓库交叉检查后，P4 精确锁定以下工具；依赖升级单独评审并重跑生成 diff、ABI 与全平台矩阵：

| 边界 | 精确版本 | 选择理由 |
|---|---|---|
| Go FFI | `uniffi = 0.31.0` + `uniffi-bindgen-go v0.7.1+v0.31.0`（revision `0b7fb4c`） | 这是当前最新的**精确兼容对**；generator 同时固定 tag 对应的 Git revision，避免可移动 tag 破坏重现；UniFFI `0.32.0` 已发布但 Go generator 尚无对应 release，不能混搭 |
| Rust cancel | `tokio-util = 0.7.19` | 使用 `CancellationToken`；adapter 保持原生 async |
| Node native | `napi = 3.12.1`、`napi-derive = 3.6.3`、`@napi-rs/cli = 3.8.6`、`cargo-zigbuild = 0.23.0`、Zig `0.16.0` | 当前稳定 release；只启用所需 Node-API/async features，并把 Linux x64 addon 的 glibc ABI floor 固定为 2.30 |
| Node shell | `just-bash = 3.4.1` | 当前 npm release；接口变化由本仓库 conformance fixture 钉住 |
| Python native | `pyo3 = 0.29.2`、`pyo3-async-runtimes = 0.29.0`、`maturin = 1.14.1` | 同代 PyO3/asyncio bridge；以 abi3 wheel 为目标 |

仓库不得依赖全局安装的 bindgen/CLI 才能重现产物。Makefile target 固定工具版本并由 lockfile/checksum 驱动；CI 重新生成后必须 `git diff --exit-code`。

## 2. Cross-language public contract

第一道 vertical gate 的三语言最小公共能力完全一致：

```text
open(config, workspace, actor)
mkdir(path, parents)
write(path, bytes, write options)
read(path) -> owned bytes + mime type + inline
exec(shell source) -> status + owned stdout bytes + stderr
close()
```

扩全 API 后覆盖 Rust L1 的 read URL、edit、move/remove/restore、list/find/grep/stat/log/undo、staging、browser upload、adopt 与 GC。SDK 不公开 L0 port trait、`OpCtx.tx`、sqlx/object_store 类型或 Rust builder 类型。

公开配置使用各语言自己的非穷尽/可扩展结构，字段与 `FsConfig` 一一对应。所有路径在语言层只做该生态必要的绝对路径规整，进入 Rust 前仍由 `WorkspacePath` 严格拒绝 traversal、NUL 与非规范路径。字节跨边界立即复制并由接收侧拥有，任何层不得保留外语 runtime pointer。

三语言错误都无损保留稳定六字段：

```text
code, message, hint, path, constraint, retryable
```

- Go：`*FsError` 实现 `error`，可由 `errors.As` 识别；context 取消在底层收敛后返回 `context.Canceled`/`DeadlineExceeded`。
- Node：`HoltFsError extends Error`，六字段为只读属性，Node `code` 保持稳定 HoltFS code。
- Python：`HoltFsError(Exception)`，六字段为只读属性并可序列化为 dict。

`close()`/`Close()` 幂等；进入 closing 后拒绝新调用，取消全部 active operation，等待底层 future 收敛后才释放 native handle。finalizer 只作遗忘 close 的最后安全网，不能替代显式生命周期。

## 3. Repository shape

```text
crates/sdk-ffi/                 # Go 私有 UniFFI bridge；runtime/cancel/DTO/error/handle
crates/sdk-node/                # napi-rs native mechanism
crates/sdk-python/              # PyO3 native mechanism
sdk-golang/
  client.go                     # 稳定公开 Go API
  errors.go                     # *FsError
  internal/bindings/            # 生成 Go binding，不允许被外部 import
  internal/native/              # 分 libc 的链接选择与受支持平台约束
sdk-node/
  src/client.ts                 # 稳定公开 TypeScript API
  src/just-bash-fs.ts           # 可选 IFileSystem adapter
  src/errors.ts
sdk-python/
  holtfs/                       # 类型提示与薄 Python wrapper
```

除 `holtfs-sdk-node` 外，每个 Rust crate 根继续 `#![forbid(unsafe_code)]`。真实编译证明 napi-rs `3.12.1` 的 `#[napi]` 会展开 `unsafe fn` 与 `#[ctor(unsafe)]`，且上游局部 allow 无法降低 crate 级 `forbid`；因此 [ADR-0009](../../docs/adr/0009-native-binding-generated-unsafe-boundary.md) 将这个唯一、隔离的 Node-API mechanism crate 收窄为 `#![deny(unsafe_code)]`，只允许上游宏生成代码局部降级。PyO3/UniFFI crate 仍为 `forbid`。仓库源文件一律不得手写 `unsafe` block、C ABI 或导出符号，并由 Makefile 扫描门禁机械检查。

## 4. Phases

### Phase 4.0 — contracts, pins and automation

1. 冻结本 spec 与验证计划，关闭 VFS provider 开放问题，更新 anchor/索引。
2. 增加 Makefile 的 `sdk-generate`、`sdk-check-generated`、`test-sdk-go`、`test-sdk-node`、`test-sdk-python`、`test-sdk` targets；不新增独立 shell script。
3. 固定 Node workspace/package manager、Python build metadata、Go module/toolchain 与 Rust FFI dependencies；lockfile 全部提交。
4. 定义跨语言 DTO/error/lifecycle contract fixture，fixture 是数据而不是复制三份断言逻辑。

### Phase 4.1 — Go vertical gate（阻塞后续全量）

1. `sdk-ffi` 以 UniFFI macro 暴露私有 object；内部持有受管理 Tokio multi-thread runtime，把 facade future `spawn` 后 await，绝不在 adapter 或 bridge 中 `block_on`。
2. 每个 operation 先同步注册唯一 token，再启动 async call；取消与 close 通过 `CancellationToken` 唤醒 future。token 注册/删除、task join 和 handle 销毁均有计数不变量。
3. 完成 SQLite file + memory 的 `open → mkdir → write bytes → read → structured error → shell exec → close`；schema provision 只经 `holtfs-schema` 显式入口。
4. 生成 binding 放进 `sdk-golang/internal/bindings`；公开 wrapper 只暴露 `context.Context`、Go DTO、`[]byte` 与 `*FsError`。
5. 通过生成可复现、`go test -race`、取消/并发 close/无 goroutine 与 handle 泄漏、glibc 与 musl 链接、Alpine builder → static ELF → `scratch` smoke。

Phase 4.1 未全部通过时，不扩展 Go API，也不并行复制未验证的生命周期机制到 Node/Python。

### Phase 4.2 — shared SDK contract and complete Go API

1. 把 vertical gate 中稳定的 DTO/error/cancel/lifecycle mechanism 抽成小模块；机制层不增加领域策略。
2. 按 Rust L1 分组扩 Go API：tree/read-write → history/search → staging/upload → adopt/GC。
3. 大字节 API 同时提供 owned `[]byte` 基础方法和惯用 `io.Reader`/`io.Writer` helper；helper 仍受 max file/output limit，不能引入 partial write。
4. 在 PG17 + real S3-compatible endpoint 跑代表流程；六组合 adapter matrix 继续由 Rust SSOT 运行，Go 跑公开 facade parity 而不复制全部 adapter internals。

### Phase 4.3 — Node SDK and just-bash adapter

1. napi-rs 只暴露异步 facade method、DTO、错误、取消和 close；公开 TypeScript wrapper 隔离 native addon shape。
2. `AbortSignal` 取消必须等待 native future 退出；并发 close 与 Node worker/event-loop 生命周期进入测试。
3. 实现 just-bash `3.4.1` `IFileSystem`：字节 read、整体 write、checked append、tree/stat/copy/move/remove；`resolvePath` 纯计算，`getAllPaths()` 返回空数组。
4. chmod、symlink、hard link、utimes 与依赖这些能力的 shell command 返回稳定 `ENOSYS`/unsupported；不向 core 添加伪实现。
5. 移植并扩展 conformance fixture，运行 just-bash 端到端；不得执行用户 JavaScript/Python，也不启用 network command。

### Phase 4.4 — Python SDK

1. PyO3 + `pyo3-async-runtimes` 把 Rust future 交给 asyncio；不占住 GIL 等待 I/O，不在 adapter 中阻塞。
2. 公开 async client 与 `async with` 生命周期；同步 convenience API 不进入 v1，避免嵌套 event loop 和隐藏 `block_on`。
3. wheel 使用 abi3，首发 Python 3.10–3.14、Linux x86-64 glibc/musl；类型提示、异常六字段与 owned `bytes` 纳入 wheel smoke。
4. 运行与 Go/Node 相同的 facade parity fixture，并覆盖 task cancellation、async context manager 与重复 close。

### Phase 4.5 — release and docs closure

1. GitHub Actions 构建 Rust crate/CLI、npm native packages、Python wheels、Go native assets；全部 artifact 纳入 SHA-256/体积清单，产物集合生成聚合 SBOM 与 license inventory，并对每个 release subject 生成 provenance。
2. Go 首发只支持 Linux x86-64 glibc/musl，`CGO_ENABLED=1`；其他 `GOOS/GOARCH` 编译期明确失败。Node/Python 支持矩阵按实际 CI artifact 声明，不发布未验证 target。
3. 增加 Rust/Node/Python/Go quickstart、配置与最小权限说明、事务能力表、迁移/adopt 指南、版本兼容表。
4. 三语言 parity、真实端点、release install smoke、依赖审计与独立发布扫描全绿后，anchor P4/spec 状态转 Implemented。

## 5. Definition of Done

- 三种 SDK 的公开 API 不泄漏生成器/Rust 内部类型，领域行为与 Rust facade 一致；
- 所有 native Rust crate 无手写 unsafe、无 `block_on`、无同步 adapter method；
- cancel/close/error/bytes 生命周期在三种 runtime 下有自动化竞争与泄漏证据；
- Node L2 只走 just-bash async adapter，不注册禁止能力，不 patch 宿主全局 `fs`；
- Go glibc/musl 与 Python/Node 声明平台均由真实 install/consumer smoke 证明；
- 生成物可复现，release artifact 有 checksum/SBOM/provenance，文档与实际支持矩阵一致；
- Rust 全门禁、adapter 六组合与三语言 SDK parity/真实端点门禁全绿。

## 6. Closure（2026-08-21）

Phase 4.0–4.5 已按本计划关闭。共同 fixture 位于 `sdk-contract/fixture-v1.json`；私有 bridge、三种惯用 wrapper、just-bash adapter、glibc/musl native packaging、干净 consumer matrix、真实 PostgreSQL 17 + MinIO 流程及不可覆盖的 GitHub Release pipeline 均已落地。可重复命令与实际证据登记在 [`0008-p4-sdk-release-verification-plan`](./0008-p4-sdk-release-verification-plan.md#11-implementation-evidence2026-08-21)。公共 npm/PyPI/Go proxy 与静态站仍是渠道运维动作，不属于 P4 代码缺口，启用前不得宣称可用。

## Cross-references

- ← [`0001-holtfs-design`](./0001-holtfs-design.md)
- ↔ [`0008-p4-sdk-release-verification-plan`](./0008-p4-sdk-release-verification-plan.md)
- ↔ [Go SDK FFI spike](../../docs/research/spike-go-sdk-ffi.md)
- ↔ [Node VFS provider spike](../../docs/research/spike-platformatic-vfs-provider.md)
- ↔ [ADR-0004](../../docs/adr/0004-shell-layer-reuse-strategy.md)
