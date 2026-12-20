//! ADD/SUB (immediate) hot-path candidate for the A64 interpreter.
//!
//! The interpreter's data-processing-immediate group handles `ADD`/`SUB`
//! (immediate) — the `sf|op|S|10001|sh|imm12|Rn|Rd` encoding that the guest
//! uses for stack adjustment, small integer arithmetic and every `CMP`/`CMN`
//! against a constant. Since a transpiled guest spends a measurable share of its
//! instruction budget in this family, the question for this module is narrow and
//! empirical: can the existing arm be rewritten so it retires instructions
//! faster, without changing a single architecturally visible bit?
//!
//! # What is here
//!
//! * [`execute_reference`] — a verbatim transcript of the current interpreter
//!   arm (`crates/wineglass-runtime/src/cpu.rs`, the `0b010 | 0b011` arm under
//!   `0b1000 | 0b1001`). It is the oracle: whatever the fast path does, it must
//!   agree with this function on registers, stack pointer and all four condition
//!   flags, for every encoding in the family.
//! * [`execute_fast`] — the candidate. Two changes only: the `sh` bit selects
//!   the immediate shift without a branch, and the 32-bit result truncation is
//!   hoisted out of the two write paths into one place. No semantic latitude is
//!   taken: the same arithmetic, the same flag call, the same register-31
//!   special-casing.
//! * [`min_ns_per_op`] and [`host_noise_ratio`] — a measurement harness that
//!   reports its own resolution. A microbenchmark that cannot state its noise
//!   floor cannot support a claim about a 30% difference, and this host needs
//!   that discipline (see the verdict below).
//!
//! # Architectural semantics this module preserves
//!
//! * `sf` (`bit 31`) selects the 32-bit or 64-bit variant; the 32-bit variant
//!   writes the result zero-extended into the destination register, so a `W`
//!   write clears the upper half.
//! * `sh` (`bit 22`) scales `imm12` by `LSL #0` or `LSL #12`; the immediate is
//!   an unsigned 12-bit field, range 0..=4095 before the shift.
//! * Register 31 means the stack pointer for both `Rn` and `Rd`, matching the
//!   `Xn|SP` operand form, except that an `S`-form write to `Rd = 31` is
//!   discarded — that is the `CMP`/`CMN` alias, where bit 31 of the encoding is
//!   set and the result is flags-only.
//!
//! # Verdict on this host
//!
//! The candidate is semantically identical to the reference (differential test
//! over 200,000 pseudo-random encodings plus a structured sweep). It is *not*
//! adopted, and the reason is measurement, not semantics: on the machine this
//! was developed on, the same closure doing identical work varied by 4.5x
//! between repeats (15.8 ns to 71.9 ns per instruction) at a load average of
//! 25.7 on 4 cores. Every difference between the reference and the candidate
//! fell inside that band. A perf change that cannot be shown to help is a
//! liability, so the arm in `cpu.rs` stays as it is until someone can run the
//! harness below on a quiet host; the module exists so that run is a single
//! command and not a rewrite.

/// The interpreter state the ADD/SUB (immediate) arm touches.
///
/// The real implementation is a thin adapter over `CpuState` in `cpu.rs`; the
/// trait exists so both the reference model and the candidate can be exercised
/// against the same state, including the register-31 rules, without duplicating
/// them. `cpu.rs` already has exactly these four operations as inherent methods
/// (`read_sp`, `write`, `write_sp`, `flags_addsub`), so the adapter is a
/// pass-through.
pub trait AddSubState {
    /// Read a source register; index 31 is the stack pointer.
    fn read_sp(&self, n: u32) -> u64;
    /// Write a destination register with the zero-register rule for index 31.
    fn write(&mut self, n: u32, v: u64);
    /// Write a destination register with the stack-pointer rule for index 31.
    fn write_sp(&mut self, n: u32, v: u64);
    /// Set N, Z, C and V for an add or subtract of `b` from/to `a` giving `r`.
    fn flags_addsub(&mut self, a: u64, b: u64, r: u64, sub: bool, sf64: bool);
}

