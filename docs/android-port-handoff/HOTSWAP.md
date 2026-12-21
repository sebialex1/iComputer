# Native hot swap (dev iteration without APK reinstall)

Status: implemented and packaging-validated locally; on-device mechanism
proven with a separate probe package; the one-time shell install into the
real Wineglass app still needs one CI-signed APK (a push the user must
approve), after which `hot` mode needs no APK reinstall and no CI round trip.

## Architecture

Two native libraries ship in the APK (`lib/arm64-v8a/`):

- `libwineglass_android.so` — the **stable shell**
  (`crates/wineglass-android/packaging/shell.cpp`, ~62 KB). The manifest's
  `android.app.lib_name` and Java `System.loadLibrary("wineglass_android")`
  load this. It exports `ANativeActivity_onCreate` and a no-op `JNI_OnLoad`.
  It contains no engine code.
- `libwineglass_engine.so` — the **engine**: the former
  `crates/wineglass-android` cdylib (launcher UI, guest host, Vulkan surface,
  frameworks/runtime/host via workspace crates), bundled in the APK as the
  fallback payload.

Shell startup (`ANativeActivity_onCreate`):

1. Look for a hot payload in the app-specific external files dir:
   `payload/ENABLE_HOT` marker + `payload/libwineglass_engine.so` +
   `payload/libwineglass_engine.so.sha256`.
2. Read payload bytes, verify SHA-256 against the sidecar (shell has its own
   SHA-256; verified against FIPS 180-4 vectors).
3. Load via `memfd_create` + `android_dlopen_ext(ANDROID_DLEXT_USE_LIBRARY_FD)`;
   on failure, copy into internal `files/payload/` and `dlopen` by path.
4. Verify `wineglass_engine_abi_version() == 1`, log
   `wineglass_engine_build_id()`.
5. Call engine `wineglass_engine_register_natives(vm, activity)` (the engine
   was dlopened manually, so JVM name resolution would not find its `Java_*`
   exports; explicit `RegisterNatives` fixes that).
6. Forward `ANativeActivity_onCreate(activity, saved, size)` to the engine.

Any failure (missing/corrupt/hash/ABI/dlopen/register) falls back to the
bundled engine sibling (`dladdr` on the shell to find the APK lib dir).

## Probe evidence (S22, SDK 36, targetSdk 34, separate package)

Throwaway package `io.github.sebialex1.wineglassprobe` (own debug signer,
uninstalled afterwards; Wineglass pid/data untouched — same pid 11847 and
`lastUpdateTime` before/after):

| Route | Result |
|---|---|
| `dlopen` absolute path in internal `files/` | **OK** (symbol `probe_answer()==42`) |
| `dlopen` absolute path in `code_cache/` | **OK** |
| `android_dlopen_ext` files path | **OK** |
| `System.load` files/code_cache paths | **OK** |
| memfd + `android_dlopen_ext(ANDROID_DLEXT_USE_LIBRARY_FD)` | **OK** |
| plain `dlopen("/proc/self/fd/N")` | FAIL: `library "/proc/self/fd/N" not found` |
| `dlopen` from external files dir (`/storage/emulated/0/Android/data/...`) | FAIL: `not accessible for the namespace` (adb push **into** that dir works) |

## Commands

```sh
# One-time: install the shell APK (CI-signed, data preserved)
scripts/dev-cycle.sh ci

# Normal iteration: build engine, push payload, restart, verify build marker
scripts/dev-cycle.sh hot

# Roll back to the previous hot payload
scripts/dev-cycle.sh hot-rollback
```

`hot` builds only the engine crate (dev profile by default,
`WINEGLASS_PROFILE=release` to override), stamps `WINEGLASS_COMMIT=hot-<epoch>`,
pushes payload+sidecar+marker to the external payload dir, backs the previous
payload up to `*.prev.so`, restarts the activity, and verifies the shell log
line `sha256=<expected>` appears. On verification failure it restores the
previous payload and relaunches. Measured locally: engine dev build is
incremental (full dev build of the current tree: ~69 s cold; incremental
small changes expected in seconds), push of the stripped payload is a few
MB over adb, restart+verify is a few seconds.

## Security boundary

- Release/user installs have no marker/payload, so the bundled engine always
  runs. Enabling hot mode requires write access to the app's external files
  directory (adb/dev shell) — i.e. physical/USB-debugging access, the same
  trust level as installing a debug APK.
- Payload must match its SHA-256 sidecar (integrity, not authenticity — there
  is no payload signature; anyone with adb write access could plant a payload
  and its sidecar together. Treat hot mode as a dev-only channel; the shell
  intentionally cannot distinguish a hostile local payload, only corruption).
- ABI version and hash are checked before `dlopen` symbol resolution and
  registration; mismatch falls back to bundled.

## Limits / next steps

- **One-time shell install is still pending**: the installed phone app is the
  pre-split single-library build signed by CI. Installing the shell APK with
  `adb install -r` preserves data only with the CI signer, which requires one
  push + CI build (user-approved) and `dev-cycle.sh ci`. Until then, hot mode
  cannot be exercised on Wineglass itself; mechanism proof is the probe
  package above plus local APK packaging validation
  (`wineglass-android-arm64-debug.apk` containing shell 61,824 B + engine
  33,800,736 B stripped + classes.dex).
- `local` mode in dev-cycle.sh still repacks the engine as
  `libwineglass_android.so` (pre-split layout). It remains valid for
  pre-split installs; prefer `hot` for shell installs.
- Engine build-id is the build date/time from `build.rs`
  (`WINEGLASS_BUILD_ID`, `YY-MMDD-HHMM` e.g. `26-1221-1348`), shown in
  Settings > About and logged by the shell at startup, so each build reads
  differently (one-minute resolution). The timezone is locked to UTC on
  every machine, ignoring the host `TZ`. The shell also logs the full
  payload SHA-256.
- Shell changes (rare) still require a full APK reinstall via `ci`.

## Exact stop point

Local commits on `android-port` (not pushed): shell/engine split
(`packaging/shell.cpp`, engine `wineglass_engine_*` exports + native
registration), `scripts/build-apk.sh` two-library packaging,
`scripts/dev-cycle.sh hot/hot-rollback`, this doc. Next step when the user
approves a push: `scripts/dev-cycle.sh ci` once (installs shell, data
preserved), then `scripts/dev-cycle.sh hot` to prove marker change ->
restart -> new build id with IPAs/containers/saves intact.
