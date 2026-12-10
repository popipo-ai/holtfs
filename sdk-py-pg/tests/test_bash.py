"""Offline tests for the programmable virtual Bash and the Agent tool factory."""

from __future__ import annotations

import json
import sys
import types
from types import SimpleNamespace
from typing import Any, cast

import pytest

from holtfs_pg import (
    FsErrorFields,
    HoltFsBash,
    HoltFsError,
    HoltFsPgClient,
    WriteOptions,
    create_holtfs_bash_tool,
)
from holtfs_pg.types import FileContent, Savepoint


def _node(path: str, kind: str = "file") -> dict[str, Any]:
    name = path.rstrip("/").rsplit("/", 1)[-1]
    return {
        "id": f"id-{path}",
        "workspace_id": "ws",
        "parent_id": None,
        "name": name,
        "kind": kind,
        "current_revision_id": f"rev-{path}",
        "deleted_at": None,
        "created_at": "2026-01-01T00:00:00Z",
        "modified_at": "2026-01-01T00:00:00Z",
    }


def _not_found(path: str) -> HoltFsError:
    return HoltFsError(
        FsErrorFields(
            code="not_found",
            message=f"path not found: {path}",
            hint="list the parent",
            path=path,
            constraint=None,
            retryable=False,
        )
    )


CAPABILITIES: dict[str, Any] = {
    "revision_chain": "full",
    "presign": {"get": True, "put": True},
    "kernel_version": "test",
    "kernel_contract_version": 1,
    "layout_mode": "managed",
    "layout_contract_version": 1,
    "layout_fingerprint": "f" * 64,
    "schema_version": 4,
}


