# wg_rt_last — remaining runtime + Android wiring pass

Branch: `android-port` (never `main`). Date: 2026-12-21.
Orchestrator: `/root`. Ten target modules: six in `wineglass-runtime`, four in `wineglass-android`.

## Scope

Finish the last unwired modules from the previous handoff (`agents/wg_rt.md`, `agents/memory_fastpath.md`):

- A. Runtime performance fast paths: `perf_inline_page_lookup_in_memory_reads.rs`, `perf_fast_path_for_add_sub_immediate.rs` — wire only if reachable from the real path and measurably faster.
- B. Runtime NEON models that failed differential tests when previously registered: `cpu/isa_neon_abs_neg_saturation.rs`, `cpu/isa_neon_rev64_rev32.rs`.
- C. Runtime stubs previously blocked on missing hooks: `stubs/os_readlink.rs`, `stubs/os_sem_wait_sem_post.rs`.
- D. Android modules: `input_ime_action_key_handling.rs`, `launcher/error_surface_for_failed_import.rs`, `launcher/localisation_scaffolding_for_launcher_strings.rs`, `launcher/per-app_save_data_export.rs`.

Rules honoured: no edits to `wineglass-frameworks` or `wineglass-host`; `stubs/guest_tcp_readiness.rs` never touched (preserved uncommitted experiment); no git commit/push/checkout/reset/stash; all cargo through `/tmp/wg-build.sh`.

## Verdicts

| Tracker | File | Verdict |
| --- | --- | --- |
| runtime | `perf_inline_page_lookup_in_memory_reads.rs` | REJECTED — measured, slower or neutral on dominant small reads |
| runtime | `perf_fast_path_for_add_sub_immediate.rs` | REJECTED — measured 8.6–8.8% slower |
| runtime | `cpu/isa_neon_abs_neg_saturation.rs` | REJECTED — failing assertion; module claim wrong per LLVM |
| runtime | `cpu/isa_neon_rev64_rev32.rs` | REJECTED — two failing assertions, both test-harness defects; model unproven |
| runtime | `stubs/os_readlink.rs` | BLOCKED — still no guest VFS |
| runtime | `stubs/os_sem_wait_sem_post.rs` | BLOCKED — no POSIX semaphore ABI |
| android | `input_ime_action_key_handling.rs` | BLOCKED — no returnKeyType source and no Return delivery |
| android | `launcher/error_surface_for_failed_import.rs` | WIRED — compiles |
| android | `launcher/localisation_scaffolding_for_launcher_strings.rs` | WIRED — compiles |
| android | `launcher/per-app_save_data_export.rs` | BLOCKED — no file delivery path |

## Files changed

`crates/wineglass-android/src/launcher_ui.rs`

- `#[path]` mods for `launcher/error_surface_for_failed_import.rs` (as `import_failures`) and `launcher/localisation_scaffolding_for_launcher_strings.rs` (as `strings`).
- New `LauncherUi` fields: `failures: import_failures::ImportFailureLog`, `failures_file: PathBuf`, `catalogue: strings::Catalogue`, `locale: strings::Locale`.
- `new()` builds `failures_file` under `data.paths.files`, loads the catalogue and locale preference (warnings go to `wlog!`), resolves the locale, loads the failure log, sets `notice` from it, then rescans.
- New methods `load_failures`, `save_failures`, `t` (catalogue text → `strings::source_text` → key fallback) and `tf` (via `strings::format`), so an absent or partial catalogue renders the original English text.
- `rescan()` records a failure for warnings beginning `unreadable bundle: `, taking the file name from the path and deduping on name plus reason so rescans do not inflate counts; logs and saves when something is recorded.
- Import tap acknowledges the failure log and saves it.
- About twenty hard-coded launcher strings now go through `t`/`tf`; the `REMOVE_CONFIRM` const became `self.t("remove.confirm")` at both the compare and set sites; `display_folder_name` gained a `fallback` parameter; the settings back-header title is hoisted so the borrow of `t` is not held across the mutation.
- New `resolve_locale` doing an RFC 4647 `strings::lookup` against `translated_locales()` plus the source locale `en`.

`crates/wineglass-android/src/intent.rs`

- New `pub fn system_locale(app: &AndroidApp) -> Option<String>` calling `java/util/Locale.getDefault()` then `toLanguageTag()` through `with_activity`, returning `None` on any failure. A misplaced doc comment was fixed so `java_string` keeps its own.

`crates/wineglass-android/src/appdata.rs`

- `Data` gained `pub locale: Option<String>`, set in `Data::new` from `crate::intent::system_locale(app)`.

`crates/wineglass-runtime/src/cpu.rs` — temporarily registered both NEON models to run their differential tests, then reverted. The file is unchanged from baseline (`git status` shows no modification); the only `isa_neon` mods are the pre-existing `isa_neon_saddl_saddl2` and `isa_neon_tbl_tbx`.

