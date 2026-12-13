#!/usr/bin/env node
/**
 * Stdio JSON-RPC smoke test for `holtfs mcp`.
 *
 * Spawns the real CLI as `holtfs mcp --workspace <fresh-uuid> --database-url
 * <holtfs_runtime-dsn> --write-mode staging` and asserts the protocol surface:
 * initialize, the exact six tools, a staged write, staging info, the commit
 * approval gate, and abort. No MCP SDK dependency; plain child_process +
 * readline, newline-delimited JSON-RPC 2.0.
 */

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { randomUUID } from "node:crypto";
import readline from "node:readline";

import { CLI_BIN, HOLTFS_DSN } from "./config.mjs";

const STEP_COUNT = 6;
const TOOL_NAMES = [
  "holtfs_bash",
  "holtfs_diff",
  "holtfs_edit",
  "holtfs_savepoint",
  "holtfs_staging",
  "holtfs_undo_to",
];

let completed = 0;

function step(name) {
  completed += 1;
  console.log(`PASS ${completed}/${STEP_COUNT} ${name}`);
}

/** Minimal newline-delimited JSON-RPC 2.0 client over a child process. */
class JsonRpcClient {
  #child;
  #nextId = 1;
  #pending = new Map();
  #lines;

  constructor(child) {
    this.#child = child;
    this.#lines = readline.createInterface({ input: child.stdout });
    this.#lines.on("line", (line) => {
      let message;
      try {
        message = JSON.parse(line);
      } catch {
        return; // stdout diagnostics are ignored; only protocol frames matter
      }
      const pending = message.id === undefined ? undefined : this.#pending.get(message.id);
      if (pending === undefined) return;
      this.#pending.delete(message.id);
      clearTimeout(pending.timer);
      if (message.error !== undefined) {
        pending.reject(
          new Error(`JSON-RPC error ${message.error.code}: ${message.error.message}`),
        );
      } else {
        pending.resolve(message.result);
      }
    });
  }

  request(method, params) {
    const id = this.#nextId;
    this.#nextId += 1;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.#pending.delete(id);
        reject(new Error(`timed out waiting for ${method}`));
      }, 15_000);
      this.#pending.set(id, { resolve, reject, timer });
      this.#send({ jsonrpc: "2.0", id, method, ...(params === undefined ? {} : { params }) });
    });
  }

  notify(method, params) {
    this.#send({ jsonrpc: "2.0", method, ...(params === undefined ? {} : { params }) });
  }

  async close() {
    this.#lines.close();
    this.#child.stdin.end();
    const exited = once(this.#child, "exit");
    const killed = new Promise((resolve) => {
      setTimeout(() => {
        this.#child.kill("SIGKILL");
        resolve();
      }, 5_000).unref();
    });
    await Promise.race([exited, killed]);
  }

  #send(message) {
    this.#child.stdin.write(`${JSON.stringify(message)}\n`);
  }
}

async function callTool(rpc, name, args) {
  const result = await rpc.request("tools/call", { name, arguments: args });
  assert.ok(Array.isArray(result.content) && result.content.length === 1);
  const text = result.content[0].text;
  assert.equal(typeof text, "string");
  return { isError: result.isError === true, payload: JSON.parse(text) };
}

const workspace = randomUUID();
const child = spawn(
  CLI_BIN,
  [
    "mcp",
    "--workspace",
    workspace,
    "--database-url",
    HOLTFS_DSN,
    "--write-mode",
    "staging",
  ],
  { stdio: ["pipe", "pipe", "pipe"] },
);

let stderr = "";
child.stderr.on("data", (chunk) => {
  stderr += chunk.toString();
});
child.on("error", (error) => {
  console.error(`failed to spawn ${CLI_BIN}: ${error.message}`);
});

const rpc = new JsonRpcClient(child);

try {
  const initialized = await rpc.request("initialize", {
    protocolVersion: "2025-11-25",
    capabilities: {},
    clientInfo: { name: "holtfs-example-mcp-smoke", version: "0.0.0" },
  });
  assert.equal(initialized.protocolVersion, "2025-11-25");
  assert.equal(initialized.serverInfo.name, "holtfs");
  assert.ok(initialized.capabilities.tools !== undefined);
  rpc.notify("notifications/initialized", {});
  step("initialize");

  const listed = await rpc.request("tools/list", {});
  const names = listed.tools.map((tool) => tool.name).sort();
  assert.deepEqual(names, TOOL_NAMES);
  step("tools/list exposes exactly the six restricted tools");

  const written = await callTool(rpc, "holtfs_bash", {
    command: "echo '# mcp smoke' > /smoke.md",
  });
  assert.equal(written.isError, false);
  assert.equal(written.payload.write_mode, "staging");
  assert.equal(written.payload.exit_code, 0);
  step("holtfs_bash stages a write");

  const info = await callTool(rpc, "holtfs_staging", { action: "info" });
  assert.equal(info.isError, false);
  assert.equal(info.payload.active, true);
  assert.equal(info.payload.status, "open");
  assert.equal(typeof info.payload.session_id, "string");
  step("holtfs_staging info reports the open session");

  const commit = await callTool(rpc, "holtfs_staging", { action: "commit" });
  assert.equal(commit.isError, true);
  assert.equal(commit.payload.code, "unsupported");
  assert.equal(commit.payload.constraint, "staging_commit_requires_host_approval");
  step("holtfs_staging commit is refused without host approval");

  const abort = await callTool(rpc, "holtfs_staging", { action: "abort" });
  assert.equal(abort.isError, false);
  assert.equal(abort.payload.aborted, true);
  step("holtfs_staging abort succeeds");

  await rpc.close();
  assert.equal(child.exitCode, 0, `holtfs mcp exited ${child.exitCode}: ${stderr}`);
  console.log(`\nPASS ${completed}/${STEP_COUNT}`);
  console.log("holtfs mcp stdio smoke: OK");
} catch (error) {
  child.kill("SIGKILL");
  console.error(`FAIL ${completed + 1}/${STEP_COUNT}`);
  console.error(error instanceof Error ? (error.stack ?? error.message) : String(error));
  if (stderr.trim() !== "") console.error(`holtfs mcp stderr:\n${stderr.trim()}`);
  process.exitCode = 1;
}
