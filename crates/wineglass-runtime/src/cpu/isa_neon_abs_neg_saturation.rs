//! Verification model for AArch64 Advanced SIMD `ABS`/`NEG`/`SQABS`/`SQNEG`.
//!
//! The emulator decodes these in [`super::exec_neon_int`]'s two-register
//! miscellaneous group (opcode 7 for `SQABS`/`SQNEG`, opcode 11 for
//! `ABS`/`NEG`), and nothing tested them: a search for `SQABS`, `SQNEG` or a
//! NEON absolute-value test in the runtime finds no coverage. This module is the
//! independent second opinion the task asks for — a from-the-specification model
//! of what each instruction must compute, hand-computed vectors that pin the
//! model, and (inside the crate only) a differential test that runs the real
//! decoder against the model for every lane width, both vector widths, both
//! polarities and the values that matter.
//!
//! Semantics modelled, from Arm's description of the instructions:
//!
//! * `ABS` computes the absolute value of each element, and "if the value in an
//!   element of the source vector is the most negative value, the result for
//!   that element is the same as the value in that element" — the result wraps,
//!   it does not saturate. `NEG` has the same edge: negating the most negative
//!   value leaves it unchanged.
//! * `SQABS`/`SQNEG` are the signed saturating forms: the same operations, but
//!   the most negative value saturates to the most positive value instead of
//!   wrapping.
//! * The arrangement is `size:Q`: `size` 00/01/10 with `Q` 0 or 1 gives 8B/16B,
//!   4H/8H and 2S/4S, and `size` 11 gives 2D for `Q` 1 while `Q` 0 is RESERVED.
//!
//! Deliberately not verified, with the reason attached in [`UNVERIFIED`]: the
//! cumulative saturation flag and the scalar byte/halfword/word forms of
//! `ABS`/`NEG`. Guessing at these would produce a green test for behaviour the
//! runtime does not have.

/// Widest lane this instruction family takes, in bits.
pub const MAX_LANE_BITS: usize = 64;

/// Lane widths the vector forms support, as `size` field values.
pub const LANE_SIZES: [u32; 4] = [0, 1, 2, 3];

/// Things this module does not verify, each with the reason. Reported rather
/// than silently skipped.
pub const UNVERIFIED: &[(&str, &str)] = &[
    (
        "sqabs.qc-flag",
        "SQABS/SQNEG must accumulate the cumulative saturation flag; the runtime \
         models no FPSR register state, so the flag cannot be set or observed, and \
         no test here can prove it",
    ),
    (
        "abs.scalar-byte-halfword-word",
        "the two-register miscellaneous path declines scalar ABS/NEG for sizes 8, \
         16 and 32 (only the 64-bit scalar form is decoded), so those encodings \
         have behaviour to verify only once they are implemented",
    ),
    (
        "neg.differential-scalar-64",
        "scalar 64-bit ABS/NEG share the vector 2D arithmetic but a different \
         operand encoding; the differential test covers the vector forms and the \
         scalar forms only where the decoder accepts them",
    ),
];

/// Whether an arrangement is architecturally defined: `size:Q`.
///
/// `size` 11 with `Q` 0 is RESERVED, everything else in the table is defined.
pub fn arrangement_defined(size: u32, q: bool) -> bool {
    size <= 3 && !(size == 3 && !q)
}

/// Bits in one lane for a `size` field value.
pub fn lane_bits(size: u32) -> Option<usize> {
    match size {
        0 => Some(8),
        1 => Some(16),
        2 => Some(32),
        3 => Some(64),
        _ => None,
    }
}

/// Lanes in the destination: 64 bits (`Q`=0) or 128 bits (`Q`=1) over the lane
/// width.
pub fn lane_count(bits: usize, q: bool) -> Option<usize> {
    if bits == 0 || bits > MAX_LANE_BITS || bits % 8 != 0 {
        return None;
    }
    Some((if q { 128 } else { 64 }) / bits)
}

fn mask(bits: usize) -> u128 {
    if bits >= 128 {
        u128::MAX
    } else {
        (1u128 << bits) - 1
    }
}

/// Sign-extend the low `bits` of `value`.
pub fn sign_extend(value: u128, bits: usize) -> i128 {
    let shift = 128 - bits;
    ((value << shift) as i128) >> shift
}

