# ui_settings (#19)

## Scope
Settings completeness/hierarchy; touch-drag scroll blocker.

## Files changed
None in source. `launcher/settings*.rs` does not exist; the settings page is `settings_page` in `launcher_ui.rs` (owned by launcher_ui). Only this log was written.

## Commands run
Read-only inspection (rg/sed/git status) of launcher_ui.rs, audio.rs, display.rs, platform.rs, appdata.rs, BLOCKERS.md. No cargo, no phone.

## Findings
Existing sections: Appearance (icon size, grid), Folders (IPA folder, rescan on resume), Hidden apps (restore), Logs, About (version, commit via WINEGLASS_COMMIT). All real.
Runtime contracts checked: audio.rs only exposes `host_output_available()` (no volume/enable pref); display.rs has `enter_fullscreen`/`set_orientation` (per-launch orientation, no persisted user mode); no frame cap, input mapping, compat toggle, or per-app storage accounting API exists. So no new controls were added (adding them would be fake).

## Touch-drag scroll
Cause is not in my files: `settings_page` sets `.drag_to_scroll(false)` on the "settings-scroll" ScrollArea (comment: host gesture arbitration handles touch scroll). The ignored harness test `touch_drag_scrolls_settings` replays raw pointer drags without that host arbitration, so the marker never moves. Either the test must emulate the host's scroll path, or drag_to_scroll must be enabled (risk: fling after aborted press noted in the comment). Needs launcher_ui owner; not verified on device.

## Previews
preview_settings_top/bottom not regenerated: no settings source changed, so output would be identical.

## Blockers (for BLOCKERS.md)
- Display: no persisted scale/fit/rotation/status-bar preference contract (display.rs only sets per-launch orientation). Owner: host/platform.
- Audio: audio.rs has only `host_output_available()`; no enable/volume contract. Owner: guest_runtime.
- Input: no calibration/controller-mapping contract in platform.rs/touch.rs. Owner: host/platform.
- Performance: no frame cap/budget control. Owner: guest_runtime/platform.
- Compatibility: no validated diagnostic/stub-policy API. Owner: guest_runtime + framework stubs.
- Storage: no per-bundle data location/size/delete API. Owner: guest_runtime.
- Touch drag: `drag_to_scroll(false)` in settings_page conflicts with test; owner launcher_ui.

## Requested integration
None (nothing to register).

## Exact next step
launcher_ui: decide whether the test should drive the host gesture path or enable drag_to_scroll; then un-ignore the test and regenerate preview_settings_*.

## Update (launcher_ui.rs ownership)
- touch_drag_scrolls_settings: already un-ignored and PASSING (replays through real touch.rs Gesture -> wheel deltas; drag_to_scroll(false) is correct design). Earlier blocker is resolved; remove from BLOCKERS.md. Not device-verified.
- Applied: header Import is now a white primary button (theme::pill primary; Plus glyph removed); grid label font 12 / width cell-2 so "Geometry Dash" is no longer elided (verified in preview_library_9.png); log text colour p.muted -> p.text.
- Previews regenerated (harness run, commit 4f7d50f). Settings top fits one screen with no hidden apps, so top/bottom are identical (95000 bytes each). Inspected top + library_9 visually: clean.
- Harness test: 20 passed, 2 FAILED, both in src/touch.rs (not mine; touch.rs/gestures.rs in flux): touch::tests::landscape_rotations_exact (got (400,800) want (0,0)) and portrait_cutout_offset_and_scale (100.00001 vs 100.0, float exactness). Run before my small edits; UI tests all pass.
- Runtime settings blockers unchanged (above).
