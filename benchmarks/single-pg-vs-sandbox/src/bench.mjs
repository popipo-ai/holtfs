#!/usr/bin/env node
/**
 * Reproducible single-PostgreSQL HoltFS vs container-sandbox benchmark.
 *
 * Five workloads:
 *   1. session cold start (new workspace + first 4 KiB write)
 *   2. core agent file operations (write / read / edit / ls / grep)
 *   3. same-transaction business write (order row + receipt file)
 *   4. multi-tenant density and isolation at scale
 *   5. concurrent agent sessions
 *
 * Usage:
 *   node src/bench.mjs                  # full run, writes results/latest.json
 *   node src/bench.mjs --quick          # small, fast confidence run
 *   node src/bench.mjs --out <path>     # override the JSON destination
 *   node src/bench.mjs --verify <path>  # validate an existing result file
 *
 * Every Docker container this process starts is labeled `holtfs-bench=1` and
 * removed in a `finally` block, including cold `docker run --rm` containers
 * that fail or time out. No external service other than the local PostgreSQL
 * container and pre-pulled `alpine:3.21` is required.
 */

import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { promises as fsp } from "node:fs";
import os from "node:os";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";

import pg from "pg";

import { HoltFsError, HoltFsPgClient, MemoryStorage, poolExecutor } from "@holtfs/pg";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const DEFAULT_OUT = path.join(HERE, "..", "results", "latest.json");

const DOCKER_IMAGE = process.env.HOLTFS_BENCH_IMAGE ?? "alpine:3.21";
const PG_CONTAINER = process.env.HOLTFS_BENCH_PG_CONTAINER ?? "holtfs-bench-pg";
const PG_HOST = process.env.HOLTFS_BENCH_PG_HOST ?? "127.0.0.1";
const PG_PORT = process.env.HOLTFS_BENCH_PG_PORT ?? "55434";
const PG_DATABASE = process.env.HOLTFS_BENCH_PG_DATABASE ?? "postgres";

const HOLTFS_DSN =
  process.env.HOLTFS_BENCH_HOLTFS_DSN ??
  `postgres://holtfs_runtime:bench-only-holtfs@${PG_HOST}:${PG_PORT}/${PG_DATABASE}`;
const APP_DSN =
  process.env.HOLTFS_BENCH_APP_DSN ??
  `postgres://bench_app_runtime:bench-only-app@${PG_HOST}:${PG_PORT}/${PG_DATABASE}`;

const GREP_NEEDLE = "holtfs-bench-needle";
const DENSITY_NEEDLE = "holtfs-bench-density";
const LS_FILES = 100;
const GREP_TARGET_FILES = 5;
const FILES_PER_WORKSPACE = 10;

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

function parseArgs(argv) {
  const options = { quick: false, out: DEFAULT_OUT, verify: null };
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (arg === "--quick") {
      options.quick = true;
    } else if (arg === "--out") {
      index += 1;
      if (index >= argv.length) throw new Error("--out requires a path");
      options.out = path.resolve(argv[index]);
    } else if (arg === "--verify") {
      index += 1;
      if (index >= argv.length) throw new Error("--verify requires a path");
      options.verify = path.resolve(argv[index]);
    } else if (arg === "--help" || arg === "-h") {
      console.log(
        [
          "Usage: node src/bench.mjs [--quick] [--out <json-path>]",
          "       node src/bench.mjs --verify <json-path>",
        ].join("\n"),
      );
      process.exit(0);
    } else {
      throw new Error(`unknown argument: ${arg}`);
    }
  }
  return options;
}

function countsFor(quick) {
  return {
    sessionColdStart: {
      holtfs: { warmup: quick ? 1 : 5, samples: quick ? 5 : 30 },
      dockerCold: { warmup: quick ? 1 : 2, samples: quick ? 3 : 15 },
      dockerWarm: { warmup: quick ? 1 : 5, samples: quick ? 5 : 50 },
    },
    coreFileOps: {
      warmup: quick ? 2 : 10,
      samples: quick ? 10 : 100,
      grepFiles: quick ? 50 : 500,
    },
    sameTxBusinessWrite: { warmup: quick ? 2 : 10, samples: quick ? 10 : 100 },
    multiTenantDensity: {
      workspaces: quick ? 50 : 1000,
      filesPerWorkspace: FILES_PER_WORKSPACE,
      idleContainers: quick ? 3 : 10,
      measurement: { warmup: quick ? 2 : 10, samples: quick ? 10 : 100 },
    },
    concurrentSessions: {
      sessions: quick ? 4 : 10,
      opsPerSession: quick ? 5 : 20,
      warmupOpsPerSession: 3,
    },
  };
}

// ---------------------------------------------------------------------------
// Small utilities
// ---------------------------------------------------------------------------

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function round(value, digits = 3) {
  const factor = 10 ** digits;
  return Math.round(value * factor) / factor;
}

function elapsedMs(started) {
  return Number(process.hrtime.bigint() - started) / 1e6;
}

async function timeMs(body) {
  const started = process.hrtime.bigint();
  await body();
  return elapsedMs(started);
}

function summarize(samples, extra = {}) {
  if (samples.length === 0) throw new Error("cannot summarize zero samples");
  const sorted = [...samples].sort((left, right) => left - right);
  const at = (quantile) => {
    const index = Math.min(sorted.length - 1, Math.max(0, Math.ceil(quantile * sorted.length) - 1));
    return sorted[index];
  };
  const mean = sorted.reduce((sum, value) => sum + value, 0) / sorted.length;
  return {
    n: sorted.length,
    p50Ms: round(at(0.5)),
    p95Ms: round(at(0.95)),
    p99Ms: round(at(0.99)),
    meanMs: round(mean),
    ...extra,
  };
}

async function measureSeries(warmup, samples, body) {
  for (let index = 0; index < warmup; index += 1) await body(index);
  const results = [];
  for (let index = 0; index < samples; index += 1) {
    results.push(await timeMs(() => body(index)));
  }
  return results;
}

