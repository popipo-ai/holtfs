# Benchmarks: Single-PostgreSQL HoltFS vs Container Sandboxes

English | [简体中文](benchmarks.zh-CN.md)

This report compares **HoltFS Single-PostgreSQL Filesystem & Shell API**
(`@holtfs/pg` over the PostgreSQL 17.6 static-function kernel) with **container
execution sandboxes** (`alpine:3.21` cold `docker run` and warm `docker exec`)
and with **raw local disk** (Node `fs/promises`). Raw local disk is a
theoretical lower bound, not a product: it has no durability, revision history,
audit log, or tenant isolation.

Every number below comes verbatim from one full run of
`make benchmark-single-pg` on the machine described in
[§2](#2-test-environment--methodology). The machine-readable output is
`benchmarks/single-pg-vs-sandbox/results/latest.json`. Nothing is estimated
except the arithmetic container-RAM projection, which is labeled as such.

## 1. Executive summary

- **Session cold start: 12.64 ms vs 116.41 ms (9.21×).** A fresh HoltFS
  workspace (UUID + `open()` handshake + `mkdir` + first 4 KiB write) completes
  in **12.643 ms p50**, while a pre-pulled cold `docker run alpine:3.21` that
  creates a container and writes the same file takes **116.413 ms p50**. A warm
  `docker exec` takes **23.280 ms p50**.
- **Core operations are sub-millisecond to low-millisecond.** HoltFS does a
  4 KiB `write` in **0.856 ms**, `read` in **0.455 ms**, and single-line `edit`
  in **1.140 ms** p50. The same warm `docker exec` operations cost
  **23.397 ms**, **25.000 ms**, and **28.076 ms** respectively. Listing 100
  files is **2.787 ms** vs **27.747 ms**; grepping 500 files is **15.633 ms** vs
  **34.538 ms**.
- **Atomic business + file write costs 3.95 ms, and it actually rolls back.**
  One transaction writes an `app.orders` row and a 4 KiB receipt file in
  **3.952 ms p50** (**4.596 ms p95**); the separate “DB insert + `docker exec`”
  path costs **26.053 ms p50** (**6.59×** slower) and is recorded with
  `atomicRollback: false`. A rollback probe left **0 orders and 0 files**.
- **1,000 tenants fit in one PostgreSQL.** 1,000 workspaces × 10 files
  (10,000 nodes) occupy **31,719,424 bytes (~30 MB)** of relation + index space
  and the PostgreSQL container uses **65,441,628 bytes (~62.4 MiB)** of RAM.
  Per-workspace operations stay sub-millisecond with all 999 siblings present:
  `read` **0.598 ms**, `write` **0.842 ms**, `grep` **0.657 ms** p50.
- **Concurrency: 5,880.9 ops/sec vs 223.5 ops/sec (26.31×).** Ten agent
  sessions sharing one `pg.Pool` completed 200 `write`/`edit`/`read` operations
  in **34.0 ms**; ten warm containers took **894.8 ms**.

## 2. Test environment & methodology

| Item | Value |
|---|---|
| Date (UTC) | 2026-12-13T03:19:30.717Z |
| Machine | Apple M6, 12 cores, 16 GiB RAM |
| OS | Darwin 27.0.0, arm64 |
| Node.js | v24.21.0 |
| PostgreSQL | 17.6 (`postgres:17.6-alpine`) |
| Docker | 29.5.2 |
| Sandbox image | `alpine:3.21` (pre-pulled before timing) |
| HoltFS layout | `managed`, storage `memory`, `inline_threshold` 65536 |
| Database endpoint | `127.0.0.1:55434` (disposable compose database) |

**What is measured.** HoltFS calls go through `@holtfs/pg` to the real
static-function kernel (one `SELECT` round trip per operation, durable
transaction, immutable revision, `op_log`). Docker calls spawn the real Docker
CLI and cross the Docker Desktop VM boundary on macOS. Raw local disk runs
`fs/promises` in the benchmark process.

**Warmup and samples** (warmups are always discarded before any timer starts):

| Workload | Samples (per backend) | Warmup |
|---|---|---|
| 1 — session cold start | HoltFS 30, Docker cold 15, Docker warm 50 | 5 / 2 / 5 |
| 2 — core file ops (each op) | 100 | 10 |
| 3 — same-transaction write | 100 | 10 |
| 4 — density per-workspace ops | 100 | 10 |
| 5 — concurrent sessions | 10 sessions × 20 ops = 200 ops | 3 ops per session |

Percentiles use nearest-rank on the sorted samples. `opsPerSec` is measured
wall-clock throughput over the 200 timed operations, not a per-op reciprocal.
The `alpine:3.21` image is pulled once before any timer starts, so image
download is never included in container cold-start latency.

**Reproduce exactly:**

```sh
make benchmark-single-pg-smoke   # small samples; verifies the full pipeline + JSON schema
make benchmark-single-pg         # the run that produced this report
```

`make benchmark-single-pg` provisions the disposable database, applies
generated least-privilege grants, runs `holtfs doctor`, builds `sdk-pg`,
pre-pulls `alpine:3.21`, runs the harness, and removes every container on exit
(including Ctrl-C and failures).

## 3. Measured results

### Workload 1 — session cold start (provision workspace + first 4 KiB write)

HoltFS: new random workspace UUID → `HoltFsPgClient.open()` → `mkdir /notes` →
`write /notes/init.md` (4,096 bytes). Docker cold: `docker run --rm` creates the
container and writes `/workspace/init.md`. Docker warm: `docker exec` writes a
file in an already-running container.

| Backend | n | p50 (ms) | p95 (ms) | p99 (ms) | mean (ms) |
|---|---:|---:|---:|---:|---:|
| **HoltFS single-PG** | 30 | **12.643** | **13.201** | **13.384** | **12.700** |
| Docker cold container | 15 | 116.413 | 121.302 | 121.302 | 115.057 |
| Docker warm `exec` | 50 | 23.280 | 28.558 | 31.873 | 24.012 |

HoltFS is **9.21×** faster than a cold container and **1.84×** faster than a
warm `docker exec` for this workload. The cold-container number excludes image
download.

### Workload 2 — core agent file operations (4 KiB payload)

`write` overwrites a 4 KiB file. `read` reads it. `edit` replaces one exact
line. `ls` lists a 100-file directory. `grep` finds a substring in a 500-file
workspace with 5 matching files. HoltFS uses `op_grep` over inline content;
Docker uses `grep -r`; local disk scans files in-process.

| Operation | Backend | n | p50 (ms) | p95 (ms) | p99 (ms) | mean (ms) |
|---|---|---:|---:|---:|---:|---:|
| write | **HoltFS single-PG** | 100 | **0.856** | **0.886** | **0.896** | **0.853** |
| write | Docker warm `exec` | 100 | 23.397 | 29.346 | 31.085 | 24.218 |
| write | Raw local disk | 100 | 0.056 | 0.066 | 0.070 | 0.058 |
| read | **HoltFS single-PG** | 100 | **0.455** | **0.526** | **0.668** | **0.456** |
| read | Docker warm `exec` | 100 | 25.000 | 30.161 | 33.153 | 25.275 |
| read | Raw local disk | 100 | 0.036 | 0.059 | 0.067 | 0.040 |
| edit | **HoltFS single-PG** | 100 | **1.140** | **1.462** | **1.538** | **1.177** |
| edit | Docker warm `exec` | 100 | 28.076 | 33.047 | 35.667 | 28.446 |
| edit | Raw local disk | 100 | 0.099 | 0.142 | 0.147 | 0.101 |
| ls (100 files) | **HoltFS single-PG** | 100 | **2.787** | **3.688** | **4.062** | **2.946** |
| ls (100 files) | Docker warm `exec` | 100 | 27.747 | 33.827 | 35.012 | 28.281 |
| ls (100 files) | Raw local disk | 100 | 0.052 | 0.062 | 0.076 | 0.050 |
| grep (500 files) | **HoltFS single-PG** | 100 | **15.633** | **19.242** | **21.723** | **16.071** |
| grep (500 files) | Docker warm `exec` | 100 | 34.538 | 41.765 | 45.191 | 34.973 |
| grep (500 files) | Raw local disk | 100 | 15.171 | 20.114 | 28.360 | 15.837 |

Warm `docker exec` is **27.33×** slower for `write`, **54.95×** for `read`,
**24.63×** for `edit`, **9.96×** for `ls`, and **2.21×** for `grep`. On 500-file
`grep`, HoltFS (**15.633 ms** p50, **21.723 ms** p99) tracks close to the raw
in-process local scan (**15.171 ms** p50, **28.360 ms** p99) because PostgreSQL
scans inline content inside one C query rather than issuing 500 async file
opens.

Raw local disk remains the fastest path for single-file in-process I/O: it is
**15.29×** faster than HoltFS for `write`, **12.64×** for `read`, and **53.60×**
for `ls`, with none of HoltFS's durability, versioning, or isolation guarantees.

### Workload 3 — same-transaction business write (order row + receipt file)

| Path | n | p50 (ms) | p95 (ms) | p99 (ms) | mean (ms) | Atomic rollback |
|---|---:|---:|---:|---:|---:|---|
| **HoltFS: `BEGIN` → `INSERT app.orders` → `withTx.write(receipt)` → `COMMIT`** | 100 | **3.952** | **4.596** | **8.099** | **4.065** | **yes** |
| Separate DB insert + warm `docker exec` receipt | 100 | 26.053 | 31.179 | 33.986 | 26.095 | no |

The atomic path is **6.59×** faster at p50 and commits both rows or neither.
The rollback probe (`ROLLBACK` after both writes) found **0 orders** and
**0 files**. The separate path has no cross-resource rollback: a crash between
the `INSERT` and the file write leaves a permanent dual-write window.

### Workload 4 — multi-tenant density and isolation at scale

1,000 independent workspaces × 10 files each = **10,000 nodes**, seeded
set-wise via SQL in **851.3 ms**. Measurements run on workspace #1 while the
other 999 workspaces coexist in the same `nodes` / `revisions` tables.

| Metric | Measured value |
|---|---|
| Workspaces | 1,000 |
| Files (nodes) | 10,000 |
| Seeding time | 851.3 ms |
| Kernel relation + index size (baseline) | 3,784,704 bytes (`3696 kB`) |
| Kernel relation + index size (with 1,000 workspaces) | 31,719,424 bytes (`30 MB`) |
| Kernel size delta | 27,934,720 bytes (~2,793 bytes per node) |
| PostgreSQL container RAM | 65,441,628 bytes (~62.4 MiB) |

Per-workspace latency on workspace #1, with 999 siblings present:

| Operation | n | p50 (ms) | p95 (ms) | p99 (ms) | mean (ms) |
|---|---:|---:|---:|---:|---:|
| read `/f01.md` | 100 | **0.598** | **0.900** | **0.940** | **0.614** |
| write `/probe.md` | 100 | **0.842** | **0.887** | **0.897** | **0.846** |
| grep `holtfs-bench-density` | 100 | **0.657** | **0.681** | **0.700** | **0.659** |

Docker container baseline measured on 10 idle `alpine:3.21` containers
(`sleep 300`):

| Metric | Measured value |
|---|---|
| Idle containers measured | 10 |
| Min container RAM | 331,776 bytes |
| Median container RAM | 339,968 bytes |
| Max container RAM | 344,064 bytes |
| Total RAM for 10 idle containers | 3,375,104 bytes |
| **Arithmetic projection for 1,000 idle workspaces** | **339,968,000 bytes (~0.32 GiB)** |

The 1,000-container figure is **`1,000 × measured median`**, an arithmetic
projection, not a measurement. It also excludes the VM/host memory needed to
run 1,000 containers and any actual agent workload inside them. The PostgreSQL
number is a real `docker stats --no-stream` reading from the single container
that already holds all 1,000 tenants.

### Workload 5 — concurrent agent sessions

Ten sessions, each on its own workspace, running a `write` → `edit` → `read`
micro-loop: 10 × 20 = **200 timed operations** (after 3 discarded warmup ops
per session).

| Backend | Sessions | Ops | Wall (ms) | p50 (ms) | p95 (ms) | p99 (ms) | mean (ms) | ops/sec |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **HoltFS single-PG** (one `pg.Pool`) | 10 | 200 | **34.0** | **1.585** | **2.424** | **2.883** | **1.613** | **5,880.9** |
| Warm Docker containers | 10 | 200 | 894.8 | 41.926 | 57.477 | 64.273 | 43.297 | 223.5 |

HoltFS sustains **26.31×** the aggregate throughput because each operation is
one in-process database round trip rather than a Docker CLI spawn, an exec into
the container runtime, and a shell process.

### Cross-check: the kernel's own micro-latency

An independent spike measured the same PostgreSQL function kernel on PG 17.12
with 64-byte writes: **0.598 ms p50 / 1.138 ms p95** for the single-RTT managed
kernel versus **2.860 ms / 3.496 ms** for the older multi-round-trip Rust
adapter. This benchmark's 4 KiB `write` at **0.856 ms p50** is consistent with
that order of magnitude after adding the larger payload, the trigram index, and
a real `pg` driver round trip on this machine. See
[`research/spike-pg-kernel-emitter.md`](research/spike-pg-kernel-emitter.md)
§Gate 6.

## 4. Qualitative context vs cloud microVM sandboxes

No cloud-sandbox millisecond numbers are claimed here. The comparison is
structural:

| Dimension | HoltFS single-PG | Cloud microVM sandbox |
|---|---|---|
| Execution model | In-process library, one SQL round trip per operation | Separate VM per session; commands cross a VM boundary |
| Cold start | Open a workspace + issue a write (measured **12.643 ms** p50 here, local PG) | VM boot + image/volume attach + guest agent handshake + file sync |
| Durability | Same PostgreSQL transaction as business rows; immutable revisions, `op_log` | Usually a separate object store or volume; file writes and DB writes are separate systems |
| Atomicity with business data | `withTx` commits the order row and the receipt in one transaction (measured **3.952 ms** p50) | Dual-write window between the business DB and the VM filesystem |
| Multi-tenancy | Row-level isolation in one schema; 1,000 tenants measured in ~30 MB | One VM/container per tenant; memory scales with tenant count |
| Arbitrary code execution | **Not supported** by design (capability sandbox, restricted write ops) | The primary feature: run `pytest`, `gcc`, `git`, arbitrary binaries |
| Operational surface | PostgreSQL only | VM orchestrator, image registry, volume sync, guest agent |

The architectural advantage is not “faster at everything.” It is that the file
graph, the audit log, and the business transaction live in the **same
database**, so there is no VM to boot and no second system to reconcile. See
[ADR-0001](adr/0001-library-not-mount.md) (library, not mount),
[ADR-0006](adr/0006-layered-api-restricted-writes.md) (restricted writes), and
[ADR-0013](adr/0013-pg-static-function-kernel.md) (static-function kernel).

## 5. Honest tradeoffs — when HoltFS is slower or the wrong tool

- **Pure in-process I/O inside an already-warm process is faster.** Raw local
  disk does a 4 KiB write in **0.056 ms** and a read in **0.036 ms** p50 —
  **15.29×** and **12.64×** faster than HoltFS — because it skips the database,
  the revision chain, the audit log, and the network. If a workload never needs
  durability, history, isolation, or a host transaction, do not put a database
  in front of it.
- **Large binaries and repositories.** The benchmark uses 4 KiB inline files.
  Multi-GB artifacts, model weights, and full Git repositories should go to
  S3/OSS object storage (which HoltFS supports) or a real VM, not into
  PostgreSQL inline content.
- **Arbitrary code execution.** HoltFS never runs user code. If the task is
  `pytest`, `gcc`, `npm install`, or `git clone`, a container or microVM is the
  right tool; HoltFS is a filesystem and shell API for agents, not an execution
  sandbox.
- **High-contention writes to the same workspace.** This benchmark gives every
  concurrent session its own workspace. Concurrent structural writes in one
  workspace serialize on the tree lock; that is the correct semantics, but it
  is not a throughput path.
- **Docker numbers on macOS include the VM boundary.** The `docker exec`
  latencies here (**~23–42 ms**) are dominated by Docker Desktop process/VM
  overhead. On a Linux host, warm exec is materially cheaper; the HoltFS
  numbers would also improve slightly because the PostgreSQL container is
  closer, but the ratio is host-dependent. Re-run on your own hardware rather
  than extrapolating.
- **PostgreSQL GIN index maintenance and checkpoints.** Under sustained heavy
  inline writes, `pg_trgm` GIN pending-list flushes and checkpoints can cause
  periodic tail-latency spikes on shared instances; tune `gin_pending_list_limit`
  or move large/high-churn blobs to S3/OSS when needed.

## 6. How to reproduce on your own hardware

```sh
# Fast confidence run: small samples, schema assertions, full teardown.
make benchmark-single-pg-smoke

# Full run: the sample counts used in this report.
make benchmark-single-pg

# Validate an existing result file.
cd benchmarks/single-pg-vs-sandbox
node src/bench.mjs --verify results/latest.json
```

Requirements: Docker, Node.js ≥ 20.18.1, and a Rust toolchain (the target
builds `holtfs-cli` locally). The run needs no cloud credentials and no
network access beyond pulling `postgres:17.6-alpine` and `alpine:3.21` (plus
local `npm` packages on first run). Full methodology and the JSON schema are
documented in [`benchmarks/single-pg-vs-sandbox/README.md`](../benchmarks/single-pg-vs-sandbox/README.md).
For the single-database architecture this benchmark exercises, see the
[Single-PG agent reference example](../examples/single-pg-agent/README.md).
