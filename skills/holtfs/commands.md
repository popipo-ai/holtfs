# HoltFS shell commands

A deliberately small, Unix-aligned subset. All 18 commands run inside the workspace; nothing executes external programs.

**Grammar**: single/double quotes and backslash escapes; `;` (sequence), `&&` / `||` (short-circuit), `|` (pipe); a single `>` / `>>` redirect **only on `echo`**. Everything else is rejected with `unsupported_syntax` and a hint (see the rejection list below).

**Conventions**: every command accepts `--` to stop flag parsing (use it for paths starting with `-`). `grep` with no match exits status 1 with empty stderr. Pipeline output (and total output per command string) is bounded by `max_output_bytes`.

## Browse

| Command | Flags | Behavior |
|---|---|---|
| `ls` [--] [path] | `-l` long (type/size/RFC3339/path columns), `-R` recursive | stable sort; defaults to `/` |
| `tree` [--] [path] | — | indented tree of the subtree |
| `stat` -- path | — | kind, size, mime, current revision id, integrity/ownership |
| `find` [path] [-name glob] [-type f\|d] | — | recursive under `path`; glob is basename-only: `*` any chars, `?` one char, case-sensitive |

## Read

| Command | Flags | Behavior |
|---|---|---|
| `cat` -- path... | — | raw bytes (binary-safe) |
| `head` / `tail` [-n N] [--] [path] | `-n N` (separated form) | with pipeline stdin, reads stdin instead of the path |
| `wc` [--] [path] | `-c` bytes / `-l` lines / `-w` words | same stdin rule |
| `url` [--ttl SEC] -- path | — | presigned download URL for external content; inline content or presign-less backends return a structured error |

## Search

| Command | Flags | Behavior |
|---|---|---|
| `grep` [-rni] [--] pattern [path] | `-r` recursive, `-n` line numbers (`path:line:text`), `-i` ASCII case fold | substring match (no regex); as a single command it is pushed down to SQL; in a pipeline later stages run in bounded memory |

## Write (only these four verbs exist)

| Command | Behavior |
|---|---|
| `echo` [--] text... | prints text; `> path` overwrites the whole file, `>> path` appends (checked read + concat + CAS write). Redirect targets must be absolute workspace paths |
| `mkdir` [-p] -- path... | `-p` creates parents |
| `mv` -- src dst | move/rename; node identity is preserved |
| `cp` -- src dst | whole-file copy (files only) |
| `rm` [-r] -- path... | **soft delete** — recoverable with `restore`; `-r` for directories |
| `restore` -- path... | undo a soft delete (restores the same delete batch) |

## History

| Command | Behavior |
|---|---|
| `log` [--last N] [--] [path] | operation log, newest first; machine-readable UUIDs |
| `undo` -- path revision-id | append a new revision pointing at the old content (never rewrites history) |

**On a current_only workspace** (bound layout without a revision chain — check
`capabilities()` first): `undo` returns structured `unsupported` (there is no history
to return to); `log` keeps working unchanged — the audit log is unaffected by the
profile. Also note `echo >>`/`edit` there never carry a CAS base: appends and edits
overwrite the current content with last-writer-wins semantics, so two agents writing
the same file concurrently can lose one update. If that matters, the task belongs on a
`full` profile workspace.

## Rejected syntax (will never work — do not retry)

`&` background, `!`, `time`, command substitution `$(...)`/backticks, parameter/arithmetic expansion (`$VAR`, `$((...))`), tilde/brace expansion, here-docs/here-strings, process substitution, assignments, fd/stdin/stderr redirects (`<`, `2>`, `>&`, `>|`), compound commands (`if`/`for`/`{...}`/functions). The error tells you what to write instead.

## Examples

```sh
mkdir -p -- /notes && echo "first draft" > /notes/a.md
cat -- /notes/a.md | grep -n draft
find /notes -name '*.md'
log --last 5 -- /notes/a.md
undo -- /notes/a.md 0198c511-4328-7a41-8ea2-cb554956d245
```

## `@holtfs/pg` TypeScript Virtual Bash extensions

The zero-FFI TypeScript client ships its own programmable virtual Bash. It
implements the **same 18 built-in commands** documented above (same restricted
grammar, same whole-file write semantics) and adds three new command names
(`edit`, `diff`, `savepoint`), the session form `undo --to`, write modes, and
host command registration. These extensions are **not**
part of the Rust `holtfs-sh` `CommandRegistry`; they exist only in
`HoltFsBash` from `@holtfs/pg`.

- `edit -- <path> <old> <new>` — replace exactly one literal fragment. On
  inline text it calls the single-RTT kernel `op_edit_text`; zero matches is
  `not_found`, multiple matches is `conflict`, external content falls back to
  read + unique replace + overwrite.
- `diff [--rev <revA> <revB>] [--] <pathA> [pathB]` — unified line diff of two
  files, or of two revisions of one file. In `staging` mode a single-path diff
  shows the committed content against the staged shadow.
- `savepoint` — print the serializable savepoint token as JSON.
- `undo --to <savepoint-json> [--on-conflict skip|abort]` — session-level
  compensation; the single-file form `undo -- <path> <revision-id>` remains.

Write modes (`HoltFsBash({ writeMode })`):

- `direct` — writes land immediately, or inside the host transaction when the
  client came from `withTx`.
- `staging` — writes become staged operations in an automatically opened
  `StagingSession`. Other readers cannot see them. The host calls
  `bash.commitStaging()` to publish atomically or `bash.abortStaging()` to
  discard; `bash.stagingInfo()` reports the session.
- `readonly` — every write (`echo >`/`>>`, `mkdir`, `mv`, `cp`, `rm`,
  `restore`, `edit`, `undo`) is refused with structured `unsupported`
  (`constraint: write_mode_readonly`) before any database access.

Host commands: `bash.registerCommand(name, { description, execute })` registers
a business command that participates in `;`, `&&`, `||`, and Unix pipelines. The
handler receives `{ args, stdin, client, writeMode }` and returns
`{ stdout, stderr?, exitCode? }` or a string. Built-in command names and shell
keywords are reserved.

Staged visibility: in `staging` mode the Bash `cat` and single-path `diff`
commands see the in-memory staged shadow, while `ls`/`find`/`grep` and all
external readers see only committed state. The host commits or aborts the
session; nothing is half-visible in the database.

Tool wrapper: `createHoltfsBashTool(bash, options?)` returns an object with
`description`, `inputSchema`, `parameters`, `jsonSchema`, and `execute`. The
description embeds a condensed copy of this skill (current write mode, hard
rules, command list, error mnemonic); output is bounded by `maxOutputChars`
(default 16000, ~4000 tokens) and the result reports `truncated`,
`writeMode`, and `outputChars`.
