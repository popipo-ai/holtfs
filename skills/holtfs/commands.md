# HoltFS shell commands

A deliberately small, Unix-aligned subset. Commands run only inside the workspace; nothing executes external programs. The reference between the markers is generated from the same `CommandSpec` values used by `CommandRegistry` and `help --json`; do not edit it by hand.

At runtime, use `help` for a human summary, `help <command>` for one command, or `help --json` for the versioned machine contract. A registered command can still require a runtime capability: inspect `runtime_requirements`, query workspace capabilities when available, and treat the structured execution error as final truth.

<!-- BEGIN GENERATED: holtfs-command-catalog -->

Catalog: `holtfs.shell.rust-l2` · surface `1.0` · schema 1 · fingerprint `sha256:6ce06f6e3085d47e585a4aa6c32fcbce879c9cd2e6d80629070ec752199683c1`

## Supported grammar

- Quoting: `single_quotes`, `double_quotes`, `backslash_escape`.
- Composition: `;`, `&&`, `||`, `|`.
- Option terminator: `--`.
- Unsupported syntax fails with `unsupported_syntax`.
- Bounded by: `max_source_bytes`, `max_command_count`, `max_pipe_stages`, `max_output_bytes`.
- `>` is accepted only for `echo` and performs `whole_file_overwrite`.
- `>>` is accepted only for `echo` and performs `checked_append`.

## Commands

### Browse

#### `ls`

```sh
ls [-lR] [--] [path]
```

list directory children in stable lexical order

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `never`

| Option | Value | Meaning |
|---|---|---|
| `-l` | — | print type, size, modification time, and path |
| `-R` | — | list descendants recursively |

Exit statuses: `0` success.

Examples:

```sh
ls -l -- /notes
```

list one directory with metadata.

#### `stat`

```sh
stat -- path
```

print stable metadata for one node

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `never`

Exit statuses: `0` success.

Examples:

```sh
stat -- /notes/a.md
```

inspect one file without reading its content.

#### `tree`

```sh
tree [--] [path]
```

render an indented subtree

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `never`

Exit statuses: `0` success.

Examples:

```sh
tree -- /notes
```

show the notes subtree.

### Read

#### `cat`

```sh
cat [--] [path...]
```

concatenate file bytes or pipeline input

- stdin: `fallback_when_path_absent`
- stdout: `bytes`
- mutation: `never`

Exit statuses: `0` success.

Examples:

```sh
cat -- /notes/a.md
```

read one workspace file as raw bytes.

#### `head`

```sh
head [-n N] [--] [path]
```

return the first lines of a file or pipeline input

- stdin: `fallback_when_path_absent`
- stdout: `bytes`
- mutation: `never`

| Option | Value | Meaning |
|---|---|---|
| `-n` | `N` | positive number of lines; defaults to 10 |

Exit statuses: `0` success.

Examples:

```sh
head -n 5 -- /notes/a.md
```

read the first five lines.

#### `tail`

```sh
tail [-n N] [--] [path]
```

return the last lines of a file or pipeline input

- stdin: `fallback_when_path_absent`
- stdout: `bytes`
- mutation: `never`

| Option | Value | Meaning |
|---|---|---|
| `-n` | `N` | positive number of lines; defaults to 10 |

Exit statuses: `0` success.

Examples:

```sh
tail -n 5 -- /notes/a.md
```

read the last five lines.

#### `url`

```sh
url [--ttl SEC] -- path
```

create a presigned download URL for externally stored content

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `never`
- runtime requirements: `storage.presign_get`

| Option | Value | Meaning |
|---|---|---|
| `--ttl` | `SEC` | positive URL lifetime in seconds; defaults to 300 |

Exit statuses: `0` success.

Examples:

```sh
url --ttl 60 -- /assets/report.pdf
```

create a one-minute download URL.

#### `wc`

```sh
wc [-c|-l|-w] [--] [path]
```

count bytes, lines, or ASCII-delimited words

- stdin: `fallback_when_path_absent`
- stdout: `utf8_text`
- mutation: `never`

| Option | Value | Meaning |
|---|---|---|
| `-c` | — | print byte count |
| `-l` | — | print newline count |
| `-w` | — | print ASCII-delimited word count |

Exit statuses: `0` success.

Examples:

```sh
wc -l -- /notes/a.md
```

count lines in one file.

### Search

#### `find`

```sh
find [path] [-name GLOB] [-type f|d]
```

find descendants by basename glob and node kind

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `never`

