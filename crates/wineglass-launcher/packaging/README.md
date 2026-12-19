# Wineglass release packages

The packages contain the launcher and the matching Wineglass runtime only. Supply your own local, compatible IPA in the launcher. No games, user files, or logs are included.

## Build a draft on GitHub

In **Actions → Wineglass release**, select **Run workflow** on the default branch and enter an unused version such as **v0.1.0**. GitHub builds and verifies the Windows executable and Linux AppImage, then attaches both to a draft release. Review its files and notes in **Releases** before publishing. The manual workflow does not create or move a tag.

Pushing a protected version tag remains the separate automatic publishing path.

## Windows x86-64

From the repository root:

```powershell
cargo build --locked --release -p wineglass-cli --bin icomputer
$env:WINEGLASS_EMBED_RUNTIME = (Resolve-Path .\target\release\icomputer.exe).Path
cargo build --locked --release --manifest-path crates/wineglass-launcher/Cargo.toml --features bundled-runtime
Copy-Item crates/wineglass-launcher/target/release/wineglass-launcher.exe Wineglass-Windows-x86_64.exe
$p = Start-Process -FilePath (Resolve-Path .\Wineglass-Windows-x86_64.exe) -ArgumentList '--verify-bundle' -WindowStyle Hidden -Wait -PassThru
if ($p.ExitCode -ne 0) { exit $p.ExitCode }
```

Open the single executable normally. Its bound runtime is installed in a content-keyed subdirectory of Wineglass Launcher's per-user cache. Installation is atomic; the launcher compares cached bytes with the embedded payload and does not execute a modified file. Moving the executable or installing a new release does not move preferences, per-app data or logs. If a local cache executable is damaged, close that runtime and remove its version-specific cache directory before retrying.

## Linux x86-64

Build on a Linux distribution compatible with the minimum OS versions you support. Set `LINUXDEPLOY`, `APPIMAGETOOL`, and `APPIMAGE_RUNTIME` to the absolute paths of trusted, pinned upstream packaging tools and the x86-64 AppImage runtime.

```bash
cargo build --locked --release -p wineglass-cli --bin icomputer
WINEGLASS_EMBED_RUNTIME="$(realpath target/release/icomputer)" \
  cargo build --locked --release --manifest-path crates/wineglass-launcher/Cargo.toml --features bundled-runtime
bash crates/wineglass-launcher/packaging/build-appimage.sh \
  target/release/icomputer crates/wineglass-launcher/target/release/wineglass-launcher \
  "$PWD/Wineglass-Linux-x86_64.AppImage"
APPIMAGE_EXTRACT_AND_RUN=1 ./Wineglass-Linux-x86_64.AppImage --verify-bundle
```

The AppImage bundles the matching runtime and its relocatable libraries. The host still needs a compatible desktop and graphics driver, including Vulkan for the guest runtime. The smoke check runs only the bundled runtime's help command; no game, graphics window, or account is involved. If FUSE isn't available, current AppImage runtimes can use `APPIMAGE_EXTRACT_AND_RUN=1`.

Use **Paste IPA path** for local IPAs on Linux. On-disk game logs are available on both platforms. The game log opens as a Windows console or a separate Linux viewer; closing the Linux viewer leaves the game running. The native file-picker UI is currently Windows-only.

The launcher keeps its preferences in the platform's per-user Wineglass Launcher configuration directory. The runtime keeps its game data and game logs in the separate platform's per-user Wineglass data directory, with logs under `logs`. Those paths do not depend on the executable's location or release version.

References: [Cargo build scripts](https://doc.rust-lang.org/cargo/reference/build-scripts.html), [AppDir specification](https://docs.appimage.org/reference/appdir.html), and [Packaging native binaries](https://docs.appimage.org/packaging-guide/from-source/native-binaries.html).
