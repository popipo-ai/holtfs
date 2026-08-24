# HoltFS — Agent Guide

> 本文件是本仓库 AI agent（以及人类贡献者）的约束性工程规范。`CLAUDE.md` 通过 `@AGENTS.md` 引用本文件。

## Project Rules（HoltFS 特有，优先级最高）

1. **独立发布红线**：仓库任何文件（代码、文档、注释、commit message、测试数据）**不得出现宿主项目代号**（GitHub org URL `popipo-ai` 除外）。本仓库独立开源发布，宿主集成信息不落地于此。
2. **分层方向不可反转**：调用方向 `shell → core → adapters`；crate 依赖方向 `shell → core ← db/storage`（**port trait 与领域类型定义在 `holtfs-core`，adapter 实现 crate 依赖 core，core 不依赖任何 adapter crate**，装配在 facade）。`holtfs-shell` 只经 `CommandRegistry` 分发命令，不绕过注册表直连 core。
3. **Adapter 全异步**：`DbAdapter` / `StorageAdapter` 一律 async，**禁止同步阻塞方法，任何实现不得 `block_on`**。`clippy.toml` 已禁 `std::fs::*`/`std::process::Command` 作为互保。
4. **迁移只在 `holtfs-schema`**：`holtfs-db` 与 `holtfs-core` 永不执行 DDL；runtime 只读检查契约版本（`SELECT max(version)`）。契约唯一事实源是 `specs/schema/`，DDL 变更必须同步契约文档与 `SCHEMA_VERSION`。唯一例外：bound layout 的物理表 DDL 与迁移记账由宿主拥有（见红线 7），runtime 对它们改验 layout contract version + catalog 校验，holtfs-schema 同样不为它们生成 DDL。
5. **Adapter 改动必须跑契约测试全矩阵**：db{sqlite, pg} × storage{memory, local, s3} 的行为测试套件参数化全跑，不得只测单后端。
6. **设计文档锚点与 ADR 效力**：`specs/feat/0001-holtfs-design.md` 是项目的 anchor spec。代码与它有出入时，要么改代码，要么先改 spec 并在 commit message 说明——不允许静默漂移。`Accepted` 状态的 ADR（`docs/adr/`）具有同等约束力：推翻旧决策 = 新 ADR + 旧 ADR 标记 `Superseded`，不得改写既有 ADR 的历史结论。
7. **表所有权边界（字段级）**：fs 逻辑契约（`nodes` / `revisions` / `op_log` / `workspaces` 及 staging/upload/lease 协调表）的**映射字段**由 HoltFS 独占 mutation authority——宿主永不直接写映射字段，HoltFS **永不读写未映射的宿主字段，永不提供访问宿主业务表的 API，永不 join 业务表**。物理布局由 `DbLayout` 决定：`managed`（默认，HoltFS 规范表，可配 schema）或 `bound`（**仅 PostgreSQL**，绑定宿主既有合约兼容表；仅 identifier mapping，identifier 连接前校验并 quote）。最易发生的无意违反仍是「为一个报表顺手 join 业务表」——一旦破例，「宿主可只授予映射列权限」这条安全承诺立即作废，prompt injection 的可触及边界随之扩大到整个业务库。bound 表的数据库角色必须用 **column-level GRANT** 钉死边界（仅映射列可读写，扩展列零授权），不得用表级授权代替。注意事务共享不算违反：`OpCtx.tx` 在宿主连接上写的仍然只是自己的映射字段（PG 事务边界是连接级，表所有权是字段级）。可绑单元只有 `file_graph` 关系闭包（`nodes` + `revisions` + `revision_metadata`）整体绑定，其余表恒 managed。见 [ADR-0011](docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)（现行决策；承接并收紧 [ADR-0010](docs/adr/0010-logical-contract-physical-layout.md)，后者 supersede [ADR-0003](docs/adr/0003-table-ownership-boundary.md)）。
8. **`DbAdapter` object-safety 不变量**：`Arc<dyn DbAdapter>` 是架构约束，**trait 方法禁止引入任何泛型参数**——包括「让方法接受泛型 sqlx `Executor`」这种最直觉的写法，实测触发 `E0038: not dyn compatible`。宿主事务一律经 `OpCtx.tx: Option<&mut (dyn Any + Send)>` 传入并在 adapter 内 downcast，方言不匹配返回结构化 `dialect_mismatch` 错误。CI 需有编译期断言测试钉死该不变量。见 [spike-external-transaction-handle](docs/research/spike-external-transaction-handle.md)。
9. **形态与写语义红线**：HoltFS 是库（`sandbox in agent`），**永不提供 FUSE / NFS / CSI 挂载形态**，也**不执行任何用户代码**——它是能力沙箱（限制 API 表面），不是执行沙箱（隔离代码执行）。写路径恒为受限 op 集（整体覆写 / 追加 / 软删除 / 移动），**不得为追求 POSIX 完整性引入部分写、随机写或文件锁**：受限是语义安全网，不是尚未完成的功能。见 [ADR-0001](docs/adr/0001-library-not-mount.md)。

