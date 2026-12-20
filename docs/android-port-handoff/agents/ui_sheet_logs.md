# ui_sheet_logs (#20)
## Scope
Sheet actions visibility, log viewer copy/share/clear, selectable text, auto-scroll, size bound.
## Files changed
- crates/wineglass-android/src/logfile.rs: log file size bound. Trims to last 512 KiB (line boundary) on open and every ~256 KiB written once the file exceeds 2 MiB. Test trim_keeps_whole_tail_lines added.
## Findings (no edit; sheet/log UI lives in launcher_ui.rs, owned by ui_settings)
- app_sheet: Open and Hide/Remove are already outside the details ScrollArea, with details_max derived from screen height, so they are always on screen. A desktop test app_sheet_actions_fit_short_screens exists in harness/src/ui_tests.rs (not re-run).
- logs_page: Copy/Share/Refresh/Clear exist, stick_to_bottom(true) is set, the viewer reads only the last 256 KiB (TAIL_LIMIT). Clear truncates the file; the append handle stays valid.
- Log text is a non-selectable Label (monospace 11pt, muted colour). On a touch device selection is impractical; Copy covers it. Optional legibility patch for ui_settings: use p.text instead of p.muted in logs_page Label colour.
## Commands / tests
- rustc --edition 2021 --test src/logfile.rs && run: 1 passed (standalone).
- /tmp/wg-build.sh ndk ... check: FAILED in wineglass-host (E0277, another agent's in-flight file), not from logfile.rs. logfile.rs is therefore not Android-compile-verified by cargo, only standalone rustc.
## Measured evidence
Only the unit test above. Not done: regenerated preview_app_sheet*/preview_logs* PNGs (no UI change made, harness build not attempted given the broken host crate). JNI clipboard/share: UNVERIFIED on device; installed APK is old CI build, no device run.
## Blockers
wineglass-host compile error from another agent; launcher_ui.rs not mine.
## Requested integration
For ui_settings (launcher_ui.rs logs_page): change `.color(p.muted)` to `.color(p.text)` on the log Label for legibility. Nothing else required.
## Next step
After CI APK: on phone open Settings > Log, tap Copy/Share, check logcat for "log copy"/"log share: share sheet opened"; rerun harness previews once host builds.