/// Keep the low `bits` of a signed value.
pub fn truncate(value: i128, bits: usize) -> u128 {
    (value as u128) & mask(bits)
}

/// The most negative value a `bits`-wide signed lane can hold.
pub fn lane_min(bits: usize) -> i128 {
    -(1i128 << (bits - 1))
}

/// The most positive value a `bits`-wide signed lane can hold.
pub fn lane_max(bits: usize) -> i128 {
    (1i128 << (bits - 1)) - 1
}

/// Saturate a signed value into a `bits`-wide lane.
pub fn saturate(value: i128, bits: usize) -> i128 {
    value.clamp(lane_min(bits), lane_max(bits))
}

/// `ABS` on one lane: absolute value, wrapping for the most negative value.
pub fn abs_lane(value: i128, bits: usize) -> u128 {
    truncate(value.wrapping_abs(), bits)
}

/// `NEG` on one lane: negation, wrapping for the most negative value.
pub fn neg_lane(value: i128, bits: usize) -> u128 {
    truncate(value.wrapping_neg(), bits)
}

/// `SQABS` on one lane: absolute value, saturating.
pub fn sqabs_lane(value: i128, bits: usize) -> u128 {
    truncate(saturate(value.saturating_abs(), bits), bits)
}

/// `SQNEG` on one lane: negation, saturating.
pub fn sqneg_lane(value: i128, bits: usize) -> u128 {
    truncate(saturate(value.saturating_neg(), bits), bits)
}

/// What a two-register miscellaneous opcode means for this family.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Signed {
    /// Opcode 11 with `U`=0: `ABS`; with `U`=1: `NEG`.
    Wrapping,
    /// Opcode 7 with `U`=0: `SQABS`; with `U`=1: `SQNEG`.
    Saturating,
}

impl Signed {
    /// Map the encoded opcode and `U` bit, or `None` when the pair is not one of
    /// these four instructions.
    pub fn from_encoding(op: u32, u: bool) -> Option<Self> {
        match (op, u) {
            (11, false) | (11, true) => Some(Self::Wrapping),
            (7, false) | (7, true) => Some(Self::Saturating),
            _ => None,
        }
    }

    /// `U`=1 selects the negating form of the pair.
    pub fn negates(u: bool) -> bool {
        u
    }

    /// Compute one lane.
    pub fn lane(self, value: i128, bits: usize, u: bool) -> u128 {
        match (self, Self::negates(u)) {
            (Self::Wrapping, false) => abs_lane(value, bits),
            (Self::Wrapping, true) => neg_lane(value, bits),
            (Self::Saturating, false) => sqabs_lane(value, bits),
            (Self::Saturating, true) => sqneg_lane(value, bits),
        }
    }
}

/// Compute a whole destination register the way the instruction must: lane by
/// lane, with the bits above the active width cleared.
pub fn reference(
    source: u128,
    bits: usize,
    lanes: usize,
    kind: Signed,
    u: bool,
) -> Option<u128> {
    if bits == 0 || bits > MAX_LANE_BITS || lanes == 0 || lanes * bits > 128 {
        return None;
    }
    let mut out = 0u128;
    for lane in 0..lanes {
        let value = sign_extend((source >> (lane * bits)) & mask(bits), bits);
        out |= kind.lane(value, bits, u) << (lane * bits);
    }
    Some(out)
}

/// A one-line report for an unverified case, in the shape the runtime's other
/// capability logs use.
pub fn unverified_log_line(case: &str) -> String {
    match UNVERIFIED.iter().find(|(name, _)| *name == case) {
        Some((name, reason)) => format!("[cpu:neon-abs-neg-unverified] {name}: {reason}"),
        None => format!(
            "[cpu:neon-abs-neg-unverified] {case}: no reason recorded, so treat as unimplemented"
        ),
    }
}

// The differential test needs the real decoder, so it only exists inside the
// crate. Standalone `rustc --test --cfg standalone_reference` runs the
// hand-computed vectors below without it.
#[cfg(all(test, not(standalone_reference)))]
mod differential {
    use super::super::CpuState;
    use super::*;

    /// Encode a vector two-register miscellaneous word: `0 Q U 01110 size 1
    /// 00000 opcode Rn Rd`.
    fn encode(op: u32, u: bool, size: u32, q: bool, rd: u32, rn: u32) -> u32 {
        0x0e20_0800
            | (u32::from(q) << 30)
            | (u32::from(u) << 29)
            | (size << 22)
            | (op << 12)
            | (rn << 5)
            | rd
    }