function asciiPayload(bytes, label) {
  const header = `# ${label}\nline: alpha\n`;
  const filler = "benchmark-payload ";
  let text = header;
  while (text.length < bytes) text += filler;
  return Buffer.from(text.slice(0, bytes), "utf8");
}

function grepFixture(index, needle) {
  const marker = index <= GREP_TARGET_FILES ? needle : "none";
  return Buffer.from(
    `# grep fixture ${index}\nmarker=${marker}\n${"lorem ipsum dolor sit amet ".repeat(40)}\n`,
    "utf8",
  );
}

function loopPayload(counter) {
  return Buffer.from(`# loop\ncounter=${counter}\nnote: alpha\n${"x".repeat(400)}\n`, "utf8");
}

function shellQuote(value) {
  return `'${value.replaceAll("'", `'\\''`)}'`;
}

// ---------------------------------------------------------------------------
// Process / Docker helpers
// ---------------------------------------------------------------------------

function runCommand(command, args, { input, timeoutMs = 600_000 } = {}) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, { stdio: ["pipe", "pipe", "pipe"] });
    const stdout = [];
    const stderr = [];
    let settled = false;

    const finish = (error) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (error) {
        error.stdout = Buffer.concat(stdout).toString();
        error.stderr = Buffer.concat(stderr).toString();
        reject(error);
        return;
      }
      resolve({ stdout: Buffer.concat(stdout), stderr: Buffer.concat(stderr) });
    };

    const timer = setTimeout(() => {
      child.kill("SIGKILL");
      finish(new Error(`${command} ${args.slice(0, 2).join(" ")} timed out after ${timeoutMs}ms`));
    }, timeoutMs);

    child.stdout.on("data", (chunk) => stdout.push(chunk));
    child.stderr.on("data", (chunk) => stderr.push(chunk));
    child.on("error", finish);
    child.on("close", (code) => {
      if (code === 0) {
        finish();
      } else {
        finish(
          new Error(
            `${command} exited ${code}: ${Buffer.concat(stderr).toString().trim().slice(0, 2_000)}`,
          ),
        );
      }
    });
    child.stdin.on("error", () => undefined); // exit code / close decides the outcome
    if (input === undefined) child.stdin.end();
    else child.stdin.end(input);
  });
}

async function runOk(command, args, options = {}) {
  return runCommand(command, args, options);
}

const trackedContainers = new Set();

function containerName(role) {
  return `holtfs-bench-${role}-${randomUUID().slice(0, 8)}`;
}

async function startDetachedContainer(name, commandArgs) {
  trackedContainers.add(name);
  try {
    await runOk("docker", [
      "run",
      "-d",
      "--name",
      name,
      "--label",
      "holtfs-bench=1",
      DOCKER_IMAGE,
      ...commandArgs,
    ]);
  } catch (error) {
    trackedContainers.delete(name);
    throw error;
  }
  return name;
}

async function removeContainer(name) {
  if (!name) return;
  try {
    await runCommand("docker", ["rm", "-f", name], { timeoutMs: 60_000 });
  } catch {
    // Already gone (for example a successful `docker run --rm`); nothing to do.
  }
  trackedContainers.delete(name);
}

async function cleanupContainers() {
  for (const name of [...trackedContainers]) await removeContainer(name);
}

// Ctrl-C / SIGTERM cannot rely on `finally` (Node exits immediately), so stop
// every container the harness owns before leaving. The Makefile trap is the
// second line of defense for the compose database.
let shuttingDown = false;
async function shutdown(signal) {
  if (shuttingDown) return;
  shuttingDown = true;
  await cleanupContainers().catch(() => undefined);
  process.exit(signal === "SIGINT" ? 130 : 143);
}
process.once("SIGINT", () => void shutdown("SIGINT"));
process.once("SIGTERM", () => void shutdown("SIGTERM"));

async function dockerExec(name, script, options = {}) {
  const args = ["exec"];
  if (options.input !== undefined) args.push("-i");
  args.push(name, "sh", "-c", script);
  return runCommand("docker", args, options);
}

async function ensureDockerImage() {
  try {
    await runCommand("docker", ["image", "inspect", DOCKER_IMAGE], { timeoutMs: 30_000 });
  } catch {
    console.log(`pulling ${DOCKER_IMAGE} (never counted in any timing) ...`);
    await runOk("docker", ["pull", DOCKER_IMAGE], { timeoutMs: 600_000 });
  }
}

function parseDockerMemory(text) {
  const match = /^\s*([0-9]+(?:\.[0-9]+)?)\s*([KMGTP]?i?B)/.exec(text);
  if (match === null) throw new Error(`cannot parse docker memory usage: ${JSON.stringify(text)}`);
  const factors = {
    B: 1,
    kB: 1_000,
    KB: 1_000,
    KiB: 1_024,
    MB: 1_000_000,
    MiB: 1_024 ** 2,
    GB: 1_000_000_000,
    GiB: 1_024 ** 3,
    TB: 1_000_000_000_000,
    TiB: 1_024 ** 4,
  };
  const factor = factors[match[2]];
  if (factor === undefined) throw new Error(`unknown docker memory unit: ${match[2]}`);
  return Math.round(Number(match[1]) * factor);
}

async function dockerMemoryBytes(name) {
  const { stdout } = await runOk("docker", [
    "stats",
    "--no-stream",
    "--format",
    "{{.MemUsage}}",
    name,
  ]);
  return parseDockerMemory(stdout.toString());
}

// ---------------------------------------------------------------------------
// HoltFS helpers
// ---------------------------------------------------------------------------

async function openWorkspace(pool, workspaceId, actor) {
  return HoltFsPgClient.open({
    executor: poolExecutor(pool),
    workspaceId,
    actor,
    storage: new MemoryStorage(),
    inlineThreshold: 65_536,
  });
}

// ---------------------------------------------------------------------------
// Workload 1 — session cold start
// ---------------------------------------------------------------------------

async function workloadSessionColdStart(counts, pools) {
  const payload = asciiPayload(4_096, "cold-start");

  const holtfs = summarize(
    await measureSeries(counts.holtfs.warmup, counts.holtfs.samples, async () => {
      const client = await openWorkspace(pools.holtfs, randomUUID(), "bench:cold-start");
      await client.mkdir("/notes", true);
      await client.write("/notes/init.md", payload, { mimeType: "text/markdown" });
    }),
  );

  const coldScript = "mkdir -p /workspace && cat > /workspace/init.md";
  for (let index = 0; index < counts.dockerCold.warmup; index += 1) {
    const name = containerName("cold-warmup");
    trackedContainers.add(name);
    try {
      await runCommand(
        "docker",
        [
          "run",
          "--rm",
          "--name",
          name,
          "--label",
          "holtfs-bench=1",
          "-i",
          DOCKER_IMAGE,
          "sh",
          "-c",
          coldScript,
        ],
        { input: payload, timeoutMs: 120_000 },
      );
      trackedContainers.delete(name);
    } catch (error) {
      await removeContainer(name);
      throw error;
    }
  }

  const coldSamples = [];
  for (let index = 0; index < counts.dockerCold.samples; index += 1) {
    const name = containerName("cold");
    trackedContainers.add(name);
    try {
      const started = process.hrtime.bigint();
      await runCommand(
        "docker",
        [
          "run",
          "--rm",
          "--name",
          name,
          "--label",
          "holtfs-bench=1",
          "-i",
          DOCKER_IMAGE,
          "sh",
          "-c",
          coldScript,
        ],
        { input: payload, timeoutMs: 120_000 },
      );
      coldSamples.push(elapsedMs(started));
      trackedContainers.delete(name); // `--rm` already removed it
    } catch (error) {
      await removeContainer(name);
      throw error;
    }
  }
  const dockerCold = summarize(coldSamples);

  const warmName = await startDetachedContainer(containerName("warm"), ["sleep", "300"]);
  try {
    const dockerWarm = summarize(
      await measureSeries(
        counts.dockerWarm.warmup,
        counts.dockerWarm.samples,
        () => dockerExec(warmName, coldScript, { input: payload }),
      ),
    );
    return { holtfs, dockerCold, dockerWarm };
  } finally {
    await removeContainer(warmName);
  }
}

// ---------------------------------------------------------------------------
// Workload 2 — core agent file operations
// ---------------------------------------------------------------------------

async function setupHoltfsFixture(client, grepFiles, payload) {
  await client.mkdir("/work", true);
  await client.mkdir("/work/listdir", true);
  await client.mkdir("/work/grepdir", true);
  await client.write("/work/file.md", payload, { mimeType: "text/markdown" });
  await client.write("/work/edit.md", Buffer.from("line1\nstatus: alpha\nline3\n"), {
    mimeType: "text/plain",
  });
  for (let index = 1; index <= LS_FILES; index += 1) {
    await client.write(`/work/listdir/f${index}.md`, Buffer.from(`# list ${index}\n`), {
      mimeType: "text/markdown",
    });
  }
  for (let index = 1; index <= grepFiles; index += 1) {
    await client.write(`/work/grepdir/f${index}.md`, grepFixture(index, GREP_NEEDLE), {
      mimeType: "text/markdown",
    });
  }
}

