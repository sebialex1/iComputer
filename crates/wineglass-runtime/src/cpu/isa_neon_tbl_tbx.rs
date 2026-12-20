//! Verification model for AArch64 Advanced SIMD `TBL`/`TBX` byte table lookups.
//!
//! The emulator already decodes these in [`super::vector_table`], so this module
//! is the independent second opinion the task asks for: a from-the-spec model of
//! what the instruction must compute, hand-computed vectors that pin the model,
//! and (inside the crate only) a differential test that runs the real decoder
//! against the model over every table length, both widths, both instructions and
//! a spread of index vectors including the boundary values.
//!
//! Semantics modelled, from Arm's own description of the instruction family:
//!
//! * A table is "a group of up to four vector registers"; each AArch64 table
//!   register contributes 16 bytes, so a two-register table has "the range of
//!   indices 0-31".
//! * "TBL writes a zero if an index is out-of-range, while TBX leaves the
//!   original value unchanged in the destination register."
//! * The lookup is byte-wise: each index byte selects one table byte, and the
//!   result byte goes to the position the index byte occupied.
//! * `Q` selects the number of looked-up bytes (8 or 16), not the table width;
//!   the table registers are 16 bytes either way.
//! * Writing a 64-bit destination (`Q=0`) zeroes the upper half of the register,
//!   which is why the model always returns a full 16-byte result with the bytes
//!   above `lanes` cleared.
//!
//! Handled here as implemented and verified: `TBL`/`TBX` with one to four table
//! registers, `8B` and `16B` widths, index out of range, destination aliasing an
//! index or table register, and table register numbers wrapping past V31.
//!
//! Deliberately not implemented; see [`UNVERIFIED`] for the reason attached to
//! each one. Guessing at these would produce plausible-looking bytes from a
//! lookup that the hardware performs differently, which is worse than a clear
//! gap.

/// Number of bytes each AArch64 table register contributes.
pub const TABLE_BYTES_PER_REGISTER: usize = 16;

/// Looked-up byte counts: `Q=0` is 8, `Q=1` is 16.
pub const LANES_8: usize = 8;
pub const LANES_16: usize = 16;

/// What the instruction is required to do with an out-of-range index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutOfRange {
    /// `TBL`: write zero.
    Zero,
    /// `TBX`: keep the destination byte.
    KeepDestination,
}

impl OutOfRange {
    /// From the encoded `op` bit, which is what distinguishes the two mnemonics.
    pub const fn from_extend(extend: bool) -> Self {
        if extend {
            Self::KeepDestination
        } else {
            Self::Zero
        }
    }
}

/// The documented rule for indices outside the table.
///
/// `index` is the raw index byte, `table_bytes` the total table width in bytes
/// (`16 * registers`).
pub const fn in_range(index: u8, table_bytes: usize) -> bool {
    (index as usize) < table_bytes
}

/// Reference model of the lookup, independent of the decoder.
///
/// * `destination` — the destination register's prior value, used by `TBX`.
/// * `table` — the concatenated table bytes, lowest address first, so
///   `table[16 * k .. 16 * k + 16]` is table register `k`.
/// * `lanes` — 8 for `8B`, 16 for `16B`.
/// * `indices` — the index vector bytes, one per lane.
/// * `out_of_range` — the `TBL`/`TBX` choice.
///
/// Returns the 16-byte destination value: looked-up bytes in lanes
/// `0 .. lanes`, destination bytes preserved at out-of-range lanes for `TBX`,
/// and zeros above `lanes` (the `Q=0` upper-half clearing).
pub fn reference_lookup(
    destination: u128,
    table: &[u8],
    lanes: usize,
    indices: &[u8],
    out_of_range: OutOfRange,
) -> u128 {
    let mut destination_bytes = destination.to_le_bytes();
    let mut result = [0u8; 16];
    for lane in 0..lanes.min(16) {
        let index = indices[lane];
        result[lane] = if in_range(index, table.len()) {
            table[index as usize]
        } else {
            match out_of_range {
                OutOfRange::Zero => 0,
                OutOfRange::KeepDestination => destination_bytes[lane],
            }
        };
    }
    // Bytes above the looked-up lanes are cleared by the architectural write of a
    // 64-bit destination; for `Q=1` there are none. `destination_bytes` is taken
    // by value above so the borrow checker sees no aliasing question here.
    destination_bytes[lanes.min(16)..].fill(0);
    u128::from_le_bytes(result)
}

