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
