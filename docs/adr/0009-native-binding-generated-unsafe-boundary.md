# ADR-0009: Native binding 的生成 unsafe 边界

**Status:** Accepted
**Date:** 2026-08-20

## Context

P4 设计要求 Node 使用 napi-rs、Python 使用 PyO3，同时要求所有仓库 Rust crate 根使用 `#![forbid(unsafe_code)]`。UniFFI 与 PyO3 的实际路线能保留该 lint；但对 napi-rs `3.12.1` 做最小真实编译后，`#[napi]` 展开代码包含 Node-API 回调所需的 `unsafe fn`，注册使用 `#[ctor(unsafe)]`，并由宏生成局部 `allow(unsafe_code)`。Rust 的 `forbid` lint 不可被任何子作用域降低，因此编译直接报 `E0453`。

这不是 HoltFS 源码主动调用不安全 API，也不存在关闭注册 glue 的官方 feature。若坚持 Node binding crate 根 `forbid`，只能放弃已冻结的 napi-rs 路线、手写更危险的 C ABI，或不交付 Node SDK。

## Decision

仅 `holtfs-sdk-node` 这个隔离的 Node-API mechanism crate 使用 `#![deny(unsafe_code)]`；所有 core、facade、adapter、UniFFI 与 PyO3 crate 继续使用 `#![forbid(unsafe_code)]`。

`deny` 允许上游 `#[napi]` 宏展开的局部 allow 生效，但以下不变量必须机械检查：

1. `crates/sdk-node/src` 与 `build.rs` 不得出现手写 `unsafe fn`、`unsafe {}`、`unsafe impl`、`extern "C"`、`no_mangle` 或 `export_name`；
2. Node crate 只做参数复制/校验、结构化错误转换和调用私有 native bridge，不持有数据库、storage 或领域策略；
3. 所有 JavaScript buffer 进入异步任务前复制成 Rust-owned bytes，返回值重新分配为 JavaScript-owned `Buffer`；
4. 预期失败全部走 `Result`，不依赖 panic 穿过 Node-API；
5. napi-rs/napi-derive 精确锁版本；升级必须重跑源扫描、Node parity、取消/close 与 consumer smoke。

## Consequences

### Benefits

- 保留 napi-rs 官方的 Node-API 注册、值转换和 async runtime glue，不引入手写 FFI；
- 安全例外缩到一个无领域策略的薄 crate，其他 HoltFS crate 的不可降级 `forbid` 不变量不变；
- `deny` 仍会拒绝今后误写到仓库源文件的 unsafe，额外文本门禁覆盖宏局部 allow 可能掩盖的源级回归。

### Costs / Risks

- 编译器不再单独证明这个 crate 的完整宏展开树不含 unsafe；其 soundness 依赖固定版本 napi-rs 的上游实现；
- 每次升级 native binding 依赖都属于安全边界变更，需要人工 review 生成 diff 与依赖审计；
- 文档与自动化必须长期维护这个唯一例外，防止 `deny` 扩散到其他 crate。

## Alternatives Considered

- **继续 crate 级 `forbid`**：真实编译报 `E0453`，无法生成可加载的 Node addon。
- **手写 Node-API/C ABI**：直接违反无手写 unsafe 红线，且把内存、panic 与符号注册责任转移到本仓库，风险更高。
- **UniFFI 加第三方 Node loader**：缺少与当前异步/取消要求匹配的受支持生成器，并增加另一层不透明 native 依赖。
- **Wasm**：当前 sqlx、Tokio、PostgreSQL 与 S3 native adapter 不能迁移到浏览器式 Wasm 执行模型。

## Amendments

- 2026-08-20：napi-rs `3.12.1` / napi-derive `3.6.3` 的最小编译与上游生成源码核验完成，接受该隔离例外。