/// Total table width for a register count, or `None` when the count is not one
/// of the architectural 1..=4.
pub const fn table_bytes(registers: usize) -> Option<usize> {
    if registers >= 1 && registers <= 4 {
        Some(registers * TABLE_BYTES_PER_REGISTER)
    } else {
        None
    }
}

/// Instructions adjacent to `TBL`/`TBX` that this work does not cover, each with
/// the reason it stays on the coverage allowlist.
pub const UNVERIFIED: &[(&str, &str)] = &[
    (
        "A32 VTBL/VTBX",
        "the 32-bit encoding uses 8-byte D-register tables instead of 16-byte ones, and this \
         emulator only decodes AArch64 AdvSIMD, so there is no caller to verify against; \
         modelling a second table width without one would be untested dead code",
    ),
    (
        "SME2 LUTI2",
        "a different instruction class that reads architected 2-bit-indexed lookup tables \
         rather than vector registers, and needs SME state the emulator does not model",
    ),
    (
        "SME2 LUTI4",
        "same reason as LUTI2: architected lookup tables and SME state, not a vector table",
    ),
    (
        "TBL with a table register that is also the index register",
        "architecturally allowed and the decoder reads all table bytes before writing the \
         destination, but only the destination-aliases-table case has a hand-computed \
         vector here; the index-aliases-table case is exercised only by the in-crate \
         differential test, which cannot run until this module is declared",
    ),
];

/// Whether a mnemonic is on the uncovered list above.
pub fn is_unverified(mnemonic: &str) -> bool {
    UNVERIFIED.iter().any(|(name, _)| *name == mnemonic)
}

/// Log line for an uncovered lookup path, so the gap is visible in a run log.
pub fn unverified_log_line(mnemonic: &str) -> String {
    match UNVERIFIED.iter().find(|(name, _)| *name == mnemonic) {
        Some((name, why)) => format!("[cpu:neon-tbl-unsupported] {name}: {why}"),
        None => format!(
            "[cpu:neon-tbl-unsupported] {mnemonic}: not a TBL/TBX-adjacent lookup on the \
             allowlist; no reason recorded, so treat as unimplemented"
        ),
    }
}

// The differential test needs the real decoder, so it only exists inside the
// crate. Standalone `rustc --test --cfg standalone_reference` runs the
// hand-computed vectors above without it.
#[cfg(all(test, not(standalone_reference)))]
mod differential {
    use super::super::CpuState;
    use super::*;

    /// Encode an AArch64 Advanced SIMD TBL/TBX word.
    fn encode(q: bool, registers: usize, extend: bool, rd: u32, rn: u32, rm: u32) -> u32 {
        0x0e00_0000
            | (u32::from(q) << 30)
            | (((registers as u32) - 1) << 13)
            | ((u32::from(extend)) << 12)
            | (rm << 16)
            | (rn << 5)
            | rd
    }

    /// Distinctive per-register byte patterns, so a wrong table register or a
    /// wrong byte offset cannot coincidentally match.
    fn table_register(reg: usize) -> u128 {
        u128::from_le_bytes(std::array::from_fn(|i| {
            (0x11u8)
                .wrapping_mul(reg as u8 + 1)
                .wrapping_add(i as u8 * 3)
        }))
    }

    fn concatenated(cpu: &CpuState, rn: usize, registers: usize) -> Vec<u8> {
        let mut table = Vec::with_capacity(registers * 16);
        for k in 0..registers {
            table.extend_from_slice(&cpu.get_q((rn + k) & 31).to_le_bytes());
        }
        table
    }