## Core Principles

### Completion Discipline

- **Do Not Stop Early**: If the user's requested outcome is not fully complete, do not stop at a draft, partial pass, or "good enough" result. Continue reviewing and improving until the request is genuinely handled or a concrete blocker requires user input.
- **Polish Bar**: Before declaring work complete, ask whether the result is fully polished, concrete, correct, complete, and elegant. If there is doubt, review the work again and update it.
- **Honest Status**: Do not claim a task is finished when it is only a first pass, scaffold, or partial draft. State the remaining gaps and keep working unless the user explicitly asks to pause.

### Code Quality

- **SOLID and DRY Principles**: Maintain clean, maintainable code following SOLID and DRY principles
- **No Incomplete Code**: Never write TODO comments or temporary solutions. If you encounter such a situation:
  1. Stop the current task
  2. Review the problem globally
  3. Rethink the design and identify the best alternative solutions
  4. Proceed with the complete solution
- **Thorough Analysis**: Always perform a comprehensive review and analysis of the problem before starting work
- Do not suppress dead code, remove them; Unless explicitly requested, do not go through deprecation process, just remove the code that is no longer needed.

### Development Workflow

- **Latest Dependencies**: Always search the web for the latest dependencies or resources and their current usage patterns. If doing a deep research, put the research doc under `./docs/research`. You shall look into that directory before doing researches.
- **Automation via Makefile**:
  - Explore existing Makefile targets and use them accordingly
  - For new automation tasks, always add a Makefile target instead of creating shell scripts
  - Keep automation consistent and discoverable

## Documentation

For specs, explore `./specs` directory. Specs live at `specs/feat/{NNNN}-{feature-name}-{type}.md` where `NNNN` is a zero-padded sequence (build order within feat) and `type` is one of `prd | design | impl-plan | verification-plan | review`. Schema contract specs live at `specs/schema/`. Every spec must be registered in `./specs/README.md` (index table with status: Draft / Implemented / Superseded).

For docs, explore `./docs` directory and update `./docs/index.md` accordingly. Research memos go to `./docs/research` (see the `research` skill); ADRs go to `./docs/adr` (see `./docs/adr/README.md`). If you generate documentation that wasn't explicitly requested, place it under `./docs` and follow the same rule.

**Skill 同步（agent 面向契约，与代码同 PR）**：`skills/holtfs/` 是给 agent 的集成契约（入口 `SKILL.md` + `commands.md` / `errors.md` / `recipes.md`）。框架在 v1.1 第一天确立，内容随实现演进。以下变更**必须**在同一 PR 内更新对应文件，review 负责检查，一致性测试兜底：

- shell 内建命令集、语法面、flags、输出格式变动 → `commands.md`（registry 一致性测试会拦截命令集漂移）；
- `ErrorCode` 新增/语义变动 → `errors.md`（与 `docs/errors.md` 同一事实源，有一致性测试）；
- L1/L2 行为或生命周期流程（staging/upload/adopt/GC/undo/restore 语义）变动 → `recipes.md` 相关配方；
- 集成形态变动（facade 入口、SDK 公开面、shell 直通 vs 工具映射的取舍） → `SKILL.md` 决策表。

反向同样成立：skill 文件里写了而实现没有的行为，视为 bug 处理——要么改实现，要么先改 spec 再改 skill，不允许文档先行于实现。

## Toolchain & Build

- Always use Rust 2024 edition with the stable version pinned in `rust-toolchain.toml`.
- Run Rust verification only when the change is Rust-relevant: Rust source, generated Rust artifacts, `Cargo.toml`/`Cargo.lock`, `rust-toolchain.toml`, Makefile/CI targets that affect Rust, or specs/docs that explicitly change Rust build/test/tooling behavior.
- For Rust-relevant changes, run `cargo build`, `cargo test`, `cargo +nightly fmt`, and `cargo clippy -- -D warnings` before finishing the task (or the equivalent `make` targets).
- For changes unrelated to Rust execution or toolchain behavior, such as specs-only, docs-only, or AGENTS-only edits, do not run Rust verification. Run relevant text checks instead, such as `git diff --check`, link checks, or targeted documentation scans, and report Rust verification as not applicable.
- Use `cargo clippy -- -D warnings -W clippy::pedantic` for stricter linting. Allow specific lints with justification.
- Run `cargo audit` regularly to check for security vulnerabilities in dependencies.
- Use `cargo-deny` to enforce license policies and ban specific crates.
- DO NOT use `cargo clean` at any time. If you indeed need it, ask user for permission.

## Error Handling

- Never use `unwrap()` or `expect()` in production code. Always handle errors properly with `?` operator or explicit match.
- Use `thiserror` for library error types (with custom error enums). Use `anyhow` for application error handling.
- Implement proper error context with `.context()` or `.with_context()` when propagating errors.
- Use `Result<T>` as return type for fallible functions. Never use `Option` to represent errors.
- For unrecoverable errors in applications, use `panic!`. For libraries, always return `Result`.
- Define domain-specific error types using enums with `thiserror`. Include source errors with `#[source]`.
- HoltFS 的 agent 面向错误必须是**结构化**的（`FsError { code, message, hint, path, constraint, retryable }`）——错误格式是 API 契约的一部分，不是实现细节。

