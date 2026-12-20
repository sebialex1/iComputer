//! SM3/SM4 (ARMv8.2-A cryptography extension) helpers for the interpreter.
//!
//! The SM4 half is implemented and verified against the published GB/T 32907-2016
//! Example 1 vector: `SM4E` advances four SM4 rounds per instruction, so a block is
//! eight `SM4E` calls over the 32 round keys, followed by the word reversal that
//! turns the internal `X32..X35` state into the ciphertext order.
//!
//! The SM3 instructions (`SM3SS1`, `SM3TT1A/1B/2A/2B`, `SM3PARTW1/2`) and `SM4EKEY`
//! are deliberately NOT implemented here; see [`UNVERIFIED`] for the reason each one
//! stays on the coverage allowlist. Executing a guessed round function would produce
//! silently wrong digests or key schedules, which is worse than a clear failure.

/// The SM4 S-box (tau), applied bytewise by the round function.
pub const SM4_SBOX: [u8; 256] = [
    0xd6, 0x90, 0xe9, 0xfe, 0xcc, 0xe1, 0x3d, 0xb7, 0x16, 0xb6, 0x14, 0xc2, 0x28, 0xfb, 0x2c, 0x05,
    0x2b, 0x67, 0x9a, 0x76, 0x2a, 0xbe, 0x04, 0xc3, 0xaa, 0x44, 0x13, 0x26, 0x49, 0x86, 0x06, 0x99,
    0x9c, 0x42, 0x50, 0xf4, 0x91, 0xef, 0x98, 0x7a, 0x33, 0x54, 0x0b, 0x43, 0xed, 0xcf, 0xac, 0x62,
    0xe4, 0xb3, 0x1c, 0xa9, 0xc9, 0x08, 0xe8, 0x95, 0x80, 0xdf, 0x94, 0xfa, 0x75, 0x8f, 0x3f, 0xa6,
    0x47, 0x07, 0xa7, 0xfc, 0xf3, 0x73, 0x17, 0xba, 0x83, 0x59, 0x3c, 0x19, 0xe6, 0x85, 0x4f, 0xa8,
    0x68, 0x6b, 0x81, 0xb2, 0x71, 0x64, 0xda, 0x8b, 0xf8, 0xeb, 0x0f, 0x4b, 0x70, 0x56, 0x9d, 0x35,
    0x1e, 0x24, 0x0e, 0x5e, 0x63, 0x58, 0xd1, 0xa2, 0x25, 0x22, 0x7c, 0x3b, 0x01, 0x21, 0x78, 0x87,
    0xd4, 0x00, 0x46, 0x57, 0x9f, 0xd3, 0x27, 0x52, 0x4c, 0x36, 0x02, 0xe7, 0xa0, 0xc4, 0xc8, 0x9e,
    0xea, 0xbf, 0x8a, 0xd2, 0x40, 0xc7, 0x38, 0xb5, 0xa3, 0xf7, 0xf2, 0xce, 0xf9, 0x61, 0x15, 0xa1,
    0xe0, 0xae, 0x5d, 0xa4, 0x9b, 0x34, 0x1a, 0x55, 0xad, 0x93, 0x32, 0x30, 0xf5, 0x8c, 0xb1, 0xe3,
    0x1d, 0xf6, 0xe2, 0x2e, 0x82, 0x66, 0xca, 0x60, 0xc0, 0x29, 0x23, 0xab, 0x0d, 0x53, 0x4e, 0x6f,
    0xd5, 0xdb, 0x37, 0x45, 0xde, 0xfd, 0x8e, 0x2f, 0x03, 0xff, 0x6a, 0x72, 0x6d, 0x6c, 0x5b, 0x51,
    0x8d, 0x1b, 0xaf, 0x92, 0xbb, 0xdd, 0xbc, 0x7f, 0x11, 0xd9, 0x5c, 0x41, 0x1f, 0x10, 0x5a, 0xd8,
    0x0a, 0xc1, 0x31, 0x88, 0xa5, 0xcd, 0x7b, 0xbd, 0x2d, 0x74, 0xd0, 0x12, 0xb8, 0xe5, 0xb4, 0xb0,
    0x89, 0x69, 0x97, 0x4a, 0x0c, 0x96, 0x77, 0x7e, 0x65, 0xb9, 0xf1, 0x09, 0xc5, 0x6e, 0xc6, 0x84,
    0x18, 0xf0, 0x7d, 0xec, 0x3a, 0xdc, 0x4d, 0x20, 0x79, 0xee, 0x5f, 0x3e, 0xd7, 0xcb, 0x39, 0x48,
];

