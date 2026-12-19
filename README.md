# iComputer

**iComputer is an experimental iOS compatibility and translation layer for desktop computers, codenamed Wineglass.** Its launcher opens supported ARM64 iPhoneOS apps in native windows. iComputer interprets app instructions, implements selected iOS APIs, and draws through Vulkan without booting iOS.

[Planned downloads](#planned-downloads) · [Quickstart](#quickstart) · [Compatibility](docs/COMPATIBILITY.md) · [Build from source](#build-from-source)

## Planned downloads

iComputer targets **Windows and Linux x86-64**. These are the planned [GitHub Releases](https://github.com/sebialex1/iComputer/releases) assets, not published downloads:

| Platform | Release asset | Verification |
|---|---|---|
| Windows x86-64 | `Wineglass-Windows-x86_64.exe` | Local one-file bundle passed `--verify-bundle`; 13 launcher tests passed |
| Linux x86-64 | `Wineglass-Linux-x86_64.AppImage` | Staging fixture passed; a clean Linux AppImage launch and live gameplay still need hosted/native testing |

The Windows file includes the launcher and the Wineglass translation runtime. You do not need to download Wineglass separately. A Vulkan-capable graphics driver and Windows system libraries are still required. If `VCRUNTIME140.dll` is missing, install the [Microsoft Visual C++ v14 Redistributable for x64](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist/).

## Quickstart

1. Once your platform's asset is released, open the Windows executable or make the Linux AppImage executable (`chmod +x Wineglass-Linux-x86_64.AppImage`) and run it.
2. In the launcher, select a trusted, authorized, unencrypted ARM64 iPhoneOS `.ipa`. You can also paste its file path if the picker is unavailable. The source-built runtime accepts supported `.app` bundles as well.
3. Launch the app. It opens in a separate native window; the pointer acts as touch for supported apps. Keep it offline for the first test.

iComputer does not supply apps or Apple system files. It does not open encrypted app binaries and is not a security sandbox for untrusted apps.

## What has been tested

| App | Observed on Windows |
|---|---|
| [StandardCalculator](https://github.com/everettjf/copyapp) | The independently built unsigned ARM64 Release bundle opens, accepts keypad input, and performs calculator operations. It is not Apple's Calculator binary. |
| Geometry Dash 2.208 | The menu and local gameplay render, and audio output works in tested runs. A playtest reached the end of Stereo Madness. The post-clear fix has not been verified in a complete replay; progress was retained in a Windows save-and-reopen test. Online Featured remains blank, and some audio behavior remains unverified. |

An app that opens is not necessarily fully compatible. See [Compatibility](docs/COMPATIBILITY.md) for missing features and test scope, and [Launcher settings](docs/LAUNCHER-SETTINGS.md) for display, input, and log options.

## Build from source

Use stable Rust on a supported build host. A working Vulkan driver is needed for a native window.

```sh
cargo build --locked --release -p wineglass-cli --bins
cargo test --locked --workspace
cargo run --locked -p wineglass-cli -- doctor
cargo run --locked -p wineglass-cli -- inspect fixtures/calc_guest.macho
cargo run --locked -p wineglass-cli -- run fixtures/calc_guest.macho
```

The self-built fixtures do not require Apple SDK files. On Windows, the build outputs are `wineglass.exe` (CLI) and `icomputer.exe` (desktop entry point). The CLI also accepts `wineglass run ./Sample.ipa` or `wineglass run ./Sample.app`. See the [CI workflow](.github/workflows/ci.yml) for Linux build dependencies.

| Developer guides | |
|---|---|
| [Architecture](docs/ARCHITECTURE.md) | Loader, interpreter, frameworks, and rendering |
| [Performance](docs/PERFORMANCE.md) | How to measure frame, input, and loading delays |
| [Wineglass diagnostics MCP](tools/wineglass-mcp/README.md) | Connect a local AI client for crash summaries, troubleshooting and optional offline checks |
| [Roadmap](docs/ROADMAP.md) | Tested milestones and remaining work |
| [Reuse and licensing notes](docs/REUSE.md) | Clean-room workflow and third-party reference audits |
| [StandardCalculator import audit](docs/targets/standardcalculator-imports.md) | Historical Debug build findings and the Release regression |

When reporting a problem, include the iComputer build, host OS, app version, a short reproduction, and the relevant log lines. Remove private paths and app data. Do not attach the IPA, saves, credentials, or an unreviewed full log. Contributions should include a self-built reproduction or a focused test when possible.

The Rust workspace declares `MIT OR Apache-2.0` in [Cargo.toml](Cargo.toml). See [Reuse and licensing notes](docs/REUSE.md) for scope.
