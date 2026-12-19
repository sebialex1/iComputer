# Launcher settings and guest workers

Appearance and library settings affect the launcher. Settings passed to an app worker take effect on the next launch; they do not mutate a running game or the Windows display mode.

## Library and logs

- In **Folders**, watching is on by default. It refreshes roughly every five seconds and lists only direct `.ipa` files in the chosen folders, not files in their subfolders. Paste a file path if the picker is unavailable. The Windows native picker opens asynchronously.
- **Developer → Game log console** is on by default on Windows and Linux. It shows a local, read-only view of this launch’s worker log. On Linux, closing the native log window leaves the game running; use the game window to quit and save. On Windows, closing the console requests a normal game shutdown. Opening or sharing a log does not grant app or network permissions.
- Windows logs are under `%LOCALAPPDATA%\Wineglass\Wineglass\data\logs`. On Linux, look under the Wineglass per-user data directory, typically `$XDG_DATA_HOME/wineglass/logs` (normally `~/.local/share/wineglass/logs`). App containers live beside `logs` under `containers/app-<bundle-id>`. These paths are separate from the IPA library.
- The console emphasizes important events and warnings. The saved log retains the unfiltered runtime output. Enable **Developer → Debug logging** before launching an app for more detail in the saved log. Debug logging is off by default and can add overhead.
- Logs can include guest output, paths, and input. Review and redact them before sharing. Only the first nonempty GLES present is logged by default; real errors are still reported.

## Native presentation

| Setting | Worker environment | Effective behavior |
|---|---|---|
| Window scale | `WINEGLASS_WINDOW_SCALE`, integer `50`–`200` | Defaults to 100%. Scales the initial native window and later guest-dimension auto-resizes, not guest points or framebuffer pixels. Ordinary resizing remains aspect-fit. Maximized or fullscreen windows are not resized by guest-dimension changes. |
| VSync | `WINEGLASS_VSYNC=0` or `1` | Defaults to on (FIFO). Off selects Immediate only if the Vulkan surface advertises it; otherwise VSync remains on. It is not a guest FPS cap or a monitor refresh setting. |
| Status bar | `WINEGLASS_STATUS_BAR=0` or `1` | Defaults to on when the app allows it. Off hides the host status bar and suppresses its time, link, and battery polls. On never overrides the app's hidden-status preference. |
| Clock format | `WINEGLASS_CLOCK_24H=0` or `1` | Unset follows locale formatting. This changes only the host-drawn status-bar clock. |

Invalid values fall back only for the affected setting. Presence of `WINEGLASS_WINDOW_MAXIMIZED` starts maximized; window scale still determines the windowed size.

## Other worker options

- `WINEGLASS_GUEST_SCREEN=WIDTHxHEIGHT` sets logical guest points (240–2048 per side). The app orientation still determines width versus height. `WINEGLASS_GUEST_SCALE=2` selects 2× guest drawable density where supported; it is not the native window scale.
- Windows audio uses the selected host backend. `WINEGLASS_ENABLE_AUDIO` is enabled by presence; remove it to disable audio on a manual worker/CLI launch. `WINEGLASS_AUDIO_BACKEND=wasapi` requests WASAPI explicitly; unset or `winmm` selects WinMM. An explicit WASAPI open failure does not silently select another backend.
- **Networking** defaults to **Offline**. **Approved hosts** limits outbound traffic to named public hosts on the approved list. **All hosts** allows public destinations requested by the game and still excludes local or private hosts. For direct CLI testing, `WINEGLASS_OFFLINE` is presence-based. Explicit public-host tests use `--allow-public-host=HOST[:PORT]` for each approved host with the offline flag unset (default port 443). Do not combine with `--allow-local-network` or headless. Unsetting offline without a host list does not opt into the stricter allowlist. Online features are not guaranteed to work.
- The native window routes pointer events to supported guest touch handlers. General controller remapping and a user-set guest FPS cap are not supported.
- For brief investigations, `WINEGLASS_GLES_PRESENT_SUMMARY=1` emits at most one frame summary every two seconds. `WINEGLASS_RESOURCE_PHASE_TRACE=1` records bounded resource-phase timings. See [Performance](PERFORMANCE.md) for more diagnostics.
