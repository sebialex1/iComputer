"""Linux/X11 native viewer smoke test. Use xvfb-run; no game or personal logs.

    xvfb-run -a /usr/bin/python3 crates/wineglass-launcher/tests/linux_log_window_smoke.py PATH/TO/wineglass-launcher

Requires python3-xlib, Xvfb/xauth, libxkbcommon-x11 and a Vulkan adapter (lavapipe works).
"""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from Xlib import X, display, protocol


def wait_for(predicate, description, process, timeout=30):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        if process.poll() is not None:
            raise RuntimeError(f"viewer exited before {description}: {process.returncode}")
        value = predicate()
        if value:
            return value
        time.sleep(0.1)
    raise RuntimeError(f"timed out waiting for {description}")


def main(executable):
    binary = Path(executable).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="wineglass-log-window-") as tmp:
        base = Path(tmp)
        logs = base / "wineglass" / "logs"
        logs.mkdir(parents=True)
        runtime_dir = base / "xdg-runtime"
        runtime_dir.mkdir(mode=0o700)
        env = dict(os.environ, XDG_DATA_HOME=tmp, XDG_RUNTIME_DIR=str(runtime_dir))
        env.pop("WAYLAND_DISPLAY", None)
        with subprocess.Popen(
            [sys.executable, "-c", "import sys; sys.stdin.buffer.read()"],
            stdin=subprocess.PIPE,
        ) as game:
            try:
                stamp = time.time_ns() // 1_000_000
                path = logs / f"launch-{stamp}-{game.pid}.log"
                initial = b"Wineglass synthetic startup\n"
                path.write_bytes(initial)
                viewer = subprocess.Popen(
                    [str(binary), "--log-view", f"{game.pid}:{stamp}"], env=env,
                    stdin=subprocess.DEVNULL,
                )
                conn = display.Display()
                try:
                    root = conn.screen().root
                    name_atom = conn.intern_atom("_NET_WM_NAME")
                    def find_window():
                        # xvfb-run starts an isolated display without a window manager.
                        for window in root.query_tree().children:
                            prop = window.get_full_property(name_atom, X.AnyPropertyType)
                            if prop and prop.value == b"Wineglass Game Log":
                                return window
                        return None
                    window = wait_for(find_window, "Wineglass Game Log window", viewer)
                    def pixels():
                        if window.get_attributes().map_state != X.IsViewable:
                            return None
                        geo = window.get_geometry()
                        if geo.width < 160 or geo.height < 160:
                            return None
                        im = window.get_image(0, 0, 160, 160, X.ZPixmap, 0xFFFFFFFF)
                        data = im.data
                        # Xvfb with a 24-bit screen uses 32-bit pixels. Uniform or
                        # cleared buffers do not prove the viewer actually drew.
                        colors = {data[i:i+4] for i in range(0, len(data), 4)}
                        return data if len(colors) > 8 else None
                    before = wait_for(pixels, "first rendered frame", viewer)
                    end = b"Fixture warning: visible\nWorker exit status: 0\n"
                    with path.open("ab") as out:
                        out.write(end)
                    wait_for(lambda: (current := pixels()) and current != before,
                             "updated rendered frame", viewer)
                    # Normal window-manager protocol, never a signal or a forced exit.
                    close = protocol.event.ClientMessage(
                        window=window, client_type=conn.intern_atom("WM_PROTOCOLS"),
                        data=(32, [conn.intern_atom("WM_DELETE_WINDOW"), X.CurrentTime, 0, 0, 0]),
                    )
                    window.send_event(close, event_mask=X.NoEventMask)
                    conn.flush()
                    if viewer.wait(timeout=10) != 0:
                        raise RuntimeError("closing the viewer returned an error")
                    if game.poll() is not None:
                        raise RuntimeError("closing the viewer affected the synthetic game")
                    if path.read_bytes() != initial + end:
                        raise RuntimeError("viewer modified the on-disk fixture")
                finally:
                    conn.close()
            finally:
                # The synthetic process exits normally on EOF.
                game.stdin.close()
                game.wait(timeout=5)
    print("Linux game log: window rendered, live output updated, close left game alive.")


if __name__ == "__main__":
    main(sys.argv[1])
