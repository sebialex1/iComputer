# iComputer

**iComputer** (code name **Wineglass**) is a clean-room, open-source translation
layer that runs iOS apps in native desktop windows on **Linux first, Windows
second**. It is *not* an emulator and *not* a VM: an app running under
iComputer thinks it is on iOS, while the layer translates Mach-O loading,
ARM64 execution, Darwin syscalls, the Objective-C/Swift runtime, and
Foundation/UIKit APIs to the host OS — the way Wine works for Windows apps.

> **Status: experimental, phase 3.** No third-party Swift/iOS IPAs run yet
> and no Apple software is included, required, or redistributed. Wineglass
> now executes our own clean-room ARM64 Mach-O UIKit guest app
> (`fixtures/calc_guest.macho`): it builds a live `UIWindow` + `UILabel` +
> 19 `UIButton`s through `objc_msgSend` and runs real guest ARM64 callbacks
> on every click inside the Vulkan window. See `docs/ROADMAP.md` for what
> is done and what remains for external Swift apps (`everettjf/copyapp`).

## Launch an iOS bundle

Open **icomputer** to select an IPA or the Info.plist inside an .app folder.
Windows also accepts an IPA dropped onto icomputer.exe. From a terminal run

```sh
wineglass run ./Calculator.ipa
wineglass run ./Calculator.app
```

Use trusted, self-built or authorized unencrypted arm64 iPhoneOS samples.
The calculator target works on Windows. Other apps can stop at unsupported
instructions, framework calls, dynamic libraries or resource types. Bundle
contents are limited to 512 MiB in memory. Guest file mapping is partial
and does not provide a security boundary for untrusted apps.

Each bundle launch writes a local log. On Windows look under
`%LOCALAPPDATA%\Wineglass\Wineglass\data\logs`. On Linux use
`$XDG_DATA_HOME/wineglass/logs` (normally `~/.local/share/wineglass/logs`).
Containers live alongside logs under `containers/app-<bundle-id>`.
Logs can contain input, paths and guest strings. Review before sharing.

## The product is a window, not a console

Console output is debug logging only. The user-facing experience is a real
desktop window showing only the phone-sized app surface (390×844 logical
points, resizable with aspect preserved), mouse-as-touch input, keyboard
routing, a boot screen, and an off-by-default debug overlay (toggle with `F2`).

```sh
cargo run -p wineglass-cli -- doctor
cargo run -p wineglass-cli -- inspect fixtures/calc_guest.macho
cargo run -p wineglass-cli -- run fixtures/calc_guest.macho       # REAL guest ARM64 Mach-O UIKit Calculator!
cargo run -p wineglass-cli -- run fixtures/hello.macho            # opens the app window: "hello from iOS"
cargo run -p wineglass-cli -- run fixtures/hello.macho --headless # CI/tests: guest stdout only
cargo run -p wineglass-cli -- run fixtures/cfixture.macho --headless
cargo run -p wineglass-cli -- run --demo-calculator               # native shell preview (legacy)
```

## Compatibility Goal 001: StandardCalculator

The first real-app target is **StandardCalculator** from
[`everettjf/copyapp`](https://github.com/everettjf/copyapp) — an independently
built, clean-room rebuild of iOS Calculator behaviour (programmatic UIKit:
`UIWindow`, root `CalculatorViewController`, display label, digit buttons).
It is *not* Apple's Calculator binary (which is a private staged system app
with private entitlements and is explicitly not a target).

Goal: iComputer opens StandardCalculator in a native desktop window, renders
the UI through Vulkan, accepts mouse-as-touch input, and correctly handles
digits, clear, sign toggle, percent, decimal, `+ − × ÷`, and equals.

Today the shell includes a native calculator preview that already proves the
rendering/input/arithmetic path; the guest app itself arrives in phases 3–4
when the ObjC/Swift + UIKit runtime can execute it. We do not claim otherwise.

## Architecture (phase 1)

| Crate | Role |
|---|---|
| `wineglass-cli` | `wineglass` / `icomputer` binaries: `doctor`, `inspect`, `run` |
| `wineglass-macho` | 64-bit + fat Mach-O parsing, load commands, dyld bind opcodes, encryption rejection |
| `wineglass-loader` | Segment mapping into isolated guest memory, import-resolution plan, entry point |
| `wineglass-runtime` | Bounds-checked guest memory, CPU state, ARM64 interpreter spike, explicit stub dispatch |
| `wineglass-objc` | Objective-C class/selector registry skeleton |
| `wineglass-frameworks` | Foundation/UIKit/Darwin stub registry (`NSLog`, `UIApplicationMain`, `objc_msgSend`, …) |
| `wineglass-graphics` | Retained scene graph (future UIView/CALayer), calculator core, Vulkan/wgpu + egui app shell |
| `wineglass-tests` | Integration tests and fixture helpers |

See `docs/ARCHITECTURE.md`, `docs/ROADMAP.md`, `docs/COMPATIBILITY.md`, and
`docs/PERFORMANCE.md`.

## Engineering rules

- Rust first; C++ only where Dynarmic/Vulkan integration requires it.
- No Electron, no webview UI, no VM, no full iOS emulation.
- **Clean room only**: public documentation, observed behaviour, and our own
  test programs. No Apple binaries, IPAs, SDK files, private headers,
  decrypted apps, or Apple assets in this repository. Encrypted Mach-O
  binaries are rejected with a precise error — there is no DRM bypass.
- Linux first; Windows builds/tests run in CI and must not break by design.
- Hardware floor (design target): Intel i3-8100 + NVIDIA RTX 2060 6 GB.
  Comfortable target: Ryzen 7 5700X + RX 6700 XT. Graphics baseline:
  Vulkan 1.3 common features only.

## Building the fixture

`fixtures/hello.s` is our own minimal AArch64 assembly program (calls the
`_write` import once, returns 0). Rebuild it with clang + `ld64.lld`:

```sh
fixtures/build_hello.sh
```

No Apple SDK is involved. Parser tests also use synthetic Mach-O data built
in Rust, so `cargo test` works without any cross toolchain.

## License

Dual-licensed under MIT OR Apache-2.0. (Dynarmic, when integrated in a later
phase, is 0BSD — see `docs/ARCHITECTURE.md`.)
