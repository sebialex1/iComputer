# iComputer / Wineglass architecture

Phase 1 is a foundation spike: loader + execution + stubs + a real graphical
app shell, running our own controlled ARM64 Mach-O hello fixture on Linux.
Windows is a first-class build target from day one (CI), second in manual
graphics validation.

## Overview

```
guest Mach-O ──► wineglass-macho (parse, no execution)
                     │
                     ▼
               wineglass-loader (load plan: segments, imports, entry)
                     │
                     ▼
        wineglass-runtime (isolated guest memory + CPU + stub dispatch)
                     │            ▲
                     ▼            │
        wineglass-frameworks ── wineglass-objc (Foundation/UIKit/ObjC stubs)
                     │
                     ▼ (guest output / scene)
        wineglass-graphics (Vulkan window shell, retained scene graph)
                     │
                     ▼
        desktop window: phone surface 390×844, touch from mouse, keyboard
```

Terminal output is debug logging (loader plans, stub calls, missing imports).
The product surface is the window.

## Loader (`wineglass-macho`, `wineglass-loader`)

- Parses thin 64-bit Mach-O (`MH_MAGIC_64`, arm64) and fat binaries,
  selecting the arm64 slice. x86_64 slices are rejected with a precise error.
- Load commands handled: `LC_SEGMENT_64` (+ sections), `LC_MAIN`,
  `LC_UNIXTHREAD`/`LC_THREAD` (arm64 thread-state pc), `LC_LOAD_DYLIB` family,
  `LC_SYMTAB`, `LC_DYSYMTAB` (indirect symbol table), `LC_DYLD_INFO(_ONLY)`
  rebase/bind/weak/lazy streams, `LC_ENCRYPTION_INFO_64`,
  `LC_DYLD_CHAINED_FIXUPS` (detected; classic bind/indirect fallback used,
  warning recorded), `LC_DYLD_EXPORTS_TRIE` (recorded).
- Dyld bind opcodes decoded: set ordinal/symbol/type/addend/segment,
  do-bind variants, times-skipping.
- **Encrypted binaries are rejected** (`cryptid != 0`) before any mapping.
  There is no decryption and no DRM bypass, by design.
- The loader first builds an explicit **load plan** (entry point, segments to
  map, every import resolved to a stub address, missing imports listed,
  warnings) and only then materializes it. `wineglass inspect` prints the
  parse; the plan is logged on every `run`.

Guest memory is sparse and bounds-checked (`GuestMemory`): pages allocated on
demand inside mapped regions only; any read/write outside a mapped region is
a hard error naming the address. `__PAGEZERO` is never mapped. Import slots
(`__got`, `__la_symbol_ptr`, bind slots) are written with synthetic stub
addresses in a reserved region; the interpreter intercepts fetches there.

## CPU translation: interpreter spike now, Dynarmic next

Phase 1 ships a tiny AArch64 interpreter subset in `wineglass-runtime`
(enough for the hello fixture): `mov` wide/imm/reg, `add/sub` imm and shifted
register (with flags for `cmp`), `adrp/adr`, `ldr/str` unsigned-immediate,
`stp/ldp` (offset/pre/post), `b/bl/br/blr/ret`, conditional branch, `cbz/cbnz`,
`ldr` literal, `nop`, and a logged `svc` Darwin-syscall path. Unsupported
instructions fail with pc + encoding. A step limit guards against loops.

### Dynarmic migration path

Research note (done during phase 1, integration deferred to 1.1):

- Dynarmic (`lioncash/dynarmic`, now maintained under the MerryMage org) is a
  C++20 ARM recompiler (ARM64 guest → x86-64/AArch64 host JIT), **0BSD
  licensed** (permissive), with a clean C++ API and bring-your-own-memory
  callbacks — a good fit: our `GuestMemory` can back its read/write hooks,
  and stub addresses become JIT hooks/code injection.
- Why not in phase 1: it needs a C++ build step (CMake), an FFI bridge
  (`cxx` or a hand-written C ABI shim crate `wineglass-cpu-dynarmic`), and
  care around Windows/MSVC vs Linux toolchains. That is a contained 1.1 task
  now that the interpreter proves the loader/stub/memory contracts Dynarmic
  must satisfy. The `Machine` API (`cpu`, `memory`, `stubs`, stub-address
  interception) is deliberately the seam Dynarmic plugs into: replace
  `cpu::step` with a Dynarmic `Jit` instance over the same `GuestMemory`,
  keeping stub dispatch and missing-import errors identical.
- JIT block cache and code-cache invalidation on self-modifying guest code
  are phase-2 concerns (`docs/PERFORMANCE.md`).

## Darwin ABI and syscalls

Guest entry follows the `LC_MAIN` convention (`x0=argc, x1=argv, x2=envp,
x3=apple`, `x30` = exit sentinel so `ret` from `main` exits cleanly). The
`write`/`exit`/`putchar`/`puts`/`printf` (limited format) stubs implement
BSD semantics against captured guest stdout. `svc #0x80` (Darwin) is logged
and best-effort mapped for the common `SYS_write` shape. Mach syscalls,
threads, and signals are phase 2+ and currently fail loudly.

## Objective-C / Swift runtime (`wineglass-objc`, `wineglass-frameworks`)

Skeleton only: a class registry (seeded with `NSObject`, `NSString`,
`UIApplication`, `UIWindow`, `UIView`, `UILabel`, `UIButton`,
`UIViewController`, …), selector interning, fake object allocation, and a
logging `dispatch`. Framework stubs already registered: `NSLog`,
`UIApplicationMain` (records launch; the shell owns the event loop),
`objc_getClass`, `sel_registerName`, `sel_getUid`, `objc_msgSend`,
`class_getName`, `malloc`/`free` (stub allocator). Swift runtime metadata
(`$s…` symbols, reflection, `@objc` thunks) is phase 2 — StandardCalculator
is a Swift app, which is exactly why it is the phase 4 target, not phase 1.

