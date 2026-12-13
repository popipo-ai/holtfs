-- Benchmark database bootstrap.
-- Runs as the `postgres` superuser during container initialization.
--
-- Every credential in this file is deliberately obvious (`bench-only-...`) and
-- scoped to the disposable container on 127.0.0.1:55434. Never reuse it.
--
--   bench_owner       DDL / provisioning role (`holtfs migrate up`, grants)
--   bench_app_runtime host application pool: business DML on app.orders and,
--                     through one-way role inheritance, the HoltFS kernel
--   holtfs_runtime    agent-facing role: kernel EXECUTE + managed-table DML,
--                     zero privileges on schema app.*

CREATE SCHEMA IF NOT EXISTS app;

CREATE TABLE IF NOT EXISTS app.orders (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    status       TEXT NOT NULL CHECK (status IN ('open', 'closed')),
    priority     TEXT NOT NULL CHECK (priority IN ('low', 'normal', 'high', 'urgent')),
    amount_cents BIGINT NOT NULL CHECK (amount_cents >= 0),
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE ROLE bench_owner       LOGIN PASSWORD 'bench-only-owner'  NOSUPERUSER NOCREATEDB NOCREATEROLE;
CREATE ROLE bench_app_runtime LOGIN PASSWORD 'bench-only-app'    NOSUPERUSER NOCREATEDB NOCREATEROLE;
CREATE ROLE holtfs_runtime    LOGIN PASSWORD 'bench-only-holtfs' NOSUPERUSER NOCREATEDB NOCREATEROLE;

GRANT CONNECT ON DATABASE postgres TO bench_owner, bench_app_runtime, holtfs_runtime;
GRANT CREATE ON DATABASE postgres TO bench_owner;

-- Host business access is limited to the columns the benchmark uses.
GRANT USAGE ON SCHEMA app TO bench_app_runtime;
GRANT SELECT, INSERT ON app.orders TO bench_app_runtime;

-- Same-transaction support for workload 3: the host pool may execute the
-- HoltFS runtime role's grants on its own connection. Membership is one-way;
-- holtfs_runtime gains nothing on app.*.
GRANT holtfs_runtime TO bench_app_runtime;

-- Created once by the superuser so the non-superuser bench_owner migration
-- only has to create the optional GIN index.
CREATE EXTENSION IF NOT EXISTS pg_trgm;
