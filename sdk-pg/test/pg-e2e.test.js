/**
 * Real PostgreSQL 17 end-to-end contract for `@holtfs/pg` (0025 Phase 6).
 *
 * Provisions the three kernel arms (`managed`, `bound-full`,
 * `bound-current-only`) with the repository CLI, then replays the shared
 * `sdk-contract/fixture-v1.json` behavior suite, host-transaction commit /
 * rollback / savepoint recovery, and an end-to-end Agent Bash task chain.
 *
 * Local run:
 *   DOCKER_HOST=unix://$HOME/.colima/default/docker.sock npm run test:pg
 * Reuse an existing server with `HOLTFS_TEST_PG_URL=postgres://...`.
 */

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

import pg from "pg";

import {
  HoltFsBash,
  HoltFsPgClient,
  MemoryStorage,
  createHoltfsBashTool,
  poolExecutor,
} from "../dist/index.js";

const REPO = fileURLToPath(new URL("../..", import.meta.url));
const FIXTURE = JSON.parse(
  readFileSync(path.join(REPO, "sdk-contract", "fixture-v1.json"), "utf8"),
);
const CLI =
  process.env.HOLTFS_CLI_BIN ?? path.join(REPO, "target", "debug", "holtfs");

function docker(args) {
  return execFileSync("docker", args, { encoding: "utf8" }).trim();
}