async function setupDockerFixture(name, grepFiles) {
  const padding = "lorem ipsum dolor sit amet ".repeat(40);
  const script = [
    "set -eu",
    `pad=${shellQuote(padding)}`,
    "mkdir -p /workspace/listdir /workspace/grepdir",
    "i=1",
    'while [ "$i" -le ' + LS_FILES + " ]; do : > \"/workspace/listdir/f$i.md\"; i=$((i+1)); done",
    "i=1",
    'while [ "$i" -le ' + grepFiles + " ]; do",
    `  if [ "$i" -le ${GREP_TARGET_FILES} ]; then marker=${shellQuote(GREP_NEEDLE)}; else marker=none; fi`,
    "  printf '# grep fixture %s\\nmarker=%s\\n%s\\n' \"$i\" \"$marker\" \"$pad\" > \"/workspace/grepdir/f$i.md\"",
    "  i=$((i+1))",
    "done",
    "printf 'line1\\nstatus: alpha\\nline3\\n' > /workspace/edit.md",
  ].join("\n");
  await dockerExec(name, script, { timeoutMs: 120_000 });
}

async function setupLocalFixture(root, grepFiles, payload) {
  await fsp.mkdir(path.join(root, "listdir"), { recursive: true });
  await fsp.mkdir(path.join(root, "grepdir"), { recursive: true });
  await fsp.writeFile(path.join(root, "file.md"), payload);
  await fsp.writeFile(path.join(root, "edit.md"), "line1\nstatus: alpha\nline3\n");
  for (let index = 1; index <= LS_FILES; index += 1) {
    await fsp.writeFile(path.join(root, "listdir", `f${index}.md`), `# list ${index}\n`);
  }
  for (let index = 1; index <= grepFiles; index += 1) {
    await fsp.writeFile(path.join(root, "grepdir", `f${index}.md`), grepFixture(index, GREP_NEEDLE));
  }
}

