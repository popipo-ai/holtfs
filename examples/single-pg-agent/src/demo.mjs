#!/usr/bin/env node
/**
 * Deterministic end-to-end demo for the single-PG reference example.
 *
 * One PostgreSQL database holds `app.orders` (host business) and the `holtfs`
 * schema (filesystem kernel). Two pools / two roles:
 *
 *   app_runtime    business writes, and (through role inheritance) the same
 *                  connection can also execute HoltFS kernel calls in its
 *                  transaction -> atomic order row + receipt file
 *   holtfs_runtime agent-facing role: kernel calls only, zero app.* access
 *
 * Every step asserts; the process exits non-zero on the first failure and
 * prints a final `PASS n/n` summary.
 */

import assert from "node:assert/strict";

import pg from "pg";

import {
  HoltFsBash,
  HoltFsError,
  HoltFsPgClient,
  MemoryStorage,
  createHoltfsBashTool,
  invalidInput,
  poolExecutor,
} from "@holtfs/pg";

import { APP_DSN, HOLTFS_DSN, WORKSPACE_ID } from "./config.mjs";

const TOTAL_STEPS = 9;
let completed = 0;

/** Run one asserted step; a thrown assertion aborts the demo with a `FAIL` line. */
async function step(name, body) {
  try {
    await body();
  } catch (error) {
    console.error(`FAIL ${completed + 1}/${TOTAL_STEPS}: ${name}`);
    console.error(error instanceof Error ? (error.stack ?? error.message) : String(error));
    throw error;
  }
  completed += 1;
  console.log(`PASS ${completed}/${TOTAL_STEPS} ${name}`);
}

/** Predicate for `assert.rejects`: a structured `not_found`. */
function isNotFound(error) {
  assert.ok(error instanceof HoltFsError, `expected HoltFsError, got ${String(error)}`);
  assert.equal(error.code, "not_found");
  return true;
}

/** Create a directory tree, tolerating an existing directory (kernel `already_exists`). */
async function ensureDir(client, path) {
  try {
    await client.mkdir(path, true);
  } catch (error) {
    if (!(error instanceof HoltFsError) || error.code !== "already_exists") throw error;
  }
}

/** Read a small `--flag value` pair from a custom command's argv. */
function flagValue(args, name) {
  const index = args.indexOf(name);
  return index === -1 ? null : (args[index + 1] ?? null);
}

async function openClient(executor, actor) {
  return HoltFsPgClient.open({
    executor,
    workspaceId: WORKSPACE_ID,
    actor,
    storage: new MemoryStorage(),
    inlineThreshold: 65536,
  });
}

const appPool = new pg.Pool({ connectionString: APP_DSN, max: 4 });
const holtfsPool = new pg.Pool({ connectionString: HOLTFS_DSN, max: 4 });

