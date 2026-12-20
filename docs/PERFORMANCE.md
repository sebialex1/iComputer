# Performance and diagnostics

Measure the guest, the native renderer, and input separately. A slow guest update can hold an old frame on screen while the native window is otherwise healthy. A first-use texture conversion can also stall one host frame without affecting sustained gameplay.

## Current execution model

Wineglass interprets ARM64 instructions and caches raw instruction words. It does not generate or cache native JIT code. A release build reduces host-side overhead, but does not remove work done by the app itself.

Guest display links pace callbacks. The renderer wakes for new frames and presents through Vulkan; it can coalesce publications when the host is busy. Turning off VSync where supported does not speed up guest logic or bypass the app's own pacing. Guest drawable density changes pixel work independently of native window size.

Hardware examples from early development are not minimum requirements or performance guarantees. Use `wineglass doctor` to check the host's reported Vulkan adapter and CPU features, then measure the app path that matters. See [Launcher settings](LAUNCHER-SETTINGS.md) for display controls.

## Opt-in performance preview

With a launcher built from this source, copy [performance-preview.json](performance-preview.json) to a writable file and start the launcher with `--profile PATH_TO_COPY`. Select a supported, authorized app in the launcher. This example starts offline, uses a 500 million instruction startup limit, and opts in to a 30-second watchdog for interpreted live display callbacks. The watchdog is checked while Wineglass can run its guest loop; it cannot preempt a synchronous host call. With no override, the runtime keeps its existing step-based limit for a live callback.

The profile enables faster guest instruction dispatch and memory operations, plus guarded Vulkan framebuffer and effect paths. Unsupported state still uses the existing fallback. The optimizations and extra diagnostics are not on by default. Windows level-load replays showed gains on some paths, not all; this is not a compatibility guarantee or a general FPS improvement. Reopen without the preview profile to return to the ordinary launcher settings.

## Opt-in traces

Set only the flags needed for the next run. These are diagnostics, not performance switches.

| Flag | Measures |
|---|---|
| `WINEGLASS_FRAME_STUTTER_TRACE=1` | Guest publication and host submission cadence, frame gaps, skipped work, and publication age |
| `WINEGLASS_HOST_FRAME_TRACE=1` | Slow native redraw phases, including UI content, texture updates, and surface acquire/submit |
| `WINEGLASS_GUEST_CALLBACK_PROFILE=1` | Slow display callbacks, guest instruction counts, sampled address pages, and bounded stub timings |
| `WINEGLASS_RESOURCE_PHASE_TRACE=1` | Startup/warmup and slow live batches: image decode, plist parsing/bridge, and GLES texture uploads with null versus pixel data |
| `WINEGLASS_INPUT_STAGE_TRACE=1` | Native event receipt to queue, queue to guest, and guest input-service duration |
| `WINEGLASS_GLES_PRESENT_SUMMARY=1` | A frame and draw-batch summary at most every two seconds |

The resource trace records counts, bytes, and elapsed time, not asset names or contents in its new summary lines. Timing caps mean that only the stated number of calls were measured. A hot guest address is a sampling result, not a full call trace. Debug logs can still contain private data outside these summaries.

For a reproducible report, note the build, host/GPU, app version, guest display scale, and whether the slowdown is at startup, first level entry, first death/restart, or during sustained play. Compare equivalent actions and settings. Do not present synthetic benchmark speedups as whole-game improvements.