async function workloadCoreFileOps(counts, pools) {
  const payload = asciiPayload(4_096, "core-op");
  const client = await openWorkspace(pools.holtfs, randomUUID(), "bench:core-ops");
  await setupHoltfsFixture(client, counts.grepFiles, payload);

  const dockerName = await startDetachedContainer(containerName("core"), ["sleep", "300"]);
  const localRoot = await fsp.mkdtemp(path.join(os.tmpdir(), "holtfs-bench-"));
  try {
    await setupDockerFixture(dockerName, counts.grepFiles);
    await setupLocalFixture(localRoot, counts.grepFiles, payload);

    let holtfsEditAlpha = true;
    const holtfsOps = {
      write: () => client.write("/work/file.md", payload, { mimeType: "text/markdown" }),
      read: () => client.read("/work/file.md"),
      edit: () => {
        const from = holtfsEditAlpha ? "status: alpha" : "status: beta";
        const to = holtfsEditAlpha ? "status: beta" : "status: alpha";
        holtfsEditAlpha = !holtfsEditAlpha;
        return client.edit("/work/edit.md", from, to);
      },
      ls: async () => {
        const entries = await client.list("/work/listdir");
        if (entries.length !== LS_FILES) {
          throw new Error(`holtfs ls expected ${LS_FILES} entries, saw ${entries.length}`);
        }
      },
      grep: async () => {
        const hits = await client.grep(GREP_NEEDLE, "/work/grepdir");
        if (hits.length !== GREP_TARGET_FILES) {
          throw new Error(`holtfs grep expected ${GREP_TARGET_FILES} hits, saw ${hits.length}`);
        }
      },
    };

    let dockerEditAlpha = true;
    const dockerOps = {
      write: () => dockerExec(dockerName, "cat > /workspace/file.md", { input: payload }),
      read: () => dockerExec(dockerName, "cat /workspace/file.md"),
      edit: () => {
        const from = dockerEditAlpha ? "status: alpha" : "status: beta";
        const to = dockerEditAlpha ? "status: beta" : "status: alpha";
        dockerEditAlpha = !dockerEditAlpha;
        return dockerExec(dockerName, `sed -i 's/${from}/${to}/' /workspace/edit.md`);
      },
      ls: async () => {
        const { stdout } = await dockerExec(dockerName, "ls -1 /workspace/listdir");
        const lines = stdout.toString().split("\n").filter(Boolean);
        if (lines.length !== LS_FILES) {
          throw new Error(`docker ls expected ${LS_FILES} entries, saw ${lines.length}`);
        }
      },
      grep: async () => {
        const { stdout } = await dockerExec(
          dockerName,
          `grep -rn ${GREP_NEEDLE} /workspace/grepdir`,
        );
        const lines = stdout.toString().split("\n").filter(Boolean);
        if (lines.length !== GREP_TARGET_FILES) {
          throw new Error(`docker grep expected ${GREP_TARGET_FILES} hits, saw ${lines.length}`);
        }
      },
    };

    const localOps = {
      write: () => fsp.writeFile(path.join(localRoot, "file.md"), payload),
      read: () => fsp.readFile(path.join(localRoot, "file.md")),
      edit: async () => {
        const file = path.join(localRoot, "edit.md");
        const text = await fsp.readFile(file, "utf8");
        const next = text.includes("status: alpha")
          ? text.replace("status: alpha", "status: beta")
          : text.replace("status: beta", "status: alpha");
        await fsp.writeFile(file, next);
      },
      ls: async () => {
        const entries = await fsp.readdir(path.join(localRoot, "listdir"));
        if (entries.length !== LS_FILES) {
          throw new Error(`local ls expected ${LS_FILES} entries, saw ${entries.length}`);
        }
      },
      grep: async () => {
        let hits = 0;
        for (let index = 1; index <= counts.grepFiles; index += 1) {
          const text = await fsp.readFile(
            path.join(localRoot, "grepdir", `f${index}.md`),
            "utf8",
          );
          if (text.includes(GREP_NEEDLE)) hits += 1;
        }
        if (hits !== GREP_TARGET_FILES) {
          throw new Error(`local grep expected ${GREP_TARGET_FILES} hits, saw ${hits}`);
        }
      },
    };

    const operations = {};
    for (const operation of ["write", "read", "edit", "ls", "grep"]) {
      operations[operation] = {
        holtfs: summarize(
          await measureSeries(counts.warmup, counts.samples, holtfsOps[operation]),
        ),
        dockerWarm: summarize(
          await measureSeries(counts.warmup, counts.samples, dockerOps[operation]),
        ),
        localDisk: summarize(
          await measureSeries(counts.warmup, counts.samples, localOps[operation]),
        ),
      };
    }

    return {
      fixtures: {
        lsFiles: LS_FILES,
        grepFiles: counts.grepFiles,
        grepTargetFiles: GREP_TARGET_FILES,
        payloadBytes: payload.length,
      },
      ...operations,
    };
  } finally {
    await fsp.rm(localRoot, { recursive: true, force: true });
    await removeContainer(dockerName);
  }
}

// ---------------------------------------------------------------------------
// Workload 3 — same-transaction business write
// ---------------------------------------------------------------------------

const INSERT_ORDER_SQL =
  "INSERT INTO app.orders (status, priority, amount_cents) VALUES ('open', 'high', 4200) RETURNING id::text AS id";

async function workloadSameTxBusinessWrite(counts, pools) {
  const appPool = new pg.Pool({ connectionString: APP_DSN, max: 10 });
  const payload = asciiPayload(4_096, "receipt");
  const client = await openWorkspace(pools.holtfs, randomUUID(), "bench:same-tx");
  await client.mkdir("/receipts", true);

  try {
    const holtfsSameTx = summarize(
      await measureSeries(counts.warmup, counts.samples, async () => {
        const tx = await appPool.connect();
        try {
          await tx.query("BEGIN");
          const inserted = await tx.query(INSERT_ORDER_SQL);
          const orderId = inserted.rows[0].id;
          await client
            .withTx(tx)
            .write(`/receipts/${orderId}.md`, payload, { mimeType: "text/markdown" });
          await tx.query("COMMIT");
        } catch (error) {
          await tx.query("ROLLBACK").catch(() => undefined);
          throw error;
        } finally {
          tx.release();
        }
      }),
    );

    const dockerName = await startDetachedContainer(containerName("same-tx"), ["sleep", "300"]);
    let separateDbPlusDocker;
    try {
      await dockerExec(dockerName, "mkdir -p /workspace/receipts");
      separateDbPlusDocker = summarize(
        await measureSeries(counts.warmup, counts.samples, async () => {
          const inserted = await appPool.query(INSERT_ORDER_SQL);
          const orderId = inserted.rows[0].id;
          await dockerExec(dockerName, `cat > /workspace/receipts/${orderId}.md`, {
            input: payload,
          });
        }),
      );
    } finally {
      await removeContainer(dockerName);
    }

    // One explicit rollback probe: atomicity is a capability claim, not a latency.
    let probeOrderId;
    const tx = await appPool.connect();
    try {
      await tx.query("BEGIN");
      const inserted = await tx.query(INSERT_ORDER_SQL);
      probeOrderId = inserted.rows[0].id;
      await client
        .withTx(tx)
        .write(`/receipts/${probeOrderId}.md`, payload, { mimeType: "text/markdown" });
      await tx.query("ROLLBACK");
    } finally {
      tx.release();
    }
    const row = await appPool.query("SELECT count(*)::int AS count FROM app.orders WHERE id = $1", [
      probeOrderId,
    ]);
    let fileExists = true;
    try {
      await client.read(`/receipts/${probeOrderId}.md`);
    } catch (error) {
      if (error instanceof HoltFsError && error.code === "not_found") fileExists = false;
      else throw error;
    }
    if (row.rows[0].count !== 0 || fileExists) {
      throw new Error("same-transaction rollback probe left an orphaned row or file");
    }

    return {
      holtfsSameTx,
      separateDbPlusDocker,
      rollbackProbe: {
        ordersFound: row.rows[0].count,
        fileExists,
        atomicRollback: true,
      },
      separateBaselineAtomicRollback: false,
    };
  } finally {
    await appPool.end();
  }
}

