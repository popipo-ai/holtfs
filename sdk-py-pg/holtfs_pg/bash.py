"""End-to-end programmable virtual Bash over a HoltFS workspace."""

from __future__ import annotations

import inspect
import json
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import Any, cast

from .client import HoltFsPgClient, WriteOptions
from .errors import FsErrorFields, HoltFsError, map_pg_error
from .types import Savepoint, WriteMode
from .validate import validate_workspace_path

BUILTIN_NAMES: tuple[str, ...] = (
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
)

_RESERVED_NAMES: frozenset[str] = frozenset(
    {
        *BUILTIN_NAMES,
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
    }
)

_WRITE_COMMANDS: frozenset[str] = frozenset(
    {"mkdir", "mv", "cp", "rm", "restore", "edit", "undo"}
)

BUILTIN_DESCRIPTIONS: dict[str, str] = {
    "ls": "list a directory (-l long, -R recursive)",
    "tree": "print the subtree under a path",
    "stat": "show type/size/mime/revision for one path",
    "find": "find entries by basename glob (-name, -type f|d)",
    "cat": "print file contents",
    "head": "print the first lines (-n N)",
    "tail": "print the last lines (-n N)",
    "wc": "count lines/words/bytes (-l, -w, -c)",
    "url": "presigned GET URL for external content (--ttl SEC)",
    "grep": "substring search (-r, -n, -i); reads stdin in a pipeline",
    "echo": "print text; `> path` overwrites and `>> path` appends",
    "mkdir": "create a directory (-p parents)",
    "mv": "move or rename",
    "cp": "copy one file's content",
    "rm": "soft-delete (-r recursive; recoverable with restore)",
    "restore": "restore a soft-deleted node",
    "log": "read the operation log (--last N)",
    "undo": "undo one file to a revision id",
    "edit": "replace one exact text fragment in a file",
    "diff": "unified line diff (two paths or --rev A B one path)",
    "savepoint": "print a session savepoint token",
}


class _SyntaxRefusal(HoltFsError):
    def __init__(self, message: str, hint: str) -> None:
        super().__init__(
            FsErrorFields(
                code="unsupported_syntax",
                message=message,
                hint=hint,
                path=None,
                constraint="shell_syntax",
                retryable=False,
            )
        )


def _argument_error(command: str, message: str) -> HoltFsError:
    return HoltFsError(
        FsErrorFields(
            code="invalid_input",
            message=f"{command}: {message}",
            hint=None,
            path=None,
            constraint="shell_argument",
            retryable=False,
        )
    )


def _as_holtfs_error(error: BaseException) -> HoltFsError:
    if isinstance(error, HoltFsError):
        return error
    return map_pg_error("bash", error)


def _shell_error(error: HoltFsError) -> str:
    return error.to_json_line()


@dataclass(frozen=True, slots=True)
class CommandResult:
    stdout: str | bytes
    stderr: str | None = None
    exit_code: int | None = None


@dataclass(frozen=True, slots=True)
class CommandContext:
    args: list[str]
    stdin: bytes
    client: HoltFsPgClient
    write_mode: WriteMode


CommandHandler = Callable[[CommandContext], "CommandResult | str | Awaitable[CommandResult | str]"]


@dataclass(frozen=True, slots=True)
class CommandInfo:
    name: str
    description: str


@dataclass(frozen=True, slots=True)
class BashResult:
    exit_code: int
    stdout: bytes
    stderr: str
    truncated: bool
    write_mode: WriteMode


@dataclass(slots=True)
class _Redirect:
    path: str
    append: bool


@dataclass(slots=True)
class _Stage:
    argv: list[str]
    redirect: _Redirect | None = None


@dataclass(slots=True)
class _Job:
    stages: list[_Stage]
    next: str | None


@dataclass(frozen=True, slots=True)
class _Token:
    kind: str
    value: str


@dataclass(slots=True)
class _Outcome:
    stdout: bytes
    stderr: str | None = None
    exit_code: int | None = None


@dataclass(slots=True)
class _CustomCommand:
    description: str
    handler: CommandHandler


@dataclass(slots=True)
class _UnifiedLine:
    kind: str
    text: str


