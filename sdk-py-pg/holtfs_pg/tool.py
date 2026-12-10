"""Ready-to-wire Agent tool factory for :class:`~holtfs_pg.bash.HoltFsBash`."""

from __future__ import annotations

import importlib
import json
from dataclasses import dataclass
from typing import Any

from .bash import HoltFsBash
from .types import WriteMode

_INPUT_SCHEMA: dict[str, Any] = {
    "type": "object",
    "properties": {
        "command": {
            "type": "string",
            "description": (
                "Restricted shell source. Absolute workspace paths only; writes are "
                "whole-file, append, soft-delete, or move."
            ),
        },
    },
    "required": ["command"],
    "additionalProperties": False,
}


def _write_mode_guidance(mode: WriteMode) -> str:
    if mode == "readonly":
        return "Write commands are DISABLED. Read, search, diff, log, and savepoint only."
    if mode == "staging":
        return (
            "Writes are staged and invisible to other readers until the host commits the "
            "session. Finish the turn with a coherent staged change set."
        )
    return (
        "Writes land immediately (or in the host transaction when the client came from "
        "with_tx). Use a savepoint before risky multi-file edits."
    )


def build_prompt(bash: HoltFsBash, extra: str = "") -> str:
    """Build the system prompt embedded in the tool description."""

    command_lines = "\n".join(
        f"- {command.name}: {command.description}" for command in bash.commands()
    )
    extra_block = "" if extra.strip() == "" else f"\nHost additions:\n{extra.strip()}\n"
    return "\n".join(
        [
            "HoltFS workspace shell. Files live in PostgreSQL with an audit log; "
            "external bytes live in object storage.",
            "",
            f"Write mode: {bash.write_mode}. {_write_mode_guidance(bash.write_mode)}",
            "",
            "Hard rules:",
            "1. Only these writes exist: whole-file overwrite, append, soft delete "
            "(recoverable), move, mkdir, restore.",
            "2. Paths are workspace-absolute; `..`, `.`, NUL and control characters are rejected.",
            "3. Errors are one JSON object with code/message/hint/path/constraint/retryable. "
            "Read `code`, follow `hint`; retry only when `retryable` is true.",
            "4. `rm` is a soft delete; `restore` brings it back. `undo` appends history instead "
            "of rewriting it.",
            "5. No external process, no command substitution, no `$VAR` expansion, no "
            "stderr/stdin redirection. Only `echo > path` and `echo >> path`.",
            "",
            "Commands:",
            command_lines,
            extra_block,
            "Self-healing mnemonic: not_found → list the parent; already_exists → pick another "
            "name; conflict → re-read before retrying; unsupported → change the operation, "
            "not the retry.",
        ]
    )


def _safe_slice(text: str, limit: int) -> str:
    if limit <= 0:
        return ""
    points = list(text)
    if len(points) <= limit:
        return text
    return "".join(points[:limit])


@dataclass(frozen=True, slots=True)
class HoltfsBashToolResult:
    exit_code: int
    stdout: str
    stderr: str
    truncated: bool
    write_mode: WriteMode
    output_chars: int


class HoltfsBashTool:
    """A standard JSON-Schema tool plus zero-dependency ecosystem projections."""

    def __init__(
        self,
        bash: HoltFsBash,
        *,
        name: str,
        description: str,
        max_output_chars: int,
        max_output_tokens: int,
    ) -> None:
        self._bash = bash
        self.name = name
        self.description = description
        self._max_output_chars = max_output_chars
        self._max_output_tokens = max_output_tokens
        self.input_schema: dict[str, Any] = _INPUT_SCHEMA
        self.parameters: dict[str, Any] = _INPUT_SCHEMA
        self.json_schema: dict[str, Any] = _INPUT_SCHEMA

    async def execute(self, command: object) -> HoltfsBashToolResult:
        if not isinstance(command, str) or command == "":
            failure = {
                "code": "invalid_input",
                "message": "command must be a non-empty string",
                "hint": 'pass "ls -l /"',
                "path": None,
                "constraint": "tool_input",
                "retryable": False,
            }
            return HoltfsBashToolResult(
                exit_code=1,
                stdout="",
                stderr=json.dumps(failure, separators=(",", ":"), ensure_ascii=False) + "\n",
                truncated=False,
                write_mode=self._bash.write_mode,
                output_chars=0,
            )
        result = await self._bash.execute(command)
        stdout = result.stdout.decode("utf-8", errors="replace")
        stderr = result.stderr
        truncated = result.truncated
        marker = "\n[truncated: max_output_chars]\n"
        if len(stdout) + len(stderr) > self._max_output_chars:
            truncated = True
            allowance = self._max_output_chars - len(marker)
            if len(stderr) > allowance:
                stderr = _safe_slice(stderr, max(0, allowance))
            stdout_budget = max(0, allowance - len(stderr))
            stdout = _safe_slice(stdout, stdout_budget)
            stderr += marker
        return HoltfsBashToolResult(
            exit_code=result.exit_code,
            stdout=stdout,
            stderr=stderr,
            truncated=truncated,
            write_mode=result.write_mode,
            output_chars=len(stdout) + len(stderr),
        )

    def to_openai_tool(self) -> dict[str, Any]:
        return {
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": self.input_schema,
            },
        }

    def to_anthropic_tool(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "description": self.description,
            "input_schema": self.input_schema,
        }

    def to_langchain_tool(self) -> Any:
        """Build a ``langchain_core.tools.StructuredTool`` (optional dependency)."""

        try:
            module = importlib.import_module("langchain_core.tools")
        except ImportError as exc:
            raise ImportError(
                "to_langchain_tool() requires the optional `langchain-core` package; "
                "install it with `pip install langchain-core`"
            ) from exc
        structured = getattr(module, "StructuredTool", None)
        if structured is None:
            raise ImportError(
                "the installed `langchain_core.tools` module does not expose StructuredTool"
            )

        async def run(command: str) -> str:
            result = await self.execute(command)
            return result.stdout if result.exit_code == 0 else (result.stderr or result.stdout)

        return structured.from_function(
            coroutine=run, name=self.name, description=self.description
        )


def create_holtfs_bash_tool(
    bash: HoltFsBash,
    *,
    name: str = "holtfs_bash",
    description: str | None = None,
    max_output_chars: int = 16_000,
    max_output_tokens: int | None = None,
    extra_prompt: str = "",
) -> HoltfsBashTool:
    """Create a bounded Agent tool backed by a :class:`HoltFsBash`."""

    if max_output_tokens is not None:
        resolved_chars = max(1, max_output_tokens) * 4
    else:
        resolved_chars = max_output_chars
    if resolved_chars <= 0:
        raise ValueError("max_output_chars must be positive")
    prompt = build_prompt(bash, extra_prompt)
    budget = f"\n\nOutput budget: at most {resolved_chars} characters (~{(resolved_chars + 3) // 4} tokens)."
    resolved_description = prompt + budget if description is None else f"{description}\n\n{prompt}"
    return HoltfsBashTool(
        bash,
        name=name,
        description=resolved_description,
        max_output_chars=resolved_chars,
        max_output_tokens=(resolved_chars + 3) // 4,
    )


__all__ = [
    "HoltfsBashTool",
    "HoltfsBashToolResult",
    "build_prompt",
    "create_holtfs_bash_tool",
]
