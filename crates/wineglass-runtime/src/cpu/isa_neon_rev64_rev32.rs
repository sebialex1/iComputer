//! Verification model for AArch64 Advanced SIMD `REV64` and `REV32`.
//!
//! The emulator already decodes these in [`super::vector_misc`], so this module is the
//! independent second opinion the task asks for: a from-the-spec model of what each
//! instruction must compute, hand-computed vectors that pin the model, and — inside the
//! crate only — a differential test that runs the real decoder against the model for
//! every encodable element size, both register widths and a spread of source patterns.
//!
//! Semantics modelled, from Arm's own description of the instructions:
//!
//! * `REV64` "reverses the order of the elements in each doubleword" of the source; the
//!   element size is a byte, halfword or word, so `REV64` handles `8B`, `16B`, `4H`,
//!   `8H`, `2S` and `4S`.
//! * `REV32` "reverses the order of the elements in each word" — a 32-bit group — with
//!   byte or halfword elements, so `REV32` handles `8B`, `16B`, `4H` and `8H`.
//! * An element size that is not smaller than the group (a 32-bit element for `REV32`,
//!   a 64-bit element for `REV64`) leaves the instruction unallocated, so the decoder
//!   must decline the word rather than invent a result.
//! * `Q` selects a 64-bit or 128-bit destination. A 64-bit destination write clears the
//!   upper 64 bits of the register, so the model always returns a full 16-byte result
//!   with the bytes above the written width cleared.
//! * The reversal is a permutation within each group only: bytes never cross a group
//!   boundary, so each group of the destination depends on exactly one group of the
//!   source.
//!
//! Covered here as implemented and verified: `REV64` and `REV32`, both widths, every
//! allocated element size, group independence, and the unallocated sizes.
//!
//! Deliberately not covered; see [`UNVERIFIED`] for the reason attached to each one.

/// Reversal group width in bits for `REV32`.
pub const REV32_GROUP_BITS: u32 = 32;

/// Reversal group width in bits for `REV64`.
pub const REV64_GROUP_BITS: u32 = 64;

/// Reversal group width in bits for the adjacent `REV16`, which this module does not
/// model (see [`UNVERIFIED`]).
pub const REV16_GROUP_BITS: u32 = 16;

/// A register width as a bit count: `Q=0` writes 64 bits, `Q=1` writes 128.
pub const fn register_bits(q: bool) -> u32 {
    if q {
        128
    } else {
        64
    }
}

/// Element count for a group width, element width and register width.
///
/// `None` when the element is not smaller than the group, which is exactly the case
/// where the instruction is unallocated.
pub const fn element_count(group_bits: u32, element_bits: u32, q: bool) -> Option<usize> {
    if element_bits == 0 || group_bits == 0 || element_bits >= group_bits {
        return None;
    }
    let width = register_bits(q);
    if element_bits > width {
        return None;
    }
    Some((width / element_bits) as usize)
}

/// Elements per group: how far apart two elements that swap places are.
pub const fn elements_per_group(group_bits: u32, element_bits: u32) -> Option<usize> {
    if element_bits == 0 || element_bits >= group_bits {
        return None;
    }
    Some((group_bits / element_bits) as usize)
}

/// Reference model of the reversal, independent of the decoder.
///
/// `source` is the full 128-bit source register value, `group_bits` is 32 for `REV32`
/// and 64 for `REV64`, `element_bits` is the element size, and `q` is the destination
/// width. Returns the 16-byte destination value, or `None` for an unallocated element
/// size, which the decoder must also decline.
pub fn reference_reverse(
    source: u128,
    group_bits: u32,
    element_bits: u32,
    q: bool,
) -> Option<u128> {
    let lanes = element_count(group_bits, element_bits, q)?;
    let per_group = elements_per_group(group_bits, element_bits)?;
    let width = register_bits(q) as usize;
    let bytes = source.to_le_bytes();
    let mut result = [0u8; 16];
    let lane_bytes = (element_bits / 8) as usize;
    for lane in 0..lanes {
        // Within a group the element order is reversed, which is the same as
        // inverting the low index bits of the element position.
        let from = lane ^ (per_group - 1);
        let from_byte = from * lane_bytes;
        let to_byte = lane * lane_bytes;
        if to_byte + lane_bytes > width {
            return None;
        }
        result[to_byte..to_byte + lane_bytes]
            .copy_from_slice(&bytes[from_byte..from_byte + lane_bytes]);
    }
    Some(u128::from_le_bytes(result))
}

