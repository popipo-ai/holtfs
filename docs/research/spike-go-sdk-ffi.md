# Spike：Go SDK FFI 可行性

> 日期：2026-08-20  
> 状态：PASS WITH GATES  
> 问题：P4 能否在不重写 Rust core、不引入独立服务的前提下交付可嵌入 Go 服务的 `sdk-golang`？

## 结论

**可行，但不是纯 Go 依赖。** 推荐形态是：公开的惯用 Go API 包装私有的生成绑定，生成绑定经 cgo 调用 Rust `staticlib`；Rust 侧新增极薄的 `sdk-ffi` crate，只做类型转换、异步 runtime 桥接和生命周期管理，所有文件系统语义仍由 facade/core 实现。

首发会改变 consumer 的构建约束：`CGO_ENABLED=1`、目标平台 C 编译器和与 libc/架构匹配的 Rust 静态库成为必需。已检查的代表性 Go consumer 当前使用 Go 1.25 + Alpine，并显式以 `CGO_ENABLED=0` 构建；它需要改为 musl cgo builder，但最终产物仍可保持单个静态 ELF，并放入 `scratch`/Alpine runtime 镜像。

本结论不包含“共享宿主 Go 数据库事务”。Go driver 的连接/事务对象不能穿过 FFI 与 Rust sqlx 连接合并；`sdk-golang` 与 Node/Python SDK 一样，只承诺单 op、多 HoltFS op 原子性，跨宿主业务表仍使用 staging/saga。

`sdk-golang` 也不会复用宿主已有的 Go DB/storage client：Rust adapters 需要自己的 PostgreSQL 连接串与对象存储配置。已检查的代表性 consumer 已有直连 PostgreSQL 的运维命令和相应环境变量，因此网络与 secret 分发路径存在；主服务仍需新增仅授权 `holtfs` schema 的专用连接配置。

## 实测证据

2026-08-20 在本机 Docker 做了两个一次性 smoke；临时源码和镜像均不作为仓库产物保留。

| 验证项 | 环境 | 结果 |
|---|---|---|
| Rust `staticlib` → cgo → Go 可执行文件 | Rust 1.95、Go 1.25 Alpine、musl | PASS：`CGO_ENABLED=1` + external static link 产出静态 x86-64 ELF，并在 `scratch` 中运行 |
| 生成绑定不突破无手写 unsafe 约束 | `#![forbid(unsafe_code)]` + `#[uniffi::export]` | PASS：宏生成 scaffolding 可编译；直接手写 Rust 2024 `no_mangle` 则会被 lint 拒绝 |
| 当前 Go 生成器可消费 Rust library metadata | `uniffi-bindgen-go` `v0.7.1+v0.31.0`、UniFFI 0.31.x | PASS：从编译库生成 `.go` + `.h` |
| 生成 Go 绑定 → musl Rust `staticlib` | 同上 | PASS：绑定调用实际 Rust 导出，最终仍为静态 ELF |

该 smoke 证明的是工具链和交付形态，不替代 P4 对真实 DB/storage I/O、取消、并发 close、panic 隔离和内存生命周期的集成测试。

## 上游现状

