-- Host business schema for the single-PG reference example.
-- Runs as the `postgres` superuser during container initialization.

CREATE SCHEMA IF NOT EXISTS app;

CREATE TABLE IF NOT EXISTS app.orders (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    status       TEXT NOT NULL CHECK (status IN ('open', 'closed')),
    priority     TEXT NOT NULL CHECK (priority IN ('low', 'normal', 'high', 'urgent')),
    amount_cents BIGINT NOT NULL CHECK (amount_cents >= 0),
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

INSERT INTO app.orders (id, status, priority, amount_cents, created_at) VALUES
    ('00000000-0000-4000-8000-000000000001', 'open',   'urgent', 129900, '2026-01-02T09:00:00Z'),
    ('00000000-0000-4000-8000-000000000002', 'open',   'high',    45900, '2026-01-03T09:00:00Z'),
    ('00000000-0000-4000-8000-000000000003', 'open',   'normal',  12900, '2026-01-04T09:00:00Z'),
    ('00000000-0000-4000-8000-000000000004', 'open',   'normal',   8900, '2026-01-05T09:00:00Z'),
    ('00000000-0000-4000-8000-000000000005', 'open',   'low',      4900, '2026-01-06T09:00:00Z'),
    ('00000000-0000-4000-8000-000000000006', 'open',   'high',    34900, '2026-01-07T09:00:00Z'),
    ('00000000-0000-4000-8000-000000000007', 'closed', 'normal',  19900, '2025-12-20T09:00:00Z'),
    ('00000000-0000-4000-8000-000000000008', 'closed', 'low',      9900, '2025-12-21T09:00:00Z')
ON CONFLICT (id) DO NOTHING;
