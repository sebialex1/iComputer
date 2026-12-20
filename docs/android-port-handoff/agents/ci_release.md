# ci_release (#30)

## Scope
CI release workflow, build script, build.rs commit embedding, size report, release-profile evaluation, signing plan. Nothing committed or pushed.

## Files changed
- `.github/workflows/android.yml`: concurrency (cancel superseded runs), `WINEGLASS_COMMIT=${GITHUB_SHA::12}`, optional persistent keystore from secrets, size-report step (job summary), second artifact `Wineglass-Android-arm64-symbols`. Artifact `Wineglass-Android-arm64` unchanged. Already present and kept: Swatinem rust-cache, NDK cache, `--locked`, `cargo install cargo-ndk --locked`.
- `scripts/build-apk.sh`: strips the packaged .so (llvm-strip --strip-unneeded, keeps `.unstripped` copy; `WINEGLASS_NO_STRIP=1` opts out), persistent-key signing via `WINEGLASS_KEYSTORE*` env (passwords passed as `env:` refs to apksigner, never in argv/logs).
- `scripts/apk-size-report.sh` (new): Markdown table of APK entries (stored/uncompressed) plus top .so sections.
- `crates/wineglass-android/build.rs`: commit = `WINEGLASS_COMMIT` > `GITHUB_SHA` > git (`-dirty` suffix), 12 chars; reruns on branch-ref change (old version missed new commits on the same branch).
- About already reads `option_env!("WINEGLASS_COMMIT")` in `launcher_ui.rs:54`; no change needed there.

## Commands / checks
- `yaml.safe_load` of android.yml parses; 14 steps. `bash -n` on both scripts passes.
- build.rs compiled standalone and run: no env -> `4f7d50f83984-dirty`; `GITHUB_SHA=0123456789abcdef0123` -> `0123456789ab`; `WINEGLASS_COMMIT=abc` -> `abc`.
- `apk-size-report.sh` run on the local APK: table and section list render.
- `/tmp/wg-build.sh check --locked --offline` in crates/wineglass-android failed in `wineglass-host` (E0277, another agent's in-progress edit, not mine). Not re-run.

## Measured evidence
Last public CI run (Android #17, sha 57ee3bf, via the public API): total 2m19s; "Build, sign and verify" 73s with warm cache; cargo-ndk install 29s; artifact `Wineglass-Android-arm64` 7,136,716 bytes (zip of the APK).
Local release .so (`target/aarch64-linux-android/release`, not stripped), llvm-strip on a /tmp copy:
| variant | bytes | gzip -9 |
|---|---|---|
| as built | 19,367,672 | 6,856,562 |
| `-S` (debug only) | 18,860,528 | 6,753,531 |
| `--strip-unneeded` | 13,719,072 (-29.2%) | 5,995,459 (-12.6%) |
The .so is stored uncompressed in the APK (needed for page-aligned mmap), so the on-disk install size follows the raw number; the CI artifact follows the gzip number.
Sections of the stripped lib: .text 9.05 MB, .rodata 2.41 MB, .eh_frame 1.09 MB, .gcc_except_table 0.38 MB, .rela.dyn 0.34 MB.

## Profile evaluation (current: lto=fat, codegen-units=1, opt-level=3)
- strip: adopted in the script (measured above). Alternative `strip = "symbols"` in Cargo.toml would also drop symbols from the unstripped copy, so the script route is preferred (keeps symbolization).
- LTO/cgu: already maximum; build is 73s warm, so no CI time pressure.
- opt-level="s"/"z": not measured (release link too heavy locally, CI not run for it). Risk: slows the interpreter hot loop; do not switch without an on-device benchmark. Proposed experiment: a workflow_dispatch input that sets `CARGO_PROFILE_RELEASE_OPT_LEVEL=s` and compares the size report.
- panic=abort: would shrink .eh_frame/.gcc_except_table (about 1.4 MB, upper bound) but not measured; it also turns any panic on a worker thread into an app abort. Do not enable until the runtime's thread-panic handling is audited.

## Signing note (needs the user, not done)
CI APKs are signed with a debug key generated in CI and kept only in the Actions cache (evicted after 7 days idle, or on a new branch scope), so a new key silently makes the phone refuse the update. Plan:
1. Generate once locally: `keytool -genkeypair -keystore wineglass-release.p12 -storetype PKCS12 -alias wineglass -keyalg RSA -keysize 2048 -validity 10000`.
2. Add repo secrets `ANDROID_KEYSTORE_B64` (`base64 -w0` of the file), `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS`, optional `ANDROID_KEY_PASSWORD`. Back up the keystore offline; losing it means permanent uninstall-to-update.
3. The workflow already consumes them; without them it warns and falls back to the cached debug key.
4. One-time cost: the first persistent-key build cannot install over the current CI-key app; the user must uninstall (app data lost) once. I did not touch the phone.
Public cert SHA-256 is printed by `apksigner verify --print-certs` in the log; compare it between runs to confirm stability.

## Blockers
None for the code. Secrets and the one-time reinstall need the user.

## Requested integration
None required. Optional: `docs/ANDROID.md` should mention the symbols artifact and the secrets above.

## Exact next step
Orchestrator commits and pushes, checks the job summary size table and the About commit text on the next CI APK, then the user adds the keystore secrets.