## Async & Concurrency

- Use Tokio as async runtime. Always specify features explicitly.
- Prefer message passing (channels) over shared state. Use `tokio::sync::mpsc` for MPSC, `flume` for faster channels.
- Use `DashMap` for concurrent HashMap instead of `Mutex<HashMap>` or `RwLock<HashMap>`.
- Use `ArcSwap` for infrequently updated shared data (e.g., configuration).
- Always consider using config crate for configuration management. Always use yaml format for configuration.
- For async traits, use native `async fn` in traits (stable since Rust 1.75). **Exception**: When traits require object safety (used with `dyn Trait` for dynamic dispatch like `Arc<dyn DbAdapter>`), use `async-trait` crate and document the reason in module-level docs.
- Always handle task panics. Use `tokio::spawn` with proper error handling. Consider `tokio::task::JoinSet` for managing multiple tasks.
- Avoid blocking operations in async contexts. Use `tokio::task::spawn_blocking` for CPU-intensive or blocking operations.
- Use structured concurrency patterns. Ensure spawned tasks are awaited or explicitly detached with justification.

## Type Design & API

- Use `typed-builder` crate for builder pattern on structs with more than 5 fields. Use plain `new()` for simple constructors with few arguments.
- Make types as specific as possible. Prefer `NonZeroU32` over `u32` when zero is invalid.
- Implement `Debug` for all types. Use `#[derive(Debug)]` or implement manually with sensitive data redaction (credentials, presigned URLs).
- Make structs non-exhaustive with `#[non_exhaustive]` for library types to allow future field additions.
- Use enums for state machines. Prefer type-state pattern for compile-time state enforcement when applicable.
- Use Rust's type system to make illegal states unrepresentable. Encode invariants in types, not runtime checks.
- Do not use `Option<T>` when `T` has a default value (e.g. Vec/HashMap/HashSet). Use `Option<T>` only when `T` is truly optional.
- Always prefer to use From / TryFrom / FromStr traits for type conversion. For parsing a string with certain grammar (e.g. the shell parser in `holtfs-shell`), prefer to use latest version of winnow.

## Safety & Security

Two complementary disciplines. **Safety** is about Rust's memory and concurrency guarantees — keep the soundness contract intact so the compiler can prove correctness. **Security** is about hostile input from the outside world — validate at the boundary, defense in depth, assume any single layer will fail. Treat every value crossing a trust boundary (shell input, file content, paths, env vars, CLI args, deserialization) as hostile until proven otherwise.

### Rust Safety

- **No handwritten `unsafe`**: `#![forbid(unsafe_code)]` at every HoltFS crate root. The sole exception is the isolated `holtfs-sdk-node` Node-API mechanism crate: napi-rs expands registration glue containing `unsafe fn` plus a local allow, so [ADR-0009](docs/adr/0009-native-binding-generated-unsafe-boundary.md) requires `#![deny(unsafe_code)]` there. This permits only the upstream macro expansion to lower the lint; repository source remains mechanically forbidden from containing handwritten `unsafe`, C ABI exports, or symbol attributes.
- **No panics on external input**: `unwrap()`, `expect()`, `[]` indexing, `unreachable!()`, `todo!()`, `panic!()` reachable from user data is a DoS vector. Use `?`, `.get()`, `try_into()`, explicit `match`.
- **Checked arithmetic on external values**: Use `checked_*`/`saturating_*` explicitly when arithmetic touches user input (e.g. size_bytes, range reads).

### Input Validation

- **Validate at the boundary**: Run validation immediately at deserialization/parse time, before any business logic touches the value. Once a value enters the domain, it must already be valid.
- **Reject, don't sanitize**: Prefer rejecting invalid input over cleaning it. Sanitization has bypasses (encoding tricks, double-encoding, Unicode normalization, homoglyphs); rejection has none.
- **SQL 注入零容忍**：路径、glob、grep pattern 全部参数化绑定，禁止字符串拼接进 SQL。
- **路径穿越零容忍**：`..`、绝对路径逃逸在 path resolve 边界拒绝。

## Testing

- 每个公开 surface 至少一个 happy-path 与一个 error-path 测试；load-bearing 不变量用 property tests（proptest）。
- Adapter 契约测试是唯一被允许跳过单测改全矩阵的例外：行为套件必须参数化跑遍全部后端组合。
- 测试不得依赖执行顺序；外部资源（pg/s3）走 testcontainers，本地 CI 用 sqlite + memory/local storage 保持零依赖。

## Commits

- Conventional Commits（`feat:`, `fix:`, `docs:`, `refactor:`, `test:`, `chore:`, `ci:`），CHANGELOG 由 git-cliff 生成。
- `git add` 用具名路径，不用 `git add -A`。