class FakeClient:
    def __init__(self) -> None:
        self.files: dict[str, bytes] = {
            "/notes/a.txt": b"alpha\nbeta\n",
            "/notes/b.txt": b"alpha\ngamma\n",
        }
        self.calls: list[tuple[Any, ...]] = []
        self.staged: list[dict[str, Any]] = []
        self.undo_to_calls: list[dict[str, Any]] = []
        self.capabilities_value: dict[str, Any] = dict(CAPABILITIES)

    def capabilities(self) -> dict[str, Any]:
        return self.capabilities_value

    async def read(self, path: str) -> FileContent:
        data = self.files.get(path)
        if data is None:
            raise _not_found(path)
        return FileContent(data=data, mime_type="text/plain", inline=True)

    async def write(
        self,
        path: str,
        data: bytes,
        *,
        base_revision_id: str | None = None,
        mime_type: str | None = None,
        idempotency_key: str | None = None,
    ) -> dict[str, Any]:
        self.calls.append(("write", path))
        self.files[path] = bytes(data)
        return _node(path)

    async def edit(
        self,
        path: str,
        old_text: str,
        new_text: str,
        *,
        base_revision_id: str | None = None,
        idempotency_key: str | None = None,
    ) -> dict[str, Any]:
        self.calls.append(("edit", path))
        current = await self.read(path)
        text = current.data.decode("utf-8")
        if old_text not in text:
            raise _not_found(path)
        updated = text.replace(old_text, new_text, 1)
        self.files[path] = updated.encode("utf-8")
        return _node(path)

    async def stat(self, path: str) -> dict[str, Any]:
        data = self.files.get(path)
        if data is None:
            raise _not_found(path)
        return {
            "node": _node(path),
            "path": path,
            "size_bytes": len(data),
            "mime_type": "text/plain",
            "current_revision_id": f"rev-{path}",
            "integrity_status": "verified",
            "content_ownership": "managed",
        }

    async def list(self, path: str = "/") -> list[dict[str, Any]]:
        prefix = "/" if path == "/" else f"{path}/"
        return [
            {"node": _node(key), "path": key}
            for key in self.files
            if key.startswith(prefix) and "/" not in key[len(prefix) :]
        ]

    async def find(
        self, under: str = "/", glob: str = "*", *, limit: int | None = None
    ) -> list[dict[str, Any]]:
        prefix = "/" if under == "/" else f"{under}/"
        out: list[dict[str, Any]] = []
        for key in self.files:
            if not key.startswith(prefix):
                continue
            name = key.rsplit("/", 1)[-1]
            if glob == "*" or (glob.startswith("*.") and name.endswith(glob[1:])):
                out.append({"node": _node(key), "path": key})
        return out

    async def grep(
        self,
        pattern: str,
        under: str = "/",
        *,
        ignore_case: bool = False,
        limit: int | None = None,
        max_output_bytes: int | None = None,
    ) -> list[dict[str, Any]]:
        hits: list[dict[str, Any]] = []
        prefix = "/" if under == "/" else f"{under}/"
        for path, data in self.files.items():
            if not path.startswith(prefix):
                continue
            for index, line in enumerate(data.decode("utf-8").split("\n")):
                haystack = line.lower() if ignore_case else line
                needle = pattern.lower() if ignore_case else pattern
                if needle in haystack:
                    hits.append(
                        {
                            "node": _node(path),
                            "path": path,
                            "line_number": index + 1,
                            "line": line,
                        }
                    )
        return hits

    async def mkdir(
        self,
        path: str,
        *,
        parents: bool = False,
        idempotency_key: str | None = None,
    ) -> dict[str, Any]:
        self.calls.append(("mkdir", path))
        return _node(path, "directory")

    async def move(
        self, source: str, destination: str, *, idempotency_key: str | None = None
    ) -> dict[str, Any]:
        self.calls.append(("move", source, destination))
        data = self.files.pop(source, None)
        if data is None:
            raise _not_found(source)
        self.files[destination] = data
        return _node(destination)

    async def remove(
        self,
        path: str,
        *,
        recursive: bool = False,
        idempotency_key: str | None = None,
    ) -> int:
        self.calls.append(("remove", path))
        self.files.pop(path, None)
        return 1

    async def restore(
        self, path: str, *, idempotency_key: str | None = None
    ) -> None:
        self.calls.append(("restore", path))

    async def log(
        self, path: str | None = None, *, last: int | None = None
    ) -> list[dict[str, Any]]:
        return []

    async def savepoint(self) -> Savepoint:
        return {
            "workspace": "ws",
            "watermark": "00000000-0000-0000-0000-000000000001",
            "created_at": "2026-01-01T00:00:00Z",
        }

    async def undo(
        self, path: str, to_revision_id: str, *, idempotency_key: str | None = None
    ) -> dict[str, Any]:
        self.calls.append(("undo", path, to_revision_id))
        return {"id": to_revision_id}

    async def undo_to(
        self,
        savepoint: Savepoint,
        *,
        on_conflict: str = "skip",
        idempotency_key: str | None = None,
    ) -> dict[str, Any]:
        self.undo_to_calls.append({"savepoint": savepoint, "on_conflict": on_conflict})
        return {"reverted": [], "conflicts": [], "completed": True}

    async def read_revision_content(self, revision_id: str) -> bytes:
        if revision_id == "rev-old":
            return b"alpha\ndelta\n"
        return b"alpha\nbeta\n"

    async def stage(
        self, *, ttl_ms: int = 300_000, idempotency_key: str | None = None
    ) -> Any:
        return SimpleNamespace(id="session-1")

    async def staging_write(
        self,
        session_id: str,
        path: str,
        data: bytes,
        options: WriteOptions | None = None,
    ) -> dict[str, Any]:
        self.staged.append({"op": "write", "session_id": session_id, "path": path})
        return {"op_id": "op", "session_id": session_id, "ordinal": 0}

    async def staging_edit(
        self,
        session_id: str,
        path: str,
        old_text: str,
        new_text: str,
        options: WriteOptions | None = None,
    ) -> dict[str, Any]:
        if path not in self.files:
            raise _not_found(path)
        self.staged.append({"op": "edit", "session_id": session_id, "path": path})
        return {"op_id": "op", "session_id": session_id, "ordinal": 0}

    async def staging_mkdir(
        self, session_id: str, path: str, parents: bool = False
    ) -> dict[str, Any]:
        self.staged.append({"op": "mkdir", "session_id": session_id, "path": path})
        return {"op_id": "op", "session_id": session_id, "ordinal": 0}

    async def staging_move(
        self, session_id: str, source: str, destination: str
    ) -> dict[str, Any]:
        self.staged.append({"op": "move", "session_id": session_id})
        return {"op_id": "op", "session_id": session_id, "ordinal": 0}

    async def staging_remove(
        self, session_id: str, path: str, recursive: bool = False
    ) -> dict[str, Any]:
        self.staged.append({"op": "remove", "session_id": session_id})
        return {"op_id": "op", "session_id": session_id, "ordinal": 0}

    async def staging_restore(
        self, session_id: str, path: str
    ) -> dict[str, Any]:
        self.staged.append({"op": "restore", "session_id": session_id})
        return {"op_id": "op", "session_id": session_id, "ordinal": 0}

    async def staging_info(self, session_id: str) -> dict[str, Any]:
        return {"id": session_id, "status": "open"}

    async def staging_commit(
        self, session_id: str, options: WriteOptions | None = None
    ) -> dict[str, Any]:
        self.staged.append({"op": "commit", "session_id": session_id})
        return {"session_id": session_id, "operations": [], "committed_at": "now"}

    async def staging_abort(self, session_id: str) -> None:
        self.staged.append({"op": "abort", "session_id": session_id})


