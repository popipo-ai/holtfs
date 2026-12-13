-- Least-privilege roles for the single-PG reference example.
-- Runs as the `postgres` superuser during container initialization.
--
-- Every credential below is deliberately obvious and example-only. Never reuse
-- these roles or passwords outside `examples/single-pg-agent/`.
--
--   app_owner      provisioning/migrator role: owns the `holtfs` schema and DDL
--   app_runtime    host application pool: SELECT/INSERT on app.orders, and
--                  inherits holtfs_runtime so `withTx` can commit a business row
--                  and a file write on the same connection
--   holtfs_runtime HoltFS/agent pool: kernel EXECUTE + managed-table DML only;
--                  zero privileges on schema app.*

CREATE ROLE app_owner      LOGIN PASSWORD 'example-only-owner'  NOSUPERUSER NOCREATEDB NOCREATEROLE;
CREATE ROLE app_runtime    LOGIN PASSWORD 'example-only-app'    NOSUPERUSER NOCREATEDB NOCREATEROLE;
CREATE ROLE holtfs_runtime LOGIN PASSWORD 'example-only-holtfs' NOSUPERUSER NOCREATEDB NOCREATEROLE;

-- Database-level entry points. app_owner gets CREATE so `holtfs migrate up`
-- can create its own schema; the runtime roles only need CONNECT.
GRANT CONNECT ON DATABASE postgres TO app_owner, app_runtime, holtfs_runtime;
GRANT CREATE ON DATABASE postgres TO app_owner;

-- Host business access is limited to the columns the demo actually uses.
GRANT USAGE ON SCHEMA app TO app_runtime;
GRANT SELECT, INSERT ON app.orders TO app_runtime;

-- Same-transaction support: the host app pool may execute the HoltFS runtime
-- role's grants (kernel EXECUTE + managed-table DML) on its own connection.
-- Membership is one-way: holtfs_runtime gains no privilege on app.*.
GRANT holtfs_runtime TO app_runtime;

-- `pg_trgm` is created here once by the superuser so the non-superuser
-- app_owner migration only has to create the GIN index, not the extension.
CREATE EXTENSION IF NOT EXISTS pg_trgm;
