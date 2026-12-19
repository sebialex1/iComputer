"""Read bounded snapshots of Wineglass launch logs; never expose their messages."""
from __future__ import annotations

import heapq
import os
from pathlib import Path
import re
import stat
import sys
from typing import Any

LOG_BYTES = 64 * 1024
MAX_FILES = 24
MAX_ENTRIES = 4096
MAX_RESULTS = 5
NAME = re.compile(r"launch-([0-9]{13})-([0-9]{1,10})\.log", re.ASCII)
HEADER = re.compile(
    rb"Wineglass ([0-9]{1,6}\.[0-9]{1,6}\.[0-9]{1,6}(?:[-+][A-Za-z0-9.+-]{1,24})?) "
    rb"(windows|linux) (x86_64|aarch64|x86|arm) build_id=([A-Za-z0-9_.-]{1,48})"
)
EXIT = re.compile(rb"Worker exit (?:code|status): (-?[0-9]{1,10}|0x[0-9a-fA-F]{1,8})")
SIGNAL = re.compile(rb"Worker signal: ([0-9]{1,3})(?: \([A-Za-z0-9 /+-]{1,48}\))?(?: \(core dumped\))?")
# Hints identify a place to investigate, not proof of cause. No dynamic command
# or log text crosses the MCP boundary; a client decides what to do next.
HINTS = (
    (b"unsupported aarch64 instruction", "unsupported_instruction", "crates/wineglass-runtime/src/cpu.rs", "cargo test --locked -p wineglass-runtime"),
    (b"unsupported instruction", "unsupported_instruction", "crates/wineglass-runtime/src/cpu.rs", "cargo test --locked -p wineglass-runtime"),
    (b"missing framework or dylib", "missing_framework", "crates/wineglass-cli/src/bundle.rs", "cargo test --locked -p wineglass-cli"),
    (b"uiapplicationmain returned without a key uiwindow", "window_not_created", "crates/wineglass-frameworks", "cargo test --locked -p wineglass-frameworks"),
    (b"guest display callback failed", "display_callback", "crates/wineglass-cli/src/main.rs", "cargo test --locked -p wineglass-cli"),
)


def default_logs() -> Path | None:
    if sys.platform == "win32":
        local = os.environ.get("LOCALAPPDATA")
        if not local:
            # Some stdio clients intentionally do not inherit LOCALAPPDATA.
            import ctypes
            folder = ctypes.create_unicode_buffer(260)
            if ctypes.windll.shell32.SHGetFolderPathW(None, 0x001C, None, 0, folder) != 0:
                return None
            local = folder.value
        if not Path(local).is_absolute():
            return None
        return Path(local) / "Wineglass" / "Wineglass" / "data" / "logs"
    if sys.platform.startswith("linux"):
        data = Path(os.environ.get("XDG_DATA_HOME", ""))
        if not data.is_absolute():
            data = Path.home() / ".local" / "share"
        return data / "wineglass" / "logs"
    return None