def shell(
    client: FakeClient | None = None, mode: str = "direct"
) -> tuple[HoltFsBash, FakeClient]:
    fake = client or FakeClient()
    return HoltFsBash(cast(HoltFsPgClient, fake), write_mode=cast(Any, mode)), fake


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "source",
    [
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
        'echo "unterminated',
    ],
)
async def test_rejected_shell_syntax_is_structured(source: str) -> None:
    bash, _ = shell()
    result = await bash.execute(source)
    assert result.exit_code == 1
    assert json.loads(result.stderr.strip())["code"] == "unsupported_syntax"


@pytest.mark.asyncio
async def test_readonly_refuses_writes_before_touching_the_client() -> None:
    bash, client = shell(mode="readonly")
    writes = [
        "echo hello > /notes/new.txt",
        "echo hello >> /notes/a.txt",
        "mkdir -- /notes/sub",
        "mv -- /notes/a.txt /notes/c.txt",
        "cp -- /notes/a.txt /notes/c.txt",
        "rm -- /notes/a.txt",
        "restore -- /notes/a.txt",
        "edit -- /notes/a.txt alpha omega",
        'undo --to \'{"workspace":"ws","watermark":"00000000-0000-0000-0000-000000000001","created_at":"now"}\'',
    ]
    for source in writes:
        result = await bash.execute(source)
        assert result.exit_code == 1, source
        error = json.loads(result.stderr.strip())
        assert error["code"] == "unsupported"
        assert error["constraint"] == "write_mode_readonly"
    assert client.calls == []


@pytest.mark.asyncio
async def test_reads_pipelines_and_append_work() -> None:
    bash, client = shell()
    result = await bash.execute("ls /notes")
    assert result.stdout.decode() == "a.txt\nb.txt\n"

    result = await bash.execute("cat -- /notes/a.txt | grep beta")
    assert result.stdout.decode() == "beta\n"

    result = await bash.execute("cat -- /notes/a.txt | grep -n alpha")
    assert result.stdout.decode() == "1:alpha\n"

    result = await bash.execute("cat -- /notes/a.txt | wc -l")
    assert result.stdout.decode() == "2\n"

    result = await bash.execute("echo gamma >> /notes/a.txt")
    assert result.exit_code == 0, result.stderr
    assert client.files["/notes/a.txt"].decode() == "alpha\nbeta\ngamma\n"

    result = await bash.execute("echo one && echo two")
    assert result.stdout.decode() == "two\n"

    result = await bash.execute("false-command || echo recovered")
    assert len(result.stderr.strip().split("\n")) == 1
    assert result.stdout.decode() == "recovered\n"