// ---------------------------------------------------------------------------
// Workload 4 — multi-tenant density and isolation
// ---------------------------------------------------------------------------

async function kernelDiskUsage(client) {
  const result = await client.query(`
    SELECT COALESCE(sum(pg_total_relation_size(c.oid)), 0)::bigint AS bytes,
           pg_size_pretty(COALESCE(sum(pg_total_relation_size(c.oid)), 0)) AS pretty
    FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname = 'holtfs' AND c.relkind = 'r'
  `);
  return { bytes: Number(result.rows[0].bytes), pretty: result.rows[0].pretty };
}

const SEED_SERIES = "FROM generate_series(1, $2::int) AS w, generate_series(1, 10) AS f";

async function seedDensityWorkspaces(client, seed, workspaces) {
  const nodeId = "md5('holtfs-bench:' || $1 || ':node:' || w || ':' || f)::uuid";
  const workspaceId = "md5('holtfs-bench:' || $1 || ':ws:' || w)::uuid";
  const revisionId = "md5('holtfs-bench:' || $1 || ':rev:' || w || ':' || f)::uuid";
  const content = `'# workspace ' || w || ' file ' || f || E'\\n' ||
      repeat('lorem ipsum dolor sit amet ', 40) || E'marker=${DENSITY_NEEDLE}\\n'`;

  await client.query("BEGIN");
  try {
    await client.query(
      `INSERT INTO holtfs.nodes (id, workspace_id, parent_id, name, kind, current_revision_id)
       SELECT ${nodeId}, ${workspaceId}, NULL,
              'f' || lpad(f::text, 2, '0') || '.md', 'file', NULL
       ${SEED_SERIES}
       ON CONFLICT (id) DO NOTHING`,
      [seed, workspaces],
    );
    await client.query(
      `INSERT INTO holtfs.revisions
         (id, node_id, base_revision_id, storage, content_text, content_key,
          content_hash, size_bytes, mime_type, status, actor)
       SELECT ${revisionId}, ${nodeId}, NULL, 'inline',
              c.text, NULL,
              encode(sha256(convert_to(c.text, 'UTF8')), 'hex'),
              octet_length(c.text), 'text/markdown', 'committed', 'bench:density'
       FROM generate_series(1, $2::int) AS w,
            generate_series(1, 10) AS f,
            LATERAL (SELECT ${content} AS text) AS c
       ON CONFLICT (id) DO NOTHING`,
      [seed, workspaces],
    );
    await client.query(
      `INSERT INTO holtfs.revision_metadata (revision_id, integrity_status, content_ownership)
       SELECT ${revisionId}, 'verified', 'managed'
       ${SEED_SERIES}
       ON CONFLICT (revision_id) DO NOTHING`,
      [seed, workspaces],
    );
    await client.query(
      `UPDATE holtfs.nodes n
       SET current_revision_id = ${revisionId}
       ${SEED_SERIES}
       WHERE n.id = ${nodeId} AND n.current_revision_id IS NULL`,
      [seed, workspaces],
    );
    await client.query(
      `INSERT INTO holtfs.op_log
         (log_id, workspace_id, node_id, op, actor, to_revision_id, detail)
       SELECT md5('holtfs-bench:' || $1 || ':log:' || w || ':' || f)::uuid,
              ${workspaceId}, ${nodeId}, 'create', 'bench:density',
              ${revisionId}, '{"seeded": true}'::jsonb
       ${SEED_SERIES}
       ON CONFLICT (log_id) DO NOTHING`,
      [seed, workspaces],
    );
    await client.query("COMMIT");
  } catch (error) {
    await client.query("ROLLBACK").catch(() => undefined);
    throw error;
  }
}