def _tokenize(source: str) -> list[_Token]:
    tokens: list[_Token] = []
    current: list[str] = []
    in_word = False
    index = 0

    def push_word() -> None:
        nonlocal in_word
        if in_word:
            tokens.append(_Token("word", "".join(current)))
            current.clear()
            in_word = False

    def push_op(value: str) -> None:
        push_word()
        tokens.append(_Token("op", value))

    length = len(source)
    while index < length:
        char = source[index]
        following = source[index + 1] if index + 1 < length else ""
        if char in {" ", "\t"}:
            push_word()
            index += 1
            continue
        if char == "\n":
            push_op(";")
            index += 1
            continue
        if char == "'":
            in_word = True
            index += 1
            closed = False
            while index < length:
                inner = source[index]
                if inner == "'":
                    closed = True
                    index += 1
                    break
                current.append(inner)
                index += 1
            if not closed:
                raise _SyntaxRefusal("unterminated single quote", "close the quoted string")
            continue
        if char == '"':
            in_word = True
            index += 1
            closed = False
            while index < length:
                inner = source[index]
                if inner == '"':
                    closed = True
                    index += 1
                    break
                if inner in {"$", "`"}:
                    raise _SyntaxRefusal(
                        "parameter and command expansion are outside the restricted grammar",
                        "write the literal value instead of `$VAR` or backticks",
                    )
                if inner == "\\":
                    escaped = source[index + 1] if index + 1 < length else ""
                    if escaped in {'"', "\\", "$", "`"}:
                        current.append(escaped)
                        index += 2
                        continue
                    current.append(inner)
                    index += 1
                    continue
                current.append(inner)
                index += 1
            if not closed:
                raise _SyntaxRefusal("unterminated double quote", "close the quoted string")
            continue
        if char == "\\":
            if index + 1 >= length:
                raise _SyntaxRefusal("trailing backslash", "remove the trailing escape")
            current.append(source[index + 1])
            in_word = True
            index += 2
            continue
        if char == "&" and following == "&":
            push_op("&&")
            index += 2
            continue
        if char == "|" and following == "|":
            push_op("||")
            index += 2
            continue
        if char == "|":
            push_op("|")
            index += 1
            continue
        if char == ";":
            push_op(";")
            index += 1
            continue
        if char == ">" and following == ">":
            push_op(">>")
            index += 2
            continue
        if char == ">":
            push_op(">")
            index += 1
            continue
        if char in {"$", "`"}:
            raise _SyntaxRefusal(
                "parameter and command expansion are outside the restricted grammar",
                "write literal text; `$VAR`, `$(...)` and backticks are rejected",
            )
        if char == "&":
            raise _SyntaxRefusal(
                "background execution is not supported",
                "run commands sequentially with `;`",
            )
        if char == "2" and following == ">":
            raise _SyntaxRefusal(
                "stderr redirection is not supported",
                "remove `2>`; errors always go to the structured stderr channel",
            )
        if char in {"<", "(", ")", "{", "}"}:
            raise _SyntaxRefusal(
                f"the character `{char}` is outside the restricted grammar",
                "use quoting, `;`, `&&`, `||`, `|`, and echo-only `>`/`>>`",
            )
        current.append(char)
        in_word = True
        index += 1
    push_word()
    return tokens


def _parse(source: str) -> list[_Job]:
    tokens = _tokenize(source)
    jobs: list[_Job] = []
    stages: list[_Stage] = []
    argv: list[str] = []
    redirect: _Redirect | None = None

    def finish_stage() -> None:
        nonlocal argv, redirect
        if not argv and redirect is None:
            return
        if not argv:
            raise _SyntaxRefusal("redirect without a command", "redirect only `echo` output")
        if redirect is not None and argv[0] != "echo":
            raise _SyntaxRefusal(
                "only `echo` supports `>` / `>>` redirection",
                "use `write`-style shell commands or the SDK for other mutations",
            )
        stages.append(_Stage(argv=argv, redirect=redirect))
        argv = []
        redirect = None

    def finish_job(next_connector: str | None) -> None:
        nonlocal stages
        finish_stage()
        if not stages:
            if next_connector is None:
                return
            raise _SyntaxRefusal("empty command", "remove the empty command")
        jobs.append(_Job(stages=stages, next=next_connector))
        stages = []

    def check_reserved(name: str) -> None:
        if name in _RESERVED_NAMES and name not in BUILTIN_NAMES:
            raise _SyntaxRefusal(
                f"compound/control keyword `{name}` is not supported",
                "use simple commands joined with `;`, `&&`, `||`, and `|`",
            )

    index = 0
    while index < len(tokens):
        token = tokens[index]
        if token.kind == "word":
            if not argv:
                check_reserved(token.value)
            argv.append(token.value)
            index += 1
            continue
        if token.value == "|":
            finish_stage()
        elif token.value == ";":
            finish_job(";")
        elif token.value == "&&":
            finish_job("&&")
        elif token.value == "||":
            finish_job("||")
        elif token.value in {">", ">>"}:
            if redirect is not None:
                raise _SyntaxRefusal(
                    "multiple redirects are not supported", "use one redirect"
                )
            if index + 1 >= len(tokens) or tokens[index + 1].kind != "word":
                raise _SyntaxRefusal("redirect is missing a path", "add an absolute path")
            redirect = _Redirect(path=tokens[index + 1].value, append=token.value == ">>")
            index += 2
            continue
        else:
            raise _SyntaxRefusal(
                f"unsupported operator `{token.value}`", "use the restricted grammar"
            )
        index += 1
    finish_job(None)
    return jobs


def _has_write(jobs: list[_Job]) -> bool:
    for job in jobs:
        for stage in job.stages:
            name = stage.argv[0] if stage.argv else ""
            if stage.redirect is not None or name in _WRITE_COMMANDS:
                return True
    return False


def _parse_flags(
    args: list[str], allowed: set[str], command: str
) -> tuple[set[str], list[str]]:
    flags: set[str] = set()
    rest: list[str] = []
    options = True
    for argument in args:
        if options and argument == "--":
            options = False
        elif options and argument.startswith("-") and argument != "-":
            letters = argument[1:]
            if not letters:
                raise _argument_error(command, "unknown option `-`")
            for letter in letters:
                if letter not in allowed:
                    raise _argument_error(command, f"unknown option `-{letter}`")
                flags.add(letter)
        else:
            rest.append(argument)
    return flags, rest


def _split_lines(text: str) -> list[str]:
    if text == "":
        return []
    lines = text.split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    return lines


def _count_matches(haystack: str, needle: str) -> int:
    if needle == "":
        return 0
    count = 0
    index = haystack.find(needle)
    while index != -1:
        count += 1
        index = haystack.find(needle, index + len(needle))
    return count


