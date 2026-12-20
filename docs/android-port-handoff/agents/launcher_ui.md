# Launcher UI (Android)

Owner: launcher UI. Files I own, and the only ones I touched:

- `crates/wineglass-android/src/launcher_ui.rs`
- `crates/wineglass-android/src/launcher/{theme,icons,library,prefs,logview}.rs`

Nothing is committed or pushed.

## Ported from the desktop launcher, file by file

The desktop launcher in `crates/wineglass-launcher/src/` is not a dependency and
was not modified; its code was adapted into the Android crate.

| Desktop file | Android file | What was ported, what changed |
| --- | --- | --- |
| `library.rs` (332 lines) | `launcher/library.rs` (447) | The IPA pipeline is a direct port: zip open, `Info.plist` read through `plist`, `CFBundleIconFiles`/`CFBundleIcons` name collection, `read_ipa`, `AppInfo`/`AppIcon`, CgBI (Apple PNG) decode, plus `size_label`/`opened_label`/`elide`. Android additions: scan merges the imported-apps root with the drop folder, groups by source folder, and skips a drop-folder file whose name already exists in the library so `import_from_drop` cannot produce duplicates. |
| `icons.rs` (278) | `launcher/icons.rs` (209) | The desktop texture-cache idea ported to a plain `egui::Context` cache keyed by path, with LRU-ish retention so hidden apps release textures. Desktop's theme/size coupling dropped. |
| `log_tail.rs` (227) | `launcher/logview.rs` (118) | Tail read from the end of the log with a line-boundary trim, plus the ANSI/OSC stripping state machine, ported almost verbatim; the desktop console window and its filters were not ported because the Android viewer is a single read-only page. |
| `prefs.rs` (152) | `launcher/prefs.rs` (118) | Hidden bundles and last-opened timestamps, atomic save through a temp file and rename, size-capped load. Android adds `rescan_on_resume`, `icon_size`, `columns`. |
| `ui.rs` (1118) | `launcher_ui.rs` (1110) | Layout ideas only: grouped grid by source folder, icon-over-label cells, uppercase group label, per-app sheet. The file itself is a rewrite; see below. |
| — | `launcher/theme.rs` (484) | New. The desktop launcher has no theme module (styling is inline in `ui.rs`); Android needs one design system for the monochrome pass and shared row/toggle/pill widgets. |

## Why `ui.rs` was rewritten instead of ported

Not preference: the desktop file cannot compile or behave on Android. Concrete
blockers, with the lines they come from in `crates/wineglass-launcher/src/ui.rs`:

1. Keyboard and focus. The desktop library has a search `TextEdit` (line 519),
   `Key::Enter` to open (631), Enter-to-commit and `Key::Escape` to close
   (769, 799). Android has no keyboard and no focus ring; the launcher receives
   `egui::RawInput` with touch events only. A search box would be a dead field.
2. Hover and context menus. `res.hovered()` (606) and `res.context_menu(...)`
   (639) drive desktop affordances. Touch has no hover, and a long-press menu is
   the correct replacement, which is what the app sheet is.
3. Desktop shell. Import uses `rfd::FileDialog` (1050) and "open file location"
   spawns `explorer.exe`/`xdg-open` (738-742). There is no shell and no `rfd` on
   Android; the SAF picker is `crate::intent::pick_ipa` and the launcher can only
   ask for it by returning `Action::ImportIpa`.
4. Desktop debugging. `capture_screen`/`capture_menu` (181-197) exist to take
   screenshots of the desktop window; meaningless on device.
5. Different host contract. Desktop `ui.rs` owns an eframe app and its window;
   Android's contract is one function, `frame(raw, size, ppp) -> (Context,
   FullOutput, Option<Action>)`, with the host owning the surface and the clock.
   Everything about window creation, `request_repaint`, and eframe plumbing has
   no counterpart.

What survived as behaviour: grid grouped by folder with the folder name above
it, icon-above-label cells with elided names, per-app sheet with bundle id,
version, size, last opened, and hide/restore.

## Public surface (final signatures)

```rust
pub struct LauncherUi;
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

