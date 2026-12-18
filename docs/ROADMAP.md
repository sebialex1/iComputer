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

## Phase 2 — Foundation console

- Dynarmic JIT integration (`wineglass-cpu-dynarmic` FFI crate).
- Broader Darwin/BSD stubs (files, time, `printf` family, errno semantics),
  `NSLog`/`NSString`/`NSNumber`/`NSArray`/`NSDictionary` behaviour.
- Guest console programs (our own fixtures) with arguments/environment.
- Chained-fixups decoding; larger real-world-style test binaries.

## Phase 3 — UIKit window/button

- `UIApplicationMain` actually drives the shell event loop; `UIWindow`,
  root view controller, `UIView`/`UILabel`/`UIButton` as scene nodes.
- Touch hit-testing through the view hierarchy; keyboard/focus routing.
- A minimal *guest* UIKit fixture app (built by us, no Apple binaries):
  one window, one label, one button that increments a counter.

## Phase 4 — Compatibility Target 001: StandardCalculator ✅ goal state

- Execute the independently built StandardCalculator from
  `everettjf/copyapp` (Swift/UIKit, programmatic UI) in the window.
- Digits, clear (AC), sign toggle (−/+), percent (%), decimal, `+ − × ÷`, `=`
  all working via mouse-as-touch; arithmetic verified by automated tests
  where possible (headless scene assertions) and manual verification.
- Swift runtime essentials for this app class: metadata, `objc_msgSend`
  interop, protocol conformance, memory management around stubs.

## Phase 5 — simple third-party IPA research

- Clean-room studies of simple, unencrypted, self-built/sample IPAs only.
- Compatibility database, missing-API reporting UX, performance tuning on
  the floor hardware (i3-8100 + RTX 2060).

Explicitly out of scope for the foreseeable future: see
`docs/COMPATIBILITY.md`.
