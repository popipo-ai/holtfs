# Spike：Node VFS provider 生态站位

> 日期：2026-08-20
>
> 状态：DECIDED — v1 不实现 `@platformatic/vfs` provider
>
> 问题：P4 的 `sdk-node` 是否应直接实现 `@platformatic/vfs` provider，并以此替代 just-bash `IFileSystem` 适配层？

## 结论

**v1 不实现 `@platformatic/vfs` provider；继续按 ADR-0004 实现 just-bash 的异步 `IFileSystem`。** 两者不是同一个抽象层：just-bash 接口允许每次文件操作返回 `Promise`，适合调用 napi-rs 后面的异步 Rust facade；`@platformatic/vfs` 同时承诺同步 `node:fs`、文件描述符、随机/部分写、软硬链接、watch 与模块加载挂载。后者会迫使 HoltFS 在 Node 边界伪造同步 I/O 或扩大明确禁止的写语义，违反 adapter 全异步和受限写操作集两条架构红线。

不把这项决定解释为永久拒绝。`sdk-node` 会把 napi facade 与 just-bash adapter 分成独立模块，并保留从公开异步 SDK 构造其他生态 adapter 的空间。只有上游形成**纯异步、无需文件描述符/随机写/同步方法**的 provider 子契约，或 HoltFS 通过新 ADR 合法改变自身写语义时，才重新评估。

## 2026-08-20 上游快照