let fs;
try {
  fs = await openClient(poolExecutor(holtfsPool), "example:demo");

  // Keep reruns against the same database deterministic: remove only this
  // example's own paths. Setup, not a counted step.
  for (const [path, recursive] of [
    ["/receipts", true],
    ["/reports", true],
    ["/undo", true],
    ["/smoke.md", false],
  ]) {
    try {
      await fs.remove(path, recursive);
    } catch (error) {
      if (!(error instanceof HoltFsError) || error.code !== "not_found") throw error;
    }
  }

  await step("handshake: managed layout, full revision chain", async () => {
    const capabilities = fs.capabilities();
    assert.equal(capabilities.layout_mode, "managed");
    assert.equal(capabilities.revision_chain, "full");
    assert.equal(capabilities.kernel_contract_version, 1);
  });

  await step("same transaction: order row + receipt file COMMIT together", async () => {
    const tx = await appPool.connect();
    let orderId;
    let receipt;
    try {
      await tx.query("BEGIN");
      const inserted = await tx.query(
        "INSERT INTO app.orders (status, priority, amount_cents) VALUES ('open', 'high', 4200) RETURNING id::text AS id",
      );
      orderId = inserted.rows[0].id;
      receipt = `# Receipt ${orderId}\n\namount_cents=4200\n`;
      const scoped = fs.withTx(tx);
      await ensureDir(scoped, "/receipts");
      await scoped.write(`/receipts/${orderId}.md`, Buffer.from(receipt, "utf8"), {
        mimeType: "text/markdown",
      });
      await tx.query("COMMIT");
    } catch (error) {
      await tx.query("ROLLBACK").catch(() => undefined);
      throw error;
    } finally {
      tx.release();
    }

    const row = await appPool.query("SELECT id::text AS id FROM app.orders WHERE id = $1", [
      orderId,
    ]);
    assert.equal(row.rowCount, 1);
    assert.equal((await fs.read(`/receipts/${orderId}.md`)).data.toString(), receipt);
  });

  await step("same transaction: ROLLBACK removes both the order row and the file", async () => {
    const tx = await appPool.connect();
    let orderId;
    try {
      await tx.query("BEGIN");
      const inserted = await tx.query(
        "INSERT INTO app.orders (status, priority, amount_cents) VALUES ('open', 'normal', 999) RETURNING id::text AS id",
      );
      orderId = inserted.rows[0].id;
      const scoped = fs.withTx(tx);
      await ensureDir(scoped, "/receipts");
      await scoped.write(`/receipts/${orderId}.md`, Buffer.from("# rolled back\n"), {
        mimeType: "text/markdown",
      });
      await tx.query("ROLLBACK");
    } finally {
      tx.release();
    }

    const row = await appPool.query("SELECT id::text AS id FROM app.orders WHERE id = $1", [
      orderId,
    ]);
    assert.equal(row.rowCount, 0);
    await assert.rejects(fs.read(`/receipts/${orderId}.md`), isNotFound);
  });

  await step("savepoint recovery: kernel not_found does not poison the host transaction", async () => {
    const tx = await appPool.connect();
    let orderId;
    let receipt;
    try {
      await tx.query("BEGIN");
      const scoped = fs.withTx(tx);

      let refused;
      try {
        await scoped.read("/receipts/does-not-exist.md");
      } catch (error) {
        refused = error;
      }
      assert.ok(refused instanceof HoltFsError, "missing read must fail with HoltFsError");
      assert.equal(refused.code, "not_found");

      // If the kernel error had aborted the outer transaction (SQLSTATE 25P02),
      // this INSERT would fail. It must succeed.
      const inserted = await tx.query(
        "INSERT INTO app.orders (status, priority, amount_cents) VALUES ('open', 'low', 1500) RETURNING id::text AS id",
      );
      orderId = inserted.rows[0].id;
      receipt = `# Recovered ${orderId}\n`;
      await ensureDir(scoped, "/receipts");
      await scoped.write(`/receipts/${orderId}.md`, Buffer.from(receipt, "utf8"), {
        mimeType: "text/markdown",
      });
      await tx.query("COMMIT");
    } catch (error) {
      await tx.query("ROLLBACK").catch(() => undefined);
      throw error;
    } finally {
      tx.release();
    }

    const row = await appPool.query("SELECT id::text AS id FROM app.orders WHERE id = $1", [
      orderId,
    ]);
    assert.equal(row.rowCount, 1);
    assert.equal((await fs.read(`/receipts/${orderId}.md`)).data.toString(), receipt);
  });

  await step("virtual bash: host business command piped through grep", async () => {
    const openOrders = await appPool.query(
      "SELECT id::text AS id FROM app.orders WHERE status = 'open' ORDER BY id",
    );
    const closedIds = new Set(
      (
        await appPool.query("SELECT id::text AS id FROM app.orders WHERE status = 'closed'")
      ).rows.map((row) => row.id),
    );

    const bash = new HoltFsBash({ client: fs, writeMode: "staging" });
    bash.registerCommand("orders", {
      description: "list business orders from the host application pool",
      async execute(context) {
        const status = flagValue(context.args, "--status") ?? "open";
        if (status !== "open" && status !== "closed") {
          throw invalidInput("orders --status must be `open` or `closed`", "orders_status");
        }
        // The host business query uses the host pool, never the HoltFS role.
        const result = await appPool.query(
          "SELECT id::text AS id, priority, amount_cents FROM app.orders WHERE status = $1 ORDER BY priority, id",
          [status],
        );
        return {
          stdout: result.rows
            .map((row) => `${row.id} priority=${row.priority} amount_cents=${row.amount_cents}\n`)
            .join(""),
        };
      },
    });

    const result = await bash.execute("orders --status open | grep priority");
    assert.equal(result.exitCode, 0, result.stderr);
    const lines = result.stdout.toString().trimEnd().split("\n").filter(Boolean);
    assert.equal(lines.length, openOrders.rows.length);
    for (const line of lines) {
      assert.match(line, /priority=(low|normal|high|urgent)/);
    }
    const text = result.stdout.toString();
    for (const id of closedIds) {
      assert.ok(!text.includes(id), `closed order ${id} leaked into the open-order output`);
    }
  });

  await step("staging approval: invisible to an outside reader until commit", async () => {
    const outsidePool = new pg.Pool({ connectionString: HOLTFS_DSN, max: 1 });
    const outside = await openClient(poolExecutor(outsidePool), "example:outside");
    try {
      const staged = new HoltFsBash({ client: fs, writeMode: "staging" });
      const tool = createHoltfsBashTool(staged);
      for (const command of [
        "mkdir -p -- /reports",
        "echo '# Daily' > /reports/daily.md",
        "edit -- /reports/daily.md '# Daily' '# Daily v2'",
        "diff -- /reports/daily.md",
      ]) {
        const outcome = await tool.execute({ command });
        assert.equal(outcome.exitCode, 0, `${command}: ${outcome.stderr}`);
        if (command.startsWith("diff")) {
          assert.match(outcome.stdout, /\+# Daily v2/);
        }
      }

      await assert.rejects(outside.read("/reports/daily.md"), isNotFound);
      const info = await staged.stagingInfo();
      assert.equal(info.status, "open");

      await staged.commitStaging();
      const committed = await outside.read("/reports/daily.md");
      assert.equal(committed.data.toString(), "# Daily v2\n");
    } finally {
      await outsidePool.end();
    }
  });

  await step("direct mode: savepoint + undo --to removes the file", async () => {
    const direct = new HoltFsBash({ client: fs, writeMode: "direct" });
    const savepoint = await direct.execute("savepoint");
    assert.equal(savepoint.exitCode, 0, savepoint.stderr);
    const token = savepoint.stdout.toString().trim();
    assert.ok(token.startsWith("{"), "savepoint must print a JSON token");

    const mkdir = await direct.execute("mkdir -p -- /undo");
    assert.equal(mkdir.exitCode, 0, mkdir.stderr);
    const write = await direct.execute("echo '# undo me' > /undo/temp.md");
    assert.equal(write.exitCode, 0, write.stderr);
    assert.equal((await fs.read("/undo/temp.md")).data.toString(), "# undo me\n");

    const undone = await direct.execute(`undo --to '${token}'`);
    assert.equal(undone.exitCode, 0, undone.stderr);
    await assert.rejects(fs.read("/undo/temp.md"), isNotFound);
  });

  await step("capability sandbox: command substitution is refused, nothing executes", async () => {
    const sandbox = new HoltFsBash({ client: fs, writeMode: "readonly" });
    const refusal = await sandbox.execute("echo $(whoami)");
    assert.equal(refusal.exitCode, 1);
    assert.equal(refusal.stdout.length, 0);
    const error = JSON.parse(refusal.stderr.trim());
    assert.equal(error.code, "unsupported_syntax");
    assert.ok(typeof error.hint === "string" && error.hint.length > 0);
  });

  await step("least privilege: holtfs_runtime cannot read app.orders; errors are redacted", async () => {
    const direct = new pg.Client({ connectionString: HOLTFS_DSN });
    await direct.connect();
    try {
      await assert.rejects(direct.query("SELECT * FROM app.orders"), (error) => {
        assert.equal(error.code, "42501", "expected PostgreSQL permission denied");
        return true;
      });
    } finally {
      await direct.end();
    }

    let kernelError;
    try {
      await fs.read("/definitely/missing.md");
    } catch (error) {
      kernelError = error;
    }
    assert.ok(kernelError instanceof HoltFsError);
    assert.equal(kernelError.code, "not_found");
    const fields = kernelError.toJSON();
    assert.deepEqual(Object.keys(fields).sort(), [
      "code",
      "constraint",
      "hint",
      "message",
      "path",
      "retryable",
    ]);
    const json = JSON.stringify(fields);
    for (const forbidden of ["CONTEXT", "app.orders", "holtfs.nodes", "postgres://", HOLTFS_DSN]) {
      assert.ok(!json.includes(forbidden), `agent-facing error leaked ${forbidden}`);
    }
  });

  console.log(`\nPASS ${completed}/${TOTAL_STEPS}`);
  console.log("single-PG agent example: OK");
} catch {
  process.exitCode = 1;
} finally {
  await Promise.allSettled([appPool.end(), holtfsPool.end()]);
}
