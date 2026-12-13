# Single-PG vs Container Sandbox — reproducible benchmark

This directory contains the harness behind
[`docs/benchmarks.md`](../../docs/benchmarks.md). It compares three ways an
agent can own a durable workspace:

| Path | What it is | Durability |
|---|---|---|
| **HoltFS single-PG** | `@holtfs/pg` over a PostgreSQL 17.6 static-function kernel | Durable transaction, immutable revision, `op_log`, per-workspace isolation |
| **Docker container** | `alpine:3.21` cold `docker run` and warm `docker exec` | Ephemeral container filesystem; no history, no audit, no host transaction |
| **Raw local disk** | Node `fs/promises` in the benchmark process | Fastest possible lower bound; no isolation, no DB, no versioning |

The raw-disk row is explicitly a **theoretical lower bound**, not a product
comparison.

## Run it

From the repository root:

```sh
make benchmark-single-pg-smoke   # small samples, ~1-2 min, verifies the JSON schema
make benchmark-single-pg         # full samples, writes results/latest.json
```

Both targets are self-contained: they start a disposable
`postgres:17.6-alpine` on `127.0.0.1:55434`, run `holtfs migrate up`, generate
least-privilege grants with `holtfs kernel package`, run `holtfs doctor`, build
`sdk-pg`, pre-pull `alpine:3.21`, run the benchmark, and tear everything down.
The teardown is a `trap ... EXIT` and also removes any container labeled
`holtfs-bench=1`, so Ctrl-C and assertion failures cannot leak containers.

Manual run (PostgreSQL must already be provisioned):

```sh
cd benchmarks/single-pg-vs-sandbox
npm install --no-package-lock
node src/bench.mjs --quick
node src/bench.mjs --out results/latest.json
node src/bench.mjs --verify results/latest.json
```

### Environment overrides

| Variable | Default |
|---|---|
| `HOLTFS_BENCH_HOLTFS_DSN` | `postgres://holtfs_runtime:bench-only-holtfs@127.0.0.1:55434/postgres` |
| `HOLTFS_BENCH_APP_DSN` | `postgres://bench_app_runtime:bench-only-app@127.0.0.1:55434/postgres` |
| `HOLTFS_BENCH_PG_CONTAINER` | `holtfs-bench-pg` |
| `HOLTFS_BENCH_IMAGE` | `alpine:3.21` |

Every credential in this directory is deliberately obvious (`bench-only-...`)
and scoped to the throwaway compose database.

## What each workload measures

1. **Session cold start** — new workspace UUID + `HoltFsPgClient.open()` +
   `mkdir /notes` + first 4 KiB write, versus a cold `docker run` that creates
   the container and writes the file, versus a warm `docker exec`. The
   `alpine:3.21` image is pre-pulled, so image download is never inside the
   timer.
2. **Core file operations** — `write`, `read`, `edit` (single-line exact
   replacement), `ls` (100 files), and `grep` (500 files, 5 matches) on all
   three paths. HoltFS uses the kernel's `op_grep` over inline content; Docker
   uses `grep -r`; local disk uses an in-process `fs/promises` scan.
3. **Same-transaction business write** — `BEGIN` → `INSERT app.orders` →
   `fs.withTx(tx).write(receipt)` → `COMMIT` on one PostgreSQL connection,
   versus a separate autocommit `INSERT` plus a warm `docker exec` receipt
   write. One rollback probe proves that HoltFS leaves zero orphaned rows and
   zero orphaned files; the separate dual-write baseline is recorded with
   `atomicRollback: false`.
4. **Multi-tenant density** — seed `W` independent workspaces × 10 files in the
   same `nodes` / `revisions` tables, measure PostgreSQL container RAM, total
   `holtfs` relation+index size, and per-workspace `read` / `write` / `grep`
   latency on workspace #1 while all siblings coexist. The container baseline
   starts `K` idle `alpine` containers, measures real per-container RAM, and
   reports a clearly labeled **arithmetic projection** for 1,000 idle
   workspaces (`1,000 × measured median`).
5. **Concurrent agent sessions** — `S` sessions, each on its own workspace,
   running a `write` → `edit` → `read` micro-loop against one `pg.Pool`
   (HoltFS) or `S` warm containers (Docker). Reports aggregate ops/sec and
   per-op latency.

Full-mode sample counts are defined in `countsFor()` inside `src/bench.mjs`;
quick mode shrinks them for CI and local smoke runs. Warmup iterations are
always discarded before timing.

## JSON schema

`results/latest.json` is a single object:

```jsonc
{
  "schemaVersion": 1,
  "metadata": {
    "timestamp": "…", "mode": "full | quick",
    "os": "…", "arch": "…", "cpuModel": "…", "cpuCount": 0,
    "totalMemGb": 0, "nodeVersion": "…", "postgresVersion": "…",
    "dockerVersion": "…", "dockerImage": "alpine:3.21",
    "storage": "memory", "inlineThreshold": 65536
  },
  "counts": { /* exact warmup/sample counts used */ },
  "workloads": {
    "sessionColdStart":   { "holtfs": Stats, "dockerCold": Stats, "dockerWarm": Stats },
    "coreFileOps":        { "write": Backends, "read": Backends, "edit": Backends,
                            "ls": Backends, "grep": Backends,
                            "fixtures": { "lsFiles": 100, "grepFiles": 500, … } },
    "sameTxBusinessWrite":{ "holtfsSameTx": Stats, "separateDbPlusDocker": Stats,
                            "rollbackProbe": { "ordersFound": 0, "fileExists": false,
                                               "atomicRollback": true },
                            "separateBaselineAtomicRollback": false },
    "multiTenantDensity": { "workspaces": 1000, "filesPerWorkspace": 10,
                            "nodesSeeded": 10000, "seedingMs": 0,
                            "postgres": { "containerMemoryBytes": 0 },
                            "kernelDisk": { "baselineBytes": 0, "totalBytes": 0,
                                            "deltaBytes": 0, … },
                            "perWorkspace": { "read": Stats, "write": Stats, "grep": Stats },
                            "dockerBaseline": { "containers": 10,
                                                "memoryBytes": { "min": 0, "median": 0, … },
                                                "projection1000IdleWorkspacesBytes": 0 } },
    "concurrentSessions": { "holtfs": Stats, "warmDocker": Stats }
  }
}
```

`Stats` is `{ n, p50Ms, p95Ms, p99Ms, meanMs, opsPerSec? }`. `Backends` is
`{ holtfs, dockerWarm, localDisk }`, each a `Stats`. Percentiles use
nearest-rank on the sorted samples. `--verify` checks that all five workloads
and the required metadata fields are present.

## Honest limitations

- Docker timings on macOS include the Docker Desktop / Colima VM boundary;
  they are not bare-metal container numbers.
- The raw local-disk row writes directly inside an already-running Node
  process. It has no durability, revision history, tenant isolation, or audit
  log — that is exactly why it is fast.
- Density RAM is measured with `docker stats --no-stream`; the 1,000-container
  figure is arithmetic, not a measurement.
- Workload 4 seeds nodes and inline revisions set-wise via SQL. Seeding is
  setup, never timed; the measured reads, writes, and greps all go through the
  real kernel.