/// System parameter FK, XORed into the key before the first key-schedule round.
pub const SM4_FK: [u32; 4] = [0xa3b1_bac6, 0x56aa_3350, 0x677d_9197, 0xb270_22dc];

/// Round constants CK: the four bytes of `CK[i]` are `(4i+j)*7` modulo 256, so
/// `CK[0] = 0x0007_0e15` and `CK[1] = 0x1c23_2a31`.
pub const fn sm4_ck(i: usize) -> u32 {
    let b0 = ((4 * i) * 7 & 0xff) as u32;
    let b1 = ((4 * i + 1) * 7 & 0xff) as u32;
    let b2 = ((4 * i + 2) * 7 & 0xff) as u32;
    let b3 = ((4 * i + 3) * 7 & 0xff) as u32;
    (b0 << 24) | (b1 << 16) | (b2 << 8) | b3
}

/// Bytewise S-box substitution of the four bytes of `x`.
pub const fn sm4_tau(x: u32) -> u32 {
    let b0 = SM4_SBOX[(x >> 24) as usize & 0xff] as u32;
    let b1 = SM4_SBOX[(x >> 16) as usize & 0xff] as u32;
    let b2 = SM4_SBOX[(x >> 8) as usize & 0xff] as u32;
    let b3 = SM4_SBOX[x as usize & 0xff] as u32;
    (b0 << 24) | (b1 << 16) | (b2 << 8) | b3
}

/// Round linear transform L: `b ^ rol(b,2) ^ rol(b,10) ^ rol(b,18) ^ rol(b,24)`.
pub const fn sm4_l(b: u32) -> u32 {
    b ^ b.rotate_left(2) ^ b.rotate_left(10) ^ b.rotate_left(18) ^ b.rotate_left(24)
}

/// Key-schedule linear transform L': `b ^ rol(b,13) ^ rol(b,23)`.
pub const fn sm4_l_prime(b: u32) -> u32 {
    b ^ b.rotate_left(13) ^ b.rotate_left(23)
}

/// One SM4 encryption round: `x0 ^ L(tau(x1 ^ x2 ^ x3 ^ rk))`.
pub const fn sm4_round(x0: u32, x1: u32, x2: u32, x3: u32, rk: u32) -> u32 {
    x0 ^ sm4_l(sm4_tau(x1 ^ x2 ^ x3 ^ rk))
}

/// Four 32-bit lanes of a 128-bit vector register, lane 0 in the low bits.
pub fn lanes(v: u128) -> [u32; 4] {
    [
        v as u32,
        (v >> 32) as u32,
        (v >> 64) as u32,
        (v >> 96) as u32,
    ]
}

/// Inverse of [`lanes`].
pub fn from_lanes(l: [u32; 4]) -> u128 {
    l[0] as u128 | ((l[1] as u128) << 32) | ((l[2] as u128) << 64) | ((l[3] as u128) << 96)
}