/// Encode an AArch64 Advanced SIMD `REV64`/`REV32` word.
///
/// `group_bits` picks the instruction: the two encodings differ only in bit 29, which is
/// how the decoder's `0x0e20_0800` / `0x2e20_0800` keys separate them. `element_bits` is
/// the lane size field, which the encoding can express for 8, 16 or 32 bits; whether that
/// combination is allocated is a separate question, answered by [`element_count`]. The
/// encoder must be able to produce an unallocated word so a test can prove the decoder
/// declines it.
pub fn encode_word(group_bits: u32, element_bits: u32, q: bool, rn: u32, rd: u32) -> Option<u32> {
    let base = match group_bits {
        REV32_GROUP_BITS => 0x2e20_0800u32,
        REV64_GROUP_BITS => 0x0e20_0800u32,
        _ => return None,
    };
    let size = match element_bits {
        8 => 0u32,
        16 => 1,
        32 => 2,
        _ => return None,
    };
    Some(base | (u32::from(q) << 30) | (size << 22) | ((rn & 31) << 5) | (rd & 31))
}

/// Instructions adjacent to `REV64`/`REV32` that this work does not cover, each with the
/// reason it stays on the coverage allowlist.
pub const UNVERIFIED: &[(&str, &str)] = &[
    (
        "REV16 vector",
        "a different group width (16 bits) with the same family encoding; it is decoded in \
         the same function but is not part of this task's pair, and verifying it here \
         without a caller would duplicate a model nobody asked for",
    ),
    (
        "A32 VREV64/VREV32",
        "the 32-bit encoding uses D-register operands and this emulator only decodes \
         AArch64 AdvSIMD, so there is no decoder path to compare against",
    ),
    (
        "SVE REV",
        "SVE uses vector-length-agnostic register state the emulator does not model, so a \
         reference model would have no counterpart to check",
    ),
    (
        "scalar REV/REV32 on general-purpose registers",
        "a different instruction class handled by `int_bitops`, not Advanced SIMD; the \
         differential test here only drives the vector decoder",
    ),
];

/// Whether an instruction name is on the uncovered list above.
pub fn is_unverified(mnemonic: &str) -> bool {
    UNVERIFIED.iter().any(|(name, _)| *name == mnemonic)
}

/// Log line for an uncovered reversal path, so the gap is visible in a run log.
pub fn unverified_log_line(mnemonic: &str) -> String {
    match UNVERIFIED.iter().find(|(name, _)| *name == mnemonic) {
        Some((name, why)) => format!("[cpu:neon-rev-unsupported] {name}: {why}"),
        None => format!(
            "[cpu:neon-rev-unsupported] {mnemonic}: not a REV64/REV32-adjacent reversal on \
             the allowlist; no reason recorded, so treat as unimplemented"
        ),
    }
}

// The differential test needs the real decoder, so it only exists inside the crate.
// Standalone `rustc --test --cfg standalone_reference` runs the hand-computed vectors
// below without it.
#[cfg(all(test, not(standalone_reference)))]
mod differential {
    use super::super::CpuState;
    use super::*;

    /// A source whose byte `n` is distinctive per register and per position, so a wrong
    /// lane or a wrong group cannot coincidentally match.
    fn source_pattern(reg: usize) -> u128 {
        u128::from_le_bytes(std::array::from_fn(|i| {
            (0x31u8)
                .wrapping_mul(reg as u8 + 1)
                .wrapping_add(i as u8 * 7)
        }))
    }