## Frameworks: retained scene graph always

UIKit/CoreAnimation will be modelled as a retained scene graph rendered into
the shell window, never as immediate-mode redraws of guest internals:

- `UIView` hierarchy ↔ `SceneNode::View` (frame, background, corner radius)
- `CALayer` tree ↔ the same nodes (layers, images/textures, later Metal
  surfaces composited into the same Vulkan window)
- `UILabel`/`UIButton` ↔ `SceneNode::Label`/`Button` with actions and
  hit-testing (`SceneNode::hit_button`)
- Touch: mouse position inside the phone surface is converted to logical
  points (390×844 space), logged, and delivered to the hit view. Keyboard
  events route to the focused app surface (calculator preview today).

Phase 1 renders two scenes through this model: the hello fixture's output,
and the native StandardCalculator preview (clearly labelled as a shell
preview, not guest code).

## Graphics (`wineglass-graphics`)

- winit window + wgpu with the **Vulkan backend requested explicitly**
  (Linux and Windows). No Electron, no webview.
- Pure phone surface: default window inner size is 390×844 logical points
  with no desktop toolbar chrome and no fake outer bezel. On resize, the
  390×844 viewport scales with aspect preserved and black letterbox bars.
- Exact logical-coordinate layout for the hello screen, boot screen, and
  StandardCalculator preview (plus `render_offscreen_rgba` for headless
  Vulkan verification).
- Debug overlay (off by default, toggle with `F2`): FPS, guest state,
  missing imports, last stub call, last touch/key.
- Graphics baseline is Vulkan 1.3 common features only (see
  `docs/PERFORMANCE.md`). If no Vulkan device exists, `doctor` says so and
  `run` fails with a precise message instead of falling back silently.

## Host Services (`wineglass-host`)

- **Time:** Real host wall-clock (`SystemTime`), monotonic clock (`Instant`),
  and local timezone (`localtime_r` on Unix, `GetLocalTime` /
  `GetTimeZoneInformation` on Windows). Backs the shell status bar (cached,
  refreshed every 10s, 12h/24h based on locale), Darwin `time`/`clock`/
  `gettimeofday`/`clock_gettime`/`mach_absolute_time`/`mach_timebase_info`, and
  `NSDate`/`NSTimeZone`. No fixed epoch exists in production code.
- **Battery:** Linux reads `/sys/class/power_supply/*/capacity` and `status`
  (filtering `type == "Battery"`, averaging across multiple batteries). Windows
  calls `GetSystemPowerStatus`. On desktops with no battery, `UIDevice` reports
  `batteryLevel = -1.0` and `batteryState = Unknown`, and the status bar renders
  a plugged-in `AC` indicator with no fake percentage. Cached every 30s.
- **Networking:** Mediated HTTP/1.1 (`std::net::TcpStream`), HTTPS via host
  TLS (`curl --proto =https --tlsv1.2`, certificate verification strictly on),
  and minimal BSD socket stubs (`socket`, `connect`, `send`, `recv`, `close`,
  `setsockopt`, `getsockopt`, `getaddrinfo`), backing `NSURL`, `NSURLRequest`,
  `NSMutableURLRequest`, `NSURLSession`, `NSHTTPURLResponse`, `NSData`, and
  `NSError`. **Security policy:** `localhost`, loopback, RFC1918 private,
  link-local, multicast, and unspecified addresses are **blocked by default**
  (and re-checked on every redirect hop); pass `--allow-local-network` for local
  dev fixtures.
- **Link status:** `wineglass-host::link` detects the real primary host
  interface (Wi-Fi vs Ethernet) — Linux from sysfs (`/sys/class/net/*`
  `operstate`/`carrier`, wireless via `wireless/`/`/proc/net/wireless`),
  Windows by parsing `ipconfig` adapter sections. The iOS-style status
  bar draws a Wi-Fi fan only when Wi-Fi is the associated link; Ethernet,
  offline, and loopback draw no connectivity icon (as on a real iPhone —
  no plug/globe glyph, no slashed Wi-Fi, no fake cellular bars), refreshed
  every 10s. The debug overlay names the detected interface
  (`Ethernet (enp2s0, connected)`). No SSID or signal strength is shown —
  neither is available std-only without shelling to platform tools, so
  none is faked. Battery rendering follows the same iOS rules: rounded
  outline/cap with fill = real level, full-white on AC/desktop with no
  text label, green fill + in-battery bolt while charging, red at ≤20%.

## Sandbox

Guest memory is isolated (sparse pages, mapped regions only), the interpreter
checks every access, stub dispatch is explicit, and unknown imports fail
loudly. There is no host filesystem/network access for guest code in phase 1:
stubs capture output in memory. Network, file, and entitlement mediation are
designed as stub registries in later phases; nothing guest-controlled reaches
host syscalls directly at any layer.

- See [`docs/REUSE.md`](REUSE.md) for the `atomsprout/vphone-windows`
  licensing audit and separation rules (no QEMU, no `reims-vgpu`, no vendored
  code).
- See [`docs/targets/standardcalculator-imports.md`](targets/standardcalculator-imports.md)
  for the pinned `everettjf/copyapp` StandardCalculator API/launch-blocker audit.

## Non-goals (phase 1–4)

No UIKit completion, no Swift runtime, no Metal, no IPA packaging, no
emulation of iOS itself. Phase 1 proves: parse → plan → map → execute →
stub → render in a window.
