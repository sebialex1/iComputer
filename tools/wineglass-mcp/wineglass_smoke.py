"""Opt-in, allowlisted Wineglass smoke test. Not a general launcher."""
from __future__ import annotations

import hashlib
import os
from pathlib import Path
import stat
import subprocess
import tempfile
import threading
from typing import Literal

HELLO_ID = "hello-headless"
FIXTURE_HASH = "11ef7bc709a06d439c1cf6587ceb5b154440a9b59eea04b29ad29e7a8f545ed8"
EXPECTED = b"hello from iOS"
OUTPUT_LIMIT = 256
TIMEOUT = 15
RUNTIME_NAMES = {"wineglass", "wineglass.exe", "icomputer", "icomputer.exe"}
HERE = Path(__file__).resolve().parent
PROJECT_FIXTURE = HERE.parents[1] / "fixtures" / "hello.macho"
PLAYTESTS = [{
    "test_id": HELLO_ID,
    "purpose": "Check that the offline, headless runtime can execute Wineglass's built-in Mach-O smoke fixture.",
    "scope": "One first-party fixture; no real game, user data, network, or interactive input.",
}]


def _file(path: Path) -> bool:
    info = path.lstat()
    return (stat.S_ISREG(info.st_mode) and not path.is_symlink()
            and not getattr(info, "st_file_attributes", 0) & 0x400)


def _environment(private: Path) -> dict[str, str]:
    # Do not inherit guest overrides, proxy variables, credentials or DLL hooks.
    env = {k: os.environ[k] for k in ("SystemRoot", "WINDIR") if k in os.environ}
    env.update({k: str(private) for k in (
        "HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "TEMP", "TMP", "TMPDIR",
        "XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME",
    )})
    env["WINEGLASS_OFFLINE"] = "1"
    return env


def run_smoke(runtime: Path, test_id: str = HELLO_ID, *, fixture: Path | None = None) -> dict:
    response: dict = {"test_id": HELLO_ID, "status": "unavailable"}
    if test_id != HELLO_ID:
        return {"status": "unknown_test"}
    try:
        # The operator sets the trusted executable when starting the MCP.
        # Tool calls cannot supply a path, flags, environment or a guest.
        if not runtime.is_absolute() or runtime.name.lower() not in RUNTIME_NAMES or not _file(runtime):
            return response
        runtime = runtime.resolve(strict=True)
        if runtime.name.lower() not in RUNTIME_NAMES:
            return response
        with runtime.open("rb") as file:
            if file.read(4)[:2] != b"MZ" and os.name == "nt":
                return response
            if os.name != "nt":
                file.seek(0)
                if file.read(4) != b"\x7fELF":
                    return response

        source = fixture if fixture is not None else PROJECT_FIXTURE
        if not _file(source):
            return {**response, "status": "fixture_unavailable"}
        with source.open("rb") as file:
            contents = file.read(128 * 1024 + 1)
        if hashlib.sha256(contents).hexdigest() != FIXTURE_HASH:
            return {**response, "status": "fixture_unavailable"}

        with tempfile.TemporaryDirectory(prefix="wineglass-smoke-") as directory:
            private = Path(directory)
            guest = private / "hello.macho"
            guest.write_bytes(contents)
            argv = [str(runtime), "run", str(guest), "--headless"]
            kwargs = {"creationflags": subprocess.CREATE_NO_WINDOW} if os.name == "nt" else {}
            # As the fixture is byte-pinned, its expected output is tiny.
            # Keep raw output private and return only the outcome.
            with tempfile.TemporaryFile(dir=private) as stdout:
                run = subprocess.run(argv, shell=False, stdin=subprocess.DEVNULL,
                                     stdout=stdout, stderr=subprocess.DEVNULL,
                                     cwd=private, env=_environment(private), timeout=TIMEOUT, **kwargs)
                stdout.seek(0)
                output = stdout.read(OUTPUT_LIMIT + 1)
            if run.returncode != 0:
                return {**response, "status": "runtime_failed", "exit_code": run.returncode}
            return {**response, "status": "passed" if output.rstrip(b"\r\n") == EXPECTED else "unexpected_output"}
    except subprocess.TimeoutExpired:
        return {**response, "status": "timed_out"}
    except OSError:
        return response


def register_smoke_tools(server, *, runtime: Path, fixture: Path | None = None) -> None:
    """Register only on explicit operator opt-in; no autostart or arbitrary launch capability."""
    from mcp.types import ToolAnnotations

    run_lock = threading.Lock()

    @server.tool(annotations=ToolAnnotations(readOnlyHint=True, openWorldHint=False))
    def list_playtests() -> dict:
        """List the fixed offline Wineglass smoke fixtures this developer enabled."""
        return {"playtests": PLAYTESTS}

    @server.tool(annotations=ToolAnnotations(readOnlyHint=False, destructiveHint=False,
                                            idempotentHint=True, openWorldHint=False))
    def run_playtest(test_id: Literal["hello-headless"] = "hello-headless") -> dict:
        """Run one approved offline fixture and return its result; never launch a user game."""
        if not run_lock.acquire(blocking=False):
            return {"test_id": HELLO_ID, "status": "busy"}
        try:
            return run_smoke(runtime, test_id, fixture=fixture)
        finally:
            run_lock.release()
