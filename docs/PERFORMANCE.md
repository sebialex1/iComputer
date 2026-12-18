# Performance targets

## Hardware baselines

| Tier | CPU | GPU | Expectation |
|---|---|---|---|
| Floor (must be smooth) | Intel i3-8100 (4 cores, AVX2, no AVX-512) | NVIDIA RTX 2060 6 GB | Phase-4 calculator feels native |
| Comfortable (should fly) | AMD Ryzen 7 5700X | AMD RX 6700 XT | Headroom for heavier UI apps |

Design rule: if it runs smoothly on the floor, it is acceptable. Phase 1 was
developed and verified on exactly the floor machine (i3-8100 + RTX 2060).

## Graphics baseline

Vulkan 1.3 **common features only**. The shell requests the wgpu Vulkan
backend explicitly and uses no vendor extensions, no ray tracing, no
mesh/fragment-shader extensions. A 390×844 surface at 60 fps is trivial for
either GPU tier; the budget belongs to CPU translation, not pixels.

## CPU translation strategy

- **Phase 1:** interpreter subset (correctness first; step-capped).
- **Phase 1.1+:** Dynarmic JIT (ARM64 → x86-64). Translation blocks cached
  by guest pc; the debug overlay reports FPS so JIT wins are visible.
  Self-modifying guest code must invalidate cached blocks (Dynarmic hooks).
- Interpreter/JIT share the same `GuestMemory` and stub-address dispatch,
  so performance work never changes stub semantics.

## Objective-C dispatch

`objc_msgSend` is the hottest path in real UIKit apps. Phase-3 design:
selector interning to small integers (already the registry's model), a
direct-mapped dispatch cache keyed by (class, selector), and IMP pointers
resolved at registration time — the standard runtime shape, implemented
clean-room from public behaviour.

## Frame pacing

The shell renders on redraw with a mailbox/fifo present mode, measures FPS
with an EMA shown in the debug overlay, and targets a steady 60 Hz for UI
scenes. Guest animation timers (later `CADisplayLink`-equivalent) will be
paced against the same clock; touch input is delivered on the shell's event
turn, not from a polling thread.

## What we will measure

- `wineglass doctor` reports CPU features (AVX2 etc.) and the Vulkan device
  so "slow" reports start from facts.
- Per-phase: hello fixture steps/sec (interpreter baseline), then the same
  under Dynarmic; calculator input-to-photon feel on the floor GPU.
