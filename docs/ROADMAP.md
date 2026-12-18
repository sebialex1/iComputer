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

## Phase 4 — Compatibility Target 001: external Swift StandardCalculator (next)

- Execute the independently built **Swift** `StandardCalculator` from
  `everettjf/copyapp` (real Swift/UIKit binary, not our C/ObjC fixture).
- Needs: Dynarmic JIT (`wineglass-cpu-dynarmic`), Swift runtime metadata &
  ARC (`$s…` symbols, protocol conformance, witness tables), Auto Layout /
  `UIStackView` / constraint engine, and broader Foundation/UIKit coverage.

## Phase 5 — simple third-party IPA research

- Clean-room studies of simple, unencrypted, self-built/sample IPAs only.
- Compatibility database, missing-API reporting UX, performance tuning on
  the floor hardware (i3-8100 + RTX 2060).

Explicitly out of scope for the foreseeable future: see
`docs/COMPATIBILITY.md`.