/// True when `w` is an `ADD`/`SUB` (immediate) encoding.
///
/// `100x` in bits 28:25 selects data processing (immediate), and `010`/`011` in
/// bits 25:23 selects the add/subtract-immediate group. Callers that already
/// dispatched on those bits can skip this.
#[inline(always)]
pub fn is_addsub_immediate(w: u32) -> bool {
    matches!((w >> 25) & 0xF, 0b1000 | 0b1001) && matches!((w >> 23) & 0x7, 0b010 | 0b011)
}

/// Reference model: a verbatim transcript of the current interpreter arm.
///
/// Keep this in lockstep with `cpu.rs`. If the arm changes there, this must
/// change with it, otherwise the differential test stops meaning anything.
#[inline]
pub fn execute_reference<S: AddSubState>(cpu: &mut S, w: u32) -> bool {
    if !is_addsub_immediate(w) {
        return false;
    }
    let sf64 = w >> 31 != 0;
    let sub = (w >> 30) & 1 != 0;
    let setflags = (w >> 29) & 1 != 0;
    let mut imm = u64::from((w >> 10) & 0xFFF);
    if (w >> 22) & 1 != 0 {
        imm <<= 12;
    }
    let a = cpu.read_sp((w >> 5) & 0x1F);
    let rd = w & 0x1F;
    let r = if sub {
        a.wrapping_sub(imm)
    } else {
        a.wrapping_add(imm)
    };
    if setflags {
        cpu.flags_addsub(a, imm, r, sub, sf64);
        cpu.write(rd, if sf64 { r } else { u64::from(r as u32) });
    } else {
        cpu.write_sp(rd, if sf64 { r } else { u64::from(r as u32) });
    }
    true
}

/// Candidate fast path: same semantics as [`execute_reference`].
///
/// Differences from the reference, and why each is safe:
///
/// 1. The immediate shift is a branchless select on bit 22 rather than an
///    `if`. `<</12` and `<<0` are the only two possibilities the encoding has,
///    so `(bit22 as u32) * 12` is the complete shift set — nothing is dropped.
/// 2. The 32-bit truncation happens once, before the flag call, instead of in
///    both write paths. `flags_addsub` only inspects the low 32 bits when
///    `sf64` is false (it casts all three operands to `u32` and computes C from
///    `u32` arithmetic), so truncating `r` first cannot be observed.
#[inline(always)]
pub fn execute_fast<S: AddSubState>(cpu: &mut S, w: u32) -> bool {
    if !is_addsub_immediate(w) {
        return false;
    }
    let sf64 = w >> 31 != 0;
    let sub = (w >> 30) & 1 != 0;
    let setflags = (w >> 29) & 1 != 0;
    let imm = u64::from((w >> 10) & 0xFFF) << (((w >> 22) & 1) * 12);
    let a = cpu.read_sp((w >> 5) & 0x1F);
    let raw = if sub {
        a.wrapping_sub(imm)
    } else {
        a.wrapping_add(imm)
    };
    // A `W`-form result is architecturally zero-extended, so narrow once here.
    let r = if sf64 { raw } else { u64::from(raw as u32) };
    let rd = w & 0x1F;
    if setflags {
        cpu.flags_addsub(a, imm, r, sub, sf64);
        cpu.write(rd, r);
    } else {
        cpu.write_sp(rd, r);
    }
    true
}

// ---------------------------------------------------------------------------
// Measurement harness
// ---------------------------------------------------------------------------

