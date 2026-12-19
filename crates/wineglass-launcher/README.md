# Wineglass Launcher

A native desktop library for local IPA files. It stays open separately from the Wineglass runtime and starts the chosen IPA in the existing **icomputer** executable. It doesn't upload, copy, decrypt, or patch the app.

## Build and run on Windows

From this repository, build the existing Wineglass runtime and the separate launcher:

```powershell
cargo build -p wineglass-cli --bin icomputer
cargo build --manifest-path crates/wineglass-launcher/Cargo.toml
```

Run the launcher with a specific runtime and optionally one local IPA:

```powershell
& .\crates\wineglass-launcher\target\debug\wineglass-launcher.exe --runtime .\target\debug\icomputer.exe --ipa 'C:\path\to\My Game.ipa'
```

If both executables are in the same folder, the launcher finds the runtime without the `--runtime` flag. Double-click a tile or right-click it for Open, Info, or Open file location. Use **Settings → Folders** to group IPAs by their source folders. Folder scans are shallow, local, and only use folders you select.

Appearance and folders are saved independently of runtime data. Scale, Vsync, status bar and clock format, guest dimensions and density, maximization, Windows sound output, and approved public network hosts are passed to the next app launch. Default network mode is Offline. Public host mode requires explicit host rules (optionally with a port); local networking is not enabled. Disabling Vsync depends on the display driver, and an app may hide its own status bar. Clear data is disabled.

## Verify without starting a game

```powershell
cargo test --manifest-path crates/wineglass-launcher/Cargo.toml
```

The test suite includes a fake child that captures arguments and environment. `--capture <directory>` renders the library, Info, Folders and Appearance views offscreen without creating launcher preferences or starting the game. `--inspect-ipa <file>` checks metadata and icon extraction.

Use --profile <JSON file> to keep a demo setup separate from the default launcher preferences. Developer settings can override the next launch's startup step limit (1 to 200,000,000); by default Wineglass chooses its own limit.

On Windows and Linux, **Developer → Game log console** is on by default. It opens a separate, read-only view of that launch’s runtime log. On Linux this is a native window, not a terminal: closing it leaves both the game and launcher running. On Windows, closing the console requests a normal game shutdown; it never closes the launcher.

For single-file release builds, see [packaging/README.md](packaging/README.md). Those packages include their matching runtime and do not contain IPAs.

Developer → Debug logging is off by default and independent of the game log console. It adds local timing summaries and status on the next launch and may affect performance.