    /// Values that matter for this family, per lane width: the most negative
    /// value, its neighbour, -1, 0, 1, and the most positive value.
    fn probe_values(bits: usize) -> [i128; 6] {
        [
            lane_min(bits),
            lane_min(bits) + 1,
            -1,
            0,
            1,
            lane_max(bits),
        ]
    }

    fn lane_pattern(bits: usize, lanes: usize) -> u128 {
        let probes = probe_values(bits);
        let mut source = 0u128;
        for lane in 0..lanes {
            let value = probes[lane % probes.len()];
            source |= truncate(value, bits) << (lane * bits);
        }
        source
    }

    fn check(op: u32, u: bool, size: u32, q: bool) {
        let bits = lane_bits(size).unwrap();
        let lanes = lane_count(bits, q).unwrap();
        let kind = Signed::from_encoding(op, u).expect("opcode is one of the four");
        let rn = 3u32;
        let rd = 7u32;
        let source = lane_pattern(bits, lanes);
        let expected = reference(source, bits, lanes, kind, u).unwrap();
        let mut cpu = CpuState::default();
        // Fill the whole register with a pattern the instruction must overwrite,
        // including the upper half when Q=0.
        cpu.set_q(rd as usize, 0xa5a5_a5a5_a5a5_a5a5_a5a5_a5a5_a5a5_a5a5);
        cpu.set_q(rn as usize, source);
        let word = encode(op, u, size, q, rd, rn);
        assert_eq!(
            cpu.exec_neon_int(word),
            Some(()),
            "word {word:#010x} op={op} u={u} size={size} q={q} not decoded"
        );
        assert_eq!(
            cpu.get_q(rd as usize),
            expected,
            "word {word:#010x} op={op} u={u} size={size} q={q} source={source:#034x}"
        );
    }

    #[test]
    fn decoder_matches_the_model_for_every_defined_arrangement() {
        for size in LANE_SIZES {
            for q in [false, true] {
                if !arrangement_defined(size, q) {
                    // size 11 with Q=0 is RESERVED: nothing to compare.
                    continue;
                }
                for op in [7u32, 11u32] {
                    for u in [false, true] {
                        check(op, u, size, q);
                    }
                }
            }
        }
    }

    #[test]
    fn decoder_matches_the_model_on_single_value_sweeps() {
        // One lane value at a time, so a failure names the exact input rather
        // than a mixed register.
        for bits in [8usize, 16, 32, 64] {
            let size = match bits {
                8 => 0,
                16 => 1,
                32 => 2,
                _ => 3,
            };
            let q = bits == 64;
            let lanes = lane_count(bits, q).unwrap();
            for value in probe_values(bits) {
                let mut source = 0u128;
                for lane in 0..lanes {
                    source |= truncate(value, bits) << (lane * bits);
                }
                for op in [7u32, 11u32] {
                    for u in [false, true] {
                        let kind = Signed::from_encoding(op, u).unwrap();
                        let expected = reference(source, bits, lanes, kind, u).unwrap();
                        let mut cpu = CpuState::default();
                        cpu.set_q(5, source);
                        let word = encode(op, u, size, q, 6, 5);
                        assert_eq!(cpu.exec_neon_int(word), Some(()));
                        assert_eq!(
                            cpu.get_q(6),
                            expected,
                            "op={op} u={u} bits={bits} value={value}"
                        );
                    }
                }
            }
        }
    }

    /// Encode a scalar two-register miscellaneous word: `01 U 11110 size 1
    /// 00000 opcode Rn Rd`.
    fn scalar_encode(op: u32, u: bool, size: u32, rd: u32, rn: u32) -> u32 {
        0x5e20_0800 | (u32::from(u) << 29) | (size << 22) | (op << 12) | (rn << 5) | rd
    }