@pytest.mark.asyncio
async def test_edit_diff_savepoint_and_undo_to() -> None:
    bash, client = shell()

    result = await bash.execute("edit -- /notes/a.txt alpha omega")
    assert result.exit_code == 0, result.stderr
    assert client.files["/notes/a.txt"].decode() == "omega\nbeta\n"

    result = await bash.execute("diff -- /notes/a.txt /notes/b.txt")
    diff = result.stdout.decode()
    assert "--- /notes/a.txt" in diff
    assert "+alpha" in diff
    assert "+gamma" in diff
    assert "-omega" in diff
    assert "-beta" in diff

    result = await bash.execute("diff --rev rev-old rev-new -- /notes/a.txt")
    assert "--- /notes/a.txt@rev-old" in result.stdout.decode()
    assert "+beta" in result.stdout.decode()
    assert "-delta" in result.stdout.decode()

    result = await bash.execute("savepoint")
    token = json.loads(result.stdout)
    assert token["watermark"] == "00000000-0000-0000-0000-000000000001"

    result = await bash.execute(f"undo --to '{json.dumps(token)}' --on-conflict abort")
    assert result.exit_code == 0, result.stderr
    assert client.undo_to_calls[0]["on_conflict"] == "abort"
    assert json.loads(result.stdout)["completed"] is True


@pytest.mark.asyncio
async def test_register_command_validates_names_and_joins_pipelines() -> None:
    bash, _ = shell()
    with pytest.raises(HoltFsError):
        bash.register_command("ls", lambda _ctx: "")
    with pytest.raises(HoltFsError):
        bash.register_command("if", lambda _ctx: "")
    with pytest.raises(HoltFsError):
        bash.register_command("bad name", lambda _ctx: "")

    bash.register_command(
        "orders",
        lambda ctx: f"order-a {' '.join(ctx.args)}\n",
        description="list open orders from the host business table",
    )
    bash.register_command(
        "upper",
        lambda ctx: ctx.stdin.decode("utf-8").upper(),
        description="uppercase stdin",
    )
    with pytest.raises(HoltFsError):
        bash.register_command("orders", lambda _ctx: "")

    result = await bash.execute("orders --status open | grep priority")
    assert result.exit_code == 1
    assert result.stdout == b""

    result = await bash.execute("orders --status open | upper")
    assert result.stdout.decode() == "ORDER-A --STATUS OPEN\n"

    names = [command.name for command in bash.commands()]
    assert "orders" in names
    assert "upper" in names


@pytest.mark.asyncio
async def test_staging_routes_writes_and_diff_shows_the_shadow() -> None:
    bash, client = shell(mode="staging")
    result = await bash.execute("echo staged > /reports/daily.md")
    assert result.exit_code == 0, result.stderr
    assert bash.staging_id() == "session-1"
    assert any(
        entry["op"] == "write" and entry["path"] == "/reports/daily.md"
        for entry in client.staged
    )

    result = await bash.execute("diff -- /reports/daily.md")
    assert "+staged" in result.stdout.decode()

    result = await bash.execute("staging-not-a-command")
    assert json.loads(result.stderr.strip())["code"] == "unsupported"

    info = await bash.staging_info()
    assert info["id"] == "session-1"
    committed = await bash.commit_staging()
    assert committed["session_id"] == "session-1"
    assert bash.staging_id() is None


@pytest.mark.asyncio
async def test_staging_overwrite_replaces_shadow_and_ambiguous_edit_conflicts() -> None:
    bash, _ = shell(mode="staging")
    await bash.execute("echo one > /notes/x.txt")
    await bash.execute("echo two > /notes/x.txt")
    result = await bash.execute("diff -- /notes/x.txt")
    assert "+two" in result.stdout.decode()
    assert "+one" not in result.stdout.decode()

    await bash.execute("echo aaa > /notes/y.txt")
    result = await bash.execute("edit -- /notes/y.txt a b")
    assert result.exit_code == 1
    assert json.loads(result.stderr.strip())["code"] == "conflict"