    fn check_case(group_bits: u32, element_bits: u32, q: bool, rn: u32, rd: u32) {
        let mut cpu = CpuState::default();
        let source = source_pattern(rn as usize);
        cpu.set_q(rn as usize, source);
        cpu.set_q(rd as usize, u128::from_le_bytes([0xa5; 16]));
        let expected = reference_reverse(source, group_bits, element_bits, q);
        let word = encode_word(group_bits, element_bits, q, rn, rd).expect("allocated");
        match expected {
            Some(expected) => {
                assert_eq!(cpu.vector_misc(word), Some(()), "{word:#010x} not decoded");
                assert_eq!(
                    cpu.get_q(rd as usize),
                    expected,
                    "word {word:#010x} group={group_bits} element={element_bits} q={q}"
                );
            }
            None => assert_eq!(
                cpu.vector_misc(word),
                None,
                "unallocated {word:#010x} group={group_bits} element={element_bits} q={q} \
                 must be declined"
            ),
        }
    }

    #[test]
    fn decoder_matches_the_model_for_every_allocated_case() {
        for group_bits in [REV32_GROUP_BITS, REV64_GROUP_BITS] {
            for element_bits in [8, 16, 32, 64] {
                for q in [false, true] {
                    for (rn, rd) in [(0u32, 1u32), (31, 0), (17, 17), (5, 31)] {
                        check_case(group_bits, element_bits, q, rn, rd);
                    }
                }
            }
        }
    }

    #[test]
    fn decoder_declines_the_unallocated_element_sizes() {
        // A 32-bit element in REV32 and a 64-bit element in REV64 are not allocatable.
        for (group_bits, element_bits) in [(REV32_GROUP_BITS, 32u32), (REV64_GROUP_BITS, 64)] {
            for q in [false, true] {
                let word = encode_word(group_bits, element_bits, q, 2, 3).unwrap();
                assert_eq!(
                    cpu_rejects(word),
                    true,
                    "{word:#010x} group={group_bits} element={element_bits} should be declined"
                );
            }
        }
    }

