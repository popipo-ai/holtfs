# PostgreSQL Kernel Provisioning & Least-Privilege Setup

Runtime clients (`@holtfs/pg`, `holtfs-pg`, `sdk-go-pg`, Rust `holtfs::open`) **never execute DDL**. Choose one of the four PostgreSQL provisioning channels below (or SQLite for zero-dependency local dev).

---

## Minimal `holtfs.yaml`

```yaml
db:
  url: postgres://holtfs_migrator@127.0.0.1:5432/app
  schema: holtfs
  pool_size: 4
  layout:
    mode: managed

storage:
  backend:
    # Single-PG inline mode: text & files <= inline_threshold stay in PostgreSQL.
    # Replace with `s3` or `oss` when you need large binary offload or presigned uploads.
    kind: memory

inline_threshold: 65536
```

Optional S3 / native Alibaba Cloud OSS storage block:

```yaml
# S3-compatible (AWS S3, MinIO, R2, Supabase S3)
storage:
  backend:
    kind: s3
    endpoint: https://s3.us-east-1.amazonaws.com
    region: us-east-1
    bucket: app-bucket
    access_key_id: ${S3_ACCESS_KEY_ID}
    secret_access_key: ${S3_SECRET_ACCESS_KEY}
    prefix: holtfs
    path_style: false

# Native Alibaba Cloud OSS
storage:
  backend:
    kind: oss
    endpoint: https://oss-cn-hangzhou.aliyuncs.com
    # presign_endpoint: https://public.example.com
    bucket: app-bucket
    access_key_id: ${OSS_ACCESS_KEY_ID}
    access_key_secret: ${OSS_ACCESS_KEY_SECRET}
    managed_prefix: holtfs
    addressing_style: virtual
```

Environment overrides supported by the CLI: `HOLTFS_CONFIG`, `HOLTFS_DATABASE_URL`, `HOLTFS_DATABASE_SCHEMA`, `HOLTFS_DATABASE_POOL_SIZE`, `HOLTFS_STORAGE_KIND`, `HOLTFS_LOCAL_ROOT`, `HOLTFS_S3_*`, `HOLTFS_OSS_*`.

---

## Channel A — CLI Migration (`holtfs migrate up`)

Fastest path for apps, Docker Compose, and CI pipelines:

```sh
# 1. Inspect planned migrations without connecting (optional)
holtfs migrate status --config holtfs.yaml --dry-run

# 2. Apply managed tables + PostgreSQL static function kernel + control row
holtfs migrate up --config holtfs.yaml

# 3. Verify using the least-privilege runtime config
holtfs doctor --config holtfs.runtime.yaml
```

---

## Channel B — Offline DBA SQL Pipeline (`holtfs kernel emit`)

Zero database connection; emits byte-deterministic SQL for DBA review and your existing migration runner (Prisma, Drizzle, Goose, Flyway, Alembic, Sqitch):

```sh
holtfs kernel emit \
  --config holtfs.yaml \
  --runtime-role holtfs_runtime \
  --out ./migrations/holtfs-kernel
```

Generated artifacts:
- `kernel.sql` — all static PL/pgSQL functions (`SECURITY INVOKER`, `SET search_path = ''`, zero `EXECUTE`/`format()`, zero `SELECT *`)
- `control.sql` — `holtfs.control` upsert recording kernel contract version & fingerprint
- `grants.sql` — least-privilege `USAGE` + `EXECUTE` + table DML + `control`/`schema_migrations` read-only grants for `holtfs_runtime`
- `manifest.json` — versions, SHA-256 checksums, function counts

---

## Channel C — Standard PostgreSQL / Pigsty `pgext`

Pure-SQL extension (`trusted = true`, `superuser = false`, PG 15–17). Installable by a non-superuser database owner with zero shared libraries and no `shared_preload_libraries`:

```sh
# 1. Generate extension files offline
holtfs kernel package --runtime-role holtfs_runtime --out ./kernel-packages

# 2. Copy pgext/holtfs.control and pgext/holtfs--<version>.sql
#    into $(pg_config --sharedir)/extension/
# 3. As non-superuser DB owner:
psql -v ON_ERROR_STOP=1 -d "$DATABASE" -c 'CREATE EXTENSION holtfs;'
psql -v ON_ERROR_STOP=1 -d "$DATABASE" -f ./kernel-packages/pgext/post_install_grants.sql
```

---

## Channel D — Supabase `pg_tle`

Installable by a non-superuser `pgtle_admin`:

```sh
holtfs kernel package --runtime-role holtfs_runtime --out ./kernel-packages

psql -v ON_ERROR_STOP=1 -d "$DATABASE" -f ./kernel-packages/pgtle/pgtle_extension.sql
psql -v ON_ERROR_STOP=1 -d "$DATABASE" -c 'CREATE EXTENSION holtfs;'
psql -v ON_ERROR_STOP=1 -d "$DATABASE" -f ./kernel-packages/pgtle/post_install_grants.sql
```

---

## Least-Privilege Runtime Role Boundary

Every generated kernel function runs as `SECURITY INVOKER`. Installing the extension or running `migrate up` does **not** grant access to the runtime role — always apply `grants.sql` / `post_install_grants.sql` (or the equivalent SQL below) for your `holtfs_runtime` role:

```sql
GRANT CONNECT ON DATABASE app_database TO holtfs_runtime;
GRANT USAGE ON SCHEMA holtfs TO holtfs_runtime;
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA holtfs TO holtfs_runtime;
GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA holtfs TO holtfs_runtime;

-- Keep control and schema_migrations strictly read-only for runtime:
REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON holtfs.control FROM holtfs_runtime;
REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON holtfs.schema_migrations FROM holtfs_runtime;

-- Revoke PUBLIC EXECUTE and grant EXECUTE on kernel functions only to holtfs_runtime
-- (generated automatically in grants.sql / post_install_grants.sql).
```

Do **not** grant `holtfs_runtime` access to host business tables (for `bound` layouts on existing host tables, use PostgreSQL **column-level `GRANT`** as generated by `holtfs adopt verify`).

---

## Local Zero-Dependency Dev (SQLite, no PostgreSQL)

For quick local prototyping with `holtfs sh` or `holtfs mcp`:

```sh
touch /tmp/holtfs.db
holtfs --db sqlite:///tmp/holtfs.db migrate up
holtfs --db sqlite:///tmp/holtfs.db doctor

WORKSPACE_ID=00000000-0000-0000-0000-000000000001
holtfs --db sqlite:///tmp/holtfs.db sh --workspace "$WORKSPACE_ID" -c \
  'mkdir -p -- /notes; echo hello > /notes/hello.txt; cat -- /notes/hello.txt'
```

Note: SQLite does not support PL/pgSQL kernels, zero-FFI `*-pg` clients, or `bound` layouts.