| Option | Value | Meaning |
|---|---|---|
| `-name` | `GLOB` | case-sensitive basename glob using * and ? |
| `-type` | `f|d` | restrict results to files or directories |

Exit statuses: `0` success.

Examples:

```sh
find /notes -name '*.md' -type f
```

find Markdown files under notes.

#### `grep`

```sh
grep [-rni] [--] pattern [path]
```

find a non-empty literal byte substring in content

- stdin: `fallback_when_path_absent`
- stdout: `utf8_text`
- mutation: `never`

| Option | Value | Meaning |
|---|---|---|
| `-r` | — | accepted for Unix compatibility; workspace search is recursive |
| `-n` | — | include one-based line numbers |
| `-i` | — | compare ASCII letters without case |

Exit statuses: `0` success; `1` no match; stderr remains empty.

Examples:

```sh
grep -rn -- draft /notes
```

recursively find draft with line numbers.

### Write

#### `cp`

```sh
cp -- source destination
```

copy one complete file into a new revision

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `always`

Exit statuses: `0` success.

Examples:

```sh
cp -- /notes/a.md /notes/a-copy.md
```

copy one whole file.

#### `echo`

```sh
echo [--] [text...]
```

print text; an allowed redirect overwrites or appends a whole file

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `syntax_dependent` (`echo ... > path`, `echo ... >> path`)

Exit statuses: `0` success.

Examples:

```sh
echo draft > /notes/a.md
```

overwrite a whole file with one text line.

#### `mkdir`

```sh
mkdir [-p] -- path...
```

create one or more directories

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `always`

| Option | Value | Meaning |
|---|---|---|
| `-p` | — | create missing parent directories |

Exit statuses: `0` success.

Examples:

```sh
mkdir -p -- /notes/drafts
```

create a directory and missing parents.

#### `mv`

```sh
mv -- source destination
```

move or rename one node while preserving identity

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `always`

Exit statuses: `0` success.

Examples:

```sh
mv -- /notes/a.md /notes/archive/a.md
```

move one node to a new absolute path.

#### `restore`

```sh
restore -- path...
```

restore nodes from their soft-delete batch

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `always`

Exit statuses: `0` success.

Examples:

```sh
restore -- /notes/drafts
```

restore a recoverably deleted subtree.

#### `rm`

```sh
rm [-r] -- path...
```

soft-delete files or directory subtrees

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `always`

| Option | Value | Meaning |
|---|---|---|
| `-r` | — | allow recursive directory deletion |

Exit statuses: `0` success.

Examples:

```sh
rm -r -- /notes/drafts
```

soft-delete a directory subtree.

### History

#### `log`

```sh
log [--last N] [--] [path]
```

print newest-first append-only operation history

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `never`

| Option | Value | Meaning |
|---|---|---|
| `--last` | `N` | positive maximum result count; defaults to 20 |

Exit statuses: `0` success.

Examples:

```sh
log --last 5 -- /notes/a.md
```

show the five newest operations for one path.

#### `undo`

```sh
undo -- path revision-id
```

append a revision that restores earlier immutable content

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `always`

Exit statuses: `0` success.

Examples:

```sh
undo -- /notes/a.md 0198c511-4328-7a41-8ea2-cb554956d245
```

restore an earlier revision without rewriting history.

### Discovery

#### `help`

```sh
help [--json] [command]
```

describe the registered Rust L2 command surface

- stdin: `ignored`
- stdout: `utf8_text`
- mutation: `never`

| Option | Value | Meaning |
|---|---|---|
| `--json` | — | emit canonical machine-readable JSON |

Exit statuses: `0` success.

Examples:

```sh
help
```

list commands for a human reader.

```sh
help --json grep
```

inspect one command as JSON.
<!-- END GENERATED: holtfs-command-catalog -->

## Rejected syntax

Anything outside the generated grammar whitelist is rejected with `unsupported_syntax`; do not retry it in another spelling. This includes `&` background execution, `!`, `time`, command substitution (`$(...)` or backticks), parameter/arithmetic expansion (`$VAR`, `$((...))`), tilde/brace expansion, here-docs/here-strings, process substitution, assignments, fd/stdin/stderr redirects (`<`, `2>`, `>&`, `>|`), and compound commands (`if`, `for`, `{...}`, functions).

Errors are one structured JSON line on stderr. Read `code` first, follow `hint`, then consult [errors.md](errors.md). Output and total source execution remain bounded; `quota_exceeded` is an honest failure, never a silently truncated success.
