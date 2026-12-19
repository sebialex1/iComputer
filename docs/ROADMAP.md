# Roadmap

A compatibility milestone describes the specific behavior tested. An app launching or a test passing does not establish full app support, platform parity, or a ship date.

## Foundations delivered

- The parser/loader and bounded ARM64 interpreter run the project's own Mach-O fixtures. Supported classic and chained fixups are applied; unknown execution paths are reported rather than silently treated as supported.
- The UIKit scene and native Vulkan shell run the project-owned ARM64 calculator and real guest input callbacks.
- The pinned external StandardCalculator Release build was tested on Windows. The older [Debug import audit](targets/standardcalculator-imports.md) documents a different binary layout.
- The launcher and separate workers load supported local app bundles, map selected resources and app container operations, translate part of OpenGL ES, and support selected audio output and guest lifecycle behavior.

## Current validation target

Geometry Dash 2.208 is a local Windows compatibility test, not the scope of Wineglass. Menu, gameplay, audio output, and a run to the end of Stereo Madness were observed. The post-clear fix still needs a complete replay. Save persistence, online Featured, and some audio paths need independent checks. See [Compatibility](COMPATIBILITY.md) for the exact limits rather than treating this as a completed target.

The release targets Windows and Linux x86-64. The Windows executable passed local `--verify-bundle`. The Linux AppImage staging fixture passed, but clean AppImage launch and Linux gameplay still need hosted/native tests. Neither asset has been published.

## Priorities

1. Re-test full local level flow, including restart, level clear, and close/reopen. Keep fixtures for any missing API or CPU behavior that has a reproducible test case.
2. Broaden generic framework and rendering coverage. Validate the specific effects, inputs, and audio routes an app uses rather than adding app-specific workarounds.
3. Verify opted-in networking paths separately from offline play, with bounded policy and no assumptions about remote services or accounts.
4. Measure cold loading, slow guest callbacks, and host render or audio delays before optimizing. Document configuration and test coverage rather than target FPS.
5. Add more self-built or authorized test targets and validate release assets and app behavior independently on both platforms.

See [Architecture](ARCHITECTURE.md), [Performance](PERFORMANCE.md), and [Reuse and licensing notes](REUSE.md).
