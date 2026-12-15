# Contributing to HoltFS

Thanks for your interest in HoltFS. Contributions of all sizes are welcome — bug reports, documentation improvements, tests, and focused code changes. This guide covers what to read before proposing a design change, how to verify your work locally, and the standards we enforce in review.

## Before Opening a Large PR

HoltFS intentionally rejects some common filesystem and sandbox features. Before investing in a large design or implementation, review the architecture decisions and specs so your proposal aligns with the project's boundaries:

- [docs/adr/README.md](docs/adr/README.md) — accepted Architecture Decision Records. In particular:
  - [ADR-0001](docs/adr/0001-library-not-mount.md) — HoltFS is an in-process library/API/MCP surface; it will never provide FUSE/NFS/CSI mounts, POSIX random writes/locks, or arbitrary code execution.
  - [ADR-0011](docs/adr/0011-file-graph-closure-and-fail-closed-gates.md) — `bound` layout binds the `file_graph` closure only, with fail-closed gates and column-level `GRANT`s.
  - [ADR-0013](docs/adr/0013-pg-static-function-kernel.md) — PostgreSQL static-function kernel and zero-FFI thin clients.
- [specs/README.md](specs/README.md) — index of design specs, schema contracts, implementation plans, and verification plans, anchored by [specs/feat/0001-holtfs-design.md](specs/feat/0001-holtfs-design.md).

For significant changes that alter architecture, semantics, or a documented decision, open an issue to discuss the approach first. Changing an `Accepted` ADR requires a new ADR plus marking the old one `Superseded` (see [docs/adr/README.md](docs/adr/README.md)); do not rewrite the historical conclusion of an existing ADR.

## Engineering Standards

All contributors must follow [AGENTS.md](AGENTS.md). Key rules enforced in review and CI:

- **Layering is one-directional.** Call direction is `shell → core → adapters`; crate dependency direction is `shell → core ← db/storage`. Port traits and domain types live in `holtfs-core`; adapter crates depend on core; core never depends on adapter crates. `holtfs-shell` dispatches commands only through `CommandRegistry`.
- **Adapters are fully async.** `DbAdapter` and `StorageAdapter` methods are async, with no blocking methods and no `block_on`. `DbAdapter` must remain object-safe (`Arc<dyn DbAdapter>`): trait methods may not introduce generic parameters, including generic `sqlx::Executor` parameters.
- **DDL lives only in `holtfs-schema`.** `holtfs-db` and `holtfs-core` never execute DDL. Schema contract specs in `specs/schema/` are the single source of truth; DDL changes must update the contract document and `SCHEMA_VERSION`.
- **No handwritten `unsafe`.** Crate roots use `#![forbid(unsafe_code)]`; only the isolated `holtfs-sdk-node` mechanism crate uses `#![deny(unsafe_code)]` under the generated-boundary rule in [ADR-0009](docs/adr/0009-native-binding-generated-unsafe-boundary.md).
- **No panics on external input.** Production Rust must not use `unwrap()` or `expect()`; return domain-specific errors and validate input at the boundary (reject invalid input rather than sanitizing it).
- **Table ownership boundary.** HoltFS never reads or writes unmapped host business columns, never joins business tables, and never provides APIs to access business tables.
- **Skill synchronization.** Changes to shell commands/flags/output, `ErrorCode` values or semantics, L1/L2 workflows, or integration surfaces must update the matching files under `skills/holtfs/` in the same PR (see the skill-sync section of [AGENTS.md](AGENTS.md)).
- **Docs stay in sync with behavior.** Anchor specs in `specs/` and accepted ADRs are binding; fix the code or update the spec (and explain in the commit/PR) rather than silently drifting.
- **No host-specific identifiers or secrets.** Repository files, commit messages, and test data must not contain private host project identifiers or credentials.

## Local Development and Verification

Prerequisites depend on what you touch: the pinned Rust toolchain from `rust-toolchain.toml`, plus Node/Python/Go toolchains and Docker when running SDK, kernel-packaging, example, or benchmark targets. Use the `make` targets rather than ad-hoc scripts.

For Rust changes, run at least:

```sh
make build
make test
make fmt-check
make clippy
```

Additional verification targets:

```sh
# Zero-FFI SDK suites
make test-sdk-pg       # @holtfs/pg (TypeScript): typecheck, tests, pack smoke
make test-sdk-py-pg    # holtfs-pg (Python): pyright, tests, pure wheel smoke
make test-sdk-go-pg    # sdk-go-pg (Go): vet, race tests, cross-compile

# PostgreSQL kernel packages (pg_tle / pgext) end-to-end (needs Docker)
make test-kernel-packaging

# Single-PG Agent reference example end-to-end (needs Docker)
make example-single-pg-agent

# Single-PG vs container-sandbox benchmark smoke (needs Docker and Node)
make benchmark-single-pg-smoke
```

Other useful checks: `make sdk-version-check` (version consistency across packages), `make test-sdk-pg-contract`, `make test-sdk-py-pg-contract`, and `make test-sdk-go-pg-contract` when your change affects the PostgreSQL kernel clients or contract behavior. Adapter changes must pass the full adapter contract matrix (`make test-contract`), not a single backend.

For documentation-only or config-only changes, skip Rust builds; run relevant text/link checks (for example `git diff --check`).

## Pull Requests and Commits

- **Keep PRs small and focused.** One logical change per PR makes review faster and bisects safer.
- **Include tests for behavior changes.** New public surfaces should cover both happy and error paths; load-bearing invariants should use property tests where appropriate.
- **Use Conventional Commits:** `feat:`, `fix:`, `docs:`, `refactor:`, `test:`, `chore:`, `ci:`. Changelog entries are generated with `git-cliff`.
- **Describe verification.** In the PR template, list the exact `make` or `cargo` commands you ran and their results.
- **Keep docs and skills in sync.** Update `specs/`, `docs/`, and `skills/holtfs/` when behavior, errors, commands, or integration surfaces change.
- **Never commit secrets or host-specific values.** Redact DSNs, tokens, and credentials in issues, logs, and tests.

Report security issues privately via [SECURITY.md](SECURITY.md), never in public issues or PRs.

## Licensing

By submitting a contribution for inclusion in HoltFS, you agree that your contribution is dual-licensed under [Apache License, Version 2.0](LICENSE-APACHE) OR [MIT license](LICENSE-MIT) at the recipient's option, without any additional terms or conditions ("inbound = outbound"). Do not submit contributions you do not have the right to license on these terms.