async function workloadMultiTenantDensity(counts, pools) {
  const seed = randomUUID().replaceAll("-", "");
  const workspaces = counts.workspaces;
  const measurement = counts.measurement;

  const seedClient = new pg.Client({ connectionString: HOLTFS_DSN });
  await seedClient.connect();
  let baseline;
  let total;
  try {
    baseline = await kernelDiskUsage(seedClient);
    const seedingStarted = process.hrtime.bigint();
    await seedDensityWorkspaces(seedClient, seed, workspaces);
    const seedingMs = round(elapsedMs(seedingStarted), 1);
    total = await kernelDiskUsage(seedClient);

    const pgMemoryBytes = await dockerMemoryBytes(PG_CONTAINER);

    // Workspace #1 is a real workspace; the other W-1 workspaces coexist in the
    // same nodes/revisions tables.
    const firstResult = await seedClient.query(
      `SELECT md5('holtfs-bench:' || $1 || ':ws:' || 1)::uuid::text AS workspace_id`,
      [seed],
    );
    const workspaceId = firstResult.rows[0].workspace_id;
    const client = await openWorkspace(pools.holtfs, workspaceId, "bench:density");
    const payload = asciiPayload(4_096, "density-probe");

    const read = summarize(
      await measureSeries(measurement.warmup, measurement.samples, () => client.read("/f01.md")),
    );
    const write = summarize(
      await measureSeries(measurement.warmup, measurement.samples, () =>
        client.write("/probe.md", payload, { mimeType: "text/markdown" }),
      ),
    );
    const grep = summarize(
      await measureSeries(measurement.warmup, measurement.samples, async () => {
        const hits = await client.grep(DENSITY_NEEDLE);
        if (hits.length !== FILES_PER_WORKSPACE) {
          throw new Error(
            `density grep expected ${FILES_PER_WORKSPACE} hits, saw ${hits.length}`,
          );
        }
      }),
    );

    const idleCount = counts.idleContainers;
    const idleNames = [];
    let dockerBaseline;
    try {
      for (let index = 0; index < idleCount; index += 1) {
        idleNames.push(
          await startDetachedContainer(containerName(`idle-${index}`), ["sleep", "300"]),
        );
      }
      await sleep(1_500); // let `docker stats` settle after creation
      const memories = [];
      for (const name of idleNames) memories.push(await dockerMemoryBytes(name));
      const sorted = [...memories].sort((left, right) => left - right);
      const median = sorted[Math.floor(sorted.length / 2)];
      dockerBaseline = {
        containers: idleCount,
        memoryBytes: {
          min: sorted[0],
          median,
          max: sorted[sorted.length - 1],
          total: memories.reduce((sum, value) => sum + value, 0),
        },
        projection1000IdleWorkspacesBytes: median * 1000,
        projectionNote:
          "arithmetic projection: 1,000 x measured median idle container RAM (not a measurement)",
      };
    } finally {
      for (const name of idleNames) await removeContainer(name);
    }

    return {
      workspaces,
      filesPerWorkspace: FILES_PER_WORKSPACE,
      nodesSeeded: workspaces * FILES_PER_WORKSPACE,
      seedingMs,
      postgres: { containerMemoryBytes: pgMemoryBytes },
      kernelDisk: {
        baselineBytes: baseline.bytes,
        baselinePretty: baseline.pretty,
        totalBytes: total.bytes,
        totalPretty: total.pretty,
        deltaBytes: total.bytes - baseline.bytes,
      },
      perWorkspace: { read, write, grep },
      dockerBaseline,
    };
  } finally {
    await seedClient.end();
  }
}

// ---------------------------------------------------------------------------
// Workload 5 — concurrent agent sessions
// ---------------------------------------------------------------------------

async function runHoltfsSession(session, ops, latencies) {
  for (let index = 0; index < ops; index += 1) {
    const started = process.hrtime.bigint();
    const kind = index % 3;
    if (kind === 0) {
      session.counter += 1;
      await session.client.write("/loop.md", loopPayload(session.counter), {
        mimeType: "text/markdown",
      });
    } else if (kind === 1) {
      await session.client.edit("/loop.md", "note: alpha", "note: beta");
    } else {
      await session.client.read("/loop.md");
    }
    latencies.push(elapsedMs(started));
  }
}

async function runDockerSession(name, ops, latencies) {
  for (let index = 0; index < ops; index += 1) {
    const started = process.hrtime.bigint();
    const kind = index % 3;
    if (kind === 0) {
      await dockerExec(name, "cat > /workspace/loop.md", {
        input: loopPayload(index + 1),
      });
    } else if (kind === 1) {
      await dockerExec(name, "sed -i 's/note: alpha/note: beta/' /workspace/loop.md");
    } else {
      await dockerExec(name, "cat /workspace/loop.md");
    }
    latencies.push(elapsedMs(started));
  }
}

async function workloadConcurrentSessions(counts, pools) {
  const { sessions: sessionCount, opsPerSession, warmupOpsPerSession } = counts;
  const totalOps = sessionCount * opsPerSession;

  const holtfsSessions = [];
  for (let index = 0; index < sessionCount; index += 1) {
    const client = await openWorkspace(pools.concurrent, randomUUID(), `bench:session/${index}`);
    // Warmup cycle: create the file, toggle once, read once.
    await client.write("/loop.md", loopPayload(0), { mimeType: "text/markdown" });
    await client.edit("/loop.md", "note: alpha", "note: beta");
    await client.read("/loop.md");
    holtfsSessions.push({ client, counter: 0 });
  }

  await Promise.all(
    holtfsSessions.map((session) => runHoltfsSession(session, warmupOpsPerSession, [])),
  );
  const holtfsLatencies = [];
  const holtfsWallMs = await timeMs(async () => {
    await Promise.all(
      holtfsSessions.map((session) => runHoltfsSession(session, opsPerSession, holtfsLatencies)),
    );
  });

  const dockerNames = [];
  try {
    for (let index = 0; index < sessionCount; index += 1) {
      const name = await startDetachedContainer(containerName(`session-${index}`), [
        "sleep",
        "300",
      ]);
      dockerNames.push(name);
      await dockerExec(name, "mkdir -p /workspace && cat > /workspace/loop.md", {
        input: loopPayload(0),
      });
    }
    await Promise.all(
      dockerNames.map((name) => runDockerSession(name, warmupOpsPerSession, [])),
    );
    const dockerLatencies = [];
    const dockerWallMs = await timeMs(async () => {
      await Promise.all(
        dockerNames.map((name) => runDockerSession(name, opsPerSession, dockerLatencies)),
      );
    });

    return {
      holtfs: {
        sessions: sessionCount,
        opsTotal: totalOps,
        wallMs: round(holtfsWallMs, 1),
        ...summarize(holtfsLatencies, {
          opsPerSec: round(totalOps / (holtfsWallMs / 1000), 1),
        }),
      },
      warmDocker: {
        sessions: sessionCount,
        opsTotal: totalOps,
        wallMs: round(dockerWallMs, 1),
        ...summarize(dockerLatencies, {
          opsPerSec: round(totalOps / (dockerWallMs / 1000), 1),
        }),
      },
    };
  } finally {
    for (const name of dockerNames) await removeContainer(name);
  }
}

