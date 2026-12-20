# frameworks_matrix (#22)

## Scope
iOS core frameworks coverage matrix (implemented / missing / priority) plus optional safe-default module.

## Files changed
- docs/android-port-handoff/FRAMEWORKS_MATRIX.md (new)
- docs/android-port-handoff/agents/frameworks_matrix.md (this log)
- crates/wineglass-frameworks/src/matrix_defaults.rs (new, inert until registered)

## Commands run
rg/grep over crates/*/src for registered symbols and class names; `rustc --test` on matrix_defaults.rs standalone (no cargo, since lib.rs cannot be edited by me).

## Test output
running 3 tests ... test result: ok. 3 passed; 0 failed (standalone rustc harness; not run via cargo/workspace)

## Measured evidence
Found counts (string literal grep): gl* 96, AudioQueue 13, AudioFile 10, AudioUnit 6, SC* 12, CG* 14, Sec* 1, dispatch_* 3, objc_* 25. Missing-feature claims for NSUserDefaults/NSNotificationCenter/NSTimer/NSThread/StoreKit rest on zero grep hits.

## Blockers
None. Compile-checked only standalone; not compiled inside the crate, not device-tested.

## Requested integration
In crates/wineglass-frameworks/src/lib.rs:
1. Add `mod matrix_defaults;` next to the other `mod` lines.
2. In `FrameworkState::new()` objc init, after `audio_session::register_class(&mut objc);`:
   `for name in matrix_defaults::COMMON_GAME_CLASSES { objc.register_class(name, Some("NSObject"), vec![]); }`
   (register_class is a no-op for already-registered names; run existing tests first, since pre-registering UIImageView etc. could change guest-class resolution.)
3. In objc_msgSend, as the LAST fallback (after the existing `match sel_name` default arm logic, only where it currently returns a generic value): `if let Some(v) = matrix_defaults::resolve(&sel_name, receiver) { return StubOutcome::Return(v); }`
4. In install_framework_stubs, end: `for n in matrix_defaults::NOOP_C_SYMBOLS { if !registry.has_handler(n) { registry.register(n, stub_handler(|_, _, _| StubOutcome::Return(0))); } }`
Then remove `#[allow(dead_code)]` needs by using them (remove the inert warnings).

## Exact next step
Apply the integration, run `/tmp/wg-build.sh test -p wineglass-frameworks --offline --locked matrix`, then implement P0 items: NSUserDefaults, NSNotificationCenter, NSTimer, AVAudioPlayer, ExtAudioFile*, SecItem*/CC_*, StoreKit stubs, dispatch_async family.