| 项目 | 当前版本/状态 | 与 HoltFS 的关系 |
|---|---|---|
| [`just-bash`](https://www.npmjs.com/package/just-bash) | `3.4.1`；Node `>=20.18.1`；beta | `IFileSystem` 的 I/O 方法以 `Promise` 为主，适合作为 Node L2 shell 的机制层 |
| [`@platformatic/vfs`](https://www.npmjs.com/package/@platformatic/vfs) | `0.4.0`；Node `>=22`；6 个 dependents | 面向完整 Node `fs` 兼容与进程内 mount，provider 同时暴露 sync/async 与 fd 语义 |
| [`@cloudflare/dofs`](https://github.com/cloudflare/computer/tree/main/packages/dofs) | preview only，README 明示 API 不稳定且不适合生产 | 其 `SQLiteWorkspaceProvider` 是完整 provider 的一个平台内实现，不构成 HoltFS 必须兼容的稳定标准 |

版本由 npm registry、上游仓库与打包后的 `.d.ts`/实现交叉核对。依赖在 P4 中精确锁定；升级时重跑本 memo 的接口差异检查。

## 接口差异

### just-bash `IFileSystem`

当前接口把 `readFile`、`readFileBuffer`、`writeFile`、`appendFile`、`stat`、`mkdir`、`readdir`、`rm`、`cp`、`mv` 等 I/O 定义为 `Promise`。两个同步方法不触碰后端：`resolvePath` 只做路径计算，`getAllPaths` 允许外部实现返回空数组。这个形状可以保持：

```text
just-bash command
  → async IFileSystem adapter
  → public sdk-node async method
  → napi-rs
  → Rust facade/core/adapters
```

但 `3.4.1` 的接口已经扩展到 `chmod`、软/硬链接、`lstat`、`realpath` 与 `utimes`。HoltFS v1 不会为满足 TypeScript 形状而引入这些领域语义：adapter 对禁止能力返回稳定的 Node `ENOSYS` 映射，Node shell 构造器不注册依赖这些能力的命令。`appendFile` 仍实现为完整 read + checked concatenate + whole-file write，和 Rust L2 一致。

### `@platformatic/vfs` `VirtualProvider`

`VirtualProvider` 的 essential primitives 成对出现：`open/openSync`、`stat/statSync`、`readdir/readdirSync`、`mkdir/mkdirSync`、`rmdir/rmdirSync`、`unlink/unlinkSync`、`rename/renameSync`。默认的 `readFile`/`writeFile`/`appendFile` 又建立在可读写 file handle 上；完整 VFS 还公开 `readSync`、`writeSync`、watch、symlink、module hooks 与 process mount。

这导致三个不可接受的失真：

1. napi-rs 的 async future 不能在 Node 主线程上被同步 provider 方法等待；引入 `block_on` 会把异步边界倒置并制造死锁风险。
2. `openSync` + fd + positional write 隐含随机/部分写和文件锁式生命周期，而 HoltFS 的写安全网明确只有整体覆写、受限 append、软删除与移动。
3. provider 目标是让通用 Node 程序相信自己面对完整 `node:fs`；HoltFS 若大量返回 `ENOSYS`，形式兼容却语义不兼容，生态价值反而为负。

因此“只实现 Promise API”也不是诚实的 `@platformatic/vfs` provider：它无法满足 provider 基类及其同步 consumer 的契约。

## P4 Node 边界

P4 采用三个小模块，避免绑定生成器或 shell 生态支配公开 API：

```text
crates/sdk-node/              napi-rs 机制层；只映射 DTO、错误、取消和生命周期
sdk-node/src/client.ts        稳定、惯用的公开 TypeScript API
sdk-node/src/just-bash-fs.ts  可选 IFileSystem adapter；只依赖公开 client
```

- napi 公开方法返回 `Promise`，`AbortSignal` 通过显式取消 token 传回 Rust；取消后等待底层 future 收敛。
- `HoltFsError` 无损保留六字段，同时把稳定错误码映射为合适的 Node `code`；不得泄露 SQL、凭证或生成器类型。
- just-bash adapter 做 Node 风格路径规整后再进入 `WorkspacePath` 的严格验证边界；不能把 core 改成静默 sanitize。
- `readFileBuffer` 和所有写内容保持字节语义；跨 napi 后立即拥有自己的副本。
- `getAllPaths()` 返回空数组，避免维护可能陈旧的全树同步缓存；glob/find 通过受支持的 async 命令或 HoltFS 查询执行。
- symlink、hard link、chmod、utimes 与完整 POSIX fd surface 均明确不支持；不得在 Rust core 中增加占位实现。

## 重新评估触发器

满足任一条件时开新 spike，而不是直接修改本结论：

1. `@platformatic/vfs` 发布稳定的 async-only provider 子接口，且无需实现 sync/fd/positional write；
2. Node core 的 VFS 提案形成稳定标准，并明确支持 capability-restricted、async-only backend；
3. 有真实 consumer 只使用 provider 的异步受限子集，且能够在类型与运行时同时拒绝同步/随机写；
4. 项目通过新 ADR 改变“库而非 mount”或“禁止部分/随机写”的既有决策。

## P4 验证要求

- 精确锁定 just-bash，移植的 conformance fixture 必须随上游接口版本更新，不得沿用旧版本通过记录；
- TypeScript 编译期断言 `JustBashFs satisfies IFileSystem`；每个必需方法都有 happy path 或稳定 unsupported path；
- just-bash 端到端覆盖二进制 read、整体 write、append、tree/stat、copy/move/remove，以及被禁命令；
- `AbortSignal`、并发 `close()`、错误六字段、无 Node event-loop 阻塞进入 SDK parity matrix；
- 不添加 `@platformatic/vfs` 运行时依赖，不对 `node:fs`、module loader 或 `process` 做全局 patch。

### 实施时的 package 声明缺口（2026-08-20）

精确安装 `just-bash@3.4.1` 后确认其运行时 CJS/ESM bundle 完整，但 npm tarball 的入口 `.d.ts` 引用了未打包的 `dist/security/*`、`dist/transform/*`，且 `DirentEntry`、`ReadFileOptions`、`WriteFileOptions` 没有从 package 入口导出。TypeScript 7 会因此在第三方声明检查阶段失败。这不改变 `IFileSystem` 的运行时或结构契约；P4 adapter 继续从入口导入公开 `IFileSystem` 并用 `implements` 做完整结构检查，对三个未导出的 shape 定义等形私有类型，同时仅对依赖声明启用 `skipLibCheck`。本仓库 `src/**/*.ts` 的 strict 检查不放宽。升级 just-bash 时必须先检查上游 tarball 是否已补齐声明，补齐后删除该兼容措施。

## 参考

- [just-bash npm 与当前接口说明](https://www.npmjs.com/package/just-bash)
- [just-bash 上游仓库](https://github.com/vercel-labs/just-bash)
- [`@platformatic/vfs` npm](https://www.npmjs.com/package/@platformatic/vfs)
- [`@platformatic/vfs` 上游仓库](https://github.com/platformatic/vfs)
- [`@cloudflare/dofs` README](https://github.com/cloudflare/computer/tree/main/packages/dofs)
- [ADR-0004](../adr/0004-shell-layer-reuse-strategy.md)
- [just-bash conformance spike](./spike-just-bash-ifilesystem-conformance.md)