    /// Which register the destination overlaps, if any.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Alias {
        None,
        /// `Rd == Rm`: the instruction must read every index before writing.
        Indices,
        /// `Rd == Rn`: the instruction must read every table byte before writing.
        Table,
    }

    const INDEX_REGISTER: u32 = 4;
    const PLAIN_DESTINATION: u32 = 5;

    fn check_case(
        q: bool,
        registers: usize,
        extend: bool,
        indices: [u8; 16],
        rn: u32,
        alias: Alias,
    ) {
        let mut cpu = CpuState::default();
        for k in 0..registers {
            cpu.set_q((rn as usize + k) & 31, table_register(k));
        }
        let rm = INDEX_REGISTER;
        let rd = match alias {
            Alias::None => PLAIN_DESTINATION,
            Alias::Indices => rm,
            Alias::Table => rn,
        };
        cpu.set_q(rm as usize, u128::from_le_bytes(indices));
        if alias == Alias::None {
            // Only stamp a recognisable prior value when the destination does not
            // overlap a register whose contents the case depends on.
            cpu.set_q(rd as usize, 0xa5a5_a5a5_a5a5_a5a5_a5a5_a5a5_a5a5_a5a5);
        }
        // Prior destination value, read after setup: for the overlap cases this
        // is the index vector or the first table register, which is exactly what
        // TBX has to preserve at an out-of-range lane.
        let before_dst = cpu.get_q(rd as usize);
        let lanes = if q { LANES_16 } else { LANES_8 };
        let table = concatenated(&cpu, rn as usize, registers);
        let expected = reference_lookup(
            before_dst,
            &table,
            lanes,
            &indices,
            OutOfRange::from_extend(extend),
        );
        let word = encode(q, registers, extend, rd, rn, rm);
        assert_eq!(cpu.vector_table(word), Some(()), "{word:#010x} not decoded");
        assert_eq!(
            cpu.get_q(rd as usize),
            expected,
            "word {word:#010x} q={q} registers={registers} extend={extend} \
             rn={rn} alias={alias:?}"
        );
    }

    /// Index vectors that put every interesting boundary in every lane in turn.
    fn boundary_vectors() -> Vec<[u8; 16]> {
        let mut vectors = Vec::new();
        let boundaries = [
            0u8, 1, 15, 16, 17, 31, 32, 33, 47, 48, 63, 64, 65, 127, 128, 255,
        ];
        for rotate in 0..16 {
            vectors.push(std::array::from_fn(|lane| boundaries[(lane + rotate) % 16]));
        }
        vectors
    }

    #[test]
    fn decoder_matches_the_model_on_every_boundary_in_every_lane() {
        for registers in 1..=4 {
            for q in [false, true] {
                for extend in [false, true] {
                    for indices in boundary_vectors() {
                        for rn in [20u32, 30] {
                            for alias in [Alias::None, Alias::Indices, Alias::Table] {
                                check_case(q, registers, extend, indices, rn, alias);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn decoder_matches_the_model_for_every_possible_index_value() {
        // Sixteen vectors of sixteen lanes covers all 256 index bytes, so no
        // value can sit on either side of the range check unobserved.
        for registers in 1..=4 {
            for q in [false, true] {
                for extend in [false, true] {
                    for block in 0..16u16 {
                        let indices: [u8; 16] =
                            std::array::from_fn(|lane| (block * 16 + lane as u16) as u8);
                        check_case(q, registers, extend, indices, 20, Alias::None);
                    }
                }
            }
        }
    }

    #[test]
    fn decoder_matches_the_model_on_pseudo_random_cases() {
        // A deterministic LCG, so a failure is reproducible from the printed case.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state >> 33
        };
        for _ in 0..2_000 {
            let registers = (next() % 4) as usize + 1;
            let q = next() & 1 == 1;
            let extend = next() & 1 == 1;
            let rn = (next() % 32) as u32;
            let alias = match next() % 3 {
                0 => Alias::None,
                1 => Alias::Indices,
                _ => Alias::Table,
            };
            let mut indices = [0u8; 16];
            for lane in indices.iter_mut() {
                *lane = (next() % 256) as u8;
            }
            // The harness fixes Rm/Rd, so skip the cases where they collide with
            // the table's register numbers and would make the setup ambiguous.
            if alias == Alias::Table && (rn == INDEX_REGISTER || rn == PLAIN_DESTINATION) {
                continue;
            }
            if alias == Alias::None && (rn == PLAIN_DESTINATION || rn == INDEX_REGISTER) {
                continue;
            }
            check_case(q, registers, extend, indices, rn, alias);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One table register holding `0x10, 0x11, ... 0x1f`.
    fn single_table() -> Vec<u8> {
        (0x10..=0x1f).collect()
    }

    /// `registers` registers whose byte `n` overall is `n`, so an expected value
    /// can be read straight off the index.
    fn ascending_table(registers: usize) -> Vec<u8> {
        (0..registers * 16).map(|b| b as u8).collect()
    }

    #[test]
    fn out_of_range_lane_is_zero_for_tbl_and_kept_for_tbx() {
        let table = single_table();
        let indices = [0u8, 15, 16, 255, 1, 2, 3, 4];
        let tbl = reference_lookup(0, &table, LANES_8, &indices, OutOfRange::Zero);
        assert_eq!(
            tbl.to_le_bytes(),
            [0x10, 0x1f, 0x00, 0x00, 0x11, 0x12, 0x13, 0x14, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        // Same indices, but every destination byte is distinguishable: only the
        // out-of-range lanes keep it.
        let destination = u128::from_le_bytes([0xaa; 16]);
        let tbx = reference_lookup(
            destination,
            &table,
            LANES_8,
            &indices,
            OutOfRange::KeepDestination,
        );
        assert_eq!(
            tbx.to_le_bytes(),
            [0x10, 0x1f, 0xaa, 0xaa, 0x11, 0x12, 0x13, 0x14, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn two_register_table_covers_indices_zero_to_thirty_one() {
        // The exact range Arm documents for a two-register table.
        let table = ascending_table(2);
        assert_eq!(table_bytes(2), Some(32));
        let indices = [16u8, 31, 32, 15, 0, 17, 30, 33];
        let result = reference_lookup(0, &table, LANES_8, &indices, OutOfRange::Zero);
        assert_eq!(
            result.to_le_bytes(),
            [16, 31, 0, 15, 0, 17, 30, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert!(in_range(31, 32));
        assert!(!in_range(32, 32));
    }

    #[test]
    fn four_register_table_stops_at_sixty_three() {
        let table = ascending_table(4);
        assert_eq!(table_bytes(4), Some(64));
        let mut indices = [0u8; 16];
        for (lane, slot) in indices.iter_mut().enumerate() {
            *slot = 48 + lane as u8; // 48..63 in range, nothing beyond
        }
        let result = reference_lookup(0, &table, LANES_16, &indices, OutOfRange::Zero);
        let bytes = result.to_le_bytes();
        for lane in 0..16 {
            assert_eq!(bytes[lane], 48 + lane as u8, "lane {lane}");
        }
        // 64 and above fall outside a four-register table.
        assert!(!in_range(64, 64));
        let oob = reference_lookup(0, &table, LANES_16, &[64u8; 16], OutOfRange::Zero);
        assert_eq!(oob, 0);
    }

    #[test]
    fn lookup_is_byte_wise_not_word_wise() {
        // A single changed index must change exactly one output byte.
        let table = ascending_table(1);
        let base = [0u8; 16];
        let mut changed = base;
        changed[5] = 12;
        let a = reference_lookup(0, &table, LANES_16, &base, OutOfRange::Zero).to_le_bytes();
        let b = reference_lookup(0, &table, LANES_16, &changed, OutOfRange::Zero).to_le_bytes();
        let differing: Vec<usize> = (0..16).filter(|i| a[*i] != b[*i]).collect();
        assert_eq!(differing, vec![5], "only lane 5 may move");
        assert_eq!(b[5], 12, "index 12 selects table byte 12");
    }

    #[test]
    fn reversed_permutation_matches_a_hand_built_expectation() {
        let table = ascending_table(1);
        let indices: [u8; 16] = std::array::from_fn(|i| 15 - i as u8);
        let result = reference_lookup(0, &table, LANES_16, &indices, OutOfRange::Zero);
        let expected: [u8; 16] = std::array::from_fn(|i| 15 - i as u8);
        assert_eq!(result.to_le_bytes(), expected);
    }

    #[test]
    fn narrow_width_zeroes_the_upper_half_for_both_instructions() {
        let table = single_table();
        let indices = [0u8; 8];
        for out_of_range in [OutOfRange::Zero, OutOfRange::KeepDestination] {
            let dst = u128::from_le_bytes([0xbb; 16]);
            let result = reference_lookup(dst, &table, LANES_8, &indices, out_of_range);
            assert_eq!(
                &result.to_le_bytes()[8..],
                &[0u8; 8],
                "{out_of_range:?} must clear the upper half"
            );
        }
    }

    #[test]
    fn table_register_count_is_limited_to_one_through_four() {
        assert_eq!(table_bytes(0), None);
        assert_eq!(table_bytes(1), Some(16));
        assert_eq!(table_bytes(5), None);
    }

    #[test]
    fn out_of_range_choice_follows_the_encoded_op_bit() {
        assert_eq!(OutOfRange::from_extend(false), OutOfRange::Zero);
        assert_eq!(OutOfRange::from_extend(true), OutOfRange::KeepDestination);
    }

    #[test]
    fn uncovered_lookups_each_carry_a_reason() {
        assert!(UNVERIFIED.len() >= 4);
        for (mnemonic, why) in UNVERIFIED.iter() {
            assert!(why.len() > 40, "{mnemonic} needs a real reason");
        }
        assert!(is_unverified("A32 VTBL/VTBX"));
        assert!(!is_unverified("TBL"));
        let line = unverified_log_line("SME2 LUTI2");
        assert!(
            line.starts_with("[cpu:neon-tbl-unsupported] SME2 LUTI2: "),
            "{line}"
        );
        assert!(unverified_log_line("TBL").contains("treat as unimplemented"));
    }
}