def _line_diff(left: list[str], right: list[str]) -> list[_UnifiedLine]:
    if len(left) * len(right) > 4_000_000:
        return [_UnifiedLine("delete", text) for text in left] + [
            _UnifiedLine("insert", text) for text in right
        ]
    rows = len(left) + 1
    columns = len(right) + 1
    table = [[0] * columns for _ in range(rows)]
    for i in range(len(left) - 1, -1, -1):
        for j in range(len(right) - 1, -1, -1):
            if left[i] == right[j]:
                table[i][j] = table[i + 1][j + 1] + 1
            else:
                table[i][j] = max(table[i + 1][j], table[i][j + 1])
    out: list[_UnifiedLine] = []
    i = 0
    j = 0
    while i < len(left) and j < len(right):
        if left[i] == right[j]:
            out.append(_UnifiedLine("equal", left[i]))
            i += 1
            j += 1
        elif table[i + 1][j] >= table[i][j + 1]:
            out.append(_UnifiedLine("delete", left[i]))
            i += 1
        else:
            out.append(_UnifiedLine("insert", right[j]))
            j += 1
    while i < len(left):
        out.append(_UnifiedLine("delete", left[i]))
        i += 1
    while j < len(right):
        out.append(_UnifiedLine("insert", right[j]))
        j += 1
    return out


def _unified_diff(
    left_label: str,
    left: list[str],
    right_label: str,
    right: list[str],
) -> str:
    pairs = _line_diff(left, right)
    out: list[str] = [f"--- {left_label}", f"+++ {right_label}"]
    hunks: list[dict[str, Any]] = []
    context: list[_UnifiedLine] = []
    left_line = 0
    right_line = 0
    current: dict[str, Any] | None = None

    def flush() -> None:
        nonlocal current
        if current is not None:
            hunks.append(current)
            current = None

    for pair in pairs:
        if pair.kind == "delete":
            if current is None:
                current = {
                    "start_left": max(1, left_line - len(context)),
                    "start_right": max(1, right_line - len(context)),
                    "lines": list(context),
                }
            else:
                cast(list[_UnifiedLine], current["lines"]).extend(context)
            context = []
            cast(list[_UnifiedLine], current["lines"]).append(pair)
            left_line += 1
        elif pair.kind == "insert":
            if current is None:
                current = {
                    "start_left": max(1, left_line - len(context)),
                    "start_right": max(1, right_line - len(context)),
                    "lines": list(context),
                }
            else:
                cast(list[_UnifiedLine], current["lines"]).extend(context)
            context = []
            cast(list[_UnifiedLine], current["lines"]).append(pair)
            right_line += 1
        else:
            context.append(pair)
            left_line += 1
            right_line += 1
            if len(context) > 6:
                first = context[0]
                if current is not None:
                    cast(list[_UnifiedLine], current["lines"]).append(first)
                flush()
                context = context[1:]
    if current is not None:
        cast(list[_UnifiedLine], current["lines"]).extend(context[:3])
    flush()
    for hunk in hunks:
        lines = cast(list[_UnifiedLine], hunk["lines"])
        left_count = sum(1 for line in lines if line.kind != "insert")
        right_count = sum(1 for line in lines if line.kind != "delete")
        out.append(
            f"@@ -{hunk['start_left']},{left_count} +{hunk['start_right']},{right_count} @@"
        )
        for line in lines:
            prefix = "-" if line.kind == "delete" else "+" if line.kind == "insert" else " "
            out.append(f"{prefix}{line.text}")
    return "" if len(out) == 2 else "\n".join(out) + "\n"


