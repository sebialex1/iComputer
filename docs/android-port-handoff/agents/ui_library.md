# ui_library (#18)

## Scope
Library grid polish; library*.rs port check. No rewrite.

## Files changed
None in src. Regenerated preview_library_{1,4,9}.png (+ other preview_* and preview_evidence.log, as the harness writes them all). These are desktop harness previews, NOT device evidence.

## Commands run
WINEGLASS_OUTPUT_DIR=../../docs/android-port-handoff/agents WINEGLASS_COMMIT=preview /tmp/wg-build.sh run --offline --locked --manifest-path harness/Cargo.toml (from crates/wineglass-android)

## Test output
Harness ran to completion; log: "library: rescanned, 4 app(s)".

## Measured evidence / visual inspection
- 1 and 4 apps: black bg, white text, colour only from fixture icons, no badges/counts/pills/glow. Clean.
- Defects found (all in launcher_ui.rs, not mine):
  1. Header action is a bare "+" icon, not the white Import button (launcher_ui.rs ~line 450, theme::Glyph::Plus icon_button). Required: white filled "Import" button.
  2. 4-column grid truncates "Geometry Dash"-style names to "Geometry D…" (cell width ~ 7px margin in elide_to, line ~579). Consider 3 columns or two-line labels.
- preview_library_9.png is identical to _4: the 9-count fixtures reuse the same 4 bundle ids, and scan() de-duplicates by CFBundleIdentifier (correct behaviour). The harness needs 9 distinct ids to exercise 9 tiles; harness/src/main.rs is not mine.
- library.rs is scan/IPA logic only (no drawing); nothing to unslop there. Not device tested.

## Blockers
9-app grid not actually rendered (see above).

## Requested integration
To ui_settings (launcher_ui.rs): replace the Plus icon_button with a white-filled "Import" button (theme text black on white, rounded), keep Settings gear; fix grid label truncation. Harness owner: generate 9 distinct bundle ids.

## Exact next step
Apply the header patch, give harness 9 unique ids, rerun the preview command, re-inspect.

## Update (final)
- harness/src/main.rs: FIXTURES expanded to 9 distinct bundle ids; the 9-app case spreads them over Imported (5), "TestFlight Builds" (3), Drop folder (1).
- ui_settings applied the white Import button and the label fix. Regenerated previews (desktop harness, not device evidence) inspected: 1/4/9 are black/white, white Import pill, gear, full names ("Geometry Dash" untruncated), colour only from fixture icons, no badges/counts/glow. 9-app screen renders 9 tiles in 3 groups without clipping.
- Harness `check` passes; not device tested.
