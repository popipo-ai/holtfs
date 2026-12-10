"""Clean-venv smoke test for the pure ``py3-none-any`` wheel.

Runs with only the wheel installed (no test dependencies), proving that the
package imports and that the core public surface is usable without compiling
anything.
"""

from holtfs_pg import (
    PG_SQLSTATE_TO_CODE,
    HoltFsBash,
    MemoryStorage,
    create_holtfs_bash_tool,
    validate_workspace_path,
)


def main() -> None:
    assert len(PG_SQLSTATE_TO_CODE) == 20
    assert validate_workspace_path("/notes/a.md") == "/notes/a.md"
    storage = MemoryStorage(presign=True)
    assert storage.capabilities().presign_put
    bash = HoltFsBash(object(), write_mode="readonly")  # pyright: ignore[reportArgumentType]
    tool = create_holtfs_bash_tool(bash)
    assert tool.input_schema["required"] == ["command"]
    print("holtfs-pg pack smoke: ok")


if __name__ == "__main__":
    main()