No Rust test harness was weakened, and no module was left half-registered.

## Commands run

Runtime gate (full crate):

```sh
cd /home/mxxme/iComputer
TMPDIR=/home/mxxme/.wg-scratch/wg_rt_last /tmp/wg-build.sh test -p wineglass-runtime --offline --locked
```

Targeted NEON differential runs used the same command with the module test filter after adding the `#[cfg(test)]` registration, then the registration was reverted.

Android compile check:

```sh
cd /home/mxxme/iComputer/crates/wineglass-android
CC_aarch64_linux_android=/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android24-clang \
AR_aarch64_linux_android=/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar \
CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=/opt/android-ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android24-clang \
TMPDIR=/home/mxxme/.wg-scratch/wg_rt_last /tmp/wg-build.sh check --offline --locked --target aarch64-linux-android
```

Measurement harness: a throwaway crate at `/tmp/wg_rt_last_probe` that `#[path]`-includes the two runtime performance modules and drives their own benchmarks as tests, so the numbers come from the modules' own code rather than a re-implementation. Run with `--test probe` (doctests fail there for an unrelated TMPDIR reason).

Encodings for the NEON dispute were produced with the NDK toolchain: `aarch64-linux-android24-clang` assembling candidate instructions and `llvm-objdump -d` reading the words back.

## Test output

Runtime gate, full crate, final state:

```
failures:
    stubs::guest_tcp::readiness::tests::guest_poll_records_terminal_bits_and_ignores_negative_inputs
    stubs::guest_tcp::readiness::tests::guest_poll_rejects_unmodeled_urgent_events_and_never_fakes_wait_timeouts

test result: FAILED. 490 passed; 2 failed; 6 ignored; 0 measured; 0 filtered out; finished in 0.55s
```

Both failures are the preserved experiment `crates/wineglass-runtime/src/stubs/guest_tcp_readiness.rs`, as the task predicts. They are reported, not fixed, and that file was not touched. No other test failed.

Android: the crate is a `cdylib` excluded from the workspace with no test target, so the only honest result is a compile check. `cargo check --target aarch64-linux-android` finishes with 0 errors and 30 warnings, up from a 24-warning baseline. The added warnings are unused writer and helper APIs in the localisation module (`save_catalogue`, `save_preference`, `write_atomic`, `translation_count`, `to_tsv`, `subtags`) and `clear` in the error-surface module; every entry point the wiring calls is used. Nothing in this crate was executed on a device, so the launcher behaviour is compile-checked only.

## Measured evidence

Page-lookup fast path, two probe runs, ratio of inline variant to baseline (below 1.0 means the candidate wins):

- Hot 512 KiB: 64 B single-page 1.09 / 1.04, 100 B page-crossing 1.07 / 1.05, 4 KiB 1.08 / 1.01, 16 KiB four-page 0.90 / 0.90.
- Cold 4 MiB: 64 B 1.22 / 0.97, 100 B 1.22 / 1.03, 4 KiB 1.16 / 1.03, 16 KiB four-page 0.96 / 0.79.

Only multi-page reads that stay inside one leaf improve, and those are not the dominant shape. Verdict: REJECTED, the fast path does not pay for itself on the real small-read path.

Add/sub-immediate fast path, `bench_reference_vs_fast`, three runs: reference 6.857, 6.851, 6.845 ns/instr against candidate 7.446, 7.440, 7.451 ns/instr; the host noise ratio was 1.000–1.001x, so the gap is not scheduling noise. The candidate is slower by 8.6%, 8.6% and 8.8%. Verdict: REJECTED.

NEON abs/neg: 9 passed, 1 failed. The failure is `isa_neon_abs_neg_saturation.rs:357`:

```
assertion left == right failed: word 0x5e2078a6 size=0 must not decode as ABS/NEG
  left: Some(())  right: None
```

The module claims scalar `SQABS`/`SQNEG` reserve sizes 0–2. LLVM disagrees: `sqabs b0,b1`=0x5e207820, `sqabs h2,h3`=0x5e607862, `sqabs s4,s5`=0x5ea078a4, `sqabs d6,d7`=0x5ee078e6, `sqneg b0,b1`=0x7e207820 all assemble, so the decoder accepting `0x5e2078a6` as a scalar SQABS variant is right and the module's claim is wrong. Scalar plain `ABS`/`NEG` really are `.D` only (`abs d0,d1`=0x5ee0b820, `neg d0,d1`=0x7ee0b820, while `abs b0,b1`, `abs h0,h1` and `abs s0,s1` are invalid), so only the SQABS/SQNEG half of the module's reasoning is wrong. The test was not weakened; the registration was reverted.

NEON rev64/rev32: 13 passed, 2 failed, and both failures are defects in the module's own test harness rather than evidence about the model:

- Line 199: `word 0x2e200a31 group=32 element=8 q=false`, expected `0x8e959ca372798087`, got `0xA5A5A5A5A5A5A5A5`. The case encodes with `rn == rd == 17`, so the architecture-defined zeroing of the destination clobbers the source the expectation was computed from; the sentinel is what the instruction correctly produces. That expectation is arithmetically unachievable for that encoding.
- Line 232: `called Option::unwrap() on a None value`. `encode_word` has no case for 64-bit elements, so the case cannot be encoded at all.

So the model is neither proven nor disproven: the registration is reverted and the verdict is REJECTED-as-unproven with the two harness defects above. I did not rewrite another agent's test harness to force a pass, because a rewritten test would not be independent evidence; the exact repair is under Exact next step.

## Blockers

- `stubs/os_readlink.rs` — BLOCKED. There is no `readlink` stub or import anywhere in `stubs/`, and guest path resolution goes through `guest.rs` open/stat only. There is no guest VFS layer for the model to sit in front of. Missing hook: a guest `readlink` syscall entry plus a VFS path resolver to ask.
- `stubs/os_sem_wait_sem_post.rs` — BLOCKED. No POSIX semaphore ABI exists: no `sem_wait`, `sem_post` or `sem_open` stub or import in `stubs/`. The only park hook in the tree is the Mach semaphore wait at `cpu/pthreads.rs:720-722`, a different ABI with different ownership rules, so reusing it would model the wrong primitive. Missing hook: a POSIX `sem_wait` park and wake path.
- `input_ime_action_key_handling.rs` — BLOCKED, on both input and output. `wineglass-frameworks` exposes no `UIReturnKeyType`/`returnKeyType` at all (the keyboard surface is `wants_keyboard`, `keyboard_responder_class`, `prepare_keyboard_text`, `clear_keyboard_focus`, `reset_keyboard_baseline`), so `ime_options` has no guest value to decode. And nothing delivers a Return or action press: `WineglassActivity.onEditorAction` never calls `nativeKeyboardKey`, and `take_keyboard_keys()` has no consumer, while the guest worker command set is only Shutdown/Touch/Text/TextReset. Wiring it would install an options table no guest can populate and a handler no key press can reach. Both missing hooks live in `wineglass-frameworks` and the Java activity, which this task puts off-limits.
- `launcher/per-app_save_data_export.rs` — BLOCKED. There is no delivery destination: the launcher `Action` set is Launch, ImportIpa, PickFolder, CopyText, ShareText; the Java side implements `ACTION_SEND` with `text/plain` only, with no `EXTRA_STREAM`, no `FileProvider` and no `ACTION_CREATE_DOCUMENT`; and `Data::external_root()` returns `None`. An export that builds an archive nothing can hand to the user is not wiring, so it stays blocked. Missing hook: a file share or document-create intent plus a real export destination.
- The two `guest_tcp_readiness` failures are the expected preserved-experiment failures, not blockers introduced here.

## Requested integration

Changes outside my allowed edit set that would unblock the four BLOCKED items:

1. `wineglass-frameworks`: expose the responder's `returnKeyType` alongside `wants_keyboard`/`keyboard_responder_class`, plus a guest-side command that delivers a Return or action-key press to the focused responder. With both, `input_ime_action_key_handling.rs` becomes wireable with no new model code.
2. `wineglass-frameworks` / Java activity: a file share or `ACTION_CREATE_DOCUMENT` intent with a `FileProvider` entry and a `EXTRA_STREAM` path, plus a real `Data::external_root()`. That is what `per-app_save_data_export.rs` needs to deliver anything.
3. `wineglass-runtime`: a guest VFS with a `readlink` entry point, and a POSIX semaphore implementation with a park/wake hook. Until both exist, `os_readlink.rs` and `os_sem_wait_sem_post.rs` stay blocked by construction.

## Exact next step

1. Orchestrator: commit the three Android source files (`launcher_ui.rs`, `intent.rs`, `appdata.rs`) with the two WIRED modules. Before trusting the launcher UI on a device, exercise one import failure and one locale change manually, since this crate has no test target.
2. For `isa_neon_rev64_rev32.rs`, the module owner should fix the harness rather than the model: change the line 199 case so `rd != rn`, and add a 64-bit element case to `encode_word`. If the suite then passes, register it and let the differential test decide.
3. For `isa_neon_abs_neg_saturation.rs`, the module's claim that scalar `SQABS`/`SQNEG` reserve sizes 0–2 needs correcting against the LLVM encodings recorded above before it is worth re-running; as written it will keep failing.
4. The two performance modules should stay unregistered. The measured regressions are reproducible and go the wrong way; if someone wants the multi-page leaf case, it needs to be scoped to that access shape rather than installed as a general fast path.