/// `SM4E Vd.4S, Vn.4S`: four SM4 rounds, one per lane.
///
/// The state `X[i..i+4]` sits in the lanes of `vd`, the round keys `rk[i..i+4]` in the
/// lanes of `vn`, and the result is `X[i+4..i+8]`. The rounds are sequential inside
/// the instruction, so lane `e+1` consumes the word lane `e` just produced — this is
/// what makes four rounds fit in one instruction.
pub fn sm4e(vd: u128, vn: u128) -> u128 {
    let x = lanes(vd);
    let rk = lanes(vn);
    let mut a = x[0];
    let mut b = x[1];
    let mut c = x[2];
    let mut d = x[3];
    let mut out = [0u32; 4];
    for (e, slot) in out.iter_mut().enumerate() {
        let n = sm4_round(a, b, c, d, rk[e]);
        *slot = n;
        a = b;
        b = c;
        c = d;
        d = n;
    }
    from_lanes(out)
}

/// SM4 key schedule: 16-byte key to the 32 round keys.
pub fn sm4_round_keys(key: [u32; 4]) -> [u32; 32] {
    let mut k = [
        key[0] ^ SM4_FK[0],
        key[1] ^ SM4_FK[1],
        key[2] ^ SM4_FK[2],
        key[3] ^ SM4_FK[3],
    ];
    let mut rk = [0u32; 32];
    for (i, slot) in rk.iter_mut().enumerate() {
        let t = k[1] ^ k[2] ^ k[3] ^ sm4_ck(i);
        let n = k[0] ^ sm4_l_prime(sm4_tau(t));
        *slot = n;
        k[0] = k[1];
        k[1] = k[2];
        k[2] = k[3];
        k[3] = n;
    }
    rk
}

/// One-shot SM4 block encryption written as a plain loop over [`sm4_round`].
///
/// This is the reference the `SM4E` path is compared against: it shares the round
/// function but not the vector-register layout, so a lane-packing mistake shows up as
/// a mismatch between the two.
pub fn sm4_encrypt_block(block: [u32; 4], rk: &[u32; 32]) -> [u32; 4] {
    let mut x = block;
    for key in rk.iter() {
        let n = sm4_round(x[0], x[1], x[2], x[3], *key);
        x[0] = x[1];
        x[1] = x[2];
        x[2] = x[3];
        x[3] = n;
    }
    // ciphertext is (X35, X34, X33, X32)
    [x[3], x[2], x[1], x[0]]
}