    fn cpu_rejects(word: u32) -> bool {
        let mut cpu = CpuState::default();
        cpu.set_q(2, 0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
        cpu.set_q(3, u128::MAX);
        let before = cpu.get_q(3);
        if cpu.vector_misc(word) == Some(()) {
            assert_eq!(
                cpu.get_q(3),
                before,
                "{word:#010x} changed rd while declining"
            );
            return false;
        }
        assert_eq!(
            cpu.get_q(3),
            before,
            "{word:#010x} must not write a declined destination"
        );
        true
    }

    #[test]
    fn folded_reversals_have_no_effect_in_the_decoder_either() {
        // Two identical reversals must restore the source in the real decoder, which is
        // the property that catches a lane permutation that is not an involution.
        for (group_bits, element_bits) in [
            (REV32_GROUP_BITS, 8u32),
            (REV32_GROUP_BITS, 16),
            (REV64_GROUP_BITS, 8),
            (REV64_GROUP_BITS, 16),
            (REV64_GROUP_BITS, 32),
        ] {
            let mut cpu = CpuState::default();
            let source = source_pattern(3);
            cpu.set_q(10, source);
            let once = encode_word(group_bits, element_bits, true, 10, 11).unwrap();
            let twice = encode_word(group_bits, element_bits, true, 11, 10).unwrap();
            assert_eq!(cpu.vector_misc(once), Some(()));
            let middle = cpu.get_q(11);
            assert_eq!(cpu.vector_misc(twice), Some(()));
            assert_eq!(
                cpu.get_q(10),
                source,
                "group={group_bits} element={element_bits} not an involution"
            );
            assert_ne!(middle, source, "the first pass must change something");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(values: [u8; 16]) -> u128 {
        u128::from_le_bytes(values)
    }

    #[test]
    fn rev64_bytes_reverse_within_each_doubleword() {
        let source = bytes([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        let result = reference_reverse(source, REV64_GROUP_BITS, 8, true).unwrap();
        assert_eq!(
            result.to_le_bytes(),
            [7, 6, 5, 4, 3, 2, 1, 0, 15, 14, 13, 12, 11, 10, 9, 8]
        );
    }

    #[test]
    fn rev32_bytes_reverse_within_each_word() {
        let source = bytes([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        let result = reference_reverse(source, REV32_GROUP_BITS, 8, true).unwrap();
        assert_eq!(
            result.to_le_bytes(),
            [3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8, 15, 14, 13, 12]
        );
    }

    #[test]
    fn rev64_halfwords_reverse_four_at_a_time() {
        let source = bytes([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        let result = reference_reverse(source, REV64_GROUP_BITS, 16, true).unwrap();
        assert_eq!(
            result.to_le_bytes(),
            [6, 7, 4, 5, 2, 3, 0, 1, 14, 15, 12, 13, 10, 11, 8, 9]
        );
    }

    #[test]
    fn rev64_words_swap_pairs() {
        let source = bytes([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        let result = reference_reverse(source, REV64_GROUP_BITS, 32, true).unwrap();
        assert_eq!(
            result.to_le_bytes(),
            [4, 5, 6, 7, 0, 1, 2, 3, 12, 13, 14, 15, 8, 9, 10, 11]
        );
    }

    #[test]
    fn rev32_halfwords_swap_pairs() {
        let source = bytes([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        let result = reference_reverse(source, REV32_GROUP_BITS, 16, true).unwrap();
        assert_eq!(
            result.to_le_bytes(),
            [2, 3, 0, 1, 6, 7, 4, 5, 10, 11, 8, 9, 14, 15, 12, 13]
        );
    }

    #[test]
    fn a_sixty_four_bit_destination_clears_the_upper_half() {
        let source = bytes([0xaa; 16]);
        let narrowed = reference_reverse(source, REV32_GROUP_BITS, 8, false).unwrap();
        assert_eq!(&narrowed.to_le_bytes()[..8], &[0xaa; 8]);
        assert_eq!(&narrowed.to_le_bytes()[8..], &[0u8; 8]);
        // The low half still reverses: the pattern is uniform, so use a ramp instead.
        let ramp = bytes([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        let narrowed = reference_reverse(ramp, REV32_GROUP_BITS, 8, false).unwrap();
        assert_eq!(
            narrowed.to_le_bytes(),
            [3, 2, 1, 0, 7, 6, 5, 4, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn unallocated_element_sizes_are_rejected() {
        assert_eq!(reference_reverse(0, REV32_GROUP_BITS, 32, true), None);
        assert_eq!(reference_reverse(0, REV64_GROUP_BITS, 64, true), None);
        assert_eq!(reference_reverse(0, REV64_GROUP_BITS, 128, true), None);
        assert_eq!(reference_reverse(0, 0, 8, true), None);
        assert_eq!(element_count(REV32_GROUP_BITS, 32, true), None);
        assert_eq!(elements_per_group(REV64_GROUP_BITS, 64), None);
        // The largest allocated sizes stay valid.
        assert_eq!(element_count(REV64_GROUP_BITS, 32, true), Some(4));
        assert_eq!(element_count(REV32_GROUP_BITS, 16, true), Some(8));
        assert_eq!(elements_per_group(REV64_GROUP_BITS, 32), Some(2));
    }

    #[test]
    fn reversal_is_its_own_inverse() {
        let source = bytes([3, 1, 4, 1, 5, 9, 2, 6, 5, 3, 5, 8, 9, 7, 9, 3]);
        for (group_bits, element_bits) in [
            (REV32_GROUP_BITS, 8u32),
            (REV32_GROUP_BITS, 16),
            (REV64_GROUP_BITS, 8),
            (REV64_GROUP_BITS, 16),
            (REV64_GROUP_BITS, 32),
        ] {
            for q in [false, true] {
                let once = reference_reverse(source, group_bits, element_bits, q).unwrap();
                let twice = reference_reverse(once, group_bits, element_bits, q).unwrap();
                let restored = if q { source } else { u128::from(source as u64) };
                assert_eq!(
                    twice, restored,
                    "group={group_bits} element={element_bits} q={q}"
                );
                assert_ne!(once, source, "the first pass must change something");
            }
        }
    }

    #[test]
    fn groups_are_independent() {
        // Change one 32-bit group of a REV64 8B source and only its own output quarter(s)
        // may move.
        let base = bytes([0x10; 16]);
        let mut changed = base.to_le_bytes();
        changed[4..8].copy_from_slice(&[0x20; 4]);
        let a = reference_reverse(base, REV64_GROUP_BITS, 8, true)
            .unwrap()
            .to_le_bytes();
        let b = reference_reverse(u128::from_le_bytes(changed), REV64_GROUP_BITS, 8, true)
            .unwrap()
            .to_le_bytes();
        let differing: Vec<usize> = (0..16).filter(|i| a[*i] != b[*i]).collect();
        assert_eq!(differing, vec![0, 1, 2, 3]);
    }

    #[test]
    fn register_width_helpers_describe_the_destination() {
        assert_eq!(register_bits(false), 64);
        assert_eq!(register_bits(true), 128);
        assert_eq!(element_count(REV64_GROUP_BITS, 8, false), Some(8));
        assert_eq!(element_count(REV64_GROUP_BITS, 8, true), Some(16));
        assert_eq!(element_count(REV32_GROUP_BITS, 8, false), Some(8));
    }

    #[test]
    fn encodings_match_words_the_repository_already_treats_as_ground_truth() {
        // Literal words asserted in `cpu::vector_misc`'s own tests, re-derived here from
        // their fields. If the encoder in this module were wrong, the differential test
        // would compare the decoder against the wrong instruction.
        for (word, group_bits, element_bits, q, rn, rd) in [
            (0x6e20_0821u32, REV32_GROUP_BITS, 8u32, true, 1u32, 1u32), // REV32 V1.16B,V1.16B
            (0x4ea0_0884, REV64_GROUP_BITS, 32, true, 4, 4),            // REV64 V4.4S,V4.4S
            (0x2e60_08c6, REV32_GROUP_BITS, 16, false, 6, 6),           // REV32 V6.4H,V6.4H
            (0x6ea0_0800, REV32_GROUP_BITS, 32, true, 0, 0),            // REV32 unallocated
        ] {
            assert_eq!(
                encode_word(group_bits, element_bits, q, rn, rd),
                Some(word),
                "group={group_bits} element={element_bits} q={q} rn={rn} rd={rd}"
            );
        }
        // 0x6ea00800 is REV32 with a 32-bit element; it is unallocated and the model
        // says so. 0x4ee00800, REV64 with a 64-bit element, uses a lane size field this
        // encoder deliberately refuses to produce, so it is checked as unencodable.
        assert_eq!(element_count(REV32_GROUP_BITS, 32, true), None);
        assert_eq!(reference_reverse(0, REV64_GROUP_BITS, 64, true), None);
        assert_eq!(encode_word(0, 8, true, 0, 0), None);
        assert_eq!(encode_word(REV64_GROUP_BITS, 64, true, 0, 0), None);
        assert_eq!(encode_word(REV64_GROUP_BITS, 128, true, 0, 0), None);
    }

    #[test]
    fn uncovered_reversals_each_carry_a_reason() {
        assert!(UNVERIFIED.len() >= 4);
        for (mnemonic, why) in UNVERIFIED.iter() {
            assert!(why.len() > 40, "{mnemonic} needs a real reason");
        }
        assert!(is_unverified("REV16 vector"));
        assert!(!is_unverified("REV64"));
        let line = unverified_log_line("SVE REV");
        assert!(
            line.starts_with("[cpu:neon-rev-unsupported] SVE REV: "),
            "{line}"
        );
        assert!(unverified_log_line("REV64").contains("treat as unimplemented"));
    }
}
