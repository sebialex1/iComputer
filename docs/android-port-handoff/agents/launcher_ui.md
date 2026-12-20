# Launcher UI (Android)

## Current files

- `crates/wineglass-android/src/launcher_ui.rs`
- `crates/wineglass-android/src/launcher/{theme,icons,library,prefs,logview}.rs`
- `crates/wineglass-android/build.rs`
- `crates/wineglass-android/harness/`
- The handoff status, blockers, evidence and `preview_*` PNGs

No desktop launcher, guest runtime, host platform or APK packaging source was
changed by this polish session.

## Port boundary and why UI layout could not be copied verbatim

The desktop structure and existing library/icon/prefs logic are retained:

| Desktop source | Android source | Ported behavior |
| --- | --- | --- |
| `library.rs` | `launcher/library.rs` | IPA zip/plist reading, icon candidate handling, CgBI decoding, display labels; scoped-source grouping/import added. |
| `icons.rs` | `launcher/icons.rs` | PNG decoding and an egui texture cache keyed by bundle path. |
| `log_tail.rs` | `launcher/logview.rs` | Real file tail, escaped-terminal cleanup and reusable read-only view model. |
| `prefs.rs` | `launcher/prefs.rs` | Hidden paths, last-opened and atomic JSON persistence; actual Android appearance options added. |
| `ui.rs` | `launcher_ui.rs` | Grouped icon-over-label grid, source sections and app-details interactions. |

A direct desktop `ui.rs` dependency is a platform blocker, not merely aesthetic:
it owns an eframe desktop window, keyboard focus/search, hover/right-click menus,
`rfd::FileDialog`, `explorer.exe`/`xdg-open` and screenshot capture. Android
supplies touch input and a host-owned Vulkan surface. Its host contract is
`frame(raw, size, ppp) -> (Context, FullOutput, Option<Action>)`. The unpainted
window plumbing, keyboard/hover paths and OS file dialogs therefore cannot be
reused; the library behavior and touch-appropriate interaction model are.

## Current design

- Neutral `rgb(10,10,10)` backdrop, near-black cards, hairline dividers and
  white/gray text. No chrome gradients, glow, colored switches, badges, counts
  or labels implemented as emoji. Legacy accent preferences are ignored.
- 16 dp content margins, 16 dp card padding, 52 dp setting rows, 8 dp section
  header/card gap and 24 dp between groups. Minimum target height 44 dp.
- Consistent 12 dp corner family: compact white Import is rectangular, not a
  stadium-shaped pill. The Settings gear remains a single 44 dp target.
- Four portrait columns by default (five supported), 64 dp icons, centered
  one-line measured-pixel ellipsis, 12 dp row spacing and 24 dp only between
  folders. Sparse folders no longer have a large trailing gap.
- Folder captions are simple local names. Settings exposes the meaningful
  scoped-storage labels `Apps` and `Inbox`; never a `/home` or test fixture path.
- Settings only has functional launcher state: appearance, import from the
  drop folder, rescan-on-resume, hidden-app restore, real log actions and About.
  Unsupported runtime settings are deliberately omitted with an owner plan.
- The app sheet is bottom-anchored. It has a 56 dp icon, bundle id/version,
  source, size and last-opened. Open and Hide sit together outside the details
  scroll. No redundant file-name row, no fake Clear data.

## Host interface

```rust
pub enum Action {
    Launch(std::path::PathBuf),
    ImportIpa,
    CopyText(String),
    ShareText(String),
}

impl LauncherUi {
    pub fn new(data: crate::appdata::Data) -> Self;
    pub fn frame(&mut self, raw: egui::RawInput, size: [u32; 2], pixels_per_point: f32)
        -> (egui::Context, egui::FullOutput, Option<Action>);
    pub fn reloaded(&mut self);
    pub fn pick_finished(&mut self, outcome: crate::intent::PickOutcome);
}
```

There is intentionally no fake `ClearAppData` or runtime preference action.
Host clipboard/share/picker behavior is not proven by UI-side action emission.

## Build identity

`build.rs` uses `WINEGLASS_COMMIT` when provided, otherwise `git rev-parse
--short=12 HEAD`, and exports `cargo:rustc-env=WINEGLASS_COMMIT`. The
independent preview harness intentionally sets `WINEGLASS_COMMIT=preview`.
Without an identity, `unavailable` is explicit; there is no hardcoded stale SHA.

## Reproduction and verification

From `crates/wineglass-android`:

```sh
ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 \
  cargo ndk -t arm64-v8a -P 26 check --locked
ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 \
  cargo ndk -t arm64-v8a -P 26 build --locked
CARGO_BUILD_JOBS=2 cargo test --offline --locked --manifest-path harness/Cargo.toml
# Optional reduced output:
CARGO_BUILD_JOBS=2 cargo test --offline --locked --manifest-path harness/Cargo.toml \
  --test launcher_ui ui_tests:: -- --test-threads=1
```

Results and exact scope are in `../EVIDENCE.md`: gates pass, 8 logic tests pass,
three UI flows pass, one touch-drag regression is ignored pending its blocker.
The harness unit suite repeats the same 8 module tests when nested under the
full launcher; don't count them as 16 independent behaviors.

To recreate screenshots from the crate directory:

```sh
WINEGLASS_COMMIT=preview \
WINEGLASS_OUTPUT_DIR=../../docs/android-port-handoff/agents \
CARGO_BUILD_JOBS=2 cargo run --offline --locked --manifest-path harness/Cargo.toml
```

Harness source modules are relative to `../src`, not a user-home checkout path.
The fixtures are generated metadata/ipa zip files with generated RGB icons under
the system temporary directory. No downloaded IPA is read or copied. Host
activity, log and JNI types are the only stubs. The wheel in settings capture
is explicitly a desktop input event, not a substitute for phone touch testing.

## Remaining next step

Restore and solve the ignored `touch_drag_scrolls_settings` test: it currently
observes the Settings section marker at the same y coordinate before and after
the pointer drag. Do not remove the blocker by deleting the test. Once resolved,
rerun all harness tests, capture the scrolled page using the corrected drag and
run the Android check/link. Device installation/JNI/audio/property testing then
requires an ARM64 phone; CI owns the release APK.