The host dispatches on all four `Action` variants, opens the picker for
`ImportIpa`, and reports the result back through `pick_finished`.

## Functional, verified by rendering and by log output

- Library scan of real `.ipa` files, real icons decoded from the bundles
  (including CgBI PNGs), grouped by source folder, left-aligned 4-column grid
  (5 columns optional), 64 dp icons by default, measured-pixel label eliding.
- Launch: tap emits `Action::Launch(path)` and records the open time.
- Import: `Import` emits `Action::ImportIpa`; `pick_finished` reports
  imported/cancelled/failed; drop-folder import is a real copy plus rescan.
- App sheet: real bundle id, version, size, source, last opened; hide app;
  restore from settings.
- Settings: icon size and grid columns (apply next frame, persist), rescan on
  resume (gates the real rescan, logged), import from drop folder, view log.
- Log viewer: reads the log tail, strips terminal escapes, Copy and Share emit
  `CopyText`/`ShareText`, Clear truncates the file and reloads (verified: 218
  bytes to 35 bytes in the harness run).
- Monochrome Unslop chrome: flat `rgb(10,10,10)` background, neutral greys, no
  gradients or tint, colour only from app icons, one white primary action.

## Stubbed, and honest about it

- `Clear data` in the app sheet writes `wlog!` and shows a notice; per-app guest
  data deletion needs a host API.
- Clipboard and share sheet are `Action`s; device behaviour is unverified here.
- Commit in About prints `not embedded` until a build script supplies
  `WINEGLASS_COMMIT` (see `BLOCKERS.md`).
- Runtime settings (display scale/fit/rotation, audio, input, performance,
  compatibility, storage) are not shipped, because no launcher-scoped control can
  reach the renderer or guest. Full list and plan in `BLOCKERS.md` item 3.

## Commands run, and results

Iteration check (the required verification command):

```
cd /home/mxxme/iComputer/crates/wineglass-android
ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 cargo ndk -t arm64-v8a -P 26 check --locked
```

Result: exit 0, `Finished dev profile [unoptimized + debuginfo] target(s)`,
warnings only from `wineglass-host`, `wineglass-frameworks`, and the
pre-existing `appdata.rs`/`logfile.rs`/`renderer.rs` items. Zero warnings from
`launcher_ui.rs` or `launcher/*`.

Linked artifact:

```
ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 cargo ndk -t arm64-v8a -P 26 build --locked
```

Result: exit 0, produced
`target/aarch64-linux-android/debug/libwineglass_android.so`.

Logic harness `/tmp/launcher_logic` (desktop, `cargo test --offline`):
`test result: ok. 8 passed; 0 failed` covering icons, library, logview, prefs and
theme.

Screenshots: see `EVIDENCE.md`. They are `preview_*` PNGs rendered offscreen from
the same egui code at 1170x2532, clearly labelled as previews rather than device
evidence, for the reason in `BLOCKERS.md` item 1.

## Design decisions

- Spacing on a 4/8/12/16/24 scale: 16 dp side margins, 24 dp between section
  groups, 8 dp section header to card, 52 dp rows, 44 dp minimum touch target.
- Grid measured from `raw.screen_rect`, never `ui.available_width()` inside a
  `ScrollArea`, which reports an unbounded width; that was the original
  right-aligned single-column bug.
- Labels elided against measured pixels, so a long name truncates with an
  ellipsis instead of being clipped by the screen edge.
- Glass treatment reduced to flat surfaces: backdrop `rgb(10,10,10)`, card
  `rgb(21,21,21)`, hairline dividers `rgb(33,33,33)`, radius 16. Translucent
  white was removed after it composited in linear space and looked grey.
