/** End-to-end programmable virtual Bash over a HoltFS workspace. */

import { HoltFsError, mapPgError } from "./errors.js";
import { type HoltFsPgClient, type WriteOptions } from "./client.js";
import type { Savepoint } from "./types.js";
import { validateWorkspacePath } from "./validate.js";

export type WriteMode = "direct" | "staging" | "readonly";

export interface CommandResult {
  readonly stdout: string | Uint8Array;
  readonly stderr?: string;
  readonly exitCode?: number;
}

export interface CommandContext {
  readonly args: readonly string[];
  readonly stdin: Buffer;
  readonly client: HoltFsPgClient;
  readonly writeMode: WriteMode;
}

export type CommandHandler = (
  context: CommandContext,
) => CommandResult | string | Promise<CommandResult | string>;

export interface CustomCommand {
  readonly description: string;
  readonly execute: CommandHandler;
}

export interface BashResult {
  readonly exitCode: number;
  readonly stdout: Buffer;
  readonly stderr: string;
  readonly truncated: boolean;
  readonly writeMode: WriteMode;
}

export interface HoltFsBashOptions {
  readonly client: HoltFsPgClient;
  readonly writeMode?: WriteMode;
  readonly maxOutputBytes?: number;
}

interface Redirect {
  readonly path: string;
  readonly append: boolean;
}

interface Stage {
  readonly argv: readonly string[];
  readonly redirect?: Redirect;
}

type Connector = ";" | "&&" | "||";

interface Job {
  readonly stages: readonly Stage[];
  readonly next: Connector | null;
}

const BUILTIN_NAMES = [
  "ls",
  "tree",
  "stat",
  "find",
  "cat",
  "head",
  "tail",
  "wc",
  "url",
  "grep",
  "echo",
  "mkdir",
  "mv",
  "cp",
  "rm",
  "restore",
  "log",
  "undo",
  "edit",
  "diff",
  "savepoint",
] as const;

const RESERVED_NAMES = new Set<string>([
  ...BUILTIN_NAMES,
  "if",
  "for",
  "while",
  "until",
  "do",
  "done",
  "then",
  "fi",
  "case",
  "esac",
  "function",
  "select",
  "time",
]);

const WRITE_COMMANDS = new Set<string>([
  "mkdir",
  "mv",
  "cp",
  "rm",
  "restore",
  "edit",
  "undo",
]);

const BUILTIN_DESCRIPTIONS: Readonly<Record<string, string>> = Object.freeze({
  ls: "list a directory (-l long, -R recursive)",
  tree: "print the subtree under a path",
  stat: "show type/size/mime/revision for one path",
  find: "find entries by basename glob (-name, -type f|d)",
  cat: "print file contents",
  head: "print the first lines (-n N)",
  tail: "print the last lines (-n N)",
  wc: "count lines/words/bytes (-l, -w, -c)",
  url: "presigned GET URL for external content (--ttl SEC)",
  grep: "substring search (-r, -n, -i); reads stdin in a pipeline",
  echo: "print text; `> path` overwrites and `>> path` appends",
  mkdir: "create a directory (-p parents)",
  mv: "move or rename",
  cp: "copy one file's content",
  rm: "soft-delete (-r recursive; recoverable with restore)",
  restore: "restore a soft-deleted node",
  log: "read the operation log (--last N)",
  undo: "undo one file to a revision id",
  edit: "replace one exact text fragment in a file",
  diff: "unified line diff (two paths or --rev A B one path)",
  savepoint: "print a session savepoint token",
});

class SyntaxRefusal extends HoltFsError {
  constructor(message: string, hint: string) {
    super({
      code: "unsupported_syntax",
      message,
      hint,
      path: null,
      constraint: "shell_syntax",
      retryable: false,
    });
  }
}

function shellError(error: HoltFsError): string {
  return `${JSON.stringify(error.toJSON())}\n`;
}

function asHoltFsError(error: unknown): HoltFsError {
  if (error instanceof HoltFsError) {
    return error;
  }
  return mapPgError("bash", error);
}

function tokenize(source: string): readonly { kind: "word" | "op"; value: string }[] {
  const tokens: { kind: "word" | "op"; value: string }[] = [];
  let current = "";
  let inWord = false;
  let index = 0;

  const pushWord = (): void => {
    if (inWord) {
      tokens.push({ kind: "word", value: current });
      current = "";
      inWord = false;
    }
  };
  const pushOp = (value: string): void => {
    pushWord();
    tokens.push({ kind: "op", value });
  };

  while (index < source.length) {
    const ch = source[index] ?? "";
    const next = source[index + 1] ?? "";
    if (ch === " " || ch === "\t") {
      pushWord();
      index += 1;
      continue;
    }
    if (ch === "\n") {
      pushOp(";");
      index += 1;
      continue;
    }
    if (ch === "'") {
      inWord = true;
      index += 1;
      let closed = false;
      while (index < source.length) {
        const inner = source[index] ?? "";
        if (inner === "'") {
          closed = true;
          index += 1;
          break;
        }
        current += inner;
        index += 1;
      }
      if (!closed) {
        throw new SyntaxRefusal("unterminated single quote", "close the quoted string");
      }
      continue;
    }
    if (ch === '"') {
      inWord = true;
      index += 1;
      let closed = false;
      while (index < source.length) {
        const inner = source[index] ?? "";
        if (inner === '"') {
          closed = true;
          index += 1;
          break;
        }
        if (inner === "$" || inner === "`") {
          throw new SyntaxRefusal(
            "parameter and command expansion are outside the restricted grammar",
            "write the literal value instead of `$VAR` or backticks",
          );
        }
        if (inner === "\\") {
          const escaped = source[index + 1] ?? "";
          if (escaped === '"' || escaped === "\\" || escaped === "$" || escaped === "`") {
            current += escaped;
            index += 2;
            continue;
          }
          current += inner;
          index += 1;
          continue;
        }
        current += inner;
        index += 1;
      }
      if (!closed) {
        throw new SyntaxRefusal("unterminated double quote", "close the quoted string");
      }
      continue;
    }
    if (ch === "\\") {
      const escaped = source[index + 1];
      if (escaped === undefined) {
        throw new SyntaxRefusal("trailing backslash", "remove the trailing escape");
      }
      current += escaped;
      inWord = true;
      index += 2;
      continue;
    }
    if (ch === "&" && next === "&") {
      pushOp("&&");
      index += 2;
      continue;
    }
    if (ch === "|" && next === "|") {
      pushOp("||");
      index += 2;
      continue;
    }
    if (ch === "|") {
      pushOp("|");
      index += 1;
      continue;
    }
    if (ch === ";") {
      pushOp(";");
      index += 1;
      continue;
    }
    if (ch === ">" && next === ">") {
      pushOp(">>");
      index += 2;
      continue;
    }
    if (ch === ">") {
      pushOp(">");
      index += 1;
      continue;
    }
    if (ch === "$" || ch === "`") {
      throw new SyntaxRefusal(
        "parameter and command expansion are outside the restricted grammar",
        "write literal text; `$VAR`, `$(...)` and backticks are rejected",
      );
    }
    if (ch === "&") {
      throw new SyntaxRefusal(
        "background execution is not supported",
        "run commands sequentially with `;`",
      );
    }
    if (ch === "<" || ch === "(" || ch === ")" || ch === "{" || ch === "}") {
      throw new SyntaxRefusal(
        `the character \`${ch}\` is outside the restricted grammar`,
        "use quoting, `;`, `&&`, `||`, `|`, and echo-only `>`/`>>`",
      );
    }
    if (ch === "2" && next === ">") {
      throw new SyntaxRefusal(
        "stderr redirection is not supported",
        "remove `2>`; errors always go to the structured stderr channel",
      );
    }
    current += ch;
    inWord = true;
    index += 1;
  }
  pushWord();
  return tokens;
}

