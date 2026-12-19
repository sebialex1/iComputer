# Wineglass architecture

Wineglass is an iOS compatibility and translation layer. It loads a supported app executable and implements the host-facing behavior the app needs. The iComputer launcher manages the library and starts a separate worker for each app. The worker runs guest code and presents the app in a native window.

```text
ARM64 iPhoneOS app
  -> Mach-O parser and loader
  -> interpreter and checked guest memory
  -> Darwin, Objective-C, Swift, and framework bridges
  -> retained UIKit scene or translated OpenGL ES draws
  -> native Vulkan surface
```

## Loader and runtime

- `wineglass-macho` parses thin and universal Mach-O files, selects a supported ARM64 slice, and reads segments, symbols, and dyld metadata. The loader applies supported classic and chained fixups. Encrypted binaries are rejected; there is no decryption path.
- `wineglass-loader` builds a plan, maps guest segments, applies fixups, and installs synthetic addresses for supported imports. An unknown import reached during execution can stop the worker. Static import lists include code paths an app may never execute.
- `wineglass-runtime` interprets ARM64 instructions against sparse, bounds-checked guest memory. It caches **raw instruction words**, not translated host machine code. There is no JIT. Unsupported instructions report the guest location and encoding; execution budgets bound selected entry points and callbacks.
- The runtime implements part of the Darwin ABI, including common libc operations and a cooperative guest-thread scheduler with selected pthread and synchronization calls. This is not a Darwin kernel or a complete ABI.

## Framework and graphics paths

- `wineglass-objc` and `wineglass-frameworks` track Objective-C classes, selectors, objects, and dispatch. Supported paths can run real guest callbacks. Foundation/UIKit and Swift bridging cover selected behavior, not all APIs.
- UIKit objects can become a retained scene. The OpenGL ES path has separate state for each context and translates supported shaders, geometry, textures, and framebuffer operations. The supported shader subset is limited. Unsupported rendering paths can affect individual effects without stopping an entire app.
- `wineglass-graphics` presents retained output in a winit window using wgpu's Vulkan backend. Guest logical points, drawable pixels, and native window size are distinct. Aspect-fit presentation and pointer-to-touch mapping use the same logical scene.
- Guest display callbacks publish completed scenes for the host to redraw. The host can show the latest completed scene while a guest callback is still running. A long app update can delay both new frames and guest input handling even when host submission is fast.
- Audio output uses selected guest APIs and a bounded host PCM path. That path does not imply support for all audio formats, routes, or input devices.

## Resources, state, and networking

Apps run from bounded, in-memory bundles. The loader accounts for up to 512 MiB of bundle contents; that is not a total process memory limit. Supported guest APIs can expose bundled resources and an app-specific writable container. Containers are grouped by bundle identifier under the per-user data directory. Normal-close lifecycle and atomic data writes have fixture coverage; persistence is not established for every app.

The launcher defaults to offline. Supported networking calls run through host-side adapters. An explicit public-host allowlist is separate from local-development networking. Limitations and unsupported paths are detailed in [Compatibility](COMPATIBILITY.md) and [Launcher settings](LAUNCHER-SETTINGS.md).

Guest-memory checks, mapped virtual paths, mediated I/O, and separate worker processes are implementation boundaries. **They are not a security sandbox.** Only run apps you trust and are authorized to use.

## Source layout

| Crate | Responsibility |
|---|---|
| `wineglass-cli` | Launcher and CLI entry points; bundles and worker wiring |
| `wineglass-macho` / `wineglass-loader` | Executable parsing, mapping, fixups, and import planning |
| `wineglass-runtime` | ARM64 execution, guest memory, scheduling, and low-level stubs |
| `wineglass-objc` / `wineglass-frameworks` | Objective-C, Foundation/UIKit, graphics, and audio bridges |
| `wineglass-host` | Platform-specific clocks, networking, audio output, and system information |
| `wineglass-graphics` | Retained scenes, input mapping, and Vulkan presentation |
| `wineglass-tests` | Synthetic and end-to-end fixture tests |

See [Performance](PERFORMANCE.md) for the diagnostic split and [Roadmap](ROADMAP.md) for coverage still in progress.