// ---------------------------------------------------------------------------
// Metadata, reporting, verification
// ---------------------------------------------------------------------------

async function collectMetadata(pool, quick) {
  const versionRow = await pool.query("SELECT current_setting('server_version') AS version");
  let dockerVersion = "unknown";
  try {
    const { stdout } = await runOk("docker", ["version", "--format", "{{.Server.Version}}"], {
      timeoutMs: 30_000,
    });
    dockerVersion = stdout.toString().trim();
  } catch {
    // Keep "unknown"; the run itself will fail loudly if Docker is unusable.
  }
  return {
    timestamp: new Date().toISOString(),
    mode: quick ? "quick" : "full",
    os: `${os.type()} ${os.release()}`,
    arch: os.arch(),
    cpuModel: os.cpus()[0]?.model ?? "unknown",
    cpuCount: os.cpus().length,
    totalMemGb: round(os.totalmem() / 1_024 ** 3, 1),
    nodeVersion: process.version,
    postgresVersion: versionRow.rows[0].version,
    dockerVersion,
    dockerImage: DOCKER_IMAGE,
    storage: "memory",
    inlineThreshold: 65_536,
  };
}

function pad(value, width) {
  return String(value).padStart(width);
}

function printStatsRow(label, stats) {
  console.log(
    `${label.padEnd(30)} ${pad(stats.n, 5)} ${pad(stats.p50Ms.toFixed(2), 9)} ${pad(
      stats.p95Ms.toFixed(2),
      9,
    )} ${pad(stats.p99Ms.toFixed(2), 9)} ${pad(stats.meanMs.toFixed(2), 9)}`,
  );
}

function printHeader() {
  console.log(
    `${"backend".padEnd(30)} ${"n".padStart(5)} ${"p50 ms".padStart(9)} ${"p95 ms".padStart(
      9,
    )} ${"p99 ms".padStart(9)} ${"mean ms".padStart(9)}`,
  );
}

function printSummary(result) {
  const { workloads } = result;
  console.log("\n=== Workload 1 — session cold start (provision workspace + first 4 KiB write) ===");
  printHeader();
  printStatsRow("HoltFS single-PG", workloads.sessionColdStart.holtfs);
  printStatsRow("Docker cold container", workloads.sessionColdStart.dockerCold);
  printStatsRow("Docker warm exec", workloads.sessionColdStart.dockerWarm);

  console.log("\n=== Workload 2 — core file operations (4 KiB payload) ===");
  for (const operation of ["write", "read", "edit", "ls", "grep"]) {
    const row = workloads.coreFileOps[operation];
    console.log(`\n${operation}`);
    printHeader();
    printStatsRow("HoltFS single-PG", row.holtfs);
    printStatsRow("Docker warm exec", row.dockerWarm);
    printStatsRow("Raw local disk", row.localDisk);
  }

  console.log("\n=== Workload 3 — same-transaction business write (order + receipt) ===");
  printHeader();
  printStatsRow("HoltFS single PG tx", workloads.sameTxBusinessWrite.holtfsSameTx);
  printStatsRow(
    "Separate DB + docker exec",
    workloads.sameTxBusinessWrite.separateDbPlusDocker,
  );
  console.log(
    `atomic rollback: HoltFS=${workloads.sameTxBusinessWrite.rollbackProbe.atomicRollback}, ` +
      `separate dual write=${workloads.sameTxBusinessWrite.separateBaselineAtomicRollback}`,
  );

  console.log("\n=== Workload 4 — multi-tenant density ===");
  const density = workloads.multiTenantDensity;
  console.log(
    `${density.workspaces} workspaces x ${density.filesPerWorkspace} files = ` +
      `${density.nodesSeeded} nodes (seeded in ${density.seedingMs} ms)`,
  );
  console.log(
    `kernel disk: ${density.kernelDisk.baselinePretty} baseline -> ${density.kernelDisk.totalPretty} ` +
      `total (delta ${density.kernelDisk.deltaBytes} bytes)`,
  );
  console.log(`PostgreSQL container RAM: ${density.postgres.containerMemoryBytes} bytes`);
  printHeader();
  printStatsRow("read /f01.md", density.perWorkspace.read);
  printStatsRow("write /probe.md", density.perWorkspace.write);
  printStatsRow("grep", density.perWorkspace.grep);
  const baseline = density.dockerBaseline;
  console.log(
    `idle alpine x ${baseline.containers}: min=${baseline.memoryBytes.min}B ` +
      `median=${baseline.memoryBytes.median}B max=${baseline.memoryBytes.max}B ` +
      `total=${baseline.memoryBytes.total}B`,
  );
  console.log(
    `arithmetic projection for 1,000 idle containers: ` +
      `${baseline.projection1000IdleWorkspacesBytes} bytes ` +
      `(${round(baseline.projection1000IdleWorkspacesBytes / 1024 ** 3, 2)} GiB)`,
  );

  console.log("\n=== Workload 5 — concurrent agent sessions ===");
  printHeader();
  printStatsRow("HoltFS single-PG", workloads.concurrentSessions.holtfs);
  printStatsRow("Docker warm exec", workloads.concurrentSessions.warmDocker);
  console.log(
    `ops/sec: HoltFS=${workloads.concurrentSessions.holtfs.opsPerSec} ` +
      `Docker=${workloads.concurrentSessions.warmDocker.opsPerSec}`,
  );
}

function assertStats(value, label) {
  if (value === null || typeof value !== "object") throw new Error(`verify: ${label} is missing`);
  for (const key of ["n", "p50Ms", "p95Ms", "p99Ms", "meanMs"]) {
    if (typeof value[key] !== "number" || !Number.isFinite(value[key])) {
      throw new Error(`verify: ${label}.${key} is not a finite number`);
    }
  }
}