    #[test]
    fn scalar_forms_exist_only_for_the_doubleword_arrangement() {
        // A64 defines the scalar ABS/NEG family for .D only. The .B/.H/.S
        // encodings belong to other scalar instructions, so the decoder must
        // decline them rather than treat the low lane as a byte/halfword/word.
        for size in 0..4 {
            for op in [7u32, 11u32] {
                for u in [false, true] {
                    let word = scalar_encode(op, u, size, 6, 5);
                    let source = 0x8000_0000_0000_0000_1234_5678_9abc_def0;
                    let mut cpu = CpuState::default();
                    cpu.set_q(5, source);
                    cpu.set_q(6, 0xdead_beef_dead_beef_dead_beef_dead_beef);
                    let got = cpu.exec_neon_int(word);
                    let kind = Signed::from_encoding(op, u).expect("known opcode");
                    let expected = reference(source, 64, 1, kind, u).expect("1D defined");
                    if size == 3 {
                        assert_eq!(got, Some(()), "word {word:#010x} size={size}");
                        assert_eq!(cpu.get_q(6), expected, "word {word:#010x} size={size}");
                    } else {
                        assert_eq!(
                            got, None,
                            "word {word:#010x} size={size} must not decode as ABS/NEG"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn most_negative_lane_wraps_for_abs_and_neg_but_saturates_when_signed_saturating() {
        // Hand-computed, per lane width. The byte values are the two's
        // complement bit patterns a guest register holds.
        for (bits, min, abs_min, sq_min) in [
            (8usize, 0x80u128, 0x80u128, 0x7fu128),
            (16, 0x8000, 0x8000, 0x7fff),
            (32, 0x8000_0000, 0x8000_0000, 0x7fff_ffff),
            (
                64,
                0x8000_0000_0000_0000,
                0x8000_0000_0000_0000,
                0x7fff_ffff_ffff_ffff,
            ),
        ] {
            assert_eq!(abs_lane(lane_min(bits), bits), min, "lane min pattern");
            assert_eq!(abs_lane(lane_min(bits), bits), abs_min, "ABS wraps");
            assert_eq!(neg_lane(lane_min(bits), bits), abs_min, "NEG wraps");
            assert_eq!(sqabs_lane(lane_min(bits), bits), sq_min, "SQABS saturates");
            assert_eq!(sqneg_lane(lane_min(bits), bits), sq_min, "SQNEG saturates");
        }
    }

    #[test]
    fn byte_lane_values_match_a_hand_computed_table() {
        // (input bit pattern, ABS, NEG, SQABS, SQNEG)
        let cases = [
            (0x80u128, 0x80u128, 0x80u128, 0x7fu128, 0x7fu128), // -128
            (0x81, 0x7f, 0x7f, 0x7f, 0x7f),                     // -127
            (0xff, 0x01, 0x01, 0x01, 0x01),                     // -1
            (0x00, 0x00, 0x00, 0x00, 0x00),                     // 0
            (0x01, 0x01, 0xff, 0x01, 0xff),                     // 1
            (0x7f, 0x7f, 0x81, 0x7f, 0x81),                     // 127
            (0xaa, 0x56, 0x56, 0x56, 0x56),                     // -86
        ];
        for (input, abs, neg, sqabs, sqneg) in cases {
            let value = sign_extend(input, 8);
            assert_eq!(abs_lane(value, 8), abs, "ABS({input:#04x})");
            assert_eq!(neg_lane(value, 8), neg, "NEG({input:#04x})");
            assert_eq!(sqabs_lane(value, 8), sqabs, "SQABS({input:#04x})");
            assert_eq!(sqneg_lane(value, 8), sqneg, "SQNEG({input:#04x})");
        }
    }

    #[test]
    fn whole_register_results_match_hand_written_vectors() {
        // Eight byte lanes, lowest byte first: -128, -1, 0, 127, 1, -127, -128, -1.
        // The literal reads most significant lane first, the way a hex dump does.
        let source: u128 = 0xff80_8101_7f00_ff80;
        let lanes = 8;
        // ABS: -128 keeps 0x80 (wraps), -1 -> 1, 0 -> 0, 127 -> 127, 1 -> 1,
        // -127 -> 127, -128 -> 0x80, -1 -> 1.
        assert_eq!(
            reference(source, 8, lanes, Signed::Wrapping, false).unwrap(),
            0x0180_7f01_7f00_0180
        );
        // NEG: 1 negates to 0xff, 127 to 0x81, -127 to 0x7f, -128 to 0x80.
        assert_eq!(
            reference(source, 8, lanes, Signed::Wrapping, true).unwrap(),
            0x0180_7fff_8100_0180
        );
        // SQABS: both -128 lanes saturate to 0x7f instead of wrapping.
        assert_eq!(
            reference(source, 8, lanes, Signed::Saturating, false).unwrap(),
            0x017f_7f01_7f00_017f
        );
        // SQNEG: same saturation, and 1 still negates to 0xff.
        assert_eq!(
            reference(source, 8, lanes, Signed::Saturating, true).unwrap(),
            0x017f_7fff_8100_017f
        );
    }

    #[test]
    fn arrangement_table_matches_the_architecture() {
        // size 00/01/10 with either Q; size 11 only with Q=1 (2D).
        for size in [0u32, 1, 2] {
            assert!(LANE_SIZES.contains(&size), "size table is exhaustive");
            assert!(arrangement_defined(size, false));
            assert!(arrangement_defined(size, true));
        }
        assert!(LANE_SIZES.contains(&3));
        assert!(!arrangement_defined(3, false), "1D is RESERVED");
        assert!(arrangement_defined(3, true), "2D is defined");
        assert!(!arrangement_defined(4, false), "size 100 does not exist");

        assert_eq!(lane_bits(0), Some(8));
        assert_eq!(lane_bits(1), Some(16));
        assert_eq!(lane_bits(2), Some(32));
        assert_eq!(lane_bits(3), Some(64));
        assert_eq!(lane_bits(4), None);
        assert_eq!(lane_count(8, false), Some(8));
        assert_eq!(lane_count(8, true), Some(16));
        assert_eq!(lane_count(64, true), Some(2));
        assert_eq!(lane_count(64, false), Some(1));
        assert_eq!(lane_count(0, false), None);
    }

    #[test]
    fn encoding_maps_to_the_four_instructions() {
        assert_eq!(Signed::from_encoding(11, false), Some(Signed::Wrapping));
        assert_eq!(Signed::from_encoding(11, true), Some(Signed::Wrapping));
        assert_eq!(Signed::from_encoding(7, false), Some(Signed::Saturating));
        assert_eq!(Signed::from_encoding(7, true), Some(Signed::Saturating));
        assert_eq!(Signed::from_encoding(8, false), None);
        assert_eq!(Signed::from_encoding(10, true), None);
        // U selects which half of the pair runs.
        assert!(!Signed::negates(false));
        assert!(Signed::negates(true));
        assert_eq!(Signed::Wrapping.lane(-5, 8, false), 5);
        assert_eq!(Signed::Wrapping.lane(-5, 8, true), 5);
        assert_eq!(Signed::Saturating.lane(-128, 8, false), 0x7f);
        assert_eq!(Signed::Saturating.lane(-128, 8, true), 0x7f);
    }

    #[test]
    fn zero_uses_no_upper_bits_when_q_is_zero() {
        // 1D results are 64-bit: bits 127..64 of the destination must be zeroed
        // even though the source register held ones there.
        let source = 0x8000_0000_0000_0000_ffff_ffff_ffff_ffff;
        assert_eq!(
            reference(source, 64, 1, Signed::Wrapping, false).unwrap(),
            1
        );
        // 2S lanes (low lane 0x80000000 = INT32_MIN, high lane -1): NEG wraps
        // the low lane to itself and turns -1 into 1.
        let two_lane = 0xffff_ffff_8000_0000;
        assert_eq!(
            reference(two_lane, 32, 2, Signed::Wrapping, true).unwrap(),
            0x0000_0001_8000_0000
        );
        // 2S ABS of (INT32_MIN, INT32_MAX) is the identity, and again only the
        // low 64 bits are populated.
        let two_lane = 0x0000_0000_7fff_ffff_8000_0000;
        assert_eq!(
            reference(two_lane, 32, 2, Signed::Wrapping, false).unwrap(),
            0x7fff_ffff_8000_0000
        );
    }

    #[test]
    fn unverified_cases_each_carry_a_reason() {
        for (case, reason) in UNVERIFIED {
            assert!(!reason.is_empty(), "{case} has no reason");
            assert!(reason.len() > 30, "{case} reason is not explanatory");
            let line = unverified_log_line(case);
            assert!(line.contains(case), "{line} does not name the case");
            assert!(line.contains(reason), "{line} does not carry the reason");
        }
        // An unknown case says so instead of inventing a reason.
        let line = unverified_log_line("neon.abs.of-course-not");
        assert!(line.contains("no reason recorded"), "{line}");
    }
}
