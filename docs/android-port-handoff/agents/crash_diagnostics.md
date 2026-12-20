# crash_diagnostics (#29)

## Scope
Panic hook to in-app log, guest fault formatting with nearest symbol, trace rate limiter, previous-run crash marker, log rotation, redaction (no URLs/paths/headers/bodies).

## Files changed
- crates/wineglass-host/src/diag.rs (new, pure + desktop-tested), `pub mod diag;` in host lib.rs
- crates/wineglass-android/src/appdata.rs: rotate log >512 KiB to wineglass.log.1 (disk bound ~1 MiB), `init_diagnostics` (reports previous crash as a log line "previous run crashed: ...", installs panic hook writing PANIC line with thread, location, redacted message, guest pc/lr/slide, and logs/crash.marker).
- android lib.rs: unchanged (hook installed from Data::new).

## Commands run
- /tmp/wg-build.sh test -p wineglass-host --offline --locked diag
- /tmp/wg-build.sh ndk -t arm64-v8a -P 26 check --locked (crates/wineglass-android)

## Test output
test result: ok. 6 passed (diag::tests: nearest, fault_format, limiter_caps, redacts_urls_paths_headers, panic_line_and_marker_and_rotation, plus one unrelated filter match)

## Measured evidence
Desktop unit tests only. NDK check: no compile errors appeared in log, but the run exited rc=1 with a truncated log (while checking frameworks/loader), so Android compile is NOT confirmed. Not device-tested.

## Blockers
logfile.rs, launcher_ui.rs and the runtime are not mine, so the call-site items below need the orchestrator.

## Requested integration
1. Rate limiting: a static `RateLimiter` (wineglass_host::diag) at the workercall/firstcall trace sites: `match LIM.check("workercall", 200) { Verdict::Suppress => return, Verdict::EmitFinal => log line + "further workercall lines suppressed", _ => {} }`.
2. Guest context: runtime calls `diag::set_guest_slide(slide)` after image load and `diag::set_guest_context(pc, lr)` at import/trap boundaries (cheap relaxed atomics).
3. Guest faults: where the interpreter reports a fault, build `diag::FaultReport` and log each line of `diag::format_fault(&r, &|unslid| nearest_symbol over sorted Mach-O symtab)`.
4. Log viewer: the crash line is already in the log text; optional highlight of lines starting "previous run crashed" in launcher_ui.rs.
5. Also use `diag::redact` in intent.rs log_line.
6. Caveat: Log is opened per-path elsewhere (intent.rs) so rotation happens only at startup.

## Exact next step
Re-run the ndk check when the box is idle and confirm it finishes; apply items 1-3.
