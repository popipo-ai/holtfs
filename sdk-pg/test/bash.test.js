import assert from "node:assert/strict";
import { test } from "node:test";

import {
  HoltFsBash,
  HoltFsError,
  createHoltfsBashTool,
} from "../dist/index.js";

class FakeClient {
  constructor() {
    this.files = new Map([
      ["/notes/a.txt", Buffer.from("alpha\nbeta\n")],
      ["/notes/b.txt", Buffer.from("alpha\ngamma\n")],
    ]);
    this.calls = [];
    this.undoToCalls = [];
    this.staged = [];
    this.capabilitiesValue = {
      revision_chain: "full",
      presign: { get: true, put: true },
      kernel_version: "test",
      kernel_contract_version: 1,
      layout_mode: "managed",
      layout_contract_version: 1,
      layout_fingerprint: "f".repeat(64),
      schema_version: 4,
    };
  }

  capabilities() {
    return this.capabilitiesValue;
  }

  #node(path, data) {
    return {
      id: `id-${path}`,
      workspace_id: "ws",
      parent_id: null,
      name: path.split("/").at(-1),
      kind: "file",
      current_revision_id: `rev-${path}`,
      deleted_at: null,
      created_at: "2026-01-01T00:00:00Z",
      modified_at: "2026-01-01T00:00:00Z",
    };
  }

  async read(path) {
    const data = this.files.get(path);
    if (data === undefined) throw notFound(path);
    return { data: Buffer.from(data), mimeType: "text/plain", inline: true };
  }

  async write(path, data) {
    this.calls.push(["write", path]);
    this.files.set(path, Buffer.from(data));
    return this.#node(path, data);
  }

  async edit(path, oldText, newText) {
    this.calls.push(["edit", path]);
    const current = await this.read(path);
    const text = current.data.toString("utf8");
    if (!text.includes(oldText)) throw notFound(path);
    const updated = text.replace(oldText, newText);
    this.files.set(path, Buffer.from(updated));
    return this.#node(path, updated);
  }

  async stat(path) {
    await this.read(path);
    const data = this.files.get(path);
    return {
      node: this.#node(path, data),
      path,
      size_bytes: data.byteLength,
      mime_type: "text/plain",
      current_revision_id: `rev-${path}`,
      integrity_status: "verified",
      content_ownership: "managed",
    };
  }

  async list(path) {
    const prefix = path === "/" ? "/" : `${path}/`;
    return [...this.files.keys()]
      .filter((key) => key.startsWith(prefix) && !key.slice(prefix.length).includes("/"))
      .map((key) => ({ node: this.#node(key), path: key }));
  }

  async find(under, glob) {
    const prefix = under === "/" ? "/" : `${under}/`;
    return [...this.files.keys()]
      .filter((key) => key.startsWith(prefix))
      .filter((key) => {
        const name = key.split("/").at(-1) ?? "";
        const pattern = glob === "*" ? /^.*$/ : new RegExp(`^${glob.replaceAll(".", "\\.").replaceAll("*", ".*")}$`);
        return pattern.test(name);
      })
      .map((key) => ({ node: this.#node(key), path: key }));
  }

  async grep(pattern, under) {
    const hits = [];
    for (const [path, data] of this.files) {
      const prefix = under === "/" ? "/" : `${under}/`;
      if (!path.startsWith(prefix)) continue;
      data
        .toString("utf8")
        .split("\n")
        .forEach((line, index) => {
          if (line.includes(pattern)) {
            hits.push({ node: this.#node(path), path, line_number: index + 1, line });
          }
        });
    }
    return hits;
  }

  async mkdir(path) {
    this.calls.push(["mkdir", path]);
    return { ...this.#node(path), kind: "directory" };
  }

  async move(source, destination) {
    this.calls.push(["move", source, destination]);
    const data = this.files.get(source);
    if (data === undefined) throw notFound(source);
    this.files.delete(source);
    this.files.set(destination, data);
    return this.#node(destination, data);
  }

  async remove(path) {
    this.calls.push(["remove", path]);
    this.files.delete(path);
    return 1;
  }

  async restore(path) {
    this.calls.push(["restore", path]);
  }

  async log() {
    return [];
  }

  async savepoint() {
    return {
      workspace: "ws",
      watermark: "00000000-0000-0000-0000-000000000001",
      created_at: "2026-01-01T00:00:00Z",
    };
  }

  async undo(path, revision) {
    this.calls.push(["undo", path, revision]);
    return { id: revision };
  }

  async undoTo(savepoint, options) {
    this.undoToCalls.push({ savepoint, options });
    return { reverted: [], conflicts: [], completed: true };
  }

  async readRevisionContent(revision) {
    if (revision === "rev-old") return Buffer.from("alpha\ndelta\n");
    return Buffer.from("alpha\nbeta\n");
  }

  async stage() {
    return { id: "session-1" };
  }

  async stagingWrite(sessionId, path, data) {
    this.staged.push({ op: "write", sessionId, path, data: Buffer.from(data) });
    return { op_id: "op", session_id: sessionId, ordinal: 0 };
  }

  async stagingEdit(sessionId, path, oldText, newText) {
    const current = this.files.get(path);
    if (current === undefined) throw notFound(path);
    this.staged.push({ op: "edit", sessionId, path, oldText, newText });
    return { op_id: "op", session_id: sessionId, ordinal: 0 };
  }

  async stagingMkdir(sessionId, path, parents) {
    this.staged.push({ op: "mkdir", sessionId, path, parents });
    return { op_id: "op", session_id: sessionId, ordinal: 0 };
  }

  async stagingMove(sessionId, source, destination) {
    this.staged.push({ op: "move", sessionId, source, destination });
    return { op_id: "op", session_id: sessionId, ordinal: 0 };
  }

  async stagingRemove(sessionId, path, recursive) {
    this.staged.push({ op: "remove", sessionId, path, recursive });
    return { op_id: "op", session_id: sessionId, ordinal: 0 };
  }

  async stagingRestore(sessionId, path) {
    this.staged.push({ op: "restore", sessionId, path });
    return { op_id: "op", session_id: sessionId, ordinal: 0 };
  }

  async stagingInfo(sessionId) {
    return { id: sessionId, status: "open" };
  }

  async stagingCommit(sessionId) {
    this.staged.push({ op: "commit", sessionId });
    return { session_id: sessionId, operations: [], committed_at: "now" };
  }

  async stagingAbort(sessionId) {
    this.staged.push({ op: "abort", sessionId });
  }
}

function notFound(path) {
  return new HoltFsError({
    code: "not_found",
    message: `path not found: ${path}`,
    hint: "list the parent",
    path,
    constraint: null,
    retryable: false,
  });
}

function bash(client = new FakeClient(), mode = "direct") {
  return new HoltFsBash({ client, writeMode: mode });
}

test("rejected shell syntax returns structured unsupported_syntax", async () => {
  const shell = bash();
  const cases = [
    "echo $(whoami)",
    "echo `whoami`",
    "echo $HOME",
    "echo hi &",
    "cat < /notes/a.txt",
    "echo hi 2> /notes/a.txt",
    "if true; then echo hi; fi",
    "for x in a; do echo $x; done",
    "cat -- /notes/a.txt > /notes/b.txt",
    "echo hi >",
    "echo 'unterminated",
    "echo \"unterminated",
  ];
  for (const source of cases) {
    const result = await shell.execute(source);
    assert.equal(result.exitCode, 1, source);
    const error = JSON.parse(result.stderr.trim());
    assert.equal(error.code, "unsupported_syntax", source);
  }
});

test("readonly mode refuses every write before touching the client", async () => {
  const client = new FakeClient();
  const shell = bash(client, "readonly");
  const writes = [
    "echo hello > /notes/new.txt",
    "echo hello >> /notes/a.txt",
    "mkdir -- /notes/sub",
    "mv -- /notes/a.txt /notes/c.txt",
    "cp -- /notes/a.txt /notes/c.txt",
    "rm -- /notes/a.txt",
    "restore -- /notes/a.txt",
    "edit -- /notes/a.txt alpha omega",
    "undo --to '{\"workspace\":\"ws\",\"watermark\":\"00000000-0000-0000-0000-000000000001\",\"created_at\":\"now\"}'",
  ];
  for (const source of writes) {
    const result = await shell.execute(source);
    assert.equal(result.exitCode, 1, source);
    const error = JSON.parse(result.stderr.trim());
    assert.equal(error.code, "unsupported", source);
    assert.equal(error.constraint, "write_mode_readonly", source);
  }
  assert.deepEqual(client.calls, []);
});

test("basic reads, pipelines and append work", async () => {
  const client = new FakeClient();
  const shell = bash(client);
  let result = await shell.execute("ls /notes");
  assert.equal(result.stdout.toString(), "a.txt\nb.txt\n");

  result = await shell.execute("cat -- /notes/a.txt | grep beta");
  assert.equal(result.stdout.toString(), "beta\n");

  result = await shell.execute("cat -- /notes/a.txt | grep -n alpha");
  assert.equal(result.stdout.toString(), "1:alpha\n");

  result = await shell.execute("cat -- /notes/a.txt | wc -l");
  assert.equal(result.stdout.toString(), "2\n");

  result = await shell.execute("echo gamma >> /notes/a.txt");
  assert.equal(result.exitCode, 0, result.stderr);
  assert.equal(client.files.get("/notes/a.txt").toString(), "alpha\nbeta\ngamma\n");

  result = await shell.execute("echo one && echo two");
  assert.equal(result.stdout.toString(), "two\n");

  result = await shell.execute("false-command || echo recovered");
  assert.equal(result.stderr.trim().split("\n").length, 1);
  assert.equal(result.stdout.toString(), "recovered\n");
});

test("edit, diff, savepoint and undo --to are available", async () => {
  const client = new FakeClient();
  const shell = bash(client);

  let result = await shell.execute("edit -- /notes/a.txt alpha omega");
  assert.equal(result.exitCode, 0, result.stderr);
  assert.equal(client.files.get("/notes/a.txt").toString(), "omega\nbeta\n");

  result = await shell.execute("diff -- /notes/a.txt /notes/b.txt");
  const diff = result.stdout.toString();
  assert.match(diff, /^--- \/notes\/a\.txt/m);
  assert.match(diff, /^\+alpha$/m);
  assert.match(diff, /^\+gamma$/m);
  assert.match(diff, /^-omega$/m);
  assert.match(diff, /^-beta$/m);

  result = await shell.execute("diff --rev rev-old rev-new -- /notes/a.txt");
  assert.match(result.stdout.toString(), /^--- \/notes\/a\.txt@rev-old/m);
  assert.match(result.stdout.toString(), /^\+beta$/m);
  assert.match(result.stdout.toString(), /^-delta$/m);

  result = await shell.execute("savepoint");
  const token = JSON.parse(result.stdout.toString());
  assert.equal(token.watermark, "00000000-0000-0000-0000-000000000001");

  result = await shell.execute(`undo --to '${JSON.stringify(token)}' --on-conflict abort`);
  assert.equal(result.exitCode, 0, result.stderr);
  assert.equal(client.undoToCalls.length, 1);
  assert.equal(client.undoToCalls[0].options.onConflict, "abort");
  assert.equal(JSON.parse(result.stdout.toString()).completed, true);
});

test("registerCommand validates names and participates in pipelines", async () => {
  const client = new FakeClient();
  const shell = bash(client);
  assert.throws(() => shell.registerCommand("ls", { description: "x", execute: () => "" }), /reserved/);
  assert.throws(() => shell.registerCommand("if", { description: "x", execute: () => "" }), /reserved/);
  assert.throws(() => shell.registerCommand("bad name", { description: "x", execute: () => "" }), /invalid/);

  shell.registerCommand("orders", {
    description: "list open orders from the host business table",
    execute: ({ args }) => `order-a ${args.join(" ")}\n`,
  });
  shell.registerCommand("upper", {
    description: "uppercase stdin",
    execute: ({ stdin }) => stdin.toString("utf8").toUpperCase(),
  });
  assert.throws(
    () => shell.registerCommand("orders", { description: "again", execute: () => "" }),
    /already registered/,
  );

  let result = await shell.execute("orders --status open | grep priority");
  assert.equal(result.exitCode, 1);
  assert.equal(result.stdout.toString(), "");

  result = await shell.execute("orders --status open | upper");
  assert.equal(result.stdout.toString(), "ORDER-A --STATUS OPEN\n");

  const names = shell.commands().map((command) => command.name);
  assert.ok(names.includes("orders"));
  assert.ok(names.includes("upper"));
});

test("staging mode routes writes through the session and diff shows the shadow", async () => {
  const client = new FakeClient();
  const shell = bash(client, "staging");

  let result = await shell.execute("echo staged > /reports/daily.md");
  assert.equal(result.exitCode, 0, result.stderr);
  assert.equal(shell.stagingId(), "session-1");
  assert.ok(client.staged.some((entry) => entry.op === "write" && entry.path === "/reports/daily.md"));

  result = await shell.execute("diff -- /reports/daily.md");
  assert.match(result.stdout.toString(), /^\+staged$/m);

  result = await shell.execute("staging-not-a-command");
  assert.equal(JSON.parse(result.stderr.trim()).code, "unsupported");

  const info = await shell.stagingInfo();
  assert.equal(info.id, "session-1");
  const committed = await shell.commitStaging();
  assert.equal(committed.session_id, "session-1");
  assert.equal(shell.stagingId(), null);
});

test("staging overwrite replaces the shadow and shadowed edit rejects ambiguity", async () => {
  const client = new FakeClient();
  const shell = bash(client, "staging");

  await shell.execute("echo one > /notes/x.txt");
  await shell.execute("echo two > /notes/x.txt");
  let result = await shell.execute("diff -- /notes/x.txt");
  assert.match(result.stdout.toString(), /^\+two$/m);
  assert.ok(!result.stdout.toString().includes("+one"));

  await shell.execute("echo aaa > /notes/y.txt");
  result = await shell.execute("edit -- /notes/y.txt a b");
  assert.equal(result.exitCode, 1);
  assert.equal(JSON.parse(result.stderr.trim()).code, "conflict");
});

test("tree and echo accept the `--` terminator", async () => {
  const client = new FakeClient();
  const shell = bash(client);
  let result = await shell.execute("tree -- /notes");
  assert.match(result.stdout.toString(), /^\/notes$/m);
  result = await shell.execute("echo -- hello");
  assert.equal(result.stdout.toString(), "hello\n");
});

test("createHoltfsBashTool exposes schemas, prompt and a bounded output budget", async () => {
  const client = new FakeClient();
  const shell = bash(client, "staging");
  shell.registerCommand("huge", {
    description: "emit a lot of text",
    execute: () => "x".repeat(100),
  });
  const tool = createHoltfsBashTool(shell, { maxOutputChars: 40 });

  assert.equal(tool.name, "holtfs_bash");
  assert.equal(tool.inputSchema.type, "object");
  assert.deepEqual(tool.inputSchema.required, ["command"]);
  assert.equal(tool.parameters, tool.inputSchema);
  assert.equal(tool.jsonSchema, tool.inputSchema);
  assert.match(tool.description, /Write mode: staging/);
  assert.match(tool.description, /Write mode: staging\. Writes are staged/);
  assert.match(tool.description, /edit: replace one exact text fragment/);
  assert.match(tool.description, /huge: emit a lot of text/);

  const result = await tool.execute({ command: "huge" });
  assert.equal(result.truncated, true);
  assert.equal(result.writeMode, "staging");
  assert.ok(result.outputChars <= 40, `outputChars=${result.outputChars}`);
  assert.match(result.stderr, /max_output_chars/);

  const invalid = await tool.execute({ command: "" });
  assert.equal(invalid.exitCode, 1);
  assert.equal(JSON.parse(invalid.stderr.trim()).code, "invalid_input");
});
