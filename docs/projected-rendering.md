# Projected rendering and frame diagnostics

For a release build, use the CPU and indexed vertex options from the performance preview profile. The room rasterizer splits a projected window draw into disjoint row bands. Each band preserves triangle order. The 3D layer is limited to 640 pixels wide, while the interface stays at the window resolution. Unrecognized shader patterns still use the existing renderer. Screen-space reflections and SDR fog are approximations.

Interleaved vertex data is cached by buffer revision and format. Texture levels use weak object identity. Both caches are local to the GL context. The optional native asset path recognizes specific loader call sites in the tested Smash Hit 1.5.8 binary and falls back to guest code for other binaries. Set `WINEGLASS_DISABLE_FAST_ASSETS=1` to compare against guest decoding. The decoded asset cache is in memory only.

## Reproducing a run

Use an installed local copy of the app. In PowerShell, from the workspace root after building the release CLI, run

```powershell
$env:WINEGLASS_OFFLINE = '1'
$env:WINEGLASS_FAST_PAIR_PROBE = '1'
$env:WINEGLASS_FAST_INSTRUCTION_SLICE = '1'
$env:WINEGLASS_FAST_STRING_PATHS = '1'
$env:WINEGLASS_FAST_SCALAR_FP_MEMORY = '1'
$env:WINEGLASS_EXPERIMENTAL_INDEXED_ENDPOINT_CACHE = '1'
$env:WINEGLASS_HEADLESS_TICKS = '2500'
$env:WINEGLASS_HEADLESS_TAP = '240,429,198'
$env:WINEGLASS_HEADLESS_SECOND_TAP = '940,369,225;2050,424,191'
$env:WINEGLASS_HEADLESS_HOLD_TICKS = '4'
$env:WINEGLASS_CAPTURE_FRAME = 'tutorial.bmp'
$env:WINEGLASS_CAPTURE_TICKS = '950,1350,1850,2100,2300'
./target/release/icomputer.exe run $ipa --headless
```

Set `$ipa` to the local IPA path first. Tap coordinates assume an 844 by 390 display. The tap list must be strictly increasing and cannot overlap holds. The game also reads elapsed time, so the exact scene at a tick varies with machine speed.

For timing runs, omit captures and set `WINEGLASS_FRAME_TIMES=1`. The timing line at tick N measures the preceding iteration, including instrumentation and any input. A headless run measures throughput. For live pacing use `WINEGLASS_FRAME_STUTTER_TRACE=1` without `--headless` and check the publication gaps and skipped deadlines.

Unresolved imports and selectors in compatibility mode are logged on the first call and powers of two thereafter. Empty return registers do not implement missing side effects. Set `WINEGLASS_STRICT_IMPORTS=1` for strict import handling.