- [UniFFI 官方文档](https://mozilla.github.io/uniffi-rs/latest/)只把 Kotlin、Swift、Python列为完整支持；Go 属于第三方 binding，因此不能把生成器的 API 直接当 HoltFS 公共 API。
- [`uniffi-bindgen-go`](https://github.com/NordSecurity/uniffi-bindgen-go) 当前版本为 `0.x`，README 明确提示生成绑定的稳定性尚未确定；`v0.7.1+v0.31.0` 固定在 UniFFI 0.31.0，版本必须成对锁定。实现同时固定该 tag 对应的 revision `0b7fb4ceef12021bd7f790cc516fa9133e001813`，避免 tag 漂移。其 2026-04-16 release 修复过 async error propagation，也说明 async 路径仍需回归测试。
- [Go cgo 文档](https://pkg.go.dev/cmd/cgo)明确：使用 `import "C"` 时不能以 `CGO_ENABLED=0` 构建，交叉编译需指定目标 C 编译器；`${SRCDIR}` 可用于链接随 package 分发的预编译静态库。
- [Rust Reference 的 linkage 章节](https://doc.rust-lang.org/reference/linkage.html)明确把 `staticlib` 定位为链接进非 Rust 应用的系统静态库；它包含 Rust 上游依赖，但外部链接方仍须补齐系统库。
- [`cbindgen`](https://github.com/mozilla/cbindgen)可以从 Rust C API 生成头文件，但它只解决 header 同步，不消除 Rust 2024 导出符号所需的 unsafe attribute，也不提供对象、错误和 async scaffolding。
- 代表性 consumer 使用的对象存储提供 [S3-compatible endpoint](https://www.alibabacloud.com/help/en/oss/developer-reference/use-aws-sdks-to-access-oss)，`object_store::AmazonS3Builder` 也支持自定义 endpoint 与 virtual-hosted style，配置路径成立。但提供方只支持 S3 API 子集、要求 virtual-hosted style，且中国大陆新 bucket 的公网 endpoint 还有 CNAME 限制，因此真实凭证回归仍是集成 gate，不能只凭协议兼容性宣布通过。

## 方案比较

| 方案 | 单一语义实现 | 保持库形态 | Go 构建成本 | 结论 |
|---|---:|---:|---:|---|
| 用 Go 重写 core/adapters | ✗ | ✓ | 低 | 拒绝：两套 revision/CAS/staging/审计语义必然漂移 |
| HTTP/sidecar | ✓ | ✗ | 低 | 留待后续版本：引入部署、网络与鉴权边界，偏离 v1 嵌入式库定位 |
| 手写 C ABI + `cbindgen` | ✓ | ✓ | 中 | 技术可行，但需要手写/审计 unsafe 导出和 async handle 协议；仅作生成路线失败时的后备方案，启用前必须新 ADR |
| UniFFI 私有桥 + 公开 Go wrapper | ✓ | ✓ | 中 | **P4 推荐**：生成代码吸收不安全细节，公开 API 不受生成器形状支配 |

## 推荐边界

调用方向固定为：

```text
sdk-golang public API
  → internal generated binding
  → UniFFI C ABI
  → sdk-ffi
  → holtfs facade
  → core ports
  → db/storage adapters
```

- `sdk-ffi` 只做机制：输入验证后的 DTO 转换、opaque object 生命周期、Tokio runtime 调度、取消桥、结构化错误映射。它不得承载授权、重试、业务表访问或新的文件系统语义。
- `sdk-golang` 负责 Go 语言策略：`context.Context`、惯用命名、`[]byte`/`io.Reader` 适配、`errors.As` 可识别的 `*FsError`、幂等 `Close()`。生成 package 放在 `internal/`，不得从公开签名泄漏生成类型。
- FFI 不保留 Go pointer；跨边界的字符串/字节在调用方立即复制，buffer 只由分配侧释放。所有 opaque handle 都要有一次且仅一次释放测试。
- 所有 panic 必须在生成 scaffolding 边界转为结构化 `internal` 错误，不得 unwind 进入 Go。

## Async、取消与 runtime

HoltFS adapters 依赖 Tokio，不能只让 Go event loop 直接 poll sqlx/object-store future。`sdk-ffi` 应持有受管理的多线程 Tokio runtime，把真实 facade future spawn 到该 runtime，再让 UniFFI future await task 结果；不得在 adapter 中加入 `block_on`。

当前 `uniffi-bindgen-go` 的 async wrapper 会在 Go channel 上等待完成，适合表现为同步 Go 方法，但没有原生 `context.Context` 取消。公开 API 必须补一条库级取消通道：

```text
Go method(ctx)
  → 启动私有生成调用
  → Rust operation + CancellationToken
ctx.Done()
  → token.cancel()
  → Rust task 收敛为 cancelled FsError
  → 等待私有调用退出后返回
```

禁止在 `ctx.Done()` 后直接遗弃仍在运行的 goroutine/future。P4 退出测试需覆盖取消 DB 等待、对象上传、并发 `Close()`，并用 goroutine 数量与 handle 计数证明无泄漏。

## 发布边界

P4 首发阻塞矩阵为 Linux x86-64 的 glibc 与 musl 两套静态库；musl 形态必须通过 Alpine builder → 静态 ELF → `scratch` 运行测试。其他 `GOOS/GOARCH` 使用 build constraints 明确报 `unsupported`，不得误链不匹配的 native asset。

Go module 会随平台静态库增大。P4 发布前必须记录每个 `.a` 与 module zip 的压缩体积，并做许可证/符号导出审计；若多平台资产导致 module 体积不可接受，再拆分平台子模块，不能改成构建时静默联网下载。

版本规则：

1. 精确锁定 UniFFI、Go 生成器和 Rust toolchain，三者升级走单独 PR。
2. 生成代码必须可复现，CI 重新生成后要求 `git diff --exit-code`。
3. Go 公共 API 自己遵循 semver；内部 ABI 与生成器可变，但同一 release 的 `.go`、header、`.a` 必须来自同一 commit。
4. `CGO_ENABLED=0` 和错误 libc/架构必须在编译期给出清楚提示。

## Consumer 接入清单

P4 SDK 完成不等于 consumer 可以零改动接入。宿主侧至少需要：

1. builder 开启 `CGO_ENABLED=1`，安装目标 C toolchain；musl 构建使用与 native asset 一致的链接参数，runtime 仍可只复制单个可执行文件。
2. 给 HoltFS 单独提供 PostgreSQL URL/secret，并把数据库权限限制到 `holtfs` schema；不能把 Go `pgxpool.Pool` 或 HTTP 数据 client 传给 SDK。
3. 给 Rust storage adapter 单独提供 S3-compatible endpoint、bucket、region、virtual-hosted style 与最小权限凭证；用真实 endpoint 跑 PUT/GET/LIST/DELETE、presign GET/PUT、multipart 和 ETag/hash 行为测试。
4. 宿主先完成 workspace 授权，再把 `workspace_id` 与 actor/session/turn 传入 SDK；HoltFS 不读取宿主用户表。
5. 现有 workspace 文件不能继续与 HoltFS 双写；接入前选择一次性迁移或 P2 `adopt`，之后由 HoltFS 排他接管该命名空间。

## P4 进入与退出条件

进入完整实现前，先用真实 HoltFS facade 完成一条竖切 spike：SQLite + memory 的 `open → mkdir → write bytes → read → structured error → shell exec → close`，并加入超时取消。只有以下条件全部通过才扩展到全 API：

- crate 保持 `#![forbid(unsafe_code)]`，仓库无手写 unsafe；
- `go test -race` 通过并发读写、取消和 close；
- `FsError` 六字段无损映射，panic 不越过 FFI；
- Linux x86-64 glibc/musl 双构建通过，musl 产物在 `scratch` 运行；
- 真实 PG + S3 契约代表流程通过；
- 目标 S3-compatible endpoint 的真实凭证回归通过，不依赖“理论兼容”；
- 生成代码可复现，native asset 有 checksum/SBOM，module 体积已记录；
- 明确记录 Go SDK 不支持宿主 driver 事务共享。
