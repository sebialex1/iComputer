# Launcher UI — evidence

## What these images are, and are not

Every PNG in this folder prefixed `preview_` was rendered by compiling the real
`crates/wineglass-android/src/launcher_ui.rs` and its `launcher/` modules into an
offscreen egui + wgpu harness on this desktop machine, then painting one frame
into a 1170x2532 `Rgba8UnormSrgb` texture at `pixels_per_point = 3.0`
(logical 390 x 844 dp) and reading it back to PNG. Only the host-facing pieces
are stubbed: `appdata::Data`, `logfile::Log`, `wlog!` and `intent::PickOutcome`.
The log stub appends to the same log file the viewer reads, so the log screens
show real content, and touch input is delivered as real `egui::RawInput` pointer
events at the coordinates a finger would use.

They are not device screenshots. No Android runtime exists on this machine
(see `BLOCKERS.md` item 1). Use them to judge layout, hierarchy and widget
behaviour; do not cite them as APK evidence.

Harness output for the run that produced them: adapter `NVIDIA GeForce RTX
2060`, `screen_rect [[0,0]-[390,844]]`, `pixels_per_point 3`, every PNG
1170x2532.

## Library, one / four / nine apps per section

| File | Shows |
| --- | --- |
| `preview_library_1.png` | One real IPA (Block Drop) in one section. Left-aligned 4-column grid, 64 dp icon, single-line label, no empty-state copy, no overflow. |
| `preview_library_4.png` | Four real IPAs (Block Drop, Delta, Geometry Dash, WHITE ALBUM 2) with their real bundled icons read out of the IPA. |
| `preview_library_9.png` | Three sections (`DROP FOLDER`, `IMPORTED`, `TESTFLIGHT BUILDS`) with nine tiles. Each tile decodes a real IPA; only four distinct IPAs exist on this machine, so the nine tiles reuse those four bundles in different folders (hard links, distinct paths). The repetition is a fixture limit, not a launcher behaviour. |

Chrome is monochrome: near-black `rgb(10,10,10)` backdrop, white and neutral grey
type, one white primary action (`Import`), colour only from the app icons.

## Settings

| File | Shows |
| --- | --- |
| `preview_settings_top.png` | Full settings top: `APPEARANCE` (Icon size 64 dp, Grid 4 columns), `FOLDERS` (Imported apps, Drop folder with short display names, Import from drop folder, Rescan on resume), `LOGS` (View log) and the start of `ABOUT`. Section header to card gap is 8 dp, 24 dp between sections, rows 52 dp. |
| `preview_settings_bottom.png` | Same page scrolled: `ABOUT` with Wineglass Android 0.1.0, Commit, Display 390 x 844 dp @ 3.00x. |

Controls in these screens that act immediately and persist to `launcher.json`:
icon size steps 48/56/64/72 and grid 4/5 columns (both change the library grid on
the next frame), import from drop folder (real file copy plus rescan), rescan on
resume (gates the rescan the host triggers), View log.

"Commit" reads `not embedded` because no build script supplies a SHA; that is
recorded in `BLOCKERS.md` item 2 rather than faked.

## Log viewer: copy, share, clear

| File | Shows |
| --- | --- |
| `preview_log_viewer.png` | The in-app log viewer with the real log file tail (four real lines from the harness run), plus Copy / Share / Refresh / Clear. |
| `preview_log_copy.png` | After tapping Copy: the notice and the emitted action. Harness report line: `action: copy 161 chars` — the full log tail was handed to `Action::CopyText`. |
| `preview_log_clear.png` | After tapping Clear: the log file went from 218 bytes to 35 bytes, and its only line is `log cleared from the in-app viewer`, which is the confirmation write. The viewer is reloaded and shows the cleared log. |

Share uses the same path as Copy through `Action::ShareText`; the harness proves
the payload is emitted, not that Android's share sheet opens.

## App information sheet

| File | Shows |
| --- | --- |
| `preview_app_info.png` | Long-press on Block Drop: real bundle id `com.blockdrop.game`, `Version 1.0.82`, source folder, file name, real size `12.3 MB`, last opened. The sheet scrolls; its actions (Open, Hide app, Clear data) sit below the fold and were not captured. |

## Rescan-on-resume proof

The toggle is not decorative. `reloaded()` now logs its decision through
`wlog!`: `resume: rescanning the library` followed by
`library: rescanned, N app(s)` when on, `resume: rescan skipped, the setting is
off` when off. The library screens above contain the line
`library: rescanned, 4 app(s)` in their log dump, which is that path running.
