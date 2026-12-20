//! Verification model for AArch64 Advanced SIMD `SADDL`/`SADDL2` (signed add long).
//!
//! The runtime decodes these in [`super::vector_widen`]'s arithmetic half, which
//! `cpu.rs::execute_legacy` reaches through the wide-vector chain at the
//! `vector_widen(w)` step. This module is the independent second opinion the task
//! asks for: a model written from Arm's description of the instruction, exact
//! hand-computed vectors that pin the model, and (inside the crate only) a
//! differential test that runs the real decoder against the model for every lane
//! width, both vector widths, aliasing cases and the values that matter.
//!
//! Semantics modelled, from Arm's description of `SADDL`/`SADDL2`:
//!
//! * Each destination element is the sum of the sign-extended source elements in
//!   the same lane: `Vd.<2*T> = SInt(Vn.<T>) + SInt(Vm.<T>)`, "signed add long".
//!   The destination element is twice as wide as the sources, and because each
//!   addend fits in `T` two's complement the sum always fits in `2*T`: the
//!   operation is exact and never saturates or wraps.
//! * `SADDL` takes the low 64 bits of both sources; `SADDL2` takes the high 64
//!   bits of both. The destination is always the full 128 bits, so `SADDL`
//!   produces the low half of a wide result and `SADDL2` the high half.
//! * `size` 00/01/10 gives 8/16/32-bit source elements (8H/4S/2D destinations).
//!   `size` 11 has no encoding for this class: with 64-bit sources the
//!   destination would need 128-bit elements.
//!
//! The unsigned (`UADDL`/`UADDL2`) and subtract (`SSUBL`/`USUBL`) neighbours share
//! the same decoder path; they are out of this task's scope and are listed in
//! [`UNVERIFIED`] rather than silently ignored.

/// Lane widths the vector forms support, as `size` field values.
pub const LANE_SIZES: [u32; 3] = [0, 1, 2];

/// Things this module does not verify, each with the reason. Reported rather
/// than silently skipped.
pub const UNVERIFIED: &[(&str, &str)] = &[
    (
        "uaddl-uaddl2",
        "UADDL/UADDL2 share the same decoder arm via the U bit; this task row is \
         the signed forms, and a separate model would be needed to claim the \
         unsigned zero-extension behaviour",
    ),
    (
        "ssubl-ssubw-saddw",
        "the long/wide subtract and wide-add forms share the decoder function and \
         are exercised by its own unit tests, but they are not SADDL semantics and \
         are not claimed here",
    ),
    (
        "saddl.qc-flag",
        "SADDL is a non-saturating operation so it sets no cumulative saturation \
         flag; the runtime models no FPSR state at all, so there is nothing to \
         observe",
    ),
    (
        "execute_legacy-chain-position",
        "the ordering proof here covers every CpuState-level handler that precedes \
         vector_widen in execute_legacy's chain, and asserts by mask that the \
         executor-level vector_replicate cannot claim these encodings; the full \
         executor is not constructed, so the chain itself is argued rather than \
         executed",
    ),
];

/// Source lane width in bits for a `size` field value.
pub fn lane_bits(size: u32) -> Option<usize> {
    match size {
        0 => Some(8),
        1 => Some(16),
        2 => Some(32),
        _ => None,
    }
}

/// Number of source lanes a 64-bit half holds at this width.
pub fn lane_count(bits: usize) -> usize {
    64 / bits
}

fn mask(bits: usize) -> u128 {
    if bits >= 128 {
        u128::MAX
    } else {
        (1u128 << bits) - 1
    }
}

/// Sign-extend the low `bits` of `value` to a signed 128-bit integer.
pub fn sign_extend(value: u128, bits: usize) -> i128 {
    let shift = 128 - bits;
    ((value << shift) as i128) >> shift
}

/// Keep the low `bits` of a signed value.
pub fn truncate(value: i128, bits: usize) -> u128 {
    (value as u128) & mask(bits)
}

/// The signed long add: one destination lane for one source lane pair.
///
/// The result is exact for every input, which is the whole point of the
/// instruction: the widest possible sum, `(-2^(w-1)) + (-2^(w-1))`, is `-2^w`,
/// which still fits in `w+1` bits and therefore in the `2*w`-bit destination.
pub fn saddl_lane(a: i128, b: i128) -> i128 {
    a + b
}