class HoltFsBash:
    """A programmable virtual Bash bound to one HoltFS client."""

    def __init__(
        self,
        client: HoltFsPgClient,
        *,
        write_mode: WriteMode = "direct",
        max_output_bytes: int = 16 * 1024 * 1024,
        staging_ttl_ms: int = 300_000,
    ) -> None:
        if write_mode not in {"direct", "staging", "readonly"}:
            raise _argument_error("HoltFsBash", f"unknown write mode {write_mode!r}")
        if max_output_bytes <= 0:
            raise _argument_error("HoltFsBash", "max_output_bytes must be positive")
        if staging_ttl_ms <= 0:
            raise _argument_error("HoltFsBash", "staging_ttl_ms must be positive")
        self._client = client
        self._write_mode: WriteMode = write_mode
        self._max_output_bytes = max_output_bytes
        self._staging_ttl_ms = staging_ttl_ms
        self._custom: dict[str, _CustomCommand] = {}
        self._shadow: dict[str, bytes] = {}
        self._session_id: str | None = None

    @property
    def write_mode(self) -> WriteMode:
        return self._write_mode

    @property
    def client(self) -> HoltFsPgClient:
        return self._client

    def commands(self) -> list[CommandInfo]:
        builtins = [
            CommandInfo(name, BUILTIN_DESCRIPTIONS.get(name, name)) for name in BUILTIN_NAMES
        ]
        custom = [
            CommandInfo(name, command.description) for name, command in self._custom.items()
        ]
        return builtins + custom

    def register_command(
        self,
        name: str,
        handler: CommandHandler,
        *,
        description: str = "",
    ) -> None:
        if not name or not all(
            char.isascii() and (char.isalnum() or char in {"_", "-"}) for char in name
        ) or not (name[0].isalpha() or name[0] == "_"):
            raise _argument_error("register_command", f"invalid command name {name!r}")
        if name in _RESERVED_NAMES:
            raise _argument_error(
                "register_command", f"`{name}` is a reserved/builtin command"
            )
        if name in self._custom:
            raise _argument_error("register_command", f"`{name}` is already registered")
        self._custom[name] = _CustomCommand(
            description=description or name, handler=handler
        )

    def staging_id(self) -> str | None:
        return self._session_id

    async def staging_info(self) -> dict[str, Any]:
        if self._session_id is None:
            raise _argument_error("staging_info", "no staging session has been opened")
        return cast(dict[str, Any], await self._client.staging_info(self._session_id))

    async def commit_staging(self, options: WriteOptions | None = None) -> dict[str, Any]:
        if self._session_id is None:
            raise _argument_error("commit_staging", "no staging session has been opened")
        result = await self._client.staging_commit(self._session_id, options)
        self._session_id = None
        self._shadow.clear()
        return cast(dict[str, Any], result)

    async def abort_staging(self) -> None:
        if self._session_id is None:
            return
        await self._client.staging_abort(self._session_id)
        self._session_id = None
        self._shadow.clear()

    async def execute(self, source: str) -> BashResult:
        try:
            jobs = _parse(source)
        except HoltFsError as error:
            return BashResult(
                exit_code=1,
                stdout=b"",
                stderr=_shell_error(_as_holtfs_error(error)),
                truncated=False,
                write_mode=self._write_mode,
            )
        if self._write_mode == "readonly" and _has_write(jobs):
            refusal = HoltFsError(
                FsErrorFields(
                    code="unsupported",
                    message="write commands are disabled in readonly mode",
                    hint="construct the bash with write_mode `direct` or `staging` to allow writes",
                    path=None,
                    constraint="write_mode_readonly",
                    retryable=False,
                )
            )
            return BashResult(
                exit_code=1,
                stdout=b"",
                stderr=_shell_error(refusal),
                truncated=False,
                write_mode=self._write_mode,
            )

        status = 0
        last_stdout = b""
        last_connector = ";"
        stderr_parts: list[str] = []
        first = True
        for job in jobs:
            should_run = (
                first
                or last_connector == ";"
                or (last_connector == "&&" and status == 0)
                or (last_connector == "||" and status != 0)
            )
            first = False
            last_connector = job.next or ";"
            if not should_run:
                continue
            pipeline_input = b""
            for stage in job.stages:
                outcome = await self._run_stage(stage, pipeline_input)
                pipeline_input = outcome.stdout
                if outcome.stderr:
                    stderr_parts.append(outcome.stderr)
                status = outcome.exit_code if outcome.exit_code is not None else (
                    0 if outcome.stderr is None else 1
                )
            last_stdout = pipeline_input

        stdout = last_stdout
        truncated = False
        if len(stdout) > self._max_output_bytes:
            stdout = stdout[: self._max_output_bytes]
            truncated = True
        return BashResult(
            exit_code=status,
            stdout=stdout,
            stderr="".join(stderr_parts),
            truncated=truncated,
            write_mode=self._write_mode,
        )

    async def _run_stage(self, stage: _Stage, stdin: bytes) -> _Outcome:
        try:
            return await self._dispatch(stage, stdin)
        except Exception as error:  # noqa: BLE001 - mapped to structured stderr
            return _Outcome(
                stdout=b"",
                stderr=_shell_error(_as_holtfs_error(error)),
                exit_code=1,
            )

    async def _dispatch(self, stage: _Stage, stdin: bytes) -> _Outcome:
        name = stage.argv[0] if stage.argv else ""
        args = stage.argv[1:]
        if self._write_mode == "staging" and _is_write_stage(stage):
            await self._ensure_session()
        if name == "ls":
            return await self._ls(args)
        if name == "tree":
            return await self._tree(args)
        if name == "stat":
            return await self._stat(args)
        if name == "find":
            return await self._find(args)
        if name == "cat":
            return await self._cat(args, stdin)
        if name == "head":
            return await self._head_tail(args, stdin, "head")
        if name == "tail":
            return await self._head_tail(args, stdin, "tail")
        if name == "wc":
            return await self._wc(args, stdin)
        if name == "url":
            return await self._url(args)
        if name == "grep":
            return await self._grep(args, stdin)
        if name == "echo":
            return await self._echo(stage)
        if name == "mkdir":
            return await self._mkdir(args)
        if name == "mv":
            return await self._mv(args)
        if name == "cp":
            return await self._cp(args)
        if name == "rm":
            return await self._rm(args)
        if name == "restore":
            return await self._restore(args)
        if name == "log":
            return await self._log(args)
        if name == "undo":
            return await self._undo(args)
        if name == "edit":
            return await self._edit(args)
        if name == "diff":
            return await self._diff(args)
        if name == "savepoint":
            return await self._savepoint()
        custom = self._custom.get(name)
        if custom is None:
            raise HoltFsError(
                FsErrorFields(
                    code="unsupported",
                    message=f"unknown command: {name}",
                    hint="run a documented command; external programs are never executed",
                    path=None,
                    constraint="shell_command",
                    retryable=False,
                )
            )
        result = custom.handler(
            CommandContext(
                args=args, stdin=stdin, client=self._client, write_mode=self._write_mode
            )
        )
        if inspect.isawaitable(result):
            result = await result
        return _normalize_outcome(result)

    async def _ensure_session(self) -> None:
        if self._session_id is None:
            session = await self._client.stage(ttl_ms=self._staging_ttl_ms)
            self._session_id = session.id

    def _session_or_throw(self) -> str:
        if self._session_id is None:
            raise _argument_error("staging", "no staging session has been opened")
        return self._session_id

    async def _write(self, path: str, data: bytes) -> Any:
        if self._write_mode == "staging":
            return await self._client.staging_write(self._session_or_throw(), path, data)
        return await self._client.write(path, data)

    async def _move(self, source: str, destination: str) -> Any:
        if self._write_mode == "staging":
            return await self._client.staging_move(
                self._session_or_throw(), source, destination
            )
        return await self._client.move(source, destination)

    async def _remove(self, path: str, recursive: bool) -> Any:
        if self._write_mode == "staging":
            return await self._client.staging_remove(
                self._session_or_throw(), path, recursive
            )
        return await self._client.remove(path, recursive=recursive)

    async def _restore_path(self, path: str) -> Any:
        if self._write_mode == "staging":
            return await self._client.staging_restore(self._session_or_throw(), path)
        return await self._client.restore(path)

    async def _effective_read(self, path: str) -> bytes:
        shadowed = self._shadow.get(path)
        if shadowed is not None:
            return shadowed
        return (await self._client.read(path)).data

    async def _read_maybe(self, path: str) -> bytes | None:
        shadowed = self._shadow.get(path)
        if shadowed is not None:
            return shadowed
        try:
            return (await self._client.read(path)).data
        except HoltFsError as error:
            if error.code == "not_found":
                return None
            raise

    async def _committed_read_maybe(self, path: str) -> bytes | None:
        try:
            return (await self._client.read(path)).data
        except HoltFsError as error:
            if error.code == "not_found":
                return None
            raise

    async def _ls(self, args: list[str]) -> _Outcome:
        flags, rest = _parse_flags(args, {"l", "R"}, "ls")
        if len(rest) > 1:
            raise _argument_error("ls", "accepts at most one path")
        path = validate_workspace_path(rest[0] if rest else "/")
        if "R" in flags:
            entries = [
                entry for entry in await self._client.find(path, "*") if entry["path"] != path
            ]
        else:
            entries = await self._client.list(path)
        ordered = sorted(entries, key=lambda entry: entry["path"])
        lines: list[str] = []
        for entry in ordered:
            if "l" in flags:
                stat = await self._client.stat(entry["path"])
                letter = "d" if entry["node"]["kind"] == "directory" else "-"
                lines.append(
                    f"{letter}\t{stat['size_bytes']}\t{entry['node']['modified_at']}"
                    f"\t{entry['path']}\n"
                )
            elif "R" in flags:
                lines.append(f"{entry['path']}\n")
            else:
                lines.append(f"{entry['node']['name']}\n")
        return _Outcome(stdout="".join(lines).encode("utf-8"))

    async def _tree(self, args: list[str]) -> _Outcome:
        raw = args[0] if args else "/"
        if raw == "--":
            raw = args[1] if len(args) > 1 else "/"
        path = validate_workspace_path(raw)
        entries = [
            entry for entry in await self._client.find(path, "*") if entry["path"] != path
        ]
        base_depth = 0 if path == "/" else len(path.split("/")) - 1
        lines = [f"{path}\n"]
        for entry in sorted(entries, key=lambda item: item["path"]):
            depth = len(entry["path"].split("/")) - 1 - base_depth - 1
            indent = "  " * max(0, depth)
            suffix = "/" if entry["node"]["kind"] == "directory" else ""
            lines.append(f"{indent}{entry['node']['name']}{suffix}\n")
        return _Outcome(stdout="".join(lines).encode("utf-8"))

    async def _stat(self, args: list[str]) -> _Outcome:
        paths = args[1:] if args and args[0] == "--" else args
        if len(paths) != 1:
            raise _argument_error("stat", "expects exactly one path")
        path = validate_workspace_path(paths[0])
        stat = await self._client.stat(path)
        mime = stat["mime_type"] or "-"
        revision = stat["current_revision_id"] or "-"
        output = (
            f"type={stat['node']['kind']}\tsize={stat['size_bytes']}"
            f"\tmodified={stat['node']['modified_at']}\tmime={mime}"
            f"\trevision={revision}\tpath={stat['path']}\n"
        )
        return _Outcome(stdout=output.encode("utf-8"))

    async def _find(self, args: list[str]) -> _Outcome:
        path = "/"
        glob = "*"
        kind: str | None = None
        index = 0
        while index < len(args):
            argument = args[index]
            if argument == "-name":
                glob = args[index + 1] if index + 1 < len(args) else ""
                index += 2
                continue
            if argument == "-type":
                value = args[index + 1] if index + 1 < len(args) else ""
                if value not in {"f", "d"}:
                    raise _argument_error("find", "-type expects f or d")
                kind = "file" if value == "f" else "directory"
                index += 2
                continue
            if argument == "--":
                index += 1
                continue
            if argument.startswith("-"):
                raise _argument_error("find", f"unknown option `{argument}`")
            path = argument
            index += 1
        entries = await self._client.find(validate_workspace_path(path), glob)
        filtered = [entry for entry in entries if kind is None or entry["node"]["kind"] == kind]
        lines = [f"{entry['path']}\n" for entry in sorted(filtered, key=lambda item: item["path"])]
        return _Outcome(stdout="".join(lines).encode("utf-8"))

    async def _cat(self, args: list[str], stdin: bytes) -> _Outcome:
        paths = args[1:] if args and args[0] == "--" else args
        if not paths:
            return _Outcome(stdout=stdin)
        chunks = [await self._effective_read(validate_workspace_path(raw)) for raw in paths]
        return _Outcome(stdout=b"".join(chunks))

    async def _head_tail(
        self, args: list[str], stdin: bytes, command: str
    ) -> _Outcome:
        count = 10
        path: str | None = None
        index = 0
        while index < len(args):
            argument = args[index]
            if argument == "-n":
                value_text = args[index + 1] if index + 1 < len(args) else ""
                try:
                    value = int(value_text)
                except ValueError as exc:
                    raise _argument_error(
                        command, "-n expects a non-negative integer"
                    ) from exc
                if value < 0:
                    raise _argument_error(command, "-n expects a non-negative integer")
                count = value
                index += 2
                continue
            if argument == "--":
                index += 1
                continue
            if argument.startswith("-"):
                raise _argument_error(command, f"unknown option `{argument}`")
            path = argument
            index += 1
        if count == 0:
            raise _argument_error(command, "-n 0 is degenerate; omit the command instead")
        if stdin:
            data = stdin
        elif path is not None:
            data = await self._effective_read(validate_workspace_path(path))
        else:
            data = b""
        lines = _split_lines(data.decode("utf-8"))
        selected = lines[:count] if command == "head" else lines[-count:]
        output = "" if not selected else "\n".join(selected) + "\n"
        return _Outcome(stdout=output.encode("utf-8"))

    async def _wc(self, args: list[str], stdin: bytes) -> _Outcome:
        flags, rest = _parse_flags(args, {"c", "l", "w"}, "wc")
        if len(rest) > 1:
            raise _argument_error("wc", "accepts at most one path")
        if stdin:
            data = stdin
        elif rest:
            data = await self._effective_read(validate_workspace_path(rest[0]))
        else:
            data = b""
        text = data.decode("utf-8")
        lines = 0 if text == "" else len(text.split("\n")) - (1 if text.endswith("\n") else 0)
        words = 0 if text.strip() == "" else len(text.strip().split())
        selected = (
            ["l", "w", "c"] if not flags else [flag for flag in ("c", "l", "w") if flag in flags]
        )
        values: list[str] = []
        for flag in selected:
            if flag == "l":
                values.append(str(lines))
            elif flag == "w":
                values.append(str(words))
            else:
                values.append(str(len(data)))
        return _Outcome(stdout=(" ".join(values) + "\n").encode("utf-8"))

    async def _url(self, args: list[str]) -> _Outcome:
        ttl = 3600
        path: str | None = None
        index = 0
        while index < len(args):
            argument = args[index]
            if argument == "--ttl":
                value_text = args[index + 1] if index + 1 < len(args) else ""
                try:
                    value = int(value_text)
                except ValueError as exc:
                    raise _argument_error("url", "--ttl expects a positive integer") from exc
                if value <= 0:
                    raise _argument_error("url", "--ttl expects a positive integer")
                ttl = value
                index += 2
                continue
            if argument == "--":
                index += 1
                continue
            if argument.startswith("-"):
                raise _argument_error("url", f"unknown option `{argument}`")
            path = argument
            index += 1
        if path is None:
            raise _argument_error("url", "a path is required")
        url = await self._client.read_url(validate_workspace_path(path), ttl_sec=ttl)
        return _Outcome(stdout=f"{url}\n".encode("utf-8"))

    async def _grep(self, args: list[str], stdin: bytes) -> _Outcome:
        flags, rest = _parse_flags(args, {"r", "n", "i"}, "grep")
        if not rest or rest[0] == "":
            raise _argument_error("grep", "a non-empty pattern is required")
        pattern = rest[0]
        target = rest[1] if len(rest) > 1 else None
        fold = "i" in flags
        if target is None:
            matcher = pattern.lower() if fold else pattern
            hits: list[str] = []
            for index, line in enumerate(_split_lines(stdin.decode("utf-8"))):
                haystack = line.lower() if fold else line
                if matcher in haystack:
                    hits.append(f"{index + 1}:{line}" if "n" in flags else line)
            if not hits:
                return _Outcome(stdout=b"", exit_code=1)
            return _Outcome(stdout=("\n".join(hits) + "\n").encode("utf-8"))
        path = validate_workspace_path(target)
        hits_data = await self._client.grep(pattern, path, ignore_case=fold)
        if not hits_data:
            return _Outcome(stdout=b"", exit_code=1)
        single_file = (await self._client.stat(path))["node"]["kind"] == "file"
        lines: list[str] = []
        for hit in hits_data:
            number = f"{hit['line_number']}:" if "n" in flags else ""
            if single_file:
                lines.append(f"{number}{hit['line']}\n")
            else:
                lines.append(f"{hit['path']}:{number}{hit['line']}\n")
        return _Outcome(stdout="".join(lines).encode("utf-8"))

    async def _echo(self, stage: _Stage) -> _Outcome:
        words = stage.argv[1:]
        literal = words[1:] if words and words[0] == "--" else words
        text = f"{' '.join(literal)}\n"
        if stage.redirect is None:
            return _Outcome(stdout=text.encode("utf-8"))
        path = validate_workspace_path(stage.redirect.path)
        suffix = text.encode("utf-8")
        if self._write_mode == "staging":
            shadowed = self._shadow.get(path)
            base: str | None = None
            if shadowed is not None:
                data = shadowed + suffix if stage.redirect.append else suffix
            elif stage.redirect.append:
                committed = await self._committed_read_maybe(path)
                if committed is not None:
                    data = committed + suffix
                    if self._client.capabilities()["revision_chain"] == "full":
                        base = (await self._client.stat(path))["current_revision_id"]
                else:
                    data = suffix
            else:
                data = suffix
            await self._client.staging_write(
                self._session_or_throw(),
                path,
                data,
                WriteOptions(mime_type="text/plain", base_revision_id=base),
            )
            self._shadow[path] = data
            return _Outcome(stdout=b"")
        data = suffix
        base_revision_id: str | None = None
        if stage.redirect.append:
            try:
                stat = await self._client.stat(path)
                existing = (await self._client.read(path)).data
                data = existing + suffix
                if self._client.capabilities()["revision_chain"] == "full":
                    base_revision_id = stat["current_revision_id"]
            except HoltFsError as error:
                if error.code != "not_found":
                    raise
        await self._client.write(
            path,
            data,
            mime_type="text/plain",
            base_revision_id=base_revision_id,
        )
        return _Outcome(stdout=b"")

    async def _mkdir(self, args: list[str]) -> _Outcome:
        flags, rest = _parse_flags(args, {"p"}, "mkdir")
        paths = rest[1:] if rest and rest[0] == "--" else rest
        if not paths:
            raise _argument_error("mkdir", "at least one path is required")
        for raw in paths:
            await self._mkdir_required(validate_workspace_path(raw), "p" in flags)
        return _Outcome(stdout=b"")

    async def _mkdir_required(self, path: str, parents: bool) -> None:
        if self._write_mode == "staging":
            await self._client.staging_mkdir(self._session_or_throw(), path, parents)
        else:
            await self._client.mkdir(path, parents=parents)
        self._shadow.pop(path, None)

    async def _mv(self, args: list[str]) -> _Outcome:
        rest = args[1:] if args and args[0] == "--" else args
        if len(rest) != 2:
            raise _argument_error("mv", "expects a source and a destination")
        source = validate_workspace_path(rest[0])
        destination = validate_workspace_path(rest[1])
        await self._move(source, destination)
        if self._write_mode == "staging":
            shadowed = self._shadow.pop(source, None)
            if shadowed is not None:
                self._shadow[destination] = shadowed
        return _Outcome(stdout=b"")

    async def _cp(self, args: list[str]) -> _Outcome:
        rest = args[1:] if args and args[0] == "--" else args
        if len(rest) != 2:
            raise _argument_error("cp", "expects a source and a destination")
        source = validate_workspace_path(rest[0])
        destination = validate_workspace_path(rest[1])
        data = await self._effective_read(source)
        await self._write(destination, data)
        if self._write_mode == "staging":
            self._shadow[destination] = data
        return _Outcome(stdout=b"")

    async def _rm(self, args: list[str]) -> _Outcome:
        flags, rest = _parse_flags(args, {"r"}, "rm")
        paths = rest[1:] if rest and rest[0] == "--" else rest
        if not paths:
            raise _argument_error("rm", "at least one path is required")
        for raw in paths:
            path = validate_workspace_path(raw)
            await self._remove(path, "r" in flags)
            if self._write_mode == "staging":
                self._shadow.pop(path, None)
        return _Outcome(stdout=b"")

    async def _restore(self, args: list[str]) -> _Outcome:
        paths = args[1:] if args and args[0] == "--" else args
        if not paths:
            raise _argument_error("restore", "at least one path is required")
        for raw in paths:
            await self._restore_path(validate_workspace_path(raw))
        return _Outcome(stdout=b"")

    async def _log(self, args: list[str]) -> _Outcome:
        last = 100
        path: str | None = None
        index = 0
        while index < len(args):
            argument = args[index]
            if argument == "--last":
                value_text = args[index + 1] if index + 1 < len(args) else ""
                try:
                    value = int(value_text)
                except ValueError as exc:
                    raise _argument_error("log", "--last expects a positive integer") from exc
                if value <= 0:
                    raise _argument_error("log", "--last expects a positive integer")
                last = value
                index += 2
                continue
            if argument == "--":
                index += 1
                continue
            if argument.startswith("-"):
                raise _argument_error("log", f"unknown option `{argument}`")
            path = argument
            index += 1
        entries = await self._client.log(
            None if path is None else validate_workspace_path(path), last=last
        )
        return _Outcome(stdout=(json.dumps(entries, ensure_ascii=False) + "\n").encode("utf-8"))

    async def _undo(self, args: list[str]) -> _Outcome:
        if self._write_mode == "staging":
            raise HoltFsError(
                FsErrorFields(
                    code="unsupported",
                    message="undo cannot be staged",
                    hint="commit or abort the staging session and run undo in direct mode",
                    path=None,
                    constraint="write_mode_staging",
                    retryable=False,
                )
            )
        to_savepoint: str | None = None
        on_conflict = "skip"
        positional: list[str] = []
        index = 0
        while index < len(args):
            argument = args[index]
            if argument == "--to":
                if index + 1 >= len(args):
                    raise _argument_error("undo", "--to expects a savepoint JSON token")
                to_savepoint = args[index + 1]
                index += 2
                continue
            if argument == "--on-conflict":
                value = args[index + 1] if index + 1 < len(args) else ""
                if value not in {"skip", "abort"}:
                    raise _argument_error("undo", "--on-conflict expects skip or abort")
                on_conflict = value
                index += 2
                continue
            if argument == "--":
                index += 1
                continue
            positional.append(argument)
            index += 1
        if to_savepoint is not None:
            savepoint = _parse_savepoint(to_savepoint)
            report = await self._client.undo_to(
                savepoint, on_conflict=cast(Any, on_conflict)
            )
            return _Outcome(
                stdout=(json.dumps(report, ensure_ascii=False) + "\n").encode("utf-8")
            )
        if len(positional) != 2:
            raise _argument_error(
                "undo", "use `undo -- <path> <revision-id>` or `undo --to <json>`"
            )
        result = await self._client.undo(
            validate_workspace_path(positional[0]), positional[1]
        )
        return _Outcome(stdout=(json.dumps(result, ensure_ascii=False) + "\n").encode("utf-8"))

    async def _edit(self, args: list[str]) -> _Outcome:
        rest = args[1:] if args and args[0] == "--" else args
        if len(rest) != 3:
            raise _argument_error("edit", "expects <path> <old> <new>")
        path = validate_workspace_path(rest[0])
        old_text = rest[1]
        new_text = rest[2]
        result: Any
        if self._write_mode == "staging":
            shadowed = self._shadow.get(path)
            if shadowed is not None:
                text = shadowed.decode("utf-8")
                matches = _count_matches(text, old_text)
                if matches == 0:
                    raise HoltFsError(
                        FsErrorFields(
                            code="not_found",
                            message=f"pattern not found in {path}",
                            hint="re-read the staged content",
                            path=path,
                            constraint="edit_pattern",
                            retryable=False,
                        )
                    )
                if matches > 1:
                    raise HoltFsError(
                        FsErrorFields(
                            code="conflict",
                            message=f"pattern is not unique in {path} ({matches} matches)",
                            hint="include more surrounding context to disambiguate",
                            path=path,
                            constraint="edit_pattern",
                            retryable=False,
                        )
                    )
                updated = text.replace(old_text, new_text, 1).encode("utf-8")
                result = await self._client.staging_write(
                    self._session_or_throw(), path, updated
                )
                self._shadow[path] = updated
            else:
                result = await self._client.staging_edit(
                    self._session_or_throw(), path, old_text, new_text
                )
                current = await self._read_maybe(path)
                if current is not None:
                    text = current.decode("utf-8")
                    self._shadow[path] = text.replace(old_text, new_text, 1).encode("utf-8")
        else:
            result = await self._client.edit(path, old_text, new_text)
        return _Outcome(stdout=(json.dumps(result, ensure_ascii=False) + "\n").encode("utf-8"))

    async def _diff(self, args: list[str]) -> _Outcome:
        rev_a: str | None = None
        rev_b: str | None = None
        rest: list[str] = []
        index = 0
        while index < len(args):
            argument = args[index]
            if argument == "--rev":
                if index + 2 >= len(args):
                    raise _argument_error("diff", "--rev expects two revision ids")
                rev_a = args[index + 1]
                rev_b = args[index + 2]
                index += 3
                continue
            if argument == "--":
                index += 1
                continue
            if argument.startswith("-"):
                raise _argument_error("diff", f"unknown option `{argument}`")
            rest.append(argument)
            index += 1
        if rev_a is not None and rev_b is not None:
            if len(rest) != 1:
                raise _argument_error("diff", "--rev form expects exactly one path")
            path = validate_workspace_path(rest[0])
            left = await self._client.read_revision_content(rev_a)
            right = await self._client.read_revision_content(rev_b)
            return _Outcome(
                stdout=_unified_diff(
                    f"{path}@{rev_a}",
                    _split_lines(left.decode("utf-8")),
                    f"{path}@{rev_b}",
                    _split_lines(right.decode("utf-8")),
                ).encode("utf-8")
            )
        if not rest:
            raise _argument_error("diff", "a path is required")
        left_path = validate_workspace_path(rest[0])
        right_path = validate_workspace_path(rest[1]) if len(rest) > 1 else left_path
        if len(rest) > 1:
            left = (await self._read_maybe(left_path)) or b""
            right = (await self._read_maybe(right_path)) or b""
        else:
            left = (await self._committed_read_maybe(left_path)) or b""
            right = self._shadow.get(left_path, left)
        return _Outcome(
            stdout=_unified_diff(
                left_path,
                _split_lines(left.decode("utf-8")),
                right_path,
                _split_lines(right.decode("utf-8")),
            ).encode("utf-8")
        )

    async def _savepoint(self) -> _Outcome:
        savepoint = await self._client.savepoint()
        return _Outcome(
            stdout=(json.dumps(savepoint, ensure_ascii=False) + "\n").encode("utf-8")
        )