/// The same encryption driven through [`sm4e`], eight instructions for 32 rounds.
pub fn sm4_encrypt_block_via_sm4e(block: [u32; 4], rk: &[u32; 32]) -> [u32; 4] {
    let mut state = from_lanes(block);
    for chunk in rk.chunks_exact(4) {
        state = sm4e(state, from_lanes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    let x = lanes(state);
    [x[3], x[2], x[1], x[0]]
}

/// The same 32 round keys in decryption order.
///
/// SM4 decryption is the same round function driven by the schedule backwards; OpenSSL's
/// `ossl_sm4_decrypt` runs `SM4_RNDS(31, 30, 29, 28)` first and `SM4_RNDS(3, 2, 1, 0)`
/// last over a single key schedule, and its test decrypts the Example 2 ciphertext back
/// to the plaintext with that schedule. Keeping the reversal here, next to the schedule,
/// means the interpreter has one place to get the order right.
pub fn sm4_reverse_round_keys(rk: &[u32; 32]) -> [u32; 32] {
    let mut rev = [0u32; 32];
    for (i, slot) in rev.iter_mut().enumerate() {
        *slot = rk[31 - i];
    }
    rev
}

/// SM4 block decryption, as the reference loop over [`sm4_round`].
pub fn sm4_decrypt_block(block: [u32; 4], rk: &[u32; 32]) -> [u32; 4] {
    sm4_encrypt_block(block, &sm4_reverse_round_keys(rk))
}

/// SM4 block decryption driven through [`sm4e`] with the reversed schedule.
///
/// The instruction set has no `SM4D`: a guest decrypting loads the reversed round keys
/// into `vn` and issues the same `SM4E`, so this helper is the exact shape of the
/// interpreter's decryption path rather than a convenience wrapper.
pub fn sm4_decrypt_block_via_sm4e(block: [u32; 4], rk: &[u32; 32]) -> [u32; 4] {
    sm4_encrypt_block_via_sm4e(block, &sm4_reverse_round_keys(rk))
}

/// Parse a 16-byte block or key into big-endian words, the SM4 convention.
pub fn block_from_bytes(b: &[u8; 16]) -> [u32; 4] {
    [
        u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
        u32::from_be_bytes([b[8], b[9], b[10], b[11]]),
        u32::from_be_bytes([b[12], b[13], b[14], b[15]]),
    ]
}

/// Inverse of [`block_from_bytes`].
pub fn block_to_bytes(w: [u32; 4]) -> [u8; 16] {
    let mut o = [0u8; 16];
    for (i, v) in w.iter().enumerate() {
        o[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    o
}

/// Instructions in the SM3/SM4 group that are still not executed, with the reason.
///
/// Kept next to the implementation so the allowlist entry in the coverage test and the
/// code can be checked against each other instead of drifting apart.
pub const UNVERIFIED: &[(&str, &str)] = &[
    (
        "SM3SS1",
        "no published worked example of the SS1 boolean/add-rotate combination was obtained, \
         and the operand rotation direction is easy to get backwards; a wrong guess yields \
         valid-looking SM3 digests, so the instruction stays unimplemented",
    ),
    (
        "SM3TT1A",
        "message-expansion T-tables depend on the same unverified SS1 step; no exact vector",
    ),
    (
        "SM3TT1B",
        "message-expansion T-tables depend on the same unverified SS1 step; no exact vector",
    ),
    (
        "SM3TT2A",
        "message-expansion T-tables depend on the same unverified SS1 step; no exact vector",
    ),
    (
        "SM3TT2B",
        "message-expansion T-tables depend on the same unverified SS1 step; no exact vector",
    ),
    (
        "SM3PARTW1",
        "partial message expansion; only exercised together with SM3SS1/SM3TT",
    ),
    (
        "SM3PARTW2",
        "partial message expansion; only exercised together with SM3SS1/SM3TT",
    ),
    (
        "SM4EKEY",
        "computes four round keys per instruction; no published worked example of its \
         operand layout was obtained, and a wrong layout silently produces a wrong key \
         schedule, so only the software key schedule (verified against GB/T 32907 round \
         keys) is used",
    ),
];

/// True when `mnemonic` is an SM3/SM4 instruction that is known but not executed.
pub fn is_unverified(mnemonic: &str) -> bool {
    UNVERIFIED.iter().any(|(m, _)| *m == mnemonic)
}

/// Log line for an unimplemented SM3/SM4 instruction, for the stderr diagnostic marker.
pub fn unverified_log_line(mnemonic: &str) -> String {
    match UNVERIFIED.iter().find(|(m, _)| *m == mnemonic) {
        Some((m, why)) => format!("[cpu:sm-unsupported] {m}: {why}"),
        None => format!("[cpu:sm-unsupported] {mnemonic}: not an SM3/SM4 mnemonic"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GB/T 32907-2016 Example 1 key and plaintext.
    const GB_KEY: [u8; 16] = [
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32,
        0x10,
    ];
    /// GB/T 32907-2016 Example 1 ciphertext.
    const GB_CIPHER: [u8; 16] = [
        0x68, 0x1e, 0xdf, 0x34, 0xd2, 0x06, 0x96, 0x5e, 0x86, 0xb3, 0xe9, 0x4f, 0x53, 0x6e, 0x42,
        0x46,
    ];

    #[test]
    fn sbox_is_a_permutation_with_known_leading_entries() {
        // 0xd6, 0x90, 0xe9, 0xfe are the first four published S-box entries
        assert_eq!(&SM4_SBOX[..4], &[0xd6, 0x90, 0xe9, 0xfe]);
        let mut seen = [false; 256];
        for v in SM4_SBOX.iter() {
            assert!(!seen[*v as usize], "S-box value {v:#04x} repeats");
            seen[*v as usize] = true;
        }
        assert!(seen.iter().all(|s| *s), "S-box must cover all 256 bytes");
    }

    #[test]
    fn tau_substitutes_each_byte_independently() {
        assert_eq!(sm4_tau(0x0000_0000), 0xd6d6_d6d6);
        assert_eq!(sm4_tau(0x0123_4567), {
            let mut v = 0u32;
            for b in [0x01u8, 0x23, 0x45, 0x67] {
                v = (v << 8) | SM4_SBOX[b as usize] as u32;
            }
            v
        });
    }

    #[test]
    fn round_keys_match_published_key_schedule_values() {
        // First, second and last round keys published alongside GB/T 32907 Example 1.
        let rk = sm4_round_keys(block_from_bytes(&GB_KEY));
        assert_eq!(rk[0], 0xf121_86f9, "rk[0]");
        assert_eq!(rk[1], 0x4166_2b61, "rk[1]");
        assert_eq!(rk[31], 0x9124_a012, "rk[31]");
    }

    #[test]
    fn gb_example_1_round_function_path() {
        let rk = sm4_round_keys(block_from_bytes(&GB_KEY));
        let out = sm4_encrypt_block(block_from_bytes(&GB_KEY), &rk);
        assert_eq!(block_to_bytes(out), GB_CIPHER);
    }

    #[test]
    fn gb_example_1_decrypts_back_to_plaintext() {
        // Same schedule, reversed order: both paths must return the plaintext.
        let rk = sm4_round_keys(block_from_bytes(&GB_KEY));
        let cipher = block_from_bytes(&GB_CIPHER);
        assert_eq!(block_to_bytes(sm4_decrypt_block(cipher, &rk)), GB_KEY);
        assert_eq!(
            block_to_bytes(sm4_decrypt_block_via_sm4e(cipher, &rk)),
            GB_KEY
        );
    }

    #[test]
    fn reversing_the_schedule_twice_is_the_identity() {
        let rk = sm4_round_keys(block_from_bytes(&GB_KEY));
        let rev = sm4_reverse_round_keys(&rk);
        assert_eq!(rev[0], rk[31]);
        assert_eq!(rev[31], rk[0]);
        assert_eq!(sm4_reverse_round_keys(&rev), rk);
    }

    #[test]
    fn encrypt_then_decrypt_is_the_identity_over_many_blocks() {
        // Deterministic sweep, no RNG: sixteen plaintexts with mixed byte patterns, so
        // every byte value appears somewhere in the data path.
        let rk = sm4_round_keys(block_from_bytes(&GB_KEY));
        for n in 0..16u8 {
            let mut pt = [0u8; 16];
            for (i, b) in pt.iter_mut().enumerate() {
                *b = n
                    .wrapping_mul(0x11)
                    .wrapping_add((i as u8).wrapping_mul(0x1d));
            }
            let ct_loop = sm4_encrypt_block(block_from_bytes(&pt), &rk);
            let ct_sm4e = sm4_encrypt_block_via_sm4e(block_from_bytes(&pt), &rk);
            assert_eq!(ct_loop, ct_sm4e, "paths disagree on plaintext {n}");
            assert_eq!(
                block_to_bytes(sm4_decrypt_block(ct_loop, &rk)),
                pt,
                "loop round trip failed on plaintext {n}"
            );
            assert_eq!(
                block_to_bytes(sm4_decrypt_block_via_sm4e(ct_sm4e, &rk)),
                pt,
                "sm4e round trip failed on plaintext {n}"
            );
        }
    }

    #[test]
    fn gb_example_1_through_eight_sm4e_instructions() {
        let rk = sm4_round_keys(block_from_bytes(&GB_KEY));
        let out = sm4_encrypt_block_via_sm4e(block_from_bytes(&GB_KEY), &rk);
        assert_eq!(
            block_to_bytes(out),
            GB_CIPHER,
            "SM4E lane layout or the sequential four-round model is wrong"
        );
    }

    #[test]
    fn sm4e_advances_the_state_by_exactly_four_rounds() {
        // One SM4E from the initial state must equal the first four software rounds.
        let rk = sm4_round_keys(block_from_bytes(&GB_KEY));
        let block = block_from_bytes(&GB_KEY);
        let mut x = block;
        for key in rk.iter().take(4) {
            let n = sm4_round(x[0], x[1], x[2], x[3], *key);
            x = [x[1], x[2], x[3], n];
        }
        let one = lanes(sm4e(
            from_lanes(block),
            from_lanes([rk[0], rk[1], rk[2], rk[3]]),
        ));
        assert_eq!(one, x, "SM4E result must be X4..X7 in lanes 0..3");
    }

    #[test]
    fn sm4e_is_sequential_not_parallel_across_lanes() {
        // If all four lanes were computed from the untouched input, lane 1 would use the
        // original x2 for its third word instead of the freshly computed X4. Build both
        // answers and show the instruction matches the sequential one only.
        let rk = [0x1111_1111u32, 0x2222_2222, 0x3333_3333, 0x4444_4444];
        let x = [0x0123_4567u32, 0x89ab_cdef, 0xfedc_ba98, 0x7654_3210];
        let seq = {
            let (mut a, mut b, mut c, mut d) = (x[0], x[1], x[2], x[3]);
            let mut out = [0u32; 4];
            for (e, slot) in out.iter_mut().enumerate() {
                let n = sm4_round(a, b, c, d, rk[e]);
                *slot = n;
                a = b;
                b = c;
                c = d;
                d = n;
            }
            out
        };
        let par = [
            sm4_round(x[0], x[1], x[2], x[3], rk[0]),
            sm4_round(x[1], x[2], x[3], x[0], rk[1]),
            sm4_round(x[2], x[3], x[0], x[1], rk[2]),
            sm4_round(x[3], x[0], x[1], x[2], rk[3]),
        ];
        assert_ne!(seq, par, "test is only meaningful if the models differ");
        assert_eq!(lanes(sm4e(from_lanes(x), from_lanes(rk))), seq);
    }

    #[test]
    fn unverified_instructions_each_carry_a_reason() {
        assert!(UNVERIFIED.len() >= 8);
        for (mnemonic, why) in UNVERIFIED.iter() {
            assert!(
                mnemonic.starts_with("SM3") || mnemonic.starts_with("SM4"),
                "{mnemonic} is not an SM instruction"
            );
            assert!(why.len() > 40, "{mnemonic} needs a real reason");
        }
        assert!(is_unverified("SM4EKEY"));
        assert!(!is_unverified("SM4E"));
        let line = unverified_log_line("SM3SS1");
        assert!(line.starts_with("[cpu:sm-unsupported] SM3SS1: "), "{line}");
        assert!(unverified_log_line("SHAnotreal").contains("not an SM3/SM4 mnemonic"));
    }

    #[test]
    fn round_function_is_a_bijection_over_one_word() {
        // Sanity check that L and tau are wired in the documented order: flipping a bit in
        // the round key changes the round output, and the transform is not accidentally
        // the identity or a pure rotation.
        let a = sm4_round(
            0x0123_4567,
            0x89ab_cdef,
            0xfedc_ba98,
            0x7654_3210,
            0x0000_0000,
        );
        let b = sm4_round(
            0x0123_4567,
            0x89ab_cdef,
            0xfedc_ba98,
            0x7654_3210,
            0x0000_0001,
        );
        assert_ne!(a, b);
        assert_ne!(sm4_l(0x1234_5678), 0x1234_5678);
        assert_ne!(sm4_l_prime(0x1234_5678), sm4_l(0x1234_5678));
    }
}