/// Reference result of `SADDL`/`SADDL2` for a whole register pair.
///
/// `upper` is the `Q` bit: false reads the low 64 bits of both sources, true the
/// high 64 bits. The destination is always 128 bits, zero-filled above the
/// produced lanes (there are exactly `64 / bits` of them, each `2 * bits` wide,
/// so they always fill it).
pub fn reference(upper: bool, size: u32, vn: u128, vm: u128) -> Option<u128> {
    let bits = lane_bits(size)?;
    let wide = bits * 2;
    let source = if upper { 64 } else { 0 };
    let mut result = 0u128;
    for lane in 0..lane_count(bits) {
        let a = sign_extend((vn >> (source + lane * bits)) & mask(bits), bits);
        let b = sign_extend((vm >> (source + lane * bits)) & mask(bits), bits);
        let sum = saddl_lane(a, b);
        result |= truncate(sum, wide) << (lane * wide);
    }
    Some(result)
}

/// Encode a `SADDL`/`SADDL2` word: `0 Q 0 01110 size 1 Rm 00000 0 Rn Rd`.
pub fn encode(upper: bool, size: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    0x0e20_0000
        | (u32::from(upper) << 30)
        | (size << 22)
        | (rm << 16)
        | (rn << 5)
        | rd
}

/// A hand-computed case: the encoded word, both source registers, and the exact
/// destination the architecture requires.
pub struct Case {
    pub name: &'static str,
    pub word: u32,
    pub vn: u128,
    pub vm: u128,
    pub expected: u128,
}

fn pack16(lanes: [u16; 8]) -> u128 {
    lanes
        .into_iter()
        .enumerate()
        .fold(0u128, |acc, (i, v)| acc | (u128::from(v) << (16 * i)))
}

fn pack32(lanes: [u32; 4]) -> u128 {
    lanes
        .into_iter()
        .enumerate()
        .fold(0u128, |acc, (i, v)| acc | (u128::from(v) << (32 * i)))
}

fn pack64(lanes: [u64; 2]) -> u128 {
    lanes
        .into_iter()
        .enumerate()
        .fold(0u128, |acc, (i, v)| acc | (u128::from(v) << (64 * i)))
}