def _is_write_stage(stage: _Stage) -> bool:
    return stage.redirect is not None or (
        stage.argv[0] if stage.argv else ""
    ) in _WRITE_COMMANDS


def _normalize_outcome(result: CommandResult | str) -> _Outcome:
    if isinstance(result, str):
        return _Outcome(stdout=result.encode("utf-8"))
    stdout = result.stdout.encode("utf-8") if isinstance(result.stdout, str) else result.stdout
    return _Outcome(stdout=stdout, stderr=result.stderr, exit_code=result.exit_code)


def _parse_savepoint(value: str) -> Savepoint:
    try:
        parsed: Any = json.loads(value)
    except ValueError as exc:
        raise _argument_error("undo", "--to expects a savepoint JSON token") from exc
    if not isinstance(parsed, dict):
        raise _argument_error("undo", "--to expects {workspace, watermark, created_at}")
    parsed_map = cast(dict[str, Any], parsed)
    if (
        not isinstance(parsed_map.get("workspace"), str)
        or not isinstance(parsed_map.get("watermark"), str)
        or not isinstance(parsed_map.get("created_at"), str)
    ):
        raise _argument_error("undo", "--to expects {workspace, watermark, created_at}")
    return {
        "workspace": cast(str, parsed_map["workspace"]),
        "watermark": cast(str, parsed_map["watermark"]),
        "created_at": cast(str, parsed_map["created_at"]),
    }


def builtin_names() -> list[str]:
    return list(BUILTIN_NAMES)


__all__ = [
    "BUILTIN_DESCRIPTIONS",
    "BUILTIN_NAMES",
    "BashResult",
    "CommandContext",
    "CommandHandler",
    "CommandInfo",
    "CommandResult",
    "HoltFsBash",
    "builtin_names",
]