function parse(source: string): readonly Job[] {
  const tokens = tokenize(source);
  const jobs: Job[] = [];
  let stages: Stage[] = [];
  let argv: string[] = [];
  let redirect: Redirect | undefined;

  const finishStage = (): void => {
    if (argv.length === 0 && redirect === undefined) {
      return;
    }
    if (argv.length === 0) {
      throw new SyntaxRefusal("redirect without a command", "redirect only `echo` output");
    }
    if (redirect !== undefined && argv[0] !== "echo") {
      throw new SyntaxRefusal(
        "only `echo` supports `>` / `>>` redirection",
        "use `write`-style shell commands or the SDK for other mutations",
      );
    }
    stages.push(redirect === undefined ? { argv } : { argv, redirect });
    argv = [];
    redirect = undefined;
  };

  const finishJob = (next: Connector | null): void => {
    finishStage();
    if (stages.length === 0) {
      if (next === null) {
        return;
      }
      throw new SyntaxRefusal("empty command", "remove the empty command");
    }
    jobs.push({ stages, next });
    stages = [];
  };

  const reserved = (name: string): void => {
    if (RESERVED_NAMES.has(name) && !BUILTIN_NAMES.includes(name as (typeof BUILTIN_NAMES)[number])) {
      throw new SyntaxRefusal(
        `compound/control keyword \`${name}\` is not supported`,
        "use simple commands joined with `;`, `&&`, `||`, and `|`",
      );
    }
  };

  for (let index = 0; index < tokens.length; index += 1) {
    const token = tokens[index];
    if (token === undefined) continue;
    if (token.kind === "word") {
      if (argv.length === 0) {
        reserved(token.value);
      }
      argv.push(token.value);
      continue;
    }
    switch (token.value) {
      case "|":
        finishStage();
        break;
      case ";":
        finishJob(";");
        break;
      case "&&":
        finishJob("&&");
        break;
      case "||":
        finishJob("||");
        break;
      case ">":
      case ">>": {
        if (redirect !== undefined) {
          throw new SyntaxRefusal("multiple redirects are not supported", "use one redirect");
        }
        const target = tokens[index + 1];
        if (target === undefined || target.kind !== "word") {
          throw new SyntaxRefusal("redirect is missing a path", "add an absolute path");
        }
        redirect = { path: target.value, append: token.value === ">>" };
        index += 1;
        break;
      }
      default:
        throw new SyntaxRefusal(`unsupported operator \`${token.value}\``, "use the restricted grammar");
    }
  }
  finishJob(null);
  return jobs;
}

function hasWrite(jobs: readonly Job[]): boolean {
  for (const job of jobs) {
    for (const stage of job.stages) {
      const name = stage.argv[0] ?? "";
      if (stage.redirect !== undefined || WRITE_COMMANDS.has(name)) {
        return true;
      }
    }
  }
  return false;
}

function parseFlags(
  args: readonly string[],
  allowed: ReadonlySet<string>,
  command: string,
): { flags: Set<string>; rest: string[] } {
  const flags = new Set<string>();
  const rest: string[] = [];
  let options = true;
  for (const argument of args) {
    if (options && argument === "--") {
      options = false;
    } else if (options && argument.startsWith("-") && argument !== "-") {
      const letters = argument.slice(1);
      if (letters.length === 0) {
        throw argumentError(command, "unknown option `-`");
      }
      for (const letter of letters) {
        if (!allowed.has(letter)) {
          throw argumentError(command, `unknown option \`-${letter}\``);
        }
        flags.add(letter);
      }
    } else {
      rest.push(argument);
    }
  }
  return { flags, rest };
}

function argumentError(command: string, message: string): HoltFsError {
  return new HoltFsError({
    code: "invalid_input",
    message: `${command}: ${message}`,
    hint: null,
    path: null,
    constraint: "shell_argument",
    retryable: false,
  });
}

function splitLines(text: string): string[] {
  if (text === "") return [];
  const lines = text.split("\n");
  if (lines.at(-1) === "") {
    lines.pop();
  }
  return lines;
}

interface UnifiedLine {
  readonly kind: "equal" | "delete" | "insert";
  readonly text: string;
}