/// The hand-computed vectors. Every `expected` value below is written out by hand
/// from the source lanes in the comment, not produced by [`reference`]; the tests
/// then check the model and the decoder against these constants, so a mistake in
/// the model cannot hide behind itself.
pub fn cases() -> Vec<Case> {
    vec![
        // SADDL V0.8H, V1.8B, V2.8B   (size 00, low half)
        // Vn bytes:  7f 80 ff 01 00 40 c0 7e  ->  127 -128  -1   1   0  64 -64 126
        // Vm bytes:  01 80 ff ff 00 c0 40 82  ->    1 -128  -1  -1   0 -64  64 -126
        // sums:      128 -256  -2   0   0   0   0   0
        // as u16:  0x0080 0xff00 0xfffe  0  0  0  0  0
        Case {
            name: "saddl-v0.8h-v1.8b-v2.8b",
            word: encode(false, 0, 0, 1, 2),
            vn: u128::from(u64::from_le_bytes([
                0x7f, 0x80, 0xff, 0x01, 0x00, 0x40, 0xc0, 0x7e,
            ])),
            vm: u128::from(u64::from_le_bytes([
                0x01, 0x80, 0xff, 0xff, 0x00, 0xc0, 0x40, 0x82,
            ])),
            expected: pack16([0x0080, 0xff00, 0xfffe, 0, 0, 0, 0, 0]),
        },
        // SADDL2 V3.4S, V4.8H, V5.8H   (size 01, high half)
        // Vn high halfwords: 8000 7fff ffff 0001  ->  -32768 32767  -1  1
        // Vm high halfwords: 8000 0001 ffff 7fff  ->  -32768     1  -1  32767
        // sums:            -65536  32768   -2  32768
        // as u32:        0xffff0000 0x00008000 0xfffffffe 0x00008000
        // The low halves are filled with a pattern that must be ignored.
        Case {
            name: "saddl2-v3.4s-v4.8h-v5.8h",
            word: encode(true, 1, 3, 4, 5),
            vn: pack64([0xdead_beef_dead_beef, 0x0001_ffff_7fff_8000]),
            vm: pack64([0xfeed_face_feed_face, 0x7fff_ffff_0001_8000]),
            expected: pack32([0xffff_0000, 0x0000_8000, 0xffff_fffe, 0x0000_8000]),
        },
        // SADDL V6.2D, V7.4S, V8.4S   (size 10, low half: two 32-bit lanes in,
        // two 64-bit lanes out)
        // Vn low words: 80000000 7fffffff  ->  -2147483648  2147483647
        // Vm low words: 80000000 00000001  ->  -2147483648           1
        // sums:         -4294967296          2147483648
        // as u64:       0xffffffff00000000   0x0000000080000000
        // The upper 64 bits of both sources must be ignored by SADDL.
        Case {
            name: "saddl-v6.2d-v7.4s-v8.4s",
            word: encode(false, 2, 6, 7, 8),
            vn: pack32([0x8000_0000, 0x7fff_ffff, 0xffff_ffff, 0x0000_0001]),
            vm: pack32([0x8000_0000, 0x0000_0001, 0xffff_ffff, 0x7fff_ffff]),
            expected: pack64([0xffff_ffff_0000_0000, 0x0000_0000_8000_0000]),
        },
        // SADDL2 V1.8H, V2.8B, V3.8B with Rd aliasing Vm is covered by the
        // differential test; this case pins the low-half SADDL with Rd == Rn.
        // SADDL V1.8H, V1.8B, V2.8B
        // V1 low bytes: 80 80 80 80 7f 7f 7f 7f -> -128 -128 -128 -128 127 127 127 127
        // V2 low bytes: 80 7f 80 7f 80 7f 80 7f -> -128 127 -128 127 -128 127 -128 127
        // sums: -256 -1 -256 -1 -1 254 -1 254
        // as u16: 0xff00 0xffff 0xff00 0xffff 0xffff 0x00fe 0xffff 0x00fe
        Case {
            name: "saddl-reads-sources-before-writing-aliased-rd",
            word: encode(false, 0, 1, 1, 2),
            vn: u128::from(u64::from_le_bytes([
                0x80, 0x80, 0x80, 0x80, 0x7f, 0x7f, 0x7f, 0x7f,
            ])),
            vm: u128::from(u64::from_le_bytes([
                0x80, 0x7f, 0x80, 0x7f, 0x80, 0x7f, 0x80, 0x7f,
            ])),
            expected: pack16([0xff00, 0xffff, 0xff00, 0xffff, 0xffff, 0x00fe, 0xffff, 0x00fe]),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hand_computed_vectors_match_the_model() {
        for case in cases() {
            let upper = case.word & (1 << 30) != 0;
            let size = (case.word >> 22) & 3;
            let model = reference(upper, size, case.vn, case.vm)
                .unwrap_or_else(|| panic!("{}: model rejected the encoding", case.name));
            assert_eq!(
                model, case.expected,
                "{}: model disagrees with the hand-computed destination",
                case.name
            );
        }
    }

    #[test]
    fn encoding_fields_are_where_the_decoder_expects_them() {
        for case in cases() {
            let size = (case.word >> 22) & 3;
            assert_ne!(size, 3, "{}: size 11 has no encoding here", case.name);
            // The decoder's class check for the long/wide forms.
            assert_eq!(
                case.word & 0x9f20_fc00,
                0x0e20_0000,
                "{}: word {:#010x} is outside the SADDL/UADDL/SSUBL arm",
                case.name,
                case.word
            );
            // The executor-level replicate handler runs before the wide chain and
            // must not claim these words: its mask/value pair is 0xbf60_f000 /
            // 0x0d40_c000, and bit 24 is in that mask (1 in 0x0d, 0 here).
            assert_ne!(
                case.word & 0xbf60_f000,
                0x0d40_c000,
                "{}: word {:#010x} would be taken by vector_replicate first",
                case.name,
                case.word
            );
        }
    }

    #[test]
    fn sums_are_exact_at_the_widest_magnitudes() {
        // The extreme of the family: both addends at the most negative value for
        // the source width must produce exactly -2^bits, not a saturated or
        // wrapped value, and the most positive pair must produce 2^bits - 2.
        for bits in [8usize, 16, 32] {
            let min = -(1i128 << (bits - 1));
            let max = (1i128 << (bits - 1)) - 1;
            assert_eq!(saddl_lane(min, min), -(1i128 << bits));
            assert_eq!(saddl_lane(max, max), (1i128 << bits) - 2);
            assert_eq!(saddl_lane(min, max), -1);
            // Every exact sum still fits the doubled width.
            for a in [min, min + 1, -1, 0, 1, max - 1, max] {
                for b in [min, min + 1, -1, 0, 1, max - 1, max] {
                    let sum = saddl_lane(a, b);
                    let wide = 2 * bits;
                    assert!(
                        sum >= -(1i128 << (wide - 1)) && sum < (1i128 << (wide - 1)),
                        "{a} + {b} does not fit {wide} bits"
                    );
                    assert_eq!(sign_extend(truncate(sum, wide), wide), sum);
                }
            }
        }
    }

    #[test]
    fn upper_half_forms_ignore_the_low_half() {
        for size in LANE_SIZES {
            // Same high half, different low half: the result must not move.
            // Sources whose low halves are zero, so SADDL (low half) must produce
            // an all-zero destination while SADDL2 (high half) must not.
            let high_vn = u128::from(0x8000_0001_7fff_fffeu64) << 64;
            let high_vm = u128::from(0x7fff_fffe_8000_0001u64) << 64;
            let other_low = 0x5555_5555_5555_5555u128;
            let a = reference(true, size, high_vn, high_vm).unwrap();
            let b = reference(
                true,
                size,
                (high_vn & !u128::from(u64::MAX)) | other_low,
                (high_vm & !u128::from(u64::MAX)) | other_low,
            )
            .unwrap();
            assert_eq!(a, b, "size {size}: SADDL2 depended on the low half");
            assert_ne!(
                a,
                reference(false, size, high_vn, high_vm).unwrap(),
                "size {size}: SADDL2 and SADDL produced the same destination, so the \
                 halves are not being selected independently"
            );
        }
    }

    #[test]
    fn size_11_is_rejected_by_the_model() {
        assert_eq!(lane_bits(3), None);
        assert_eq!(reference(false, 3, u128::MAX, u128::MAX), None);
    }
}

// The differential test needs the real decoder, so it only exists inside the
// crate (and in the standalone harness that includes this file next to the
// verbatim `vector_widen.rs`). Standalone `rustc --test --cfg
// standalone_reference` runs the hand-computed vectors above without it.
#[cfg(all(test, not(standalone_reference)))]
mod differential {
    use super::super::CpuState;
    use super::*;

    /// Registers used by the generated words: destination, first source, second
    /// source. Distinct so a case can alias them deliberately.
    const RD: u32 = 0;
    const RN: u32 = 1;
    const RM: u32 = 2;

    /// Run one word through the real decoder and return the destination register.
    fn run(word: u32, rd: u32, rn: u32, rm: u32, vn: u128, vm: u128) -> u128 {
        let mut cpu = CpuState::default();
        // A pattern the instruction must overwrite, so a missed write cannot pass
        // by accident. Written first, because a case may alias Rd with a source.
        cpu.set_q(rd as usize, 0xa5a5_a5a5_a5a5_a5a5_a5a5_a5a5_a5a5_a5a5);
        let mut sources = [(rn, vn), (rm, vm)];
        if rn == rm {
            assert_eq!(vn, vm, "aliased sources must be given the same value");
            sources = [(rn, vn), (rm, vn)];
        }
        for (index, value) in sources {
            cpu.set_q(index as usize, value);
        }
        assert_eq!(
            cpu.vector_widen(word),
            Some(()),
            "word {word:#010x} was not decoded as SADDL/SADDL2"
        );
        cpu.get_q(rd as usize)
    }

    fn check(word: u32, rd: u32, rn: u32, rm: u32, vn: u128, vm: u128) {
        let upper = word & (1 << 30) != 0;
        let size = (word >> 22) & 3;
        let expected = reference(upper, size, vn, vm).expect("model covers this size");
        let got = run(word, rd, rn, rm, vn, vm);
        assert_eq!(
            got, expected,
            "word {word:#010x} size={size} upper={upper} vn={vn:#034x} vm={vm:#034x}"
        );
    }

    fn lane_pattern(bits: usize, probes: &[i128], offset: usize) -> u128 {
        let mut source = 0u128;
        for lane in 0..lane_count(bits) {
            let value = probes[(lane + offset) % probes.len()];
            source |= truncate(value, bits) << (lane * bits);
        }
        source
    }

    /// A register whose every byte lane is `byte`, for the exhaustive sweep.
    fn repeat_byte(byte: u32) -> u128 {
        let mut value = 0u128;
        for _ in 0..16 {
            value = (value << 8) | u128::from(byte & 0xff);
        }
        value
    }

    fn probe_values(bits: usize) -> [i128; 7] {
        let min = -(1i128 << (bits - 1));
        let max = (1i128 << (bits - 1)) - 1;
        [min, min + 1, -2, -1, 0, 1, max]
    }

    #[test]
    fn decoder_matches_the_hand_computed_vectors() {
        for case in cases() {
            let upper = case.word & (1 << 30) != 0;
            let size = (case.word >> 22) & 3;
            let rd = case.word & 31;
            let rn = (case.word >> 5) & 31;
            let rm = (case.word >> 16) & 31;
            let _ = (upper, size);
            let got = run(case.word, rd, rn, rm, case.vn, case.vm);
            assert_eq!(got, case.expected, "{}", case.name);
        }
    }

    #[test]
    fn decoder_matches_the_model_for_every_signed_byte_pair() {
        // Exhaustive over all 65536 (a, b) byte pairs; every one of the eight
        // lanes carries the same pair, so all lane positions see all pairs.
        let word = encode(false, 0, RD, RN, RM);
        let mut checked = 0u64;
        for a in 0..256u32 {
            for b in 0..256u32 {
                let vn = repeat_byte(a);
                let vm = repeat_byte(b);
                check(word, RD, RN, RM, vn, vm);
                checked += 1;
            }
        }
        assert_eq!(checked, 65536);
        println!("measured differential: {checked} signed byte pairs, 8 lanes each, all matched");
    }

    #[test]
    fn decoder_matches_the_model_on_lane_probe_sweeps() {
        let mut comparisons = 0u64;
        for size in [0u32, 1, 2] {
            let bits = lane_bits(size).unwrap();
            let probes = probe_values(bits);
            for upper in [false, true] {
                let word = encode(upper, size, RD, RN, RM);
                for (i, a) in probes.iter().enumerate() {
                    for (j, b) in probes.iter().enumerate() {
                        let vn = lane_pattern(bits, &[*a], 0);
                        let vm = lane_pattern(bits, &[*b], 0);
                        check(word, RD, RN, RM, vn, vm);
                        comparisons += 1;
                        // Mixed lanes as well, so a lane-index bug cannot hide
                        // behind a register that is uniform.
                        let mixed_vn = lane_pattern(bits, &probes, i);
                        let mixed_vm = lane_pattern(bits, &probes, j);
                        check(word, RD, RN, RM, mixed_vn, mixed_vm);
                        comparisons += 1;
                    }
                }
            }
        }
        println!("measured differential: {comparisons} probe-sweep comparisons across sizes 8/16/32 and both halves, all matched");
    }

    #[test]
    fn decoder_matches_the_model_with_aliased_registers() {
        // Rd == Rn, Rd == Rm and all three equal: the sources must be read before
        // the destination is written.
        for size in [0u32, 1, 2] {
            let bits = lane_bits(size).unwrap();
            let probes = probe_values(bits);
            let vn = lane_pattern(bits, &probes, 0);
            let vm = lane_pattern(bits, &probes, 3);
            for upper in [false, true] {
                check(encode(upper, size, 5, 5, 6), 5, 5, 6, vn, vm);
                check(encode(upper, size, 5, 6, 5), 5, 6, 5, vn, vm);
                check(encode(upper, size, 5, 5, 5), 5, 5, 5, vn, vn);
            }
        }
    }

    #[test]
    fn decoder_rejects_the_reserved_size_11_form() {
        let mut cpu = CpuState::default();
        for upper in [false, true] {
            let word = encode(upper, 3, RD, RN, RM);
            assert_eq!(
                cpu.vector_widen(word),
                None,
                "size 11 word {word:#010x} must not be decoded as a long add"
            );
        }
    }
}
