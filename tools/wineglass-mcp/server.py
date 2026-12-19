"""Wineglass local diagnostics MCP. This entry point only uses stdio."""
import argparse
from pathlib import Path
from typing import Annotated, Any

from mcp.server.fastmcp import FastMCP
from mcp.types import ToolAnnotations
from pydantic import Field

from diagnostics import MAX_RESULTS, default_logs, snapshot

PLAYBOOK = Path(__file__).with_name("skills") / "diagnose-wineglass-crash" / "SKILL.md"


def build_server(log_dir: Path | None, smoke_runtime: Path | None = None) -> FastMCP:
    server = FastMCP(
        "Wineglass diagnostics", log_level="WARNING",
        instructions=(
            "Use latest_launch to check the latest recorded run and recent_failures "
            "to compare failed runs. Categories and suggested tests are investigation "
            "hints, not proof of cause. No exit record does not establish a crash. "
            "The diagnose_wineglass_crash prompt gives the reusable troubleshooting workflow."
        ),
    )
    readonly = ToolAnnotations(
        readOnlyHint=True, destructiveHint=False, idempotentHint=True, openWorldHint=False,
    )

    @server.tool(annotations=readonly)
    def latest_launch() -> dict[str, Any]:
        """Get the most recent readable launch's build, worker exit, and diagnostic hint."""
        return snapshot(log_dir, limit=1)

    @server.tool(annotations=readonly)
    def recent_failures(limit: Annotated[int, Field(ge=1, le=MAX_RESULTS, strict=True)] = 3) -> dict[str, Any]:
        """Find up to five launches with a recorded nonzero worker exit or signal among the newest 24."""
        return snapshot(log_dir, limit=limit, failures_only=True)

    @server.prompt()
    def diagnose_wineglass_crash() -> str:
        """Get Wineglass's troubleshooting and regression-testing guide. No logs are read."""
        try:
            return PLAYBOOK.read_text(encoding="utf-8")
        except (OSError, UnicodeError):
            raise ValueError("The bundled Wineglass troubleshooting guide is unavailable.") from None

    if smoke_runtime is not None:
        from wineglass_smoke import register_smoke_tools
        register_smoke_tools(server, runtime=smoke_runtime)
    return server


def absolute_path(value: str) -> Path:
    path = Path(value)
    if not path.is_absolute() or ".." in path.parts:
        raise argparse.ArgumentTypeError("provide an absolute path without '..'")
    return path


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--log-dir", type=absolute_path, metavar="ABSOLUTE_DIRECTORY",
                        help="read only this local log directory instead of the platform default")
    parser.add_argument("--smoke-runtime", type=absolute_path, metavar="ABSOLUTE_WINEGLASS_BINARY",
                        help="opt in to fixed, offline, first-party fixture playtests using a trusted Wineglass executable")
    args = parser.parse_args()
    build_server(args.log_dir or default_logs(), args.smoke_runtime).run(transport="stdio")


if __name__ == "__main__":
    main()