function unifiedDiff(
  leftLabel: string,
  left: readonly string[],
  rightLabel: string,
  right: readonly string[],
): string {
  const pairs = lineDiff(left, right);
  const out: string[] = [`--- ${leftLabel}`, `+++ ${rightLabel}`];
  const hunks: { startLeft: number; startRight: number; lines: UnifiedLine[] }[] = [];
  let context: UnifiedLine[] = [];
  let leftLine = 0;
  let rightLine = 0;
  let current: { startLeft: number; startRight: number; lines: UnifiedLine[] } | null = null;
  const flush = (): void => {
    if (current !== null) {
      hunks.push(current);
      current = null;
    }
  };
  for (const pair of pairs) {
    if (pair.kind === "delete") {
      if (current === null) {
        current = {
          startLeft: Math.max(1, leftLine - context.length),
          startRight: Math.max(1, rightLine - context.length),
          lines: [...context],
        };
      } else {
        current.lines.push(...context);
      }
      context = [];
      current.lines.push(pair);
      leftLine += 1;
    } else if (pair.kind === "insert") {
      if (current === null) {
        current = {
          startLeft: Math.max(1, leftLine - context.length),
          startRight: Math.max(1, rightLine - context.length),
          lines: [...context],
        };
      } else {
        current.lines.push(...context);
      }
      context = [];
      current.lines.push(pair);
      rightLine += 1;
    } else {
      context.push(pair);
      leftLine += 1;
      rightLine += 1;
      if (context.length > 6) {
        const [first, ...tail] = context;
        if (current !== null && first !== undefined) {
          current.lines.push(first);
        }
        flush();
        context = tail;
      }
    }
  }
  if (current !== null) {
    current.lines.push(...context.slice(0, 3));
  }
  flush();
  for (const hunk of hunks) {
    const leftCount = hunk.lines.filter((line) => line.kind !== "insert").length;
    const rightCount = hunk.lines.filter((line) => line.kind !== "delete").length;
    out.push(`@@ -${hunk.startLeft},${leftCount} +${hunk.startRight},${rightCount} @@`);
    for (const line of hunk.lines) {
      const prefix = line.kind === "delete" ? "-" : line.kind === "insert" ? "+" : " ";
      out.push(`${prefix}${line.text}`);
    }
  }
  return out.length === 2 ? "" : `${out.join("\n")}\n`;
}

function lineDiff(left: readonly string[], right: readonly string[]): readonly UnifiedLine[] {
  if (left.length * right.length > 4_000_000) {
    return [
      ...left.map((text) => ({ kind: "delete" as const, text })),
      ...right.map((text) => ({ kind: "insert" as const, text })),
    ];
  }
  const rows = left.length + 1;
  const columns = right.length + 1;
  const table = new Uint32Array(rows * columns);
  for (let i = left.length - 1; i >= 0; i -= 1) {
    for (let j = right.length - 1; j >= 0; j -= 1) {
      const cell = i * columns + j;
      if (left[i] === right[j]) {
        table[cell] = (table[(i + 1) * columns + (j + 1)] ?? 0) + 1;
      } else {
        table[cell] = Math.max(table[(i + 1) * columns + j] ?? 0, table[i * columns + (j + 1)] ?? 0);
      }
    }
  }
  const out: UnifiedLine[] = [];
  let i = 0;
  let j = 0;
  while (i < left.length && j < right.length) {
    if (left[i] === right[j]) {
      out.push({ kind: "equal", text: left[i] ?? "" });
      i += 1;
      j += 1;
    } else if ((table[(i + 1) * columns + j] ?? 0) >= (table[i * columns + (j + 1)] ?? 0)) {
      out.push({ kind: "delete", text: left[i] ?? "" });
      i += 1;
    } else {
      out.push({ kind: "insert", text: right[j] ?? "" });
      j += 1;
    }
  }
  while (i < left.length) {
    out.push({ kind: "delete", text: left[i] ?? "" });
    i += 1;
  }
  while (j < right.length) {
    out.push({ kind: "insert", text: right[j] ?? "" });
    j += 1;
  }
  return out;
}

/** A programmable virtual Bash bound to one HoltFS client. */
export class HoltFsBash {
  readonly #client: HoltFsPgClient;
  readonly #writeMode: WriteMode;
  readonly #maxOutputBytes: number;
  readonly #custom = new Map<string, CustomCommand>();
  readonly #shadow = new Map<string, Buffer>();
  #session: { readonly id: string } | null = null;

  constructor(options: HoltFsBashOptions) {
    this.#client = options.client;
    this.#writeMode = options.writeMode ?? "direct";
    this.#maxOutputBytes = options.maxOutputBytes ?? 16 * 1024 * 1024;
  }

  /** Effective write mode. */
  get writeMode(): WriteMode {
    return this.#writeMode;
  }

  /** The underlying L1 client. */
  get client(): HoltFsPgClient {
    return this.#client;
  }

