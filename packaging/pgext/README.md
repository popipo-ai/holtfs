# HoltFS — Pigsty `pgext` pure-SQL extension packaging

This directory holds the distribution metadata for shipping the HoltFS PostgreSQL
kernel as a **traditional pure-SQL extension** (the `pgext` form), alongside the
Supabase `pg_tle` / `database.dev` form produced by the same compiler.

| Property | Value | Meaning |
|---|---|---|
| `kind` | `puresql` | no shared library, no C code |
| `lang` | `SQL` | `plpgsql` functions only |
| `has_lib` | `false` | nothing to load into the server |
| `has_bin` | `false` | no client binary |
| `need_ddl` | `true` | the extension owns its managed tables |
| `need_load` | `false` | no `shared_preload_libraries` entry |
| `trusted` | `true` | a non-superuser database owner can install it |
| `relocatable` | `false` | functions live in the configured `schema` |

The package contains **no `CREATE EXTENSION`**, no optional extension dependency
(no `pg_trgm`), no `SECURITY DEFINER`, and no statement that requires superuser.

## Compatibility

| PostgreSQL | Status |
|---|---|
| 15 | supported (kernel negotiated at contract v1) |
| 16 | supported |
| 17 | supported (container-verified end to end) |

The generated SQL only uses built-ins available since PostgreSQL 15:
`jsonb`, `gen_random_uuid()`, `hashtextextended()`, recursive CTEs with `CYCLE`,
and `NULLS NOT DISTINCT` (already used by the managed contract DDL).

## Generating the artifacts

The compiler is offline and deterministic — it never opens a database connection:

```bash
# from the repository root
holtfs kernel package --out target/kernel-packages
# or, without installing the CLI:
cargo run -q -p holtfs-cli -- \
  --database-url postgres://postgres@localhost/placeholder \
  kernel package --out target/kernel-packages
```

Outputs:

```text
target/kernel-packages/
  pgext/holtfs.control            # trusted = true, superuser = false, schema = 'holtfs'
  pgext/holtfs--<version>.sql     # managed DDL + kernel functions + pg_kernel control row
  pgext/post_install_grants.sql   # least-privilege grants for the runtime role
  pgtle/...                       # the Supabase pg_tle form of the same kernel
  manifest.json                   # versions, fingerprints, function counts, file list
```

`make generate` in this directory runs the same command and copies the two `pgext`
files next to this README so `make install` (PGXS) can find them.

The kernel version defaults to the crate version and can be overridden with
`--version`. The runtime role targeted by `post_install_grants.sql` defaults to
`holtfs_runtime` and can be overridden with `--runtime-role`.

## Install (non-superuser database owner)

```bash
# 1. Drop the two extension files into the server's extension directory:
#      $(pg_config --sharedir)/extension/holtfs.control
#      $(pg_config --sharedir)/extension/holtfs--<version>.sql
# 2. As the database owner (NOSUPERUSER is fine):
psql -v ON_ERROR_STOP=1 -d "$DATABASE" -c 'CREATE EXTENSION holtfs;'
# 3. Grant the least-privilege runtime role:
psql -v ON_ERROR_STOP=1 -d "$DATABASE" -f post_install_grants.sql
# 4. Verify:
holtfs doctor --config holtfs.yaml
```

`holtfs.control` sets `superuser = false` and `trusted = true`. This is required:
with the default `superuser = true`, PostgreSQL would run the extension script as
the bootstrap superuser and the objects would not belong to the installing owner,
so the owner could neither run `post_install_grants.sql` nor grant `EXECUTE` to the
runtime role.

**Installing the extension is not granting access.** Every kernel function is
`SECURITY INVOKER`; `post_install_grants.sql` is the only step that lets a business
role call the kernel, and it grants exactly:

- `USAGE` on the managed schema;
- `EXECUTE` on the emitted functions (after revoking `EXECUTE` from `PUBLIC`);
- `SELECT, INSERT, UPDATE, DELETE` on the nine coordination/file-graph tables;
- `SELECT` only on `holtfs.control` and `holtfs.schema_migrations`, with explicit
  `REVOKE INSERT, UPDATE, DELETE, TRUNCATE`.

## Verification in CI / locally

```bash
make test-kernel-packaging
```

That target starts `postgres:17.6-alpine`, mounts the two extension files read-only,
installs them as a non-superuser database owner, runs the full read/write/grep/
staging/undo chain as a non-superuser runtime role, and asserts `holtfs doctor`
reports zero failures.

## Repository

<https://github.com/popipo-ai/holtfs>
