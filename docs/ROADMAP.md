# Roadmap

Honest phases. "Done" means demonstrable in the window, not just in logs.

## Phase 1 — hello world in a window ✅ (this milestone)

- Rust workspace (8 crates), Linux-first, Windows CI.
- Mach-O parser (thin/fat arm64, segments/sections/symbols/dyld binds),
  load plan, encrypted-binary rejection.
- Tiny ARM64 interpreter subset + explicit stub dispatch
  (unknown import → symbol + library + call site).
- Own hello fixture (`fixtures/hello.s` → `hello.macho`): `wineglass run`
  opens a Vulkan desktop window showing **hello from iOS**; clicks inside
  the surface produce logged touch events; `--headless` for CI.
- `wineglass doctor`, `wineglass inspect`, unit + integration tests.
- Dynarmic researched (0BSD, C++20, bring-your-own-memory); integration is
  the first 1.1 task behind the existing `Machine` seam.

Known phase-1 limits: interpreter subset only; no ObjC/Swift execution;
calculator UI is a native shell preview (not guest code).

## Phase 1.1 — phone-screen shell & interpreter hardening ✅

- Pure 390×844 phone-screen desktop window (no desktop toolbar chrome, no
  fake outer bezel, debug overlay off by default and toggled with `F2`).
- Exact-coordinate Calculator preview layout (fixed spacing/overflow bugs,
  auto-shrinking display, active-operator inversion, keyboard `Event::Text`
  support) verified via offscreen Vulkan rendering on RTX 2060.
- Fixed AArch64 interpreter semantics: `CMP`/`SUBS` with `Rd=31` discards to
  `XZR` instead of clobbering `SP`, `CSINC` returns `Rn` when condition holds
  and `Rm+1` otherwise, `cond()` flags (`CS/HI/LS`), `ADD`/`ADDS`/`CCMN`
  overflow (`V`), 32-bit shift/divide masking, `SDIV` overflow safety,
  `TBZ`/`TBNZ`, and signed loads (`LDRSB`/`LDRSH`/`LDRSW`).
- Dynarmic integration (`wineglass-cpu-dynarmic` CMake/C-ABI crate) remains
  the next JIT step; build toolchain (`cmake`, `ninja`, `g++`) is present on
  the dev host.

## Phase 2 — Foundation console & chained fixups ✅

- `LC_DYLD_CHAINED_FIXUPS` decoding (rebases + `IMPORT`, `IMPORT_ADDEND`,
  `IMPORT_ADDEND64`, `PTR_64`/`PTR_64_OFFSET`/ARM64E pointer formats) in
  `wineglass-macho`, applied in `wineglass-loader` before stub binding.
- Freestanding C fixture (`fixtures/cfixture.c` → `fixtures/cfixture.macho`)
  executes end-to-end: guest heap (`malloc`/`free`/`calloc`/`realloc`),
  string/memory stubs (`memcpy`/`memset`/`strlen`/`strcmp`/`puts`), Darwin
  stack-variadic `printf`/`snprintf`, stack canary guards, `mul`/`div`,
  exits with code `7`.
- Scalar FP/SIMD (`d0..d31` / `s0..s31`), `FMADD`/`FMSUB`, NEON scalar
  `FCVTZS`/`FCVTZU`/`SCVTF`/`MOV`, and `StubOutcome::ReturnFloat` +
  `CallGuest` + `Machine::call_guest` host-to-guest re-entry.

## Phase 3 — Live UIKit window & guest Calculator app ✅

- Real Objective-C runtime class-pair registration
  (`objc_allocateClassPair`, `class_addMethod`, `objc_registerClassPair`)
  and guest ARM64 `IMP` dispatch through `objc_msgSend`.
- Real Foundation/UIKit/CoreAnimation object backing for `UIWindow`,
  `UIView`, `UILabel`, `UIButton`, `UIColor`, `UIFont`, `CALayer`, and
  `NSString`, compiled to a retained `SceneNode` tree rendered directly by
  the Vulkan shell (`ShellMode::GuestScene`).
- Clean-room ARM64 Mach-O guest app (`fixtures/calc_guest.c` →
  `fixtures/calc_guest.macho`): registers `CalculatorViewController`, builds
  the `UIWindow`, display `UILabel`, and 19 `UIButton`s via `objc_msgSend`,
  calls `UIApplicationMain`, and executes real guest ARM64 callbacks for
  digits, clear (`AC`), sign toggle (`±`), percent (`%`), decimal, `+ − × ÷`,
  `=`, and divide-by-zero `"Error"`. Verified both via automated end-to-end
  tests and offscreen Vulkan render (`12 + 3 = 15`).

## Phase 4 — Compatibility Target 001: external Swift StandardCalculator (Windows verified)

- Licensing/reuse audit complete: [`docs/REUSE.md`](REUSE.md) (no code
  vendored from `vphone-windows`).
- macOS CI workflow builds unsigned `iphoneos` `arm64` `.app` directly from
  pinned `everettjf/copyapp` (`a889d3773b7e9b6e0196376e0cc0e871136f5646`,
  Apache-2.0) and runs `wineglass inspect`:
  `.github/workflows/build-standard-calculator.yml`.
- Source-derived import & blocker report:
  [`docs/targets/standardcalculator-imports.md`](targets/standardcalculator-imports.md).
- Targeted blockers landed: `UIResponder`, `UIScreen`, `UILayoutGuide`
  (`safeAreaLayoutGuide`), `NSLayoutAnchor`/`NSLayoutConstraint` solver,
  `UIStackView` arranged-subview distribution, `UIImage(systemName:)` fallback
  glyphs (`list.bullet` → `≡`, `delete.left` → `⌫`), `UIColor(white:alpha:)`,
  `UIFont.systemFont(ofSize:weight:)`, `UIButton` (`titleLabel`, `setImage:`,
  `addAction:`), `UILabel` scaling flags, `NSDecimalNumber`, and minimal Swift
  ARC/runtime stubs (`swift_retain`/`release`/`bridgeObject*`/`once`/
  `beginAccess`/`endAccess`/`getInitializedObjCClass`).
- Verified on Windows with the unsigned arm64 iPhoneOS Release build from
  Actions run 50410692213. The guest delegate builds the UIKit scene and
  20 UIAction callbacks. The display shows 7+8 and 15, and AC restores 0.
  A locally zipped IPA of the same app passed the graphical check.
- Repeat the coordinate and editing checks with STANDARD_CALCULATOR set
  to the external executable and run
  `cargo test -p wineglass-tests --test standard_calculator -- --ignored`.
  CI does not contain this executable. Linux interactive proof remains open.

## Phase 5 — bundles and networking (in progress)

- The launcher accepts .app and .ipa, validates arm64 device images, indexes
  resources and exposes basic NSBundle and NSData operations. Container
  paths cover Documents, Library, Library/Preferences and tmp. Nested paths,
  atomic writes, full preferences semantics, compiled UIKit resources and
  linking embedded code remain open. Only use trusted unencrypted samples.
- Verify guest NSURLSession GET/POST, redirects, certificate validation,
  asynchronous completion, NSError and BSD sockets against deterministic
  local and public HTTPS tests. Keep private, loopback and link-local
  destinations blocked by default. Check host Wi-Fi, Ethernet and offline
  status on both platforms.

- Clean-room studies of simple, unencrypted, self-built/sample IPAs only.
- Compatibility database, missing-API reporting UX, performance tuning on
  the floor hardware (i3-8100 + RTX 2060).

Explicitly out of scope for the foreseeable future: see
`docs/COMPATIBILITY.md`.