  /** Command names and descriptions, including host-registered commands. */
  commands(): readonly { readonly name: string; readonly description: string }[] {
    const builtins = BUILTIN_NAMES.map((name) => ({
      name,
      description: BUILTIN_DESCRIPTIONS[name] ?? name,
    }));
    const custom = [...this.#custom.entries()].map(([name, command]) => ({
      name,
      description: command.description,
    }));
    return [...builtins, ...custom];
  }

  /** Register a host business command that participates in `;`, `&&`, `||`, and `|`. */
  registerCommand(name: string, command: CustomCommand): void {
    if (!/^[A-Za-z_][A-Za-z0-9_-]*$/.test(name)) {
      throw argumentError("registerCommand", `invalid command name ${JSON.stringify(name)}`);
    }
    if (RESERVED_NAMES.has(name)) {
      throw argumentError("registerCommand", `\`${name}\` is a reserved/builtin command`);
    }
    if (this.#custom.has(name)) {
      throw argumentError("registerCommand", `\`${name}\` is already registered`);
    }
    this.#custom.set(name, command);
  }

  /** Current staging session id, when one has been opened. */
  stagingId(): string | null {
    return this.#session?.id ?? null;
  }

  async stagingInfo(): Promise<unknown> {
    if (this.#session === null) {
      throw argumentError("stagingInfo", "no staging session has been opened");
    }
    return this.#client.stagingInfo(this.#session.id);
  }

  async commitStaging(options: WriteOptions = {}): Promise<unknown> {
    if (this.#session === null) {
      throw argumentError("commitStaging", "no staging session has been opened");
    }
    const result = await this.#client.stagingCommit(this.#session.id, options);
    this.#session = null;
    this.#shadow.clear();
    return result;
  }

  async abortStaging(): Promise<void> {
    if (this.#session === null) {
      return;
    }
    await this.#client.stagingAbort(this.#session.id);
    this.#session = null;
    this.#shadow.clear();
  }

  /** Execute one restricted shell source. */
  async execute(source: string): Promise<BashResult> {
    let jobs: readonly Job[];
    try {
      jobs = parse(source);
    } catch (error) {
      const mapped = asHoltFsError(error);
      return {
        exitCode: 1,
        stdout: Buffer.alloc(0),
        stderr: shellError(mapped),
        truncated: false,
        writeMode: this.#writeMode,
      };
    }
    if (this.#writeMode === "readonly" && hasWrite(jobs)) {
      const refusal = new HoltFsError({
        code: "unsupported",
        message: "write commands are disabled in readonly mode",
        hint: "construct the bash with writeMode `direct` or `staging` to allow writes",
        path: null,
        constraint: "write_mode_readonly",
        retryable: false,
      });
      return {
        exitCode: 1,
        stdout: Buffer.alloc(0),
        stderr: shellError(refusal),
        truncated: false,
        writeMode: this.#writeMode,
      };
    }

    let status = 0;
    let lastStdout: Buffer = Buffer.alloc(0);
    let lastConnector: Connector = ";";
    const stderrParts: string[] = [];
    let first = true;
    for (const job of jobs) {
      const shouldRun =
        first ||
        lastConnector === ";" ||
        (lastConnector === "&&" && status === 0) ||
        (lastConnector === "||" && status !== 0);
      first = false;
      lastConnector = job.next ?? ";";
      if (!shouldRun) {
        continue;
      }
      let pipelineInput: Buffer = Buffer.alloc(0);
      for (const stage of job.stages) {
        const outcome = await this.#runStage(stage, pipelineInput);
        pipelineInput = outcome.stdout;
        if (outcome.stderr !== undefined && outcome.stderr.length > 0) {
          stderrParts.push(outcome.stderr);
        }
        status = outcome.exitCode ?? (outcome.stderr === undefined ? 0 : 1);
      }
      lastStdout = pipelineInput;
    }

    let stdout = lastStdout;
    let truncated = false;
    if (stdout.byteLength > this.#maxOutputBytes) {
      stdout = stdout.subarray(0, this.#maxOutputBytes);
      truncated = true;
    }
    return {
      exitCode: status,
      stdout,
      stderr: stderrParts.join(""),
      truncated,
      writeMode: this.#writeMode,
    };
  }

  async #runStage(
    stage: Stage,
    stdin: Buffer,
  ): Promise<{ stdout: Buffer; stderr?: string; exitCode?: number }> {
    try {
      const outcome = await this.#dispatch(stage, stdin);
      return outcome;
    } catch (error) {
      return {
        stdout: Buffer.alloc(0),
        stderr: shellError(asHoltFsError(error)),
        exitCode: 1,
      };
    }
  }

  async #dispatch(
    stage: Stage,
    stdin: Buffer,
  ): Promise<{ stdout: Buffer; stderr?: string; exitCode?: number }> {
    const name = stage.argv[0] ?? "";
    const args = stage.argv.slice(1);
    if (this.#writeMode === "staging" && isWriteStage(stage)) {
      await this.#ensureSession();
    }
    switch (name) {
      case "ls":
        return this.#ls(args);
      case "tree":
        return this.#tree(args);
      case "stat":
        return this.#stat(args);
      case "find":
        return this.#find(args);
      case "cat":
        return this.#cat(args, stdin);
      case "head":
        return this.#headTail(args, stdin, "head");
      case "tail":
        return this.#headTail(args, stdin, "tail");
      case "wc":
        return this.#wc(args, stdin);
      case "url":
        return this.#url(args);
      case "grep":
        return this.#grep(args, stdin);
      case "echo":
        return this.#echo(stage);
      case "mkdir":
        return this.#mkdir(args);
      case "mv":
        return this.#mv(args);
      case "cp":
        return this.#cp(args);
      case "rm":
        return this.#rm(args);
      case "restore":
        return this.#restore(args);
      case "log":
        return this.#log(args);
      case "undo":
        return this.#undo(args);
      case "edit":
        return this.#edit(args);
      case "diff":
        return this.#diff(args);
      case "savepoint":
        return this.#savepoint();
      default: {
        const custom = this.#custom.get(name);
        if (custom === undefined) {
          throw new HoltFsError({
            code: "unsupported",
            message: `unknown command: ${name}`,
            hint: "run a documented command; external programs are never executed",
            path: null,
            constraint: "shell_command",
            retryable: false,
          });
        }
        const result = await custom.execute({
          args,
          stdin,
          client: this.#client,
          writeMode: this.#writeMode,
        });
        return normalizeOutcome(result);
      }
    }
  }

  async #ensureSession(): Promise<void> {
    if (this.#session === null) {
      const session = await this.#client.stage();
      this.#session = { id: session.id };
    }
  }

  #sessionOrThrow(): { readonly id: string } {
    if (this.#session === null) {
      throw argumentError("staging", "no staging session has been opened");
    }
    return this.#session;
  }

  #write(path: string, data: Buffer): Promise<unknown> {
    if (this.#writeMode === "staging") {
      return this.#client.stagingWrite(this.#sessionOrThrow().id, path, data, {});
    }
    return this.#client.write(path, data);
  }

  #move(source: string, destination: string): Promise<unknown> {
    if (this.#writeMode === "staging") {
      return this.#client.stagingMove(this.#sessionOrThrow().id, source, destination);
    }
    return this.#client.move(source, destination);
  }

  #remove(path: string, recursive: boolean): Promise<unknown> {
    if (this.#writeMode === "staging") {
      return this.#client.stagingRemove(this.#sessionOrThrow().id, path, recursive);
    }
    return this.#client.remove(path, recursive);
  }

  #restorePath(path: string): Promise<unknown> {
    if (this.#writeMode === "staging") {
      return this.#client.stagingRestore(this.#sessionOrThrow().id, path);
    }
    return this.#client.restore(path);
  }

  async #effectiveRead(path: string): Promise<Buffer> {
    const shadowed = this.#shadow.get(path);
    if (shadowed !== undefined) {
      return shadowed;
    }
    return (await this.#client.read(path)).data;
  }

  async #readMaybe(path: string): Promise<Buffer | null> {
    const shadowed = this.#shadow.get(path);
    if (shadowed !== undefined) {
      return shadowed;
    }
    try {
      return (await this.#client.read(path)).data;
    } catch (error) {
      if (error instanceof HoltFsError && error.code === "not_found") {
        return null;
      }
      throw error;
    }
  }

  async #committedReadMaybe(path: string): Promise<Buffer | null> {
    try {
      return (await this.#client.read(path)).data;
    } catch (error) {
      if (error instanceof HoltFsError && error.code === "not_found") {
        return null;
      }
      throw error;
    }
  }

  async #ls(args: readonly string[]): Promise<{ stdout: Buffer; exitCode?: number }> {
    const { flags, rest } = parseFlags(args, new Set(["l", "R"]), "ls");
    if (rest.length > 1) {
      throw argumentError("ls", "accepts at most one path");
    }
    const path = validateWorkspacePath(rest[0] ?? "/");
    const entries = flags.has("R")
      ? (await this.#client.find(path, "*")).filter((entry) => entry.path !== path)
      : await this.#client.list(path);
    const sorted = [...entries].sort((left, right) => left.path.localeCompare(right.path));
    const lines: string[] = [];
    for (const entry of sorted) {
      if (flags.has("l")) {
        const stat = await this.#client.stat(entry.path);
        const letter = entry.node.kind === "directory" ? "d" : "-";
        lines.push(
          `${letter}\t${stat.size_bytes}\t${entry.node.modified_at}\t${entry.path}\n`,
        );
      } else if (flags.has("R")) {
        lines.push(`${entry.path}\n`);
      } else {
        lines.push(`${entry.node.name}\n`);
      }
    }
    return { stdout: Buffer.from(lines.join(""), "utf8") };
  }

  async #tree(args: readonly string[]): Promise<{ stdout: Buffer }> {
    let raw = args[0] ?? "/";
    if (raw === "--") {
      raw = args[1] ?? "/";
    }
    const path = validateWorkspacePath(raw);
    const entries = (await this.#client.find(path, "*")).filter((entry) => entry.path !== path);
    const baseDepth = path === "/" ? 0 : path.split("/").length - 1;
    const lines = [`${path}\n`];
    for (const entry of [...entries].sort((left, right) => left.path.localeCompare(right.path))) {
      const depth = entry.path.split("/").length - 1 - baseDepth - 1;
      const indent = "  ".repeat(Math.max(0, depth));
      const suffix = entry.node.kind === "directory" ? "/" : "";
      lines.push(`${indent}${entry.node.name}${suffix}\n`);
    }
    return { stdout: Buffer.from(lines.join(""), "utf8") };
  }

  async #stat(args: readonly string[]): Promise<{ stdout: Buffer }> {
    const paths = args[0] === "--" ? args.slice(1) : args;
    if (paths.length !== 1) {
      throw argumentError("stat", "expects exactly one path");
    }
    const path = validateWorkspacePath(paths[0] ?? "");
    const stat = await this.#client.stat(path);
    const mime = stat.mime_type === "" ? "-" : stat.mime_type;
    const revision = stat.current_revision_id ?? "-";
    const output =
      `type=${stat.node.kind}\tsize=${stat.size_bytes}\tmodified=${stat.node.modified_at}` +
      `\tmime=${mime}\trevision=${revision}\tpath=${stat.path}\n`;
    return { stdout: Buffer.from(output, "utf8") };
  }

  async #find(args: readonly string[]): Promise<{ stdout: Buffer }> {
    let path = "/";
    let glob = "*";
    let kind: "file" | "directory" | null = null;
    for (let index = 0; index < args.length; index += 1) {
      const argument = args[index] ?? "";
      if (argument === "-name") {
        glob = args[index + 1] ?? "";
        index += 1;
      } else if (argument === "-type") {
        const value = args[index + 1] ?? "";
        if (value !== "f" && value !== "d") {
          throw argumentError("find", "-type expects f or d");
        }
        kind = value === "f" ? "file" : "directory";
        index += 1;
      } else if (argument === "--") {
        continue;
      } else if (argument.startsWith("-")) {
        throw argumentError("find", `unknown option \`${argument}\``);
      } else {
        path = argument;
      }
    }
    const entries = await this.#client.find(validateWorkspacePath(path), glob);
    const filtered = kind === null ? entries : entries.filter((entry) => entry.node.kind === kind);
    const lines = [...filtered]
      .sort((left, right) => left.path.localeCompare(right.path))
      .map((entry) => `${entry.path}\n`);
    return { stdout: Buffer.from(lines.join(""), "utf8") };
  }

  async #cat(args: readonly string[], stdin: Buffer): Promise<{ stdout: Buffer }> {
    const paths = args[0] === "--" ? args.slice(1) : args;
    if (paths.length === 0) {
      return { stdout: stdin };
    }
    const chunks: Buffer[] = [];
    for (const raw of paths) {
      chunks.push(await this.#effectiveRead(validateWorkspacePath(raw)));
    }
    return { stdout: Buffer.concat(chunks) };
  }

  async #headTail(
    args: readonly string[],
    stdin: Buffer,
    command: "head" | "tail",
  ): Promise<{ stdout: Buffer }> {
    let count = 10;
    let path: string | null = null;
    for (let index = 0; index < args.length; index += 1) {
      const argument = args[index] ?? "";
      if (argument === "-n") {
        const value = Number(args[index + 1]);
        if (!Number.isInteger(value) || value < 0) {
          throw argumentError(command, "-n expects a non-negative integer");
        }
        count = value;
        index += 1;
      } else if (argument === "--") {
        continue;
      } else if (argument.startsWith("-")) {
        throw argumentError(command, `unknown option \`${argument}\``);
      } else {
        path = argument;
      }
    }
    if (count === 0) {
      throw argumentError(command, "-n 0 is degenerate; omit the command instead");
    }
    const data =
      stdin.byteLength > 0
        ? stdin
        : path === null
          ? Buffer.alloc(0)
          : await this.#effectiveRead(validateWorkspacePath(path));
    const lines = splitLines(data.toString("utf8"));
    const selected = command === "head" ? lines.slice(0, count) : lines.slice(-count);
    const output = selected.length === 0 ? "" : `${selected.join("\n")}\n`;
    return { stdout: Buffer.from(output, "utf8") };
  }

  async #wc(args: readonly string[], stdin: Buffer): Promise<{ stdout: Buffer; exitCode?: number }> {
    const { flags, rest } = parseFlags(args, new Set(["c", "l", "w"]), "wc");
    if (rest.length > 1) {
      throw argumentError("wc", "accepts at most one path");
    }
    const data =
      stdin.byteLength > 0
        ? stdin
        : rest.length === 1
          ? await this.#effectiveRead(validateWorkspacePath(rest[0] ?? ""))
          : Buffer.alloc(0);
    const text = data.toString("utf8");
    const lines = text === "" ? 0 : text.split("\n").length - (text.endsWith("\n") ? 1 : 0);
    const words = text.trim() === "" ? 0 : text.trim().split(/\s+/).length;
    const selected = flags.size === 0 ? ["l", "w", "c"] : ["c", "l", "w"].filter((flag) => flags.has(flag));
    const values = selected.map((flag) => {
      if (flag === "l") return String(lines);
      if (flag === "w") return String(words);
      return String(data.byteLength);
    });
    return { stdout: Buffer.from(`${values.join(" ")}\n`, "utf8") };
  }

  async #url(args: readonly string[]): Promise<{ stdout: Buffer }> {
    let ttl = 3600;
    let path: string | null = null;
    for (let index = 0; index < args.length; index += 1) {
      const argument = args[index] ?? "";
      if (argument === "--ttl") {
        ttl = Number(args[index + 1]);
        if (!Number.isInteger(ttl) || ttl <= 0) {
          throw argumentError("url", "--ttl expects a positive integer");
        }
        index += 1;
      } else if (argument === "--") {
        continue;
      } else if (argument.startsWith("-")) {
        throw argumentError("url", `unknown option \`${argument}\``);
      } else {
        path = argument;
      }
    }
    if (path === null) {
      throw argumentError("url", "a path is required");
    }
    const url = await this.#client.readUrl(validateWorkspacePath(path), ttl);
    return { stdout: Buffer.from(`${url}\n`, "utf8") };
  }

  async #grep(
    args: readonly string[],
    stdin: Buffer,
  ): Promise<{ stdout: Buffer; exitCode?: number }> {
    const { flags, rest } = parseFlags(args, new Set(["r", "n", "i"]), "grep");
    const pattern = rest[0];
    if (pattern === undefined || pattern.length === 0) {
      throw argumentError("grep", "a non-empty pattern is required");
    }
    const target = rest[1];
    const fold = flags.has("i");
    if (target === undefined) {
      const matcher = fold ? pattern.toLowerCase() : pattern;
      const hits: string[] = [];
      splitLines(stdin.toString("utf8")).forEach((line, index) => {
        const haystack = fold ? line.toLowerCase() : line;
        if (haystack.includes(matcher)) {
          hits.push(flags.has("n") ? `${index + 1}:${line}` : line);
        }
      });
      if (hits.length === 0) {
        return { stdout: Buffer.alloc(0), exitCode: 1 };
      }
      return { stdout: Buffer.from(`${hits.join("\n")}\n`, "utf8") };
    }
    const path = validateWorkspacePath(target);
    const hits = await this.#client.grep(pattern, path, { ignoreCase: fold });
    if (hits.length === 0) {
      return { stdout: Buffer.alloc(0), exitCode: 1 };
    }
    const singleFile = (await this.#client.stat(path)).node.kind === "file";
    const lines = hits.map((hit) => {
      const number = flags.has("n") ? `${hit.line_number}:` : "";
      if (singleFile) {
        return `${number}${hit.line}\n`;
      }
      return `${hit.path}:${number}${hit.line}\n`;
    });
    return { stdout: Buffer.from(lines.join(""), "utf8") };
  }

  async #echo(stage: Stage): Promise<{ stdout: Buffer }> {
    const words = stage.argv.slice(1);
    const literal = words[0] === "--" ? words.slice(1) : words;
    const text = `${literal.join(" ")}\n`;
    if (stage.redirect === undefined) {
      return { stdout: Buffer.from(text, "utf8") };
    }
    const path = validateWorkspacePath(stage.redirect.path);
    const suffix = Buffer.from(text, "utf8");
    if (this.#writeMode === "staging") {
      const shadowed = this.#shadow.get(path);
      let data = suffix;
      let base: string | null = null;
      if (shadowed !== undefined) {
        data = stage.redirect.append ? Buffer.concat([shadowed, suffix]) : suffix;
      } else if (stage.redirect.append) {
        const committed = await this.#committedReadMaybe(path);
        if (committed !== null) {
          data = Buffer.concat([committed, suffix]);
          if (this.#client.capabilities().revision_chain === "full") {
            base = (await this.#client.stat(path)).current_revision_id;
          }
        }
      }
      await this.#client.stagingWrite(this.#sessionOrThrow().id, path, data, {
        mimeType: "text/plain",
        ...(base === null ? {} : { baseRevisionId: base }),
      });
      this.#shadow.set(path, data);
      return { stdout: Buffer.alloc(0) };
    }
    let data = suffix;
    let baseRevisionId: string | null = null;
    if (stage.redirect.append) {
      try {
        const stat = await this.#client.stat(path);
        const existing = (await this.#client.read(path)).data;
        data = Buffer.concat([existing, suffix]);
        baseRevisionId =
          this.#client.capabilities().revision_chain === "full"
            ? stat.current_revision_id
            : null;
      } catch (error) {
        if (!(error instanceof HoltFsError) || error.code !== "not_found") {
          throw error;
        }
      }
    }
    await this.#client.write(path, data, {
      mimeType: "text/plain",
      ...(baseRevisionId === null ? {} : { baseRevisionId }),
    });
    return { stdout: Buffer.alloc(0) };
  }

  async #mkdir(args: readonly string[]): Promise<{ stdout: Buffer }> {
    const { flags, rest } = parseFlags(args, new Set(["p"]), "mkdir");
    const paths = rest[0] === "--" ? rest.slice(1) : rest;
    if (paths.length === 0) {
      throw argumentError("mkdir", "at least one path is required");
    }
    for (const raw of paths) {
      await this.#mkdirRequired(validateWorkspacePath(raw), flags.has("p"));
    }
    return { stdout: Buffer.alloc(0) };
  }

  async #mkdirRequired(path: string, parents: boolean): Promise<void> {
    if (this.#writeMode === "staging") {
      await this.#client.stagingMkdir(this.#sessionOrThrow().id, path, parents);
    } else {
      await this.#client.mkdir(path, parents);
    }
    this.#shadow.delete(path);
  }

  async #mv(args: readonly string[]): Promise<{ stdout: Buffer }> {
    const rest = args[0] === "--" ? args.slice(1) : args;
    if (rest.length !== 2) {
      throw argumentError("mv", "expects a source and a destination");
    }
    const source = validateWorkspacePath(rest[0] ?? "");
    const destination = validateWorkspacePath(rest[1] ?? "");
    await this.#move(source, destination);
    if (this.#writeMode === "staging") {
      const shadowed = this.#shadow.get(source);
      if (shadowed !== undefined) {
        this.#shadow.delete(source);
        this.#shadow.set(destination, shadowed);
      }
    }
    return { stdout: Buffer.alloc(0) };
  }

  async #cp(args: readonly string[]): Promise<{ stdout: Buffer }> {
    const rest = args[0] === "--" ? args.slice(1) : args;
    if (rest.length !== 2) {
      throw argumentError("cp", "expects a source and a destination");
    }
    const source = validateWorkspacePath(rest[0] ?? "");
    const destination = validateWorkspacePath(rest[1] ?? "");
    const data = await this.#effectiveRead(source);
    await this.#write(destination, data);
    if (this.#writeMode === "staging") {
      this.#shadow.set(destination, data);
    }
    return { stdout: Buffer.alloc(0) };
  }

  async #rm(args: readonly string[]): Promise<{ stdout: Buffer }> {
    const { flags, rest } = parseFlags(args, new Set(["r"]), "rm");
    const paths = rest[0] === "--" ? rest.slice(1) : rest;
    if (paths.length === 0) {
      throw argumentError("rm", "at least one path is required");
    }
    for (const raw of paths) {
      const path = validateWorkspacePath(raw);
      await this.#remove(path, flags.has("r"));
      if (this.#writeMode === "staging") {
        this.#shadow.delete(path);
      }
    }
    return { stdout: Buffer.alloc(0) };
  }

  async #restore(args: readonly string[]): Promise<{ stdout: Buffer }> {
    const paths = args[0] === "--" ? args.slice(1) : args;
    if (paths.length === 0) {
      throw argumentError("restore", "at least one path is required");
    }
    for (const raw of paths) {
      await this.#restorePath(validateWorkspacePath(raw));
    }
    return { stdout: Buffer.alloc(0) };
  }

  async #log(args: readonly string[]): Promise<{ stdout: Buffer }> {
    let last = 100;
    let path: string | null = null;
    for (let index = 0; index < args.length; index += 1) {
      const argument = args[index] ?? "";
      if (argument === "--last") {
        last = Number(args[index + 1]);
        if (!Number.isInteger(last) || last <= 0) {
          throw argumentError("log", "--last expects a positive integer");
        }
        index += 1;
      } else if (argument === "--") {
        continue;
      } else if (argument.startsWith("-")) {
        throw argumentError("log", `unknown option \`${argument}\``);
      } else {
        path = argument;
      }
    }
    const entries = await this.#client.log(
      path === null ? undefined : validateWorkspacePath(path),
      { limit: last },
    );
    return { stdout: Buffer.from(`${JSON.stringify(entries)}\n`, "utf8") };
  }

  async #undo(args: readonly string[]): Promise<{ stdout: Buffer }> {
    if (this.#writeMode === "staging") {
      throw new HoltFsError({
        code: "unsupported",
        message: "undo cannot be staged",
        hint: "commit or abort the staging session and run undo in direct mode",
        path: null,
        constraint: "write_mode_staging",
        retryable: false,
      });
    }
    let toSavepoint: string | null = null;
    let onConflict = "skip";
    let path: string | null = null;
    let revision: string | null = null;
    const positional: string[] = [];
    for (let index = 0; index < args.length; index += 1) {
      const argument = args[index] ?? "";
      if (argument === "--to") {
        toSavepoint = args[index + 1] ?? null;
        if (toSavepoint === null) {
          throw argumentError("undo", "--to expects a savepoint JSON token");
        }
        index += 1;
      } else if (argument === "--on-conflict") {
        const value = args[index + 1] ?? "";
        if (value !== "skip" && value !== "abort") {
          throw argumentError("undo", "--on-conflict expects skip or abort");
        }
        onConflict = value;
        index += 1;
      } else if (argument === "--") {
        continue;
      } else {
        positional.push(argument);
      }
    }
    if (toSavepoint !== null) {
      const savepoint = parseSavepoint(toSavepoint);
      const report = await this.#client.undoTo(savepoint, {
        onConflict: onConflict as "skip" | "abort",
      });
      return { stdout: Buffer.from(`${JSON.stringify(report)}\n`, "utf8") };
    }
    if (positional.length !== 2) {
      throw argumentError("undo", "use `undo -- <path> <revision-id>` or `undo --to <json>`");
    }
    path = positional[0] ?? null;
    revision = positional[1] ?? null;
    if (path === null || revision === null) {
      throw argumentError("undo", "both a path and a revision id are required");
    }
    const result = await this.#client.undo(validateWorkspacePath(path), revision);
    return { stdout: Buffer.from(`${JSON.stringify(result)}\n`, "utf8") };
  }

  async #edit(args: readonly string[]): Promise<{ stdout: Buffer }> {
    const rest = args[0] === "--" ? args.slice(1) : args;
    if (rest.length !== 3) {
      throw argumentError("edit", "expects <path> <old> <new>");
    }
    const path = validateWorkspacePath(rest[0] ?? "");
    const oldText = rest[1] ?? "";
    const newText = rest[2] ?? "";
    let result: unknown;
    if (this.#writeMode === "staging") {
      const shadowed = this.#shadow.get(path);
      if (shadowed !== undefined) {
        // A prior staged echo already shadowed this path; stage a follow-up write
        // computed from the shadow instead of reading the (uncommitted) tree.
        const text = shadowed.toString("utf8");
        const matches = countMatches(text, oldText);
        if (matches === 0) {
          throw new HoltFsError({
            code: "not_found",
            message: `pattern not found in ${path}`,
            hint: "re-read the staged content",
            path,
            constraint: "edit_pattern",
            retryable: false,
          });
        }
        if (matches > 1) {
          throw new HoltFsError({
            code: "conflict",
            message: `pattern is not unique in ${path} (${matches} matches)`,
            hint: "include more surrounding context to disambiguate",
            path,
            constraint: "edit_pattern",
            retryable: false,
          });
        }
        const updated = Buffer.from(text.replace(oldText, newText), "utf8");
        result = await this.#client.stagingWrite(
          this.#sessionOrThrow().id,
          path,
          updated,
          {},
        );
        this.#shadow.set(path, updated);
      } else {
        result = await this.#client.stagingEdit(
          this.#sessionOrThrow().id,
          path,
          oldText,
          newText,
          {},
        );
        const current = await this.#readMaybe(path);
        if (current !== null) {
          const text = current.toString("utf8");
          this.#shadow.set(path, Buffer.from(text.replace(oldText, newText), "utf8"));
        }
      }
    } else {
      result = await this.#client.edit(path, oldText, newText);
    }
    return { stdout: Buffer.from(`${JSON.stringify(result)}\n`, "utf8") };
  }

  async #diff(args: readonly string[]): Promise<{ stdout: Buffer }> {
    let revA: string | null = null;
    let revB: string | null = null;
    const rest: string[] = [];
    for (let index = 0; index < args.length; index += 1) {
      const argument = args[index] ?? "";
      if (argument === "--rev") {
        revA = args[index + 1] ?? null;
        revB = args[index + 2] ?? null;
        if (revA === null || revB === null) {
          throw argumentError("diff", "--rev expects two revision ids");
        }
        index += 2;
      } else if (argument === "--") {
        continue;
      } else if (argument.startsWith("-")) {
        throw argumentError("diff", `unknown option \`${argument}\``);
      } else {
        rest.push(argument);
      }
    }
    if (revA !== null && revB !== null) {
      if (rest.length !== 1) {
        throw argumentError("diff", "--rev form expects exactly one path");
      }
      const path = validateWorkspacePath(rest[0] ?? "");
      const left = await this.#client.readRevisionContent(revA);
      const right = await this.#client.readRevisionContent(revB);
      return {
        stdout: Buffer.from(
          unifiedDiff(
            `${path}@${revA}`,
            splitLines(left.toString("utf8")),
            `${path}@${revB}`,
            splitLines(right.toString("utf8")),
          ),
          "utf8",
        ),
      };
    }
    if (rest.length === 0) {
      throw argumentError("diff", "a path is required");
    }
    const leftPath = validateWorkspacePath(rest[0] ?? "");
    const rightPath = rest.length > 1 ? validateWorkspacePath(rest[1] ?? "") : leftPath;
    const left =
      (rest.length > 1
        ? await this.#readMaybe(leftPath)
        : await this.#committedReadMaybe(leftPath)) ?? Buffer.alloc(0);
    const right =
      rest.length > 1
        ? ((await this.#readMaybe(rightPath)) ?? Buffer.alloc(0))
        : (this.#shadow.get(leftPath) ?? left);
    return {
      stdout: Buffer.from(
        unifiedDiff(leftPath, splitLines(left.toString("utf8")), rightPath, splitLines(right.toString("utf8"))),
        "utf8",
      ),
    };
  }

  async #savepoint(): Promise<{ stdout: Buffer }> {
    const savepoint = await this.#client.savepoint();
    return { stdout: Buffer.from(`${JSON.stringify(savepoint)}\n`, "utf8") };
  }
}

function countMatches(haystack: string, needle: string): number {
  if (needle.length === 0) return 0;
  let count = 0;
  let index = haystack.indexOf(needle);
  while (index !== -1) {
    count += 1;
    index = haystack.indexOf(needle, index + needle.length);
  }
  return count;
}

function isWriteStage(stage: Stage): boolean {
  return stage.redirect !== undefined || WRITE_COMMANDS.has(stage.argv[0] ?? "");
}

function normalizeOutcome(result: CommandResult | string): {
  stdout: Buffer;
  stderr?: string;
  exitCode?: number;
} {
  if (typeof result === "string") {
    return { stdout: Buffer.from(result, "utf8") };
  }
  const stdout =
    typeof result.stdout === "string"
      ? Buffer.from(result.stdout, "utf8")
      : Buffer.from(result.stdout);
  return {
    stdout,
    ...(result.stderr === undefined ? {} : { stderr: result.stderr }),
    ...(result.exitCode === undefined ? {} : { exitCode: result.exitCode }),
  };
}

function parseSavepoint(value: string): Savepoint {
  let parsed: unknown;
  try {
    parsed = JSON.parse(value);
  } catch {
    throw argumentError("undo", "--to expects a savepoint JSON token");
  }
  if (
    typeof parsed !== "object" ||
    parsed === null ||
    typeof (parsed as Savepoint).workspace !== "string" ||
    typeof (parsed as Savepoint).watermark !== "string" ||
    typeof (parsed as Savepoint).created_at !== "string"
  ) {
    throw argumentError("undo", "--to expects {workspace, watermark, created_at}");
  }
  return parsed as Savepoint;
}

/** Useful for tests and prompt generation. */
export function builtinNames(): readonly string[] {
  return [...BUILTIN_NAMES];
}

export { BUILTIN_DESCRIPTIONS };
