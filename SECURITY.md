# Security Policy

HoltFS is a capability sandbox and library, not an execution sandbox. It executes no user code; its security properties come from a restricted API surface, database-enforced least privilege, and redacted structured errors.

## Supported Versions

Security fixes are provided for the following versions:

| Version | Supported |
|---------|-----------|
| `0.2.x` | Yes |
| `< 0.2.0` | No |

## Reporting a Vulnerability

**Do not report vulnerabilities through public GitHub issues, pull requests, discussions, or any other public channel.**

Report vulnerabilities privately using [GitHub Private Vulnerability Reporting](https://github.com/popipo-ai/holtfs/security/advisories/new).

Please include:

- A clear description of the vulnerability and its impact.
- Affected surface (for example `@holtfs/pg`, `holtfs-pg`, `sdk-go-pg`, `holtfs mcp`, the Rust crates, or the PostgreSQL kernel packages).
- The exact HoltFS version and, where relevant, PostgreSQL, runtime, and storage backend versions.
- Reproduction steps or a minimal proof of concept.
- Any suggested mitigation.

### What to Expect

- **Initial acknowledgment:** within **3 business days** of your report.
- **Triage and severity assessment:** within **10 business days**.
- **Coordinated disclosure:** we will agree on a disclosure timeline with you based on severity and exploitability. We aim to ship a fix and publish a security advisory within **90 days** of acknowledgment; if a fix or coordinated rollout requires longer, we will keep you informed and agree on a revised timeline.
- **Credit:** we will credit reporters in the advisory unless you request otherwise.
- **No public disclosure before coordination:** please keep the report private until a fix or mitigation is available and a disclosure date is agreed.

## Security Architecture and Scope

HoltFS's threat model, guarantees, and proof-by-test matrix are documented in:

- [THREAT_MODEL.md](THREAT_MODEL.md) — who can cause harm, what they can do, where each action is blocked, and which test proves each rule.
- [docs/agent-trust-boundary.md](docs/agent-trust-boundary.md) — metadata is trusted, file content is untrusted; bounded searches fail instead of truncating; errors are a 6-field structured contract.
- [docs/errors.md](docs/errors.md) — stable error codes and their failure semantics.

### Security Properties

- **Zero arbitrary code execution.** HoltFS never provides FUSE/NFS/CSI mounts, never spawns a host shell fallback, never executes user code, and never performs partial/random writes or file locks. Write operations are limited to whole-file overwrite, append, soft delete, and move ([ADR-0001](docs/adr/0001-library-not-mount.md)).
- **Memory safety.** Every HoltFS crate root enforces `#![forbid(unsafe_code)]`. The sole exception is the isolated `holtfs-sdk-node` Node-API mechanism crate, where [ADR-0009](docs/adr/0009-native-binding-generated-unsafe-boundary.md) requires `#![deny(unsafe_code)]` so only upstream macro expansion can introduce `unsafe`; handwritten `unsafe`, C ABI exports, and symbol attributes remain mechanically forbidden.
- **Database-enforced least privilege.** Generated PostgreSQL kernel functions are `SECURITY INVOKER` with `SET search_path = ''`, without dynamic SQL execution or `SELECT *`. Under `managed` layouts the runtime role only accesses the `holtfs` schema (`control` and `schema_migrations` are read-only). Under `bound` layouts, PostgreSQL **column-level `GRANT`** is required so unmapped host business columns keep zero privilege; `bound` layouts are PostgreSQL-only, identifier-only, and fail closed on contract violations ([ADR-0011](docs/adr/0011-file-graph-closure-and-fail-closed-gates.md)).
- **Redacted structured errors.** Agent-facing errors are 6-field structured JSON objects (`code`, `message`, `hint`, `path`, `constraint`, `retryable`). Clients do not expose credentials, raw SQL, internal `CONTEXT`, or physical table names.
- **Input validation at the boundary.** Paths, globs, and search patterns are validated and bound as SQL parameters; path traversal, control characters in metadata, and unsupported shell syntax are rejected rather than sanitized.

### In Scope

We welcome reports of issues that violate the properties above or otherwise weaken the security boundary, including but not limited to:

- Escapes from path/workspace isolation or shell command restrictions.
- SQL injection, identifier injection, or unintended privilege escalation through generated SQL or the PostgreSQL kernel.
- Bypass of `bound` layout open gates, privilege manifests, or layout fingerprints.
- Leakage of secrets, credentials, raw SQL, or host paths through structured errors, logs, presigned URLs, or tooling output.
- Control-character injection or output-integrity violations that let metadata forge command output.
- Vulnerabilities in release artifacts, package metadata, or CI/release workflows in this repository.

### Out of Scope

- **Misconfigured database roles.** Grants wider than documented (for example superuser runtime roles, table-wide `GRANT` on `bound` tables, or missing column-level privilege restrictions) are deployment misconfigurations. `holtfs doctor` reports these; please open a normal issue if the documentation or doctor check is unclear.
- **Example-only and benchmark-only credentials.** Credentials committed under `examples/` and `benchmarks/` (for example `example-only-owner` or `bench-only-owner`) are intentionally local, disposable test values. They are not valid secrets and reports about them are not security vulnerabilities.
- **Compromised host process.** HoltFS runs in-process as a library. An attacker who already controls the host process can call HoltFS directly; isolating the host process is the application's responsibility.
- **Direct writes by the host.** Under `bound` layouts, the host owns physical table DDL and must not mutate mapped columns directly; bypassing HoltFS to write mapped columns is outside HoltFS's enforcement boundary.
- **Third-party dependencies and infrastructure.** Report vulnerabilities in upstream dependencies to their maintainers (or to us if HoltFS's usage makes them exploitable); vulnerabilities in cloud object stores or the PostgreSQL server itself are outside this repository's scope unless caused by HoltFS code.

## Security Updates

Security fixes are released as patch versions on the supported `0.2.x` line and documented in [CHANGELOG.md](CHANGELOG.md) and GitHub Security Advisories. Upgrade to the latest `0.2.x` release to receive fixes.
