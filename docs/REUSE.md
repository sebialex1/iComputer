# Reuse & Licensing Audit

Audit of [`atomsprout/vphone-windows`](https://github.com/atomsprout/vphone-windows)
(pinned commit `0905ed4b435dbcb00bec845632316d46ff37d76c`) and
[`everettjf/copyapp`](https://github.com/everettjf/copyapp)
(pinned commit `a889d3773b7e9b6e0196376e0cc0e871136f5646`).

> **Scope & rule:** No code from `vphone-windows` is vendored in this repository
> yet. iComputer / Wineglass is a lightweight iOS app translation layer
> (Linux first, Windows second) — **not** full iOS emulation, **not** QEMU, and
> **not** a vphone clone. No Apple binaries, firmware, IPAs, SDK files, private
> headers, decrypted apps, or DRM bypass are ever committed or required.

## 1. `atomsprout/vphone-windows` (`0905ed4b…`)

Per its root `LICENSE` and `docs/LICENSING.md`, `vphone-windows` is a composite
of separately licensed projects. Changes to each fork stay in that fork under
its own license.

| Component | Upstream / Path | License | Decision | Rationale |
|---|---|---|---|---|
| **Launcher, window shell, scripts, docs** | `atomsprout/vphone-windows` root (`app/`, `build/`, `docs/`, `tools/`) | **MIT** | **Reference / selective reuse candidate (ideas & UX)** | Permissive MIT license. Compatible with our MIT OR Apache-2.0 workspace. Note: their shell is Windows-oriented and wraps QEMU over sockets; our Rust/winit/wgpu/egui shell is already Linux-first and cross-platform. Only borrow design ideas or well-isolated helper patterns if needed, with full MIT attribution. |
| **vphone-linux scripts** | `vphone-linux/` (from `atomsprout/vphone-linux`, upstream `YahiaAngelo/vphone-linux`) | **MIT** (scripts only; deps keep their own licenses) | **Reject for core** | Orchestrates full-iOS VM creation, WSL, and APFS images — outside Wineglass's translation-layer scope. |
| **metal2vulkan** | `external/metal2vulkan` (`atomsprout/metal2vulkan`, upstream `steelbrain/metal2vulkan`) | **GPL-2.0-or-later OR LGPL-3.0-or-later** | **Possible separate component later (Phase 5+)** | Relevant only once Metal/CoreAnimation shaders need translation to Vulkan 1.3. Must **not** be statically linked into MIT/Apache-2.0 crates without respecting LGPL-3.0 relinking/dynamic-linking terms or isolating it behind a separate process/IPC boundary or Cargo feature. Keep strictly separate until Metal apps are in scope. |
| **reims-vgpu** | `external/reims-vgpu` (`atomsprout/reims-vgpu`, upstream `steelbrain/reims-vgpu`) | **GPL-2.0-or-later OR LGPL-3.0-or-later** | **Reject** | Implements Apple's paravirtual GPU protocol for a *full iOS guest VM*. Wineglass translates UIKit/CoreAnimation/Metal directly to the host Vulkan surface with no guest kernel/driver boundary. |
| **QEMU fork (`qemu-vphone`)** | `external/qemu-vphone` (`atomsprout/qemu-vphone`, based on `ChefKissInc/QEMUAppleSilicon`) | **GPL-3.0** as a whole (**AGPL-3.0** parts from ChefKiss; upstream QEMU mostly GPL-2.0-or-later) | **Reject** | Full-system emulation directly contradicts our non-VM/non-emulator goal, and AGPL-3.0/GPL-3.0 obligations would taint the repository if linked. |
| **vphone-cli** | `atomsprout/vphone-cli` (upstream `Lakr233/vphone-cli`) | **MIT** (own code) | **Reject** | VM management CLI for full virtual iPhones; not applicable. |
| **linux-apfs-rw** | `atomsprout/linux-apfs-rw` | **GPL-2.0** | **Reject** | Host filesystem driver for APFS disk images; Wineglass uses sandboxed app directories, not APFS images. |
| **usbmuxd** | `atomsprout/usbmuxd` | **GPL-2.0-only OR GPL-3.0-only** (utils LGPL-2.1-or-later) | **Reject** | USB device muxing for real/emulated iOS devices; unnecessary. |

### Attribution & separation requirements (if anything is reused later)

1. **MIT pieces (launcher/shell/docs):** Keep the original copyright notice
   (`Copyright (c) 2026 Everett`) and MIT license text in a dedicated
   `THIRD_PARTY_NOTICES.md` file alongside any adapted code, noting the source
   commit `0905ed4b435dbcb00bec845632316d46ff37d76c`.
2. **LGPL-3.0-or-later / GPL-2.0-or-later (`metal2vulkan`):** Do **not** vendor
   or statically link into `wineglass-graphics`. If adopted later for Metal-heavy
   apps, isolate it as a separate dynamically-linked component or out-of-process
   worker communicating over a documented IPC protocol, ship the corresponding
   license text, and provide exact pinned source commit information so users can
   replace/rebuild the library freely.
3. **GPL-3.0 / AGPL-3.0 (`qemu-vphone`, `reims-vgpu`, etc.):** Never link or
   vendor into this repository.

## 2. `everettjf/copyapp` (`a889d377…`)

| Field | Value |
|---|---|
| Repository | `https://github.com/everettjf/copyapp` |
| Pinned commit | `a889d3773b7e9b6e0196376e0cc0e871136f5646` |
| License | **Apache License 2.0** (`Apache-2.0`) |
| Target path | `examples/rebuild/StandardCalculator/` |
| Contents | `project.yml`, `README.md`, `Sources/AppDelegate.swift`, `Sources/CalculatorViewController.swift`, `playbooks/` |
| Clean-room status | Independent UIKit rebuild (bundle ID `dev.copyapp.standardcalculator`). No Apple executable, extracted artwork, account data, or signing credentials. |

### Policy for StandardCalculator

Even though `everettjf/copyapp` is Apache-2.0, we **prefer CI checkout over
vendoring**: `.github/workflows/build-standard-calculator.yml` checks out the
exact pinned commit `a889d3773b7e9b6e0196376e0cc0e871136f5646` on
`macos-latest`, generates the Xcode project with XcodeGen, builds an **unsigned
`iphoneos` `arm64`** `.app` bundle (`CODE_SIGNING_ALLOWED=NO`,
`CODE_SIGNING_REQUIRED=NO`), and uploads it as a GitHub Actions artifact.
No Apple binaries or Swift sources are committed to our repository.
