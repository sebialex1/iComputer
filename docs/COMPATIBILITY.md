# Compatibility — what will not work (early), honestly

iComputer is a clean-room compatibility layer. It will not run everything,
and pretending otherwise helps nobody.

## Will not work in phase 1 (by design)

- **Real iOS apps.** Phase 1 executes only our own controlled ARM64 Mach-O
  fixture. The StandardCalculator preview in the shell is native preview UI,
  not the guest Swift app (that is phase 4).
- **Encrypted / FairPlay-protected binaries.** Rejected with a precise error
  (`cryptid` reported). iComputer never decrypts apps and never bypasses DRM.
  Store IPAs as shipped are encrypted; they are not targets.
- **Apple's own system apps.** E.g. Apple's Calculator lives in
  `/private/var/staged_system_apps/` with private system entitlements. It is
  not a normal IPA and is not a target. Our Compatibility Target 001 is the
  independently built StandardCalculator rebuild instead.
- **Private Apple frameworks/entitlements.** No SPI, no private entitlements.
- **Banking/finance apps, anti-cheat, attestation.** Anything relying on
  App Attest / DeviceCheck, jailbreak detection, or anti-tamper checks will
  (and should) refuse to run. Do not expect otherwise.
- **Heavy Metal games / advanced Metal.** Metal translation is a late-phase
  compositing concern; early targets are CPU/UI-bound apps.
- **Push, cellular, TCC-gated sensors, HealthKit, etc.** No host mediation
  exists yet; these fail loudly via missing stubs.

## What "works" means

1. The binary parses and a load plan can be produced (`inspect`).
2. Missing/unknown imports fail with symbol name, originating library, and
   call site — never a silent crash or a fake success.
3. Visible UI behaviour in the window is the acceptance test. Terminal logs
   are debugging aids only.

## Clean-room rules

No Apple binaries, IPAs, SDK files, private headers, decrypted apps, or
copyrighted Apple assets in this repository — ever. Sources of truth:
public documentation, observed behaviour of running systems, and our own
test programs (`fixtures/`, synthetic Mach-O builders in the test suites).