@pytest.mark.asyncio
async def test_tree_and_echo_accept_the_double_dash_terminator() -> None:
    bash, _ = shell()
    result = await bash.execute("tree -- /notes")
    assert result.stdout.decode().startswith("/notes\n")
    result = await bash.execute("echo -- hello")
    assert result.stdout.decode() == "hello\n"


@pytest.mark.asyncio
async def test_create_tool_exposes_schema_prompt_and_a_bounded_budget() -> None:
    bash, _ = shell(mode="staging")
    bash.register_command(
        "huge", lambda _ctx: "x" * 100, description="emit a lot of text"
    )
    tool = create_holtfs_bash_tool(bash, max_output_chars=40)

    assert tool.name == "holtfs_bash"
    assert tool.input_schema["type"] == "object"
    assert tool.input_schema["required"] == ["command"]
    assert tool.parameters is tool.input_schema
    assert tool.json_schema is tool.input_schema
    assert "Write mode: staging" in tool.description
    assert "Writes are staged" in tool.description
    assert "edit: replace one exact text fragment" in tool.description
    assert "huge: emit a lot of text" in tool.description

    result = await tool.execute("huge")
    assert result.truncated is True
    assert result.write_mode == "staging"
    assert result.output_chars <= 40
    assert "max_output_chars" in result.stderr

    invalid = await tool.execute("")
    assert invalid.exit_code == 1
    assert json.loads(invalid.stderr.strip())["code"] == "invalid_input"


def test_tool_projects_to_openai_and_anthropic_shapes() -> None:
    bash, _ = shell()
    tool = create_holtfs_bash_tool(bash, max_output_tokens=100)
    openai = tool.to_openai_tool()
    assert openai["type"] == "function"
    assert openai["function"]["name"] == "holtfs_bash"
    assert openai["function"]["parameters"]["required"] == ["command"]
    anthropic = tool.to_anthropic_tool()
    assert anthropic["name"] == "holtfs_bash"
    assert anthropic["input_schema"]["required"] == ["command"]


@pytest.mark.asyncio
async def test_tool_builds_a_langchain_structured_tool_when_available() -> None:
    bash, _ = shell()
    tool = create_holtfs_bash_tool(bash)

    class StubStructuredTool:
        name = ""
        description = ""
        coroutine: Any = None

        @classmethod
        def from_function(
            cls, *, coroutine: Any, name: str, description: str
        ) -> "StubStructuredTool":
            instance = cls()
            instance.coroutine = coroutine
            instance.name = name
            instance.description = description
            return instance

    parent = types.ModuleType("langchain_core")
    module = types.ModuleType("langchain_core.tools")
    setattr(module, "StructuredTool", StubStructuredTool)
    setattr(parent, "tools", module)
    saved_parent = sys.modules.get("langchain_core")
    saved_child = sys.modules.get("langchain_core.tools")
    sys.modules["langchain_core"] = parent
    sys.modules["langchain_core.tools"] = module
    try:
        langchain_tool = tool.to_langchain_tool()
        assert langchain_tool.name == "holtfs_bash"
        output = await langchain_tool.coroutine("ls /notes")
        assert output == "a.txt\nb.txt\n"
    finally:
        if saved_parent is None:
            sys.modules.pop("langchain_core", None)
        else:
            sys.modules["langchain_core"] = saved_parent
        if saved_child is None:
            sys.modules.pop("langchain_core.tools", None)
        else:
            sys.modules["langchain_core.tools"] = saved_child


def test_tool_langchain_projection_reports_a_clear_import_error() -> None:
    bash, _ = shell()
    tool = create_holtfs_bash_tool(bash)
    saved_parent = sys.modules.pop("langchain_core", None)
    saved_child = sys.modules.pop("langchain_core.tools", None)
    try:
        with pytest.raises(ImportError, match="langchain-core"):
            tool.to_langchain_tool()
    finally:
        if saved_parent is not None:
            sys.modules["langchain_core"] = saved_parent
        if saved_child is not None:
            sys.modules["langchain_core.tools"] = saved_child
