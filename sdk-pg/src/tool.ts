/** Ready-to-wire Agent tool factory for {@link HoltFsBash}. */

import type { HoltFsBash, WriteMode } from "./bash.js";

export interface HoltfsBashToolOptions {
  readonly name?: string;
  readonly description?: string;
  readonly maxOutputChars?: number;
  readonly maxOutputTokens?: number;
  readonly extraPrompt?: string;
}

export interface HoltfsBashToolResult {
  readonly exitCode: number;
  readonly stdout: string;
  readonly stderr: string;
  readonly truncated: boolean;
  readonly writeMode: WriteMode;
  readonly outputChars: number;
}

export interface HoltfsBashTool {
  readonly name: string;
  readonly description: string;
  readonly inputSchema: Record<string, unknown>;
  /** Legacy Vercel AI SDK v4 field. */
  readonly parameters: Record<string, unknown>;
  /** Standard OpenAI/Anthropic JSON Schema envelope. */
  readonly jsonSchema: Record<string, unknown>;
  execute(input: { readonly command: string } | string): Promise<HoltfsBashToolResult>;
}

const INPUT_SCHEMA = Object.freeze({
  type: "object",
  properties: {
    command: {
      type: "string",
      description:
        "Restricted shell source. Absolute workspace paths only; writes are whole-file, append, soft-delete, or move.",
    },
  },
  required: ["command"],
  additionalProperties: false,
});

function safeSlice(text: string, limit: number): string {
  if (limit <= 0) return "";
  const points = Array.from(text);
  if (points.length <= limit) return text;
  return points.slice(0, limit).join("");
}

function writeModeGuidance(mode: WriteMode): string {
  switch (mode) {
    case "readonly":
      return "Write commands are DISABLED. Read, search, diff, log, and savepoint only.";
    case "staging":
      return "Writes are staged and invisible to other readers until the host commits the session. Finish the turn with a coherent staged change set.";
    case "direct":
      return "Writes land immediately (or in the host transaction when the client came from withTx). Use a savepoint before risky multi-file edits.";
  }
}

/** Build the system prompt embedded in the tool description. */
export function buildPrompt(bash: HoltFsBash, extra = ""): string {
  const commandLines = bash
    .commands()
    .map((command) => `- ${command.name}: ${command.description}`)
    .join("\n");
  const extraBlock = extra.trim() === "" ? "" : `\nHost additions:\n${extra.trim()}\n`;
  return [
    "HoltFS workspace shell. Files live in PostgreSQL with an audit log; external bytes live in object storage.",
    "",
    `Write mode: ${bash.writeMode}. ${writeModeGuidance(bash.writeMode)}`,
    "",
    "Hard rules:",
    "1. Only these writes exist: whole-file overwrite, append, soft delete (recoverable), move, mkdir, restore.",
    "2. Paths are workspace-absolute; `..`, `.`, NUL and control characters are rejected.",
    "3. Errors are one JSON object with code/message/hint/path/constraint/retryable. Read `code`, follow `hint`; retry only when `retryable` is true.",
    "4. `rm` is a soft delete; `restore` brings it back. `undo` appends history instead of rewriting it.",
    "5. No external process, no command substitution, no `$VAR` expansion, no stderr/stdin redirection. Only `echo > path` and `echo >> path`.",
    "",
    "Commands:",
    commandLines,
    extraBlock,
    "Self-healing mnemonic: not_found → list the parent; already_exists → pick another name; conflict → re-read before retrying; unsupported → change the operation, not the retry.",
  ].join("\n");
}

/**
 * Create a Tool object compatible with the Vercel AI SDK (v4 `parameters`,
 * v5/v6 `inputSchema`) and with standard JSON-Schema tool registries.
 */
export function createHoltfsBashTool(
  bash: HoltFsBash,
  options: HoltfsBashToolOptions = {},
): HoltfsBashTool {
  const maxOutputChars =
    options.maxOutputChars ??
    (options.maxOutputTokens === undefined ? 16_000 : Math.max(1, options.maxOutputTokens) * 4);
  const maxOutputTokens = Math.ceil(maxOutputChars / 4);
  const name = options.name ?? "holtfs_bash";
  const prompt = buildPrompt(bash, options.extraPrompt ?? "");
  const description =
    options.description === undefined
      ? `${prompt}\n\nOutput budget: at most ${maxOutputChars} characters (~${maxOutputTokens} tokens).`
      : `${options.description}\n\n${prompt}`;

  return {
    name,
    description,
    inputSchema: INPUT_SCHEMA as Record<string, unknown>,
    parameters: INPUT_SCHEMA as Record<string, unknown>,
    jsonSchema: INPUT_SCHEMA as Record<string, unknown>,
    async execute(input) {
      const command = typeof input === "string" ? input : input.command;
      if (typeof command !== "string" || command.length === 0) {
        return {
          exitCode: 1,
          stdout: "",
          stderr: `${JSON.stringify({
            code: "invalid_input",
            message: "command must be a non-empty string",
            hint: "pass {command: \"ls -l /\"}",
            path: null,
            constraint: "tool_input",
            retryable: false,
          })}\n`,
          truncated: false,
          writeMode: bash.writeMode,
          outputChars: 0,
        };
      }
      const result = await bash.execute(command);
      let stdout = result.stdout.toString("utf8");
      let stderr = result.stderr;
      let truncated = result.truncated;
      const marker = "\n[truncated: max_output_chars]\n";
      if (Array.from(stdout).length + Array.from(stderr).length > maxOutputChars) {
        truncated = true;
        const allowance = maxOutputChars - Array.from(marker).length;
        if (Array.from(stderr).length > allowance) {
          stderr = safeSlice(stderr, Math.max(0, allowance));
        }
        const stdoutBudget = Math.max(0, allowance - Array.from(stderr).length);
        stdout = safeSlice(stdout, stdoutBudget);
        stderr += marker;
      }
      const outputChars = Array.from(stdout).length + Array.from(stderr).length;
      return {
        exitCode: result.exitCode,
        stdout,
        stderr,
        truncated,
        writeMode: result.writeMode,
        outputChars,
      };
    },
  };
}