async function verifyFile(file) {
  const result = JSON.parse(await fsp.readFile(file, "utf8"));
  if (result.schemaVersion !== 1) {
    throw new Error(`verify: unexpected schemaVersion ${String(result.schemaVersion)}`);
  }
  for (const key of [
    "timestamp",
    "mode",
    "os",
    "arch",
    "cpuModel",
    "cpuCount",
    "totalMemGb",
    "nodeVersion",
    "postgresVersion",
    "dockerVersion",
  ]) {
    if (result.metadata?.[key] === undefined) {
      throw new Error(`verify: metadata.${key} is missing`);
    }
  }
  const workloads = result.workloads ?? {};
  const cold = workloads.sessionColdStart;
  if (!cold) throw new Error("verify: sessionColdStart missing");
  assertStats(cold.holtfs, "sessionColdStart.holtfs");
  assertStats(cold.dockerCold, "sessionColdStart.dockerCold");
  assertStats(cold.dockerWarm, "sessionColdStart.dockerWarm");

  const core = workloads.coreFileOps;
  if (!core) throw new Error("verify: coreFileOps missing");
  for (const operation of ["write", "read", "edit", "ls", "grep"]) {
    for (const backend of ["holtfs", "dockerWarm", "localDisk"]) {
      assertStats(core[operation]?.[backend], `coreFileOps.${operation}.${backend}`);
    }
  }

  const sameTx = workloads.sameTxBusinessWrite;
  if (!sameTx) throw new Error("verify: sameTxBusinessWrite missing");
  assertStats(sameTx.holtfsSameTx, "sameTxBusinessWrite.holtfsSameTx");
  assertStats(sameTx.separateDbPlusDocker, "sameTxBusinessWrite.separateDbPlusDocker");
  if (sameTx.rollbackProbe?.atomicRollback !== true) {
    throw new Error("verify: sameTxBusinessWrite.rollbackProbe.atomicRollback must be true");
  }
  if (sameTx.separateBaselineAtomicRollback !== false) {
    throw new Error("verify: sameTxBusinessWrite.separateBaselineAtomicRollback must be false");
  }

  const density = workloads.multiTenantDensity;
  if (!density) throw new Error("verify: multiTenantDensity missing");
  if (!(density.workspaces > 0) || !(density.nodesSeeded > 0)) {
    throw new Error("verify: multiTenantDensity workspace counts missing");
  }
  for (const operation of ["read", "write", "grep"]) {
    assertStats(density.perWorkspace?.[operation], `multiTenantDensity.perWorkspace.${operation}`);
  }
  if (!(density.dockerBaseline?.projection1000IdleWorkspacesBytes > 0)) {
    throw new Error("verify: multiTenantDensity docker projection missing");
  }

  const concurrent = workloads.concurrentSessions;
  if (!concurrent) throw new Error("verify: concurrentSessions missing");
  assertStats(concurrent.holtfs, "concurrentSessions.holtfs");
  assertStats(concurrent.warmDocker, "concurrentSessions.warmDocker");
  for (const key of ["holtfs", "warmDocker"]) {
    if (!(concurrent[key].opsPerSec > 0)) {
      throw new Error(`verify: concurrentSessions.${key}.opsPerSec missing`);
    }
  }

  console.log(`verify: ok (5 workloads, schemaVersion 1) -> ${file}`);
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

async function main() {
  const options = parseArgs(process.argv.slice(2));
  if (options.verify !== null) {
    await verifyFile(options.verify);
    return;
  }

  await ensureDockerImage();
  const counts = countsFor(options.quick);
  const pool = new pg.Pool({ connectionString: HOLTFS_DSN, max: 4 });
  const pools = { holtfs: pool, concurrent: null };
  let concurrentPool = null;

  try {
    const metadata = await collectMetadata(pool, options.quick);
    console.log(
      `HoltFS single-PG benchmark — ${metadata.mode} mode — ${metadata.timestamp}\n` +
        `${metadata.cpuModel} (${metadata.cpuCount} cores), ${metadata.totalMemGb} GiB RAM, ` +
        `${metadata.os} ${metadata.arch}\n` +
        `Node ${metadata.nodeVersion}, PostgreSQL ${metadata.postgresVersion}, ` +
        `Docker ${metadata.dockerVersion}, image ${metadata.dockerImage}\n`,
    );

    const workloads = {};
    workloads.sessionColdStart = await workloadSessionColdStart(
      counts.sessionColdStart,
      pools,
    );
    workloads.coreFileOps = await workloadCoreFileOps(counts.coreFileOps, pools);
    workloads.sameTxBusinessWrite = await workloadSameTxBusinessWrite(
      counts.sameTxBusinessWrite,
      pools,
    );
    workloads.multiTenantDensity = await workloadMultiTenantDensity(
      counts.multiTenantDensity,
      pools,
    );
    concurrentPool = new pg.Pool({
      connectionString: HOLTFS_DSN,
      max: Math.max(20, counts.concurrentSessions.sessions),
    });
    pools.concurrent = concurrentPool;
    workloads.concurrentSessions = await workloadConcurrentSessions(
      counts.concurrentSessions,
      pools,
    );

    const result = { schemaVersion: 1, metadata, counts, workloads };
    await fsp.mkdir(path.dirname(options.out), { recursive: true });
    await fsp.writeFile(options.out, `${JSON.stringify(result, null, 2)}\n`);
    printSummary(result);
    console.log(`\nJSON written to ${options.out}`);
  } finally {
    await cleanupContainers();
    if (concurrentPool !== null) await concurrentPool.end().catch(() => undefined);
    await pool.end().catch(() => undefined);
  }
}

main().catch(async (error) => {
  console.error(error instanceof Error ? (error.stack ?? error.message) : String(error));
  await cleanupContainers().catch(() => undefined);
  process.exitCode = 1;
});