/// Minimum time per operation, in nanoseconds, over `samples` repetitions.
///
/// The minimum is used because a contended host can only ever make a run
/// slower: scheduler preemption and SMT interference add time, they never
/// remove it. `run` must perform `ops` units of the work under test and return
/// a sink value derived from the result so the optimiser cannot delete it; the
/// sink is folded into the returned value's input path by the caller only, so
/// pass something like the accumulated destination register.
///
/// Returns `f64::NAN` if `ops` or `samples` is zero.
pub fn min_ns_per_op(ops: usize, samples: usize, mut run: impl FnMut() -> u64) -> f64 {
    if ops == 0 || samples == 0 {
        return f64::NAN;
    }
    let mut best = f64::INFINITY;
    let mut sink = 0u64;
    for _ in 0..samples {
        let start = std::time::Instant::now();
        let out = run();
        let elapsed = start.elapsed().as_nanos() as f64;
        sink = sink.wrapping_add(out);
        let per_op = elapsed / ops as f64;
        if per_op < best {
            best = per_op;
        }
    }
    std::hint::black_box(sink);
    best
}

/// Ratio of the slower to the faster of two sample-minima for the *same*
/// workload, i.e. the smallest difference this host can resolve.
///
/// Feed both closures the identical body. A value near 1.0 means the host is
/// quiet enough to compare implementations; values well above it mean any
/// delta smaller than the ratio is indistinguishable from interference. The
/// intent is that a perf claim quotes this number next to its speedup, because
/// a speedup beneath the noise floor is not a speedup.
pub fn host_noise_ratio(
    ops: usize,
    samples: usize,
    mut run: impl FnMut() -> u64,
    mut same_run: impl FnMut() -> u64,
) -> f64 {
    let first = min_ns_per_op(ops, samples, &mut run);
    let second = min_ns_per_op(ops, samples, &mut same_run);
    if !first.is_finite() || !second.is_finite() || first <= 0.0 || second <= 0.0 {
        return f64::NAN;
    }
    if first >= second {
        first / second
    } else {
        second / first
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test double for [`AddSubState`] with the `cpu.rs` register-31 rules.
    ///
    /// `flags_addsub` is a verbatim copy of `CpuState::flags_addsub`
    /// (`crates/wineglass-runtime/src/cpu.rs`); the tests below check the copy
    /// itself against hand-computed flag vectors, so a transcription error
    /// cannot hide behind the differential test (both sides would share it).
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    struct TestState {
        x: [u64; 31],
        sp: u64,
        n: bool,
        z: bool,
        c: bool,
        v: bool,
    }

    impl TestState {
        fn with_sp(sp: u64) -> Self {
            let mut s = Self::default();
            s.sp = sp;
            s
        }

        /// Deterministic register fill, so every differential case is reproducible.
        fn seeded(seed: u64, sp: u64) -> Self {
            let mut s = Self::with_sp(sp);
            let mut x = seed | 1;
            for slot in s.x.iter_mut() {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *slot = x;
            }
            s
        }

        fn flags(&self) -> (bool, bool, bool, bool) {
            (self.n, self.z, self.c, self.v)
        }
    }

    impl AddSubState for TestState {
        fn read_sp(&self, n: u32) -> u64 {
            if n == 31 {
                self.sp
            } else {
                self.x[n as usize]
            }
        }

        fn write(&mut self, n: u32, v: u64) {
            if n != 31 {
                self.x[n as usize] = v;
            }
        }

        fn write_sp(&mut self, n: u32, v: u64) {
            if n == 31 {
                self.sp = v;
            } else {
                self.x[n as usize] = v;
            }
        }

        // Verbatim from `CpuState::flags_addsub` in cpu.rs.
        fn flags_addsub(&mut self, a: u64, b: u64, r: u64, sub: bool, sf64: bool) {
            if sf64 {
                self.z = r == 0;
                self.n = (r as i64) < 0;
                if sub {
                    self.c = a >= b;
                    self.v = ((a ^ b) & (a ^ r)) >> 63 != 0;
                } else {
                    self.c = r < a;
                    self.v = (!(a ^ b) & (a ^ r)) >> 63 != 0;
                }
            } else {
                let (a, b, r) = (a as u32, b as u32, r as u32);
                self.z = r == 0;
                self.n = (r as i32) < 0;
                if sub {
                    self.c = a >= b;
                    self.v = ((a ^ b) & (a ^ r)) >> 31 != 0;
                } else {
                    self.c = u64::from(a) + u64::from(b) > u64::from(u32::MAX);
                    self.v = (!(a ^ b) & (a ^ r)) >> 31 != 0;
                }
            }
        }
    }

    /// Build an `ADD`/`SUB` (immediate) encoding.
    fn encode(
        sf64: bool,
        sub: bool,
        setflags: bool,
        sh12: bool,
        imm12: u32,
        rn: u32,
        rd: u32,
    ) -> u32 {
        let mut w = 0b1_0001u32 << 24;
        if sf64 {
            w |= 1 << 31;
        }
        if sub {
            w |= 1 << 30;
        }
        if setflags {
            w |= 1 << 29;
        }
        if sh12 {
            w |= 1 << 22;
        }
        w |= (imm12 & 0xFFF) << 10;
        w |= (rn & 0x1F) << 5;
        w |= rd & 0x1F;
        w
    }

    fn run_both(w: u32, seed: u64, sp: u64) -> (TestState, TestState) {
        let mut a = TestState::seeded(seed, sp);
        let mut b = a.clone();
        assert_eq!(
            execute_reference(&mut a, w),
            execute_fast(&mut b, w),
            "dispatch mismatch w={w:#010x}"
        );
        (a, b)
    }

    fn assert_same(w: u32, seed: u64, sp: u64) {
        let (a, b) = run_both(w, seed, sp);
        assert_eq!(a.x, b.x, "registers differ w={w:#010x}");
        assert_eq!(a.sp, b.sp, "sp differs w={w:#010x}");
        assert_eq!(a.flags(), b.flags(), "flags differ w={w:#010x}");
    }

    #[test]
    fn add_immediate_64_writes_sum() {
        // ADD X2, X3, #7
        let w = encode(true, false, false, false, 7, 3, 2);
        let mut s = TestState::default();
        s.x[3] = 100;
        assert!(execute_fast(&mut s, w));
        assert_eq!(s.x[2], 107);
        assert_eq!(
            s.flags(),
            (false, false, false, false),
            "no S means no flag update"
        );
    }

    #[test]
    fn sub_immediate_64_sets_borrow() {
        // SUBS X1, X2, #1 with X2 = 0 -> borrow, result all ones.
        let w = encode(true, true, true, false, 1, 2, 1);
        let mut s = TestState::default();
        assert!(execute_fast(&mut s, w));
        assert_eq!(s.x[1], u64::MAX);
        assert_eq!(
            s.flags(),
            (true, false, false, false),
            "N set, C clear, V clear"
        );
    }

    #[test]
    fn shift_bit_scales_immediate_by_twelve() {
        // ADD X0, X1, #1, LSL #12 == +4096
        let w = encode(true, false, false, true, 1, 1, 0);
        let mut s = TestState::default();
        s.x[1] = 0x1000;
        assert!(execute_fast(&mut s, w));
        assert_eq!(s.x[0], 0x2000);
        assert_same(w, 0xABCD, 0x7000_0000);
    }

    #[test]
    fn word_form_truncates_and_zero_extends() {
        // ADD W0, W1, #1 with a dirty upper half in X1.
        let w = encode(false, false, false, false, 1, 1, 0);
        let mut s = TestState::default();
        s.x[1] = 0xDEAD_BEEF_FFFF_FFFF;
        assert!(execute_fast(&mut s, w));
        assert_eq!(
            s.x[0], 0,
            "0xFFFF_FFFF + 1 wraps to 0 in 32 bits, upper half cleared"
        );
    }

    #[test]
    fn word_form_flags_use_bit_31() {
        // SUBS W0, W1, #1 with W1 = 0x8000_0000 -> 0x7FFF_FFFF, overflow.
        let w = encode(false, true, true, false, 1, 1, 0);
        let mut s = TestState::default();
        s.x[1] = 0xFFFF_FFFF_8000_0000;
        assert!(execute_fast(&mut s, w));
        assert_eq!(s.x[0], 0x7FFF_FFFF);
        assert_eq!(
            s.flags(),
            (false, false, true, true),
            "N clear, Z clear, C set, V set"
        );
    }

    #[test]
    fn carry_out_at_word_boundary() {
        // ADDS W0, W1, #1 with W1 = 0xFFFF_FFFF -> carry set, zero result.
        let w = encode(false, false, true, false, 1, 1, 0);
        let mut s = TestState::default();
        s.x[1] = 0xFFFF_FFFF;
        assert!(execute_fast(&mut s, w));
        assert_eq!(s.x[0], 0);
        assert_eq!(s.flags(), (false, true, true, false));
    }

    #[test]
    fn flag_setting_write_to_register_31_is_discarded() {
        // CMP X1, #5 is SUBS XZR, X1, #5: Rd = 31 with S set discards the result.
        let w = encode(true, true, true, false, 5, 1, 31);
        let mut s = TestState::with_sp(0x1234);
        s.x[1] = 5;
        assert!(execute_fast(&mut s, w));
        assert_eq!(s.sp, 0x1234, "sp must not change for the flag-only form");
        assert_eq!(s.flags(), (false, true, true, false), "5 - 5 sets Z and C");
    }

    #[test]
    fn non_flag_write_to_register_31_hits_sp() {
        // ADD SP, SP, #16
        let w = encode(true, false, false, false, 16, 31, 31);
        let mut s = TestState::with_sp(0x7000);
        assert!(execute_fast(&mut s, w));
        assert_eq!(s.sp, 0x7010);
    }

    #[test]
    fn source_register_31_reads_sp() {
        // ADD X0, SP, #8
        let w = encode(true, false, false, false, 8, 31, 0);
        let mut s = TestState::with_sp(0x7000);
        assert!(execute_fast(&mut s, w));
        assert_eq!(s.x[0], 0x7008);
    }

    #[test]
    fn predicate_accepts_only_add_sub_immediate() {
        assert!(is_addsub_immediate(encode(
            true, false, false, false, 0, 0, 0
        )));
        assert!(is_addsub_immediate(encode(
            true, true, true, true, 0xFFF, 31, 31
        )));
        assert!(is_addsub_immediate(encode(
            false, false, true, false, 1, 1, 1
        )));
        // ADD (shifted register) and MOVZ are neighbours, not members.
        assert!(
            !is_addsub_immediate(0x8B01_0000),
            "add x0, x0, x1 is shifted-register"
        );
        assert!(
            !is_addsub_immediate(0xD280_0000),
            "movz x0, #0 is move-wide-immediate"
        );
        assert!(!is_addsub_immediate(0xF940_0000), "ldr x0, [x0] is a load");
        assert!(!execute_fast(&mut TestState::default(), 0x8B01_0000));
    }

    #[test]
    fn differential_over_structured_encodings() {
        let immediates = [0u32, 1, 2, 0x7FF, 0x800, 0xFFE, 0xFFF];
        let registers = [0u32, 1, 2, 15, 30, 31];
        let mut cases = 0u64;
        for &imm in &immediates {
            for &rn in &registers {
                for &rd in &registers {
                    for sf64 in [false, true] {
                        for sub in [false, true] {
                            for setflags in [false, true] {
                                for sh12 in [false, true] {
                                    let w = encode(sf64, sub, setflags, sh12, imm, rn, rd);
                                    // Three starting points: zero, all-ones and a
                                    // carry-heavy pattern exercise the flag edges.
                                    assert_same(w, 0x0123_4567_89AB_CDEF, 0x7000_0000);
                                    assert_same(w, u64::MAX, u64::MAX - 16);
                                    assert_same(w, 0x8000_0000_0000_0000, 0);
                                    cases += 3;
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 7 * 6 * 6 * 2 * 2 * 2 * 2 * 3);
    }

    #[test]
    fn differential_over_random_encodings() {
        let mut w = 0x9E37_79B9u32;
        let mut seed = 0x1234_5678_9ABC_DEF0u64;
        let mut sp = 0x0000_7FF0_0000_0000u64;
        for i in 0..200_000u64 {
            w ^= w << 13;
            w ^= w >> 17;
            w ^= w << 5;
            // Keep the word inside the ADD/SUB immediate family so the arm under
            // test is the one being compared, not the dispatch guard.
            let mut enc = w & encode(true, true, true, true, 0xFFF, 31, 31);
            enc |= 0b10001 << 24;
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            sp = sp.wrapping_add(0x1_0000_0001).wrapping_mul(3) | 1;
            assert_same(enc, seed, sp);
            // And once through the predicate, so non-matching words agree too.
            let (a, b) = run_both(w, seed, sp);
            assert_eq!(a, b, "non-family word {w:#010x} diverged at case {i}");
        }
    }

    #[test]
    fn noise_harness_reports_a_finite_minimum() {
        // Correctness of the harness itself: a fixed workload has a positive,
        // finite cost per op, and a zero-op request is refused rather than
        // silently returning zero.
        let per_op = min_ns_per_op(1000, 3, || {
            let mut acc = 0u64;
            for i in 0..1000u64 {
                acc = acc.wrapping_add(i);
            }
            acc
        });
        assert!(per_op.is_finite() && per_op >= 0.0, "got {per_op}");
        assert!(min_ns_per_op(0, 3, || 0).is_nan());
        let ratio = host_noise_ratio(
            1000,
            3,
            || (0..1000u64).fold(0, u64::wrapping_add),
            || (0..1000u64).fold(0, u64::wrapping_add),
        );
        assert!(ratio.is_finite() && ratio >= 1.0, "got {ratio}");
    }

    #[test]
    #[ignore = "timing benchmark: run explicitly on a quiet host"]
    fn bench_reference_vs_fast() {
        // Same shape as the module's verdict: per-site repetition (a guest loop
        // body executing the same few encodings) is the representative pattern.
        let pattern = [
            encode(true, false, false, false, 16, 31, 31),
            encode(false, false, true, false, 1, 2, 0),
            encode(true, true, false, true, 0x10, 3, 4),
            encode(false, true, true, false, 0xFF, 1, 1),
        ];
        let ops = 4_000_000usize;
        let ref_ns = min_ns_per_op(ops * 4, 5, || {
            let mut s = TestState::with_sp(0x7000_0000);
            let mut acc = 0u64;
            for i in 0..ops {
                execute_reference(&mut s, pattern[i & 3]);
                acc = acc.wrapping_add(s.x[4]);
            }
            acc
        });
        let fast_ns = min_ns_per_op(ops * 4, 5, || {
            let mut s = TestState::with_sp(0x7000_0000);
            let mut acc = 0u64;
            for i in 0..ops {
                execute_fast(&mut s, pattern[i & 3]);
                acc = acc.wrapping_add(s.x[4]);
            }
            acc
        });
        let noise = host_noise_ratio(
            ops * 4,
            5,
            || {
                let mut s = TestState::with_sp(0x7000_0000);
                let mut acc = 0u64;
                for i in 0..ops {
                    execute_reference(&mut s, pattern[i & 3]);
                    acc = acc.wrapping_add(s.x[4]);
                }
                acc
            },
            || {
                let mut s = TestState::with_sp(0x7000_0000);
                let mut acc = 0u64;
                for i in 0..ops {
                    execute_reference(&mut s, pattern[i & 3]);
                    acc = acc.wrapping_add(s.x[4]);
                }
                acc
            },
        );
        println!("reference: {ref_ns:.3} ns/instr");
        println!("candidate: {fast_ns:.3} ns/instr");
        println!("host noise ratio: {noise:.3}x (a delta below this is not resolvable)");
        let delta = (ref_ns - fast_ns) / ref_ns;
        if delta.abs() < (noise - 1.0) {
            println!("verdict: delta inside the noise band, no claim supported");
        } else if delta > 0.0 {
            println!("verdict: candidate faster by {:.1}%", delta * 100.0);
        } else {
            println!("verdict: candidate slower by {:.1}%", -delta * 100.0);
        }
    }
}
