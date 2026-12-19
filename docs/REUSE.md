# Reuse and licensing notes

Wineglass uses public documentation, observed behavior, clean-room fixtures, and targeted tests. App compatibility work does not require adding Apple binaries, firmware, SDK files, private headers, decrypted apps, or third-party IPA files to the repository. The Rust workspace manifest declares `MIT OR Apache-2.0`; dependencies retain their own licenses.

The following records document past source-reuse decisions. They are not a review of current upstream releases or of a packaged binary.

## vphone-windows reference audit

[`atomsprout/vphone-windows`](https://github.com/atomsprout/vphone-windows) was reviewed at `0905ed4b435dbcb00bec845632316d46ff37d76c`. No code from that project has been vendored in Wineglass. Full iOS virtualization, firmware, and device emulation are outside Wineglass's architecture.

| Area reviewed | Recorded decision |
|---|---|
| Root launcher, window shell, tools, and documentation | Reference for UX ideas only. Wineglass uses its own Rust/winit/wgpu shell. |
| vphone-linux scripts and vphone-cli | Not used; intended for managing full virtual iPhones. |
| QEMU fork and reims-vgpu | Not used; require a guest OS/virtual-device boundary that Wineglass does not have. |
| metal2vulkan | Not integrated. Any later consideration would require a fresh architecture and licensing review. |
| linux-apfs-rw and usbmuxd | Not used; app containers are ordinary host directories, and Wineglass does not need device multiplexing. |

Check the exact revision and its license files before proposing reuse. Preserve required notices and confirm distribution obligations for the actual component and integration. Historical decisions do not certify a future package.

## StandardCalculator fixture

[`everettjf/copyapp`](https://github.com/everettjf/copyapp) is pinned at `a889d3773b7e9b6e0196376e0cc0e871136f5646` (recorded as Apache-2.0). The fixture source is `examples/rebuild/StandardCalculator/`. It is an independent UIKit rebuild, not Apple's Calculator executable.

The [fixture workflow](../.github/workflows/build-standard-calculator.yml) checks out the pinned source on macOS, generates an Xcode project, and builds an unsigned Release `iphoneos` ARM64 `.app` with debug dylibs and previews disabled. It saves build and inspect artifacts in Actions. The upstream Swift source and built app are not vendored in Wineglass. The [import audit](targets/standardcalculator-imports.md) distinguishes the early Debug artifact from the Release fixture used for later testing.
