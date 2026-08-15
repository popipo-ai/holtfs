# HoltFS

**Agent workspace filesystem** — file tree in your DB, bytes in your object storage, shell-grade API.

> ⚠️ **Early stage — design phase.** The architecture is specified (see below); implementation starts at P1. Nothing here is usable yet.

## What is this

HoltFS gives AI agents and applications a workspace filesystem as a library:

- **File tree in your database** — a fixed, versioned schema (PostgreSQL or SQLite) holding directories, files, and an immutable revision chain
- **Bytes in your object storage** — large/binary content lives in S3-compatible storage, indexed in the DB, served via presigned URLs
- **Three-layer API** — op primitives → semantic interface (`read`/`write`/`move`/`grep`…) → a shell layer (`ls`, `cat`, `grep`, `mv`) agents already know how to use
- **Auditable by default** — every write lands in an op log with actor, idempotency key, and CAS conflict detection

```rust
// Sketch, not yet implemented:
let fs = holtfs::open(config).await?;
fs.write("/notes/todo.md", content, opts).await?;
let hits = fs.grep("/", "refactor").await?;
```

Rust core with SDKs for Node/TypeScript and Python (planned P4).

## Status & docs

- **Design spec**: [specs/feat/0001-holtfs-design.md](specs/feat/0001-holtfs-design.md) — architecture, data model, phased plan
- **Specs index**: [specs/README.md](specs/README.md)
- **Docs index (ADR / research)**: [docs/index.md](docs/index.md)

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
