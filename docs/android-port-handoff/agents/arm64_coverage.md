# arm64_coverage (#23) log

## Scope
Close AArch64 interpreter coverage gaps for clang/iOS-style code. Baseline: 302 of 777 probed encodings (assembled with llvm-mc) returned UnsupportedInstruction. Everything new is reached only from the final "unsupported" fallthrough (plus one routing fix, see Requested integration), so previously working encodings do not change.

Now implemented (new modules, called through `Machine::exec_extra`):
- System: all HINT (nop/yield/wfe/wfi/sev/bti/paciasp...), DMB/DSB/ISB/SB, CLREX, DC ZVA, DC/IC NOP, MRS/MSR tpidr_el0, tpidrro_el0, cntvct/cntpct/cntfrq, dczid, ctr; PAC data-processing as identity, RETAA/BRAA family.
- LSE atomics: LD<op>/ST<op>/SWP all sizes and orderings, LDAPR, CAS/CASP, LDAPUR/STLUR, PRFM/PRFUM/PRFM literal as NOP.
- NEON structs: LD1-LD4/ST1-ST4 single lane, LD1R-LD4R (post-index too).
- NEON integer: three-same, three-different, two-reg misc, across-lanes, shift-by-immediate, by-element, dot product, RDM, SMOV, MOVI/MVNI msl, scalar SQDMULL/SQDMLAL/SQDMLSL.
- NEON/scalar FP: three-same incl. FMAXNM/FMINNM/FABD/FACGE/FMULX/FRECPS/FRSQRTS/pairwise, two-reg (FCVT* all roundings, FCVTN/FCVTL/FCVTXN, FRINT*, FRECPE/FRSQRTE/FRECPX, FSQRT, FCM*zero), FMAXV/FMINV, fixed-point converts, FP by-element, FCVT half, FJCVTZS.
- Crypto: AESE/AESD/AESMC/AESIMC, SHA1C/P/M/H/SU0/SU1, SHA256H/H2/SU0/SU1, PMULL/PMULL2 (1q and 8b), CRC32/CRC32C B/H/W/X, EOR3/BCAX/RAX1/XAR.

Deliberately not implemented (allowlisted in the hw test; not emitted by default iOS arm64 clang): FP16 arithmetic (fmadd h, vector .4h/.8h), FRINT32/64, FCMLA/FCADD, SHA512H/SU, SM3/SM4, SVE, BRK/UDF/HLT.

## Files changed
New: cpu/exec_extra.rs, exec_extra/hw.rs, exec_extra/hw_vectors_v1.txt, exec_system.rs, exec_atomics.rs, exec_structs.rs, exec_neon_int.rs, exec_neon_fp.rs, exec_crypto.rs.
Edited: cpu/vector_fp_minmax.rs and cpu/vector_round.rs (two tests asserted FMAXNMP/FRINTX/FRINTI vector were unsupported; those words are now implemented, so removed from the lists).
cpu.rs untouched.

## Commands run
Shared tree does not currently compile (other agents' WIP), so I built a private copy of HEAD (/home/mxxme/a23repo, own target dir) with my files and the integration patch below applied, through `/tmp/wg-build.sh test -p wineglass-runtime --offline --locked --lib ...`. Hardware oracle: a small C harness built with the NDK, run on the phone (R5CW10M42JP) under the phone lock, 7 input sets per word incl. NaN/inf/saturation patterns.

## Test output (short excerpt)
- `--lib exec_`: `test result: ok. 22 passed; 0 failed`
- full `--lib`: 338 passed, 1 failed (`stubs::guest_tcp::readiness::...guest_poll_rejects_unmodeled_urgent_events...`, unrelated to cpu).
- Hand-computed exact tests: FIPS-197 AES round 1 (aese then aesmc/aesimc), CRC32 and CRC32C check values of "123456789" (0xCBF43926, 0xE3069283), PMULL, LSE/struct/system unit tests.

## Measured evidence
- Hardware differential replay `hardware_vectors_v1`: 251 words x 7 input sets (1757 cases) recorded from a Cortex-X2/A710 phone; interpreter matches bit-exactly on all non-allowlisted words, including NaN payloads, FCVTXN round-to-odd, estimate instructions, saturation flags.
- Bugs found by it and fixed: sqrdmulh signedness, FABD NaN sign, FRECPS/FRSQRTS NaN sign, scalar FP compare mask width, FCVTXN overflow, FJCVTZS Z flag range, SHA256SU1 operand layout.
- Status: compile-checked and desktop-tested only; nothing run on-device inside the app (installed APK is old).

## Blockers
- Needs the cpu.rs hook (cpu.rs owned by cpu_hotloops); until applied none of the new code is reachable.
- Shared tree compile errors from other agents prevented building in place.

## Requested integration
Real bug in legacy routing (silent miscompile): every word with `w & 0x3e00_0000 == 0x3800_0000` goes to `execute_integer_memory`, which misdecodes LSE atomics (LDADD/SWP/LDAPR as register-offset loads/stores) and executes PRFM/PRFUM as a sign-extending 64-bit load into the prefetch operand register (clobbers x0 for `prfm pldl1keep,[x0]`, can fault).
1. In cpu.rs add: `mod exec_atomics; mod exec_crypto; mod exec_extra; mod exec_neon_fp; mod exec_neon_int; mod exec_structs; mod exec_system;`
2. In `Machine::execute`, replace the integer-memory fast route with:
```
if w & 0x3e00_0000 == 0x3800_0000 {
    if Self::is_extra_integer_memory(w) {
        return self.exec_extra(w, pc).unwrap_or(Err(ExecError::UnsupportedInstruction { pc, word: w }));
    }
    return self.execute_integer_memory(w);
}
```
3. At the end of `execute_legacy`, before the final `Err(ExecError::UnsupportedInstruction { pc, word: w })`:
```
if let Some(result) = self.exec_extra(w, pc) { return result; }
```
(The same hook is applied in my private copy via /home/mxxme/a23sync.sh; tests pass with it.)

## Exact next step
Apply items 1-3 to cpu.rs, run `/tmp/wg-build.sh test -p wineglass-runtime --offline --locked --lib exec_` and the full lib tests. Optional later: FP16 arithmetic, FCMLA, SHA512, FRINT32/64.