def _link(st: os.stat_result) -> bool:
    return stat.S_ISLNK(st.st_mode) or bool(
        getattr(st, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT
    )


def _safe_dir(path: Path) -> os.stat_result | None:
    if not path.is_absolute() or ".." in path.parts:
        return None
    if os.name == "nt":
        # Disallow UNC/device namespaces and mapped network drives. The
        # directory must be on a locally attached drive (fixed/removable/RAM).
        import ctypes
        if not re.fullmatch(r"[A-Za-z]:", path.drive):
            return None
        if ctypes.windll.kernel32.GetDriveTypeW(str(path.anchor)) not in (2, 3, 6):
            return None
    for part in (*reversed(path.parents), path):
        st = part.lstat()
        if _link(st) or not stat.S_ISDIR(st.st_mode):
            return None
    return st


def _regular(st: os.stat_result) -> bool:
    return stat.S_ISREG(st.st_mode) and not _link(st) and st.st_nlink == 1


def _same_object(left: os.stat_result, right: os.stat_result) -> bool:
    return bool(left.st_ino and right.st_ino and os.path.samestat(left, right))


def _read(path: Path, parent: os.stat_result) -> tuple[bytes, bytes, bool] | None:
    before = path.lstat()
    if not _regular(before):
        return None
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_BINARY", 0)
    with os.fdopen(os.open(path, flags), "rb", buffering=0) as source:
        st = os.fstat(source.fileno())
        current = _safe_dir(path.parent)
        if current is None or not _same_object(parent, current) or not _regular(st) or not _same_object(before, st):
            return None
        head = source.read(min(256, st.st_size))
        offset = max(0, st.st_size - LOG_BYTES)
        source.seek(offset)
        tail = source.read(min(st.st_size, LOG_BYTES))
    if offset:
        tail = tail.partition(b"\n")[2]  # The first line may only be a fragment.
    return head, tail, bool(offset)


def _report(head: bytes, tail: bytes, truncated: bool, timestamp: int) -> dict[str, Any]:
    first, separator, _ = head.partition(b"\n")
    header = HEADER.fullmatch(first.removesuffix(b"\r")) if separator else None
    runtime = None if not header else dict(zip(
        ("version", "os", "arch", "build_id"), (v.decode("ascii") for v in header.groups())
    ))
    footer = tail[:-1].rsplit(b"\n", 1)[-1].removesuffix(b"\r") if tail.endswith(b"\n") else b""
    code, sig = EXIT.fullmatch(footer), SIGNAL.fullmatch(footer)
    exit_code = None
    if code:
        raw = code[1]
        exit_code = int(raw, 16 if raw.startswith(b"0x") else 10)
        if not -(2**31) <= exit_code <= 2**32 - 1:
            exit_code = None
    signal = int(sig[1]) if sig and 0 < int(sig[1]) < 128 else None
    outcome = ("clean_exit" if exit_code == 0 else
               "failed" if exit_code is not None or signal is not None else "no_exit_record")
    category, component, suggested_test = "unclassified", None, None
    if outcome != "clean_exit":
        lowered = tail.lower()
        for marker, category_name, source, check in HINTS:
            if marker in lowered:
                category, component, suggested_test = category_name, source, check
                break
    return {
        "started_at_epoch_ms": timestamp, "runtime": runtime, "outcome": outcome,
        "exit_code": exit_code, "signal": signal, "category": category,
        "investigate": component, "suggested_test": suggested_test, "tail_truncated": truncated,
    }


def snapshot(root: Path | None, limit: int, failures_only: bool = False) -> dict[str, Any]:
    if not isinstance(limit, int) or isinstance(limit, bool) or not 1 <= limit <= MAX_RESULTS:
        raise ValueError("limit must be 1 through 5")
    reports: list[dict[str, Any]] = []
    skipped = 0

    def result(status: str) -> dict[str, Any]:
        return {"status": status, "reports": reports, "skipped": skipped}

    if root is None:
        return result("unavailable")
    try:
        parent = _safe_dir(root)
        if parent is None:
            return result("unavailable")
        candidates: list[tuple[int, int, str]] = []
        with os.scandir(root) as entries:
            for i, entry in enumerate(entries):
                if i >= MAX_ENTRIES:
                    return result("directory_limit_exceeded")
                name = NAME.fullmatch(entry.name)
                if name:
                    item = (int(name[1]), int(name[2]), entry.name)
                    if len(candidates) < MAX_FILES:
                        heapq.heappush(candidates, item)
                    else:
                        heapq.heappushpop(candidates, item)
        for timestamp, _, name in sorted(candidates, reverse=True):
            try:
                data = _read(root / name, parent)
            except OSError:
                data = None
            if data is None:
                skipped += 1
                continue
            report = _report(*data, timestamp)
            if not failures_only or report["outcome"] == "failed":
                reports.append(report)
                if len(reports) == limit:
                    break
        return result("ok" if candidates else "no_logs")
    except FileNotFoundError:
        return result("no_logs")
    except (OSError, RuntimeError):
        return result("unavailable")


def recent_launches(root: Path, limit: int, failures_only: bool = False) -> list[dict[str, Any]]:
    return snapshot(root, limit, failures_only)["reports"]