async function waitForPostgres(url, timeoutMs = 60_000) {
  const started = Date.now();
  while (Date.now() - started < timeoutMs) {
    const client = new pg.Client({ connectionString: url });
    try {
      await client.connect();
      await client.query("SELECT 1");
      await client.end();
      return true;
    } catch {
      await client.end().catch(() => undefined);
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
  }
  return false;
}

async function startStack(t) {
  if (process.env.HOLTFS_TEST_PG_URL !== undefined) {
    const url = process.env.HOLTFS_TEST_PG_URL;
    if (!(await waitForPostgres(url))) {
      throw new Error("HOLTFS_TEST_PG_URL is set but the server is not reachable");
    }
    return { url, container: null };
  }
  let container;
  try {
    docker(["version"]);
  } catch {
    return null;
  }
  container = `holtfs-sdkpg-e2e-${process.pid}-${randomBytes(3).toString("hex")}`;
  docker([
    "run",
    "--rm",
    "-d",
    "--name",
    container,
    "-e",
    "POSTGRES_PASSWORD=postgres",
    "-p",
    "127.0.0.1::5432",
    "postgres:17.6-alpine",
  ]);
  const mapping = docker(["port", container, "5432/tcp"]);
  const port = mapping.slice(mapping.lastIndexOf(":") + 1);
  const url = `postgres://postgres:postgres@127.0.0.1:${port}/postgres`;
  if (!(await waitForPostgres(url))) {
    throw new Error("postgres container did not become ready");
  }
  return { url, container };
}

function ensureCli() {
  if (!existsSync(CLI)) {
    execFileSync(
      "cargo",
      ["build", "-q", "-p", "holtfs-cli", "--offline", "--locked"],
      { cwd: REPO, stdio: "inherit" },
    );
  }
}

const MANAGED_LAYOUT = "    mode: managed";

const FULL_LAYOUT = (host) => `    mode: bound
    contract_version: 1
    file_graph:
      nodes:
        table: ${host}.workspace_files
        columns:
          id: id
          workspace_id: workspace_id
          parent_id: parent_file_id
          name: basename
          kind: node_kind
          current_revision_id: current_revision_id
          deleted_at: deleted_at
          created_at: created_at
          modified_at: updated_at
      revisions:
        table: ${host}.workspace_revisions
        columns:
          id: id
          node_id: file_id
          base_revision_id: base_revision_id
          storage: storage
          content_text: content
          content_key: object_key
          content_hash: content_hash
          size_bytes: size
          mime_type: mime
          status: commit_status
          actor: actor
          created_at: created_at
      revision_metadata:
        table: ${host}.workspace_revision_provenance
        columns:
          revision_id: revision_id
          integrity_status: integrity_status
          content_ownership: content_ownership
          created_at: created_at`;

const CO_LAYOUT = (host) => `    mode: bound
    contract_version: 2
    revision_chain: current_only
    file_graph:
      nodes:
        table: ${host}.workspace_files
        columns:
          id: id
          workspace_id: workspace_id
          parent_id: parent_file_id
          name: basename
          kind: node_kind
          current_revision_id: current_version_id
          deleted_at: deleted_at
          created_at: created_at
          modified_at: updated_at
          content_text: content
          content_key: object_key
          content_hash: content_hash
          size_bytes: size
          mime_type: mime
          actor: actor
          integrity_status: integrity_status
          content_ownership: content_ownership`;

function fullDdl(host) {
  const files = `${host}.workspace_files`;
  return [
    `CREATE SCHEMA ${host}`,
    `CREATE TABLE ${files} (
      id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
      workspace_id UUID NOT NULL,
      parent_file_id UUID,
      basename TEXT NOT NULL,
      node_kind TEXT NOT NULL,
      current_revision_id UUID,
      deleted_at TIMESTAMPTZ,
      created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      CHECK (length(basename) > 0 AND length(basename) <= 255
             AND basename NOT LIKE '%/%' AND basename <> '.' AND basename <> '..'),
      CHECK (node_kind IN ('file','directory')),
      FOREIGN KEY (parent_file_id) REFERENCES ${files}(id) ON DELETE RESTRICT,
      asset_name TEXT,
      tenant_slug TEXT NOT NULL DEFAULT 'contract'
    )`,
    `ALTER TABLE ${files} ADD CONSTRAINT workspace_files_name_no_control_chars
       CHECK (basename !~ '[\\x01-\\x1F\\x7F]')`,
    `CREATE UNIQUE INDEX workspace_files_uniq_idx ON ${files}
       (workspace_id, parent_file_id, basename) NULLS NOT DISTINCT WHERE deleted_at IS NULL`,
    `CREATE INDEX workspace_files_children_idx ON ${files}
       (workspace_id, parent_file_id) WHERE deleted_at IS NULL`,
    `CREATE INDEX workspace_files_ws_idx ON ${files} (workspace_id) WHERE deleted_at IS NULL`,
    `CREATE TABLE ${host}.workspace_revisions (
      id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
      file_id UUID NOT NULL,
      base_revision_id UUID,
      storage TEXT NOT NULL,
      content TEXT,
      object_key TEXT,
      content_hash TEXT NOT NULL,
      size BIGINT NOT NULL,
      mime TEXT NOT NULL,
      commit_status TEXT NOT NULL DEFAULT 'committed',
      actor TEXT,
      created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      FOREIGN KEY (file_id) REFERENCES ${files}(id),
      CHECK (storage IN ('inline','external')),
      CHECK (size >= 0),
      CHECK (commit_status IN ('committed','staging','abandoned')),
      CHECK (storage = 'inline'   AND content IS NOT NULL AND object_key IS NULL
          OR storage = 'external' AND object_key IS NOT NULL)
    )`,
    `CREATE INDEX workspace_revisions_file_idx ON ${host}.workspace_revisions (file_id, created_at DESC)`,
    `ALTER TABLE ${files} ADD CONSTRAINT workspace_files_current_revision_fk
       FOREIGN KEY (current_revision_id) REFERENCES ${host}.workspace_revisions(id)`,
    `CREATE TABLE ${host}.workspace_revision_provenance (
      revision_id UUID PRIMARY KEY REFERENCES ${host}.workspace_revisions(id) ON DELETE RESTRICT,
      integrity_status TEXT NOT NULL,
      content_ownership TEXT NOT NULL,
      created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      CHECK (integrity_status IN ('verified','declared')),
      CHECK (content_ownership IN ('managed','borrowed'))
    )`,
    `CREATE INDEX workspace_provenance_integrity_idx ON ${host}.workspace_revision_provenance (integrity_status)`,
    `CREATE INDEX workspace_provenance_ownership_idx ON ${host}.workspace_revision_provenance (content_ownership)`,
  ];
}

function currentOnlyDdl(host) {
  const files = `${host}.workspace_files`;
  return [
    `CREATE SCHEMA ${host}`,
    `CREATE TABLE ${files} (
      id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
      workspace_id UUID NOT NULL,
      parent_file_id UUID,
      basename TEXT NOT NULL,
      node_kind TEXT NOT NULL,
      current_version_id UUID,
      deleted_at TIMESTAMPTZ,
      created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      content TEXT,
      object_key TEXT,
      content_hash TEXT,
      size BIGINT,
      mime TEXT,
      actor TEXT,
      integrity_status TEXT,
      content_ownership TEXT,
      asset_name TEXT,
      tenant_slug TEXT NOT NULL DEFAULT 'contract',
      CHECK (length(basename) > 0 AND length(basename) <= 255
             AND basename NOT LIKE '%/%' AND basename <> '.' AND basename <> '..'),
      CHECK (node_kind IN ('file','directory')),
      FOREIGN KEY (parent_file_id) REFERENCES ${files}(id) ON DELETE RESTRICT,
      CONSTRAINT workspace_files_no_current_revision CHECK (current_version_id IS NULL),
      CONSTRAINT workspace_files_content_shape CHECK (
        (node_kind = 'directory'
          AND content IS NULL AND object_key IS NULL AND content_hash IS NULL AND size IS NULL
          AND mime IS NULL AND actor IS NULL AND integrity_status IS NULL
          AND content_ownership IS NULL)
        OR (node_kind = 'file'
          AND content_hash IS NOT NULL AND size IS NOT NULL AND mime IS NOT NULL
          AND integrity_status IS NOT NULL AND content_ownership IS NOT NULL
          AND (content IS NOT NULL) <> (object_key IS NOT NULL)
          AND size >= 0
          AND integrity_status IN ('declared','verified')
          AND content_ownership IN ('managed','borrowed')))
    )`,
    `ALTER TABLE ${files} ADD CONSTRAINT workspace_files_name_no_control_chars
       CHECK (basename !~ '[\\x01-\\x1F\\x7F]')`,
    `CREATE UNIQUE INDEX workspace_files_uniq_idx ON ${files}
       (workspace_id, parent_file_id, basename) NULLS NOT DISTINCT WHERE deleted_at IS NULL`,
    `CREATE INDEX workspace_files_children_idx ON ${files}
       (workspace_id, parent_file_id) WHERE deleted_at IS NULL`,
    `CREATE INDEX workspace_files_ws_idx ON ${files} (workspace_id) WHERE deleted_at IS NULL`,
  ];
}

async function provisionArm(url, admin, tmp, kind) {
  const suffix = randomBytes(5).toString("hex");
  const schema = `holtfs_e2e_${kind.replaceAll("-", "_")}_${suffix}`;
  const host = `host_e2e_${kind.replaceAll("-", "_")}_${suffix}`;
  let layout = MANAGED_LAYOUT;
  if (kind === "bound-full") {
    for (const statement of fullDdl(host)) {
      await admin.query(statement);
    }
    layout = FULL_LAYOUT(host);
  } else if (kind === "bound-current-only") {
    for (const statement of currentOnlyDdl(host)) {
      await admin.query(statement);
    }
    layout = CO_LAYOUT(host);
  }
  const config = path.join(tmp, `${kind}.yaml`);
  writeFileSync(
    config,
    `db:
  url: ${url}
  schema: ${schema}
  pool_size: 4
  layout:
${layout}
storage:
  backend:
    kind: memory
inline_threshold: 4096
`,
  );
  execFileSync(CLI, ["migrate", "up", "--config", config], { encoding: "utf8" });
  const pool = new pg.Pool({ connectionString: url, max: 6 });
  const storage = new MemoryStorage({ presign: true });
  const workspace = FIXTURE.workspace_id;
  const client = await HoltFsPgClient.open({
    executor: poolExecutor(pool),
    workspaceId: workspace,
    actor: FIXTURE.actor,
    schema,
    storage,
    inlineThreshold: 16,
    limits: { maxOutputBytes: 1024 * 1024 },
  });
  return { kind, schema, host, pool, storage, client, workspace };
}

async function paritySuite(arm) {
  const { client, storage } = arm;
  assert.equal(
    client.capabilities().revision_chain,
    arm.kind === "bound-current-only" ? "current_only" : "full",
  );

  await client.mkdir(FIXTURE.directory);
  const bytes = Buffer.from(FIXTURE.content_bytes);
  await client.write(FIXTURE.file, bytes, { mimeType: FIXTURE.mime_type });
  assert.deepEqual([...(await client.read(FIXTURE.file)).data], [...bytes]);
  const stat = await client.stat(FIXTURE.file);
  assert.equal(stat.size_bytes, bytes.length);
  assert.equal(stat.mime_type, FIXTURE.mime_type);

  await client.write(FIXTURE.empty_file, Buffer.alloc(0), {
    mimeType: FIXTURE.mime_type,
  });
  assert.equal((await client.read(FIXTURE.empty_file)).data.length, 0);

  for (const invalid of FIXTURE.invalid_paths) {
    await assert.rejects(
      client.write(invalid, Buffer.from("x")),
      (error) => error.code === FIXTURE.invalid_path_code,
      `invalid path ${JSON.stringify(invalid)}`,
    );
  }
  await assert.rejects(
    client.read(FIXTURE.missing_path),
    (error) => error.code === FIXTURE.not_found_code,
  );

  // Shell parity: the zero-FFI virtual Bash reads the same bytes.
  const shell = new HoltFsBash({ client, writeMode: "direct" });
  const shellResult = await shell.execute(FIXTURE.shell_source);
  assert.equal(shellResult.exitCode, 0, shellResult.stderr);
  assert.deepEqual([...shellResult.stdout], [...bytes]);

  // Adopt a borrowed object without copying bytes; reserved prefixes are refused.
  storage.seedBorrowed(
    FIXTURE.borrowed_key,
    Buffer.from(FIXTURE.borrowed_content_bytes),
  );
  const adopted = await client.adopt(FIXTURE.borrowed_path, FIXTURE.borrowed_key, {
    mode: "verify",
  });
  assert.equal(adopted.kind, "file");
  assert.equal((await client.stat(FIXTURE.borrowed_path)).content_ownership, "borrowed");
  assert.deepEqual(
    [...(await client.read(FIXTURE.borrowed_path)).data],
    [...FIXTURE.borrowed_content_bytes],
  );
  await assert.rejects(
    client.adopt(FIXTURE.reserved_adopt_path, FIXTURE.reserved_adopt_key, {
      mode: "declare",
      sha256: "0".repeat(64),
      sizeBytes: 1,
    }),
    (error) => error.code === FIXTURE.invalid_input_code,
  );

  // GC deletes only unreferenced managed objects; borrowed keys never enter the scan.
  const orphanKey = `content/${"a".repeat(63)}${randomBytes(1).toString("hex").slice(0, 1)}`;
  await storage.put({ kind: "managed", logicalKey: orphanKey }, Buffer.from("orphan"), "application/octet-stream");
  storage.setObjectAgeForTest(orphanKey, new Date(0));
  const report = await client.gcOrphans({ gracePeriodMs: 0, batchSize: 64 });
  assert.ok(report.deleted_keys.includes(orphanKey), "orphan managed object must be collected");
  await assert.rejects(
    storage.head({ kind: "managed", logicalKey: orphanKey }),
    (error) => error.code === "not_found",
  );
  assert.deepEqual(
    [...(await client.read(FIXTURE.borrowed_path)).data],
    [...FIXTURE.borrowed_content_bytes],
    "borrowed content must survive GC",
  );

  if (arm.kind === "bound-current-only") {
    await assert.rejects(
      client.write(FIXTURE.file, Buffer.from("pinned"), {
        baseRevisionId: randomUUID(),
      }),
      (error) => error.code === FIXTURE.unsupported_code,
    );
    await assert.rejects(
      client.savepoint(),
      (error) => error.code === FIXTURE.unsupported_code,
    );
    await assert.rejects(
      client.undo(FIXTURE.file, randomUUID()),
      (error) => error.code === FIXTURE.unsupported_code,
    );
    await assert.rejects(
      client.readRevision(randomUUID()),
      (error) => error.code === FIXTURE.unsupported_code,
    );

    // current_only keyed replay is path-independent: the first receipt survives
    // a move and a soft delete; a different payload conflicts.
    const suffix = randomBytes(4).toString("hex");
    const receiptPath = `/notes/receipt-${suffix}.txt`;
    const receiptKey = `co-receipt-${suffix}`;
    const payload = Buffer.from("first receipt");
    const first = await client.write(receiptPath, payload, {
      mimeType: "text/plain",
      idempotencyKey: receiptKey,
    });
    assert.equal(first.current_revision_id, null);
    const movedPath = `/notes/receipt-moved-${suffix}.txt`;
    await client.move(receiptPath, movedPath);
    await client.remove(movedPath);
    const replay = await client.write(receiptPath, payload, {
      mimeType: "text/plain",
      idempotencyKey: receiptKey,
    });
    assert.equal(replay.id, first.id);
    await assert.rejects(
      client.write(receiptPath, Buffer.from("different payload"), {
        mimeType: "text/plain",
        idempotencyKey: receiptKey,
      }),
      (error) => error.code === "idempotency_conflict",
    );
    return;
  }

  // Keyed inline edit replay: a retry returns the committed node instead of
  // failing on the now-missing original fragment; a different payload conflicts.
  const editSuffix = randomBytes(4).toString("hex");
  const editPath = `/notes/edit-${editSuffix}.txt`;
  const editKey = `edit-${editSuffix}`;
  await client.write(editPath, Buffer.from("alpha\nbeta\n"), {
    mimeType: "text/markdown",
  });
  const firstEdit = await client.edit(editPath, "alpha", "omega", {
    idempotencyKey: editKey,
  });
  const replayEdit = await client.edit(editPath, "alpha", "omega", {
    idempotencyKey: editKey,
  });
  assert.equal(replayEdit.id, firstEdit.id);
  assert.equal((await client.read(editPath)).data.toString(), "omega\nbeta\n");
  await assert.rejects(
    client.edit(editPath, "omega", "other", { idempotencyKey: editKey }),
    (error) => error.code === "idempotency_conflict",
  );

  // Savepoint + session undo on the full revision chain.
  await client.write(FIXTURE.undo_path, Buffer.from(FIXTURE.undo_content_bytes));
  const savepoint = await client.savepoint();
  await client.write(FIXTURE.undo_path, Buffer.from(FIXTURE.undo_replacement_bytes));
  await client.mkdir("/undo-extra");
  const undo = await client.undoTo(savepoint, {
    onConflict: "skip",
    idempotencyKey: `parity-undo-${randomUUID()}`,
  });
  assert.equal(undo.completed, true);
  assert.equal(undo.reverted.length, FIXTURE.undo_reverted_count);
  assert.deepEqual(
    [...(await client.read(FIXTURE.undo_path)).data],
    [...FIXTURE.undo_content_bytes],
    "undoTo must compensate the batch",
  );
}

async function transactionSuite(arm) {
  const { client, pool } = arm;
  const workspace = randomUUID();
  const txClient = await HoltFsPgClient.open({
    executor: poolExecutor(pool),
    workspaceId: workspace,
    actor: `${FIXTURE.actor}/tx`,
    schema: arm.schema,
    storage: arm.storage,
    inlineThreshold: 16,
  });
  await txClient.mkdir("/tx");

  const connection = await pool.connect();
  try {
    // 1) ROLLBACK removes both the business row and the file write.
    await connection.query("BEGIN");
    await connection.query(
      "INSERT INTO public.host_orders (status, priority, note) VALUES ('rollback', 'low', $1)",
      [`${arm.kind}-rollback`],
    );
    const scoped = txClient.withTx(connection);
    await scoped.write("/tx/rollback.txt", Buffer.from("rollback"));
    await connection.query("ROLLBACK");
    const rolled = await pool.query(
      "SELECT count(*)::int AS n FROM public.host_orders WHERE note = $1",
      [`${arm.kind}-rollback`],
    );
    assert.equal(rolled.rows[0].n, 0);
    await assert.rejects(
      txClient.read("/tx/rollback.txt"),
      (error) => error.code === "not_found",
    );

    // 2) COMMIT makes both visible together.
    await connection.query("BEGIN");
    await connection.query(
      "INSERT INTO public.host_orders (status, priority, note) VALUES ('commit', 'high', $1)",
      [`${arm.kind}-commit`],
    );
    const committedScope = txClient.withTx(connection);
    await committedScope.write("/tx/commit.txt", Buffer.from("commit"));
    await connection.query("COMMIT");
    const committed = await pool.query(
      "SELECT count(*)::int AS n FROM public.host_orders WHERE note = $1",
      [`${arm.kind}-commit`],
    );
    assert.equal(committed.rows[0].n, 1);
    assert.equal((await txClient.read("/tx/commit.txt")).data.toString(), "commit");

    // 3) Kernel errors roll back to the automatic SAVEPOINT; the host
    //    transaction keeps working and commits business + filesystem state.
    await connection.query("BEGIN");
    const recovering = txClient.withTx(connection);
    const directory = await recovering.mkdir("/sp");
    assert.equal(directory.kind, "directory");
    await recovering.write("/sp/a.txt", Buffer.from("a"));
    await recovering.write("/sp/b.txt", Buffer.from("b"));
    await assert.rejects(
      recovering.move("/sp/a.txt", "/sp/b.txt"),
      (error) => error.code === "already_exists",
    );
    await assert.rejects(
      recovering.read("/sp/missing.txt"),
      (error) => error.code === "not_found",
    );
    await recovering.write("/sp/ok.txt", Buffer.from("after-errors"));
    await connection.query(
      "INSERT INTO public.host_orders (status, priority, note) VALUES ('recovered', 'high', $1)",
      [`${arm.kind}-recovered`],
    );
    await connection.query("COMMIT");
    assert.equal((await txClient.read("/sp/ok.txt")).data.toString(), "after-errors");
    const recovered = await pool.query(
      "SELECT count(*)::int AS n FROM public.host_orders WHERE note = $1",
      [`${arm.kind}-recovered`],
    );
    assert.equal(recovered.rows[0].n, 1);
  } finally {
    try {
      await connection.query("ROLLBACK");
    } catch {
      // best effort: never return a connection with an open transaction
    }
    connection.release();
  }
}

async function agentChainSuite(arm) {
  const { client, pool } = arm;
  const workspace = randomUUID();
  const agent = await HoltFsPgClient.open({
    executor: poolExecutor(pool),
    workspaceId: workspace,
    actor: "agent:sdk-pg/agent-chain",
    schema: arm.schema,
    storage: arm.storage,
    inlineThreshold: 16,
  });
  const status = `agent-open-${randomBytes(4).toString("hex")}`;
  await pool.query(
    `INSERT INTO public.host_orders (status, priority, note) VALUES
       ($1, 'priority=high', 'first'), ($1, 'priority=low', 'second'), ('closed', 'priority=high', 'third')`,
    [status],
  );

  const bash = new HoltFsBash({ client: agent, writeMode: "staging" });
  bash.registerCommand("orders", {
    description: "list host orders by status (business table in the same PostgreSQL database)",
    execute: async ({ args }) => {
      let wanted = "open";
      for (let index = 0; index < args.length; index += 1) {
        if (args[index] === "--status") {
          wanted = args[index + 1] ?? wanted;
          index += 1;
        }
      }
      const result = await pool.query(
        "SELECT id, status, priority, note FROM public.host_orders WHERE status = $1 ORDER BY id",
        [wanted],
      );
      return `${result.rows
        .map((row) => `${row.id}\t${row.status}\t${row.priority}\t${row.note}`)
        .join("\n")}\n`;
    },
  });
  const tool = createHoltfsBashTool(bash, { maxOutputChars: 4000 });
  assert.match(tool.description, /orders: list host orders/);
  assert.match(tool.description, /Write mode: staging/);

  let result = await tool.execute({ command: `orders --status ${status} | grep priority` });
  assert.equal(result.exitCode, 0, result.stderr);
  assert.match(result.stdout, /priority=high/);
  assert.match(result.stdout, /priority=low/);
  assert.ok(!result.stdout.includes("third"));

  result = await tool.execute({ command: "mkdir -p -- /reports" });
  assert.equal(result.exitCode, 0, result.stderr);
  result = await tool.execute({ command: "echo '# Daily report' > /reports/daily.md" });
  assert.equal(result.exitCode, 0, result.stderr);
  result = await tool.execute({
    command: "edit -- /reports/daily.md '# Daily report' '# Daily report v2'",
  });
  assert.equal(result.exitCode, 0, result.stderr);
  result = await tool.execute({ command: "diff -- /reports/daily.md" });
  assert.match(result.stdout, /\+# Daily report v2/);

  await assert.rejects(
    agent.read("/reports/daily.md"),
    (error) => error.code === "not_found",
    "staged writes stay invisible to external readers",
  );
  await bash.commitStaging();
  assert.equal(
    (await agent.read("/reports/daily.md")).data.toString(),
    "# Daily report v2\n",
  );

  const direct = new HoltFsBash({ client: agent, writeMode: "direct" });
  result = await direct.execute("savepoint");
  const savepoint = JSON.parse(result.stdout.toString());
  result = await direct.execute("echo oops > /reports/mistake.md");
  assert.equal(result.exitCode, 0, result.stderr);
  assert.equal((await agent.read("/reports/mistake.md")).data.toString(), "oops\n");
  result = await direct.execute(`undo --to '${JSON.stringify(savepoint)}'`);
  assert.equal(result.exitCode, 0, result.stderr);
  await assert.rejects(
    agent.read("/reports/mistake.md"),
    (error) => error.code === "not_found",
    "undo --to compensates the mistaken create",
  );
}

test("PostgreSQL 17 three-arm parity, host transactions and Agent Bash", { timeout: 900_000 }, async (t) => {
  let stack;
  try {
    stack = await startStack(t);
  } catch (error) {
    t.skip(`PostgreSQL unavailable: ${error.message}`);
    return;
  }
  if (stack === null) {
    t.skip("docker is not available and HOLTFS_TEST_PG_URL is unset");
    return;
  }
  ensureCli();
  const tmp = mkdtempSync(path.join(tmpdir(), "holtfs-sdk-pg-"));
  const admin = new pg.Client({ connectionString: stack.url });
  await admin.connect();
  const arms = [];
  // One cleanup hook, in dependency order: pools → admin → container. This
  // prevents the driver from emitting "connection terminated unexpectedly"
  // after the container disappears.
  t.after(async () => {
    for (const arm of arms) {
      await arm.pool.end().catch(() => undefined);
    }
    await admin.end().catch(() => undefined);
    rmSync(tmp, { recursive: true, force: true });
    if (stack.container !== null) {
      try {
        docker(["rm", "-f", stack.container]);
      } catch {
        // best effort
      }
    }
  });
  await admin.query(`CREATE TABLE IF NOT EXISTS public.host_orders (
    id BIGSERIAL PRIMARY KEY,
    status TEXT NOT NULL,
    priority TEXT NOT NULL,
    note TEXT
  )`);
  await admin.query("TRUNCATE public.host_orders");

  for (const kind of ["managed", "bound-full", "bound-current-only"]) {
    arms.push(await provisionArm(stack.url, admin, tmp, kind));
  }

  for (const arm of arms) {
    await t.test(`parity fixture (${arm.kind})`, async () => {
      await paritySuite(arm);
    });
  }
  for (const arm of arms) {
    await t.test(`host transaction + savepoint recovery (${arm.kind})`, async () => {
      await transactionSuite(arm);
    });
  }
  const managed = arms.find((arm) => arm.kind === "managed");
  assert.ok(managed !== undefined);
  await t.test("workspace ownership gates revisions and staging sessions", async () => {
    const other = await HoltFsPgClient.open({
      executor: poolExecutor(managed.pool),
      workspaceId: randomUUID(),
      actor: "agent:sdk-pg/other-workspace",
      schema: managed.schema,
      storage: managed.storage,
      inlineThreshold: 16,
    });
    const session = await managed.client.stage();
    await managed.client.stagingMkdir(session.id, "/owned", true);
    await assert.rejects(
      other.stagingInfo(session.id),
      (error) => error.code === "not_found",
    );
    await assert.rejects(
      other.stagingCommit(session.id),
      (error) => error.code === "not_found",
    );
    await assert.rejects(
      other.stagingAbort(session.id),
      (error) => error.code === "not_found",
    );
    await session.abort();

    const node = await managed.client.write(
      `/notes/owner-${randomBytes(4).toString("hex")}.txt`,
      Buffer.from("owned"),
    );
    assert.ok(node.current_revision_id !== null);
    await assert.rejects(
      other.readRevision(node.current_revision_id),
      (error) => error.code === "not_found",
    );
  });
  await t.test("end-to-end Agent Bash task chain (managed)", async () => {
    await agentChainSuite(managed);
  });
});
