//! AdvSIMD integer encodings the legacy decoder lacks: three-same, three
//! different, two-register misc, across lanes, shifts by immediate,
//! by-element, scalar variants, SMOV/FMOV(top half), dot product and RDM.
//!
//! Lane arithmetic is done in i128 and narrowed explicitly, so saturation and
//! rounding follow the Arm ARM pseudocode rather than host-integer quirks.
use super::CpuState;

#[inline]
fn mask(bits: usize) -> u128 {
    if bits >= 128 {
        u128::MAX
    } else {
        (1u128 << bits) - 1
    }
}
#[inline]
fn get(v: u128, i: usize, bits: usize) -> u128 {
    (v >> (i * bits)) & mask(bits)
}
#[inline]
fn sx(x: u128, bits: usize) -> i128 {
    ((x << (128 - bits)) as i128) >> (128 - bits)
}
#[inline]
fn sat_s(x: i128, bits: usize) -> i128 {
    let hi = (1i128 << (bits - 1)) - 1;
    x.clamp(-hi - 1, hi)
}
#[inline]
fn sat_u(x: i128, bits: usize) -> i128 {
    x.clamp(0, (1i128 << bits) - 1)
}
#[inline]
fn trunc(x: i128, bits: usize) -> u128 {
    (x as u128) & mask(bits)
}

/// Value of lane `x` interpreted as signed/unsigned.
#[inline]
fn val(x: u128, bits: usize, signed: bool) -> i128 {
    if signed {
        sx(x, bits)
    } else {
        x as i128
    }
}

/// Variable shift used by SSHL/USHL/SRSHL/URSHL/SQSHL/UQSHL/SQRSHL/UQRSHL
/// and the immediate forms (`sh` > 0 left, < 0 right).
fn shift_lane(x: i128, sh: i32, bits: usize, round: bool, sat: bool, signed: bool) -> u128 {
    let r: i128 = if sh >= 0 {
        if x == 0 {
            0
        } else if sh >= 64 {
            if sat {
                if x > 0 {
                    i128::MAX / 2
                } else {
                    i128::MIN / 2
                }
            } else {
                0
            }
        } else {
            x << sh
        }
    } else {
        let s = ((-sh) as u32).min(120);
        if round {
            (x + (1i128 << (s - 1))) >> s
        } else {
            x >> s
        }
    };
    if sat {
        let r = if signed {
            sat_s(r, bits)
        } else {
            sat_u(r, bits)
        };
        trunc(r, bits)
    } else {
        trunc(r, bits)
    }
}

fn poly_mul8(a: u8, b: u8) -> u8 {
    let mut r = 0u8;
    for i in 0..8 {
        if b >> i & 1 != 0 {
            r ^= a << i;
        }
    }
    r
}

impl CpuState {
    pub(super) fn exec_neon_int(&mut self, w: u32) -> Option<()> {
        self.neon_three_same(w)
            .or_else(|| self.neon_three_diff(w))
            .or_else(|| self.neon_two_reg(w))
            .or_else(|| self.neon_across(w))
            .or_else(|| self.neon_shift_imm(w))
            .or_else(|| self.neon_by_element(w))
            .or_else(|| self.neon_three_same_extra(w))
            .or_else(|| self.neon_copy_extra(w))
            .or_else(|| self.neon_scalar_dmull(w))
            .or_else(|| self.neon_movi_msl(w))
    }

    /// SQDMULL/SQDMLAL/SQDMLSL scalar (h->s, s->d).
    fn neon_scalar_dmull(&mut self, w: u32) -> Option<()> {
        if w & 0xff20_0c00 != 0x5e20_0000 {
            return None;
        }
        let size = ((w >> 22) & 3) as usize;
        let op = (w >> 12) & 15;
        if !matches!(op, 9 | 11 | 13) || size == 0 || size == 3 {
            return None;
        }
        let (rd, rn, rm) = (
            (w & 31) as usize,
            ((w >> 5) & 31) as usize,
            ((w >> 16) & 31) as usize,
        );
        let e = 8 << size;
        let wide = 2 * e;
        let a = val(get(self.get_q(rn), 0, e), e, true);
        let b = val(get(self.get_q(rm), 0, e), e, true);
        let acc = val(get(self.get_q(rd), 0, wide), wide, true);
        let p = sat_s(2 * a * b, wide);
        let r = match op {
            9 => sat_s(acc + p, wide),
            11 => sat_s(acc - p, wide),
            _ => p,
        };
        self.set_q(rd, trunc(r, wide));
        Some(())
    }

    /// MOVI/MVNI with the shifting-ones (MSL) forms, cmode 110x.
    fn neon_movi_msl(&mut self, w: u32) -> Option<()> {
        if w & 0x9ff8_0400 != 0x0f00_0400 || (w >> 12) & 14 != 12 {
            return None;
        }
        let q = (w >> 30) & 1 != 0;
        let inv = (w >> 29) & 1 != 0;
        let imm = (((w >> 16) & 7) << 5) | ((w >> 5) & 31);
        let sh = if (w >> 12) & 1 == 0 { 8 } else { 16 };
        let mut v = (imm << sh) | ((1u32 << sh) - 1);
        if inv {
            v = !v;
        }
        let lane = v as u128;
        let full = lane | lane << 32 | lane << 64 | lane << 96;
        self.put_vec((w & 31) as usize, full, q);
        Some(())
    }

    fn put_vec(&mut self, d: usize, v: u128, q: bool) {
        self.set_q(d, if q { v } else { v & mask(64) });
    }

    // ---- three registers, same type -------------------------------------
    fn neon_three_same(&mut self, w: u32) -> Option<()> {
        let scalar = w & 0xdf20_0400 == 0x5e20_0400;
        if !scalar && w & 0x9f20_0400 != 0x0e20_0400 {
            return None;
        }
        let u = (w >> 29) & 1 != 0;
        let size = ((w >> 22) & 3) as usize;
        let op = (w >> 11) & 31;
        let q = !scalar && (w >> 30) & 1 != 0;
        if op >= 24 || op == 3 {
            return None;
        }
        let bits = 8 << size;
        if scalar {
            let ok = match op {
                1 | 5 | 9 | 11 => true,
                6 | 7 | 8 | 10 | 16 | 17 => size == 3,
                22 => size == 1 || size == 2,
                _ => false,
            };
            if !ok {
                return None;
            }
        } else {
            if size == 3 && !q {
                return None;
            }
            let ok = match op {
                0 | 2 | 4 | 12 | 13 | 14 | 15 | 20 | 21 | 18 => size != 3,
                19 => size != 3 && (!u || size == 0),
                22 => size == 1 || size == 2,
                23 => !u,
                _ => true,
            };
            if !ok {
                return None;
            }
        }
        let (rd, rn, rm) = (
            (w & 31) as usize,
            ((w >> 5) & 31) as usize,
            ((w >> 16) & 31) as usize,
        );
        let (n, m, d) = (self.get_q(rn), self.get_q(rm), self.get_q(rd));
        let lanes = if scalar { 1 } else { (64 << q as usize) / bits };
        let mut out = 0u128;
        if matches!(op, 20 | 21 | 23) {
            // Pairwise: concatenate (m:n) and combine adjacent elements.
            let cat = |i: usize| {
                if i < lanes {
                    get(n, i, bits)
                } else {
                    get(m, i - lanes, bits)
                }
            };
            for i in 0..lanes {
                let (a, b) = (cat(2 * i), cat(2 * i + 1));
                let (x, y) = (val(a, bits, !u), val(b, bits, !u));
                let r = match op {
                    20 => x.max(y),
                    21 => x.min(y),
                    _ => x + y,
                };
                out |= trunc(r, bits) << (i * bits);
            }
            self.put_vec(rd, out, q);
            return Some(());
        }
        for i in 0..lanes {
            let (a, b, c) = (get(n, i, bits), get(m, i, bits), get(d, i, bits));
            let sg = if op == 22 { true } else { !u };
            let (x, y) = (val(a, bits, sg), val(b, bits, sg));
            let sh = (b & 0xff) as u8 as i8 as i32;
            let r: u128 = match op {
                0 => trunc((x + y) >> 1, bits),
                1 => trunc(
                    if u {
                        sat_u(x + y, bits)
                    } else {
                        sat_s(x + y, bits)
                    },
                    bits,
                ),
                2 => trunc((x + y + 1) >> 1, bits),
                4 => trunc((x - y) >> 1, bits),
                5 => trunc(
                    if u {
                        sat_u(x - y, bits)
                    } else {
                        sat_s(x - y, bits)
                    },
                    bits,
                ),
                6 => {
                    if x > y {
                        mask(bits)
                    } else {
                        0
                    }
                }
                7 => {
                    if x >= y {
                        mask(bits)
                    } else {
                        0
                    }
                }
                8 => shift_lane(x, sh, bits, false, false, !u),
                9 => shift_lane(x, sh, bits, false, true, !u),
                10 => shift_lane(x, sh, bits, true, false, !u),
                11 => shift_lane(x, sh, bits, true, true, !u),
                12 => trunc(x.max(y), bits),
                13 => trunc(x.min(y), bits),
                14 => trunc((x - y).abs(), bits),
                15 => trunc(c as i128 + (x - y).abs(), bits),
                16 => {
                    if u {
                        trunc(a as i128 - b as i128, bits)
                    } else {
                        trunc(a as i128 + b as i128, bits)
                    }
                }
                17 => {
                    let t = if u { a == b } else { a & b != 0 };
                    if t {
                        mask(bits)
                    } else {
                        0
                    }
                }
                18 => {
                    let p = (a * b) & mask(bits);
                    if u {
                        c.wrapping_sub(p) & mask(bits)
                    } else {
                        c.wrapping_add(p) & mask(bits)
                    }
                }
                19 => {
                    if u {
                        poly_mul8(a as u8, b as u8) as u128
                    } else {
                        (a * b) & mask(bits)
                    }
                }
                _ => {
                    // 22: SQDMULH / SQRDMULH
                    let mut p = 2 * x * y;
                    if u {
                        p += 1i128 << (bits - 1);
                    }
                    trunc(sat_s(p >> bits, bits), bits)
                }
            };
            out |= r << (i * bits);
        }
        self.put_vec(rd, out, q);
        Some(())
    }

    // ---- three registers, different types ---------------------------------
    fn neon_three_diff(&mut self, w: u32) -> Option<()> {
        if w & 0x9f20_0c00 != 0x0e20_0000 {
            return None;
        }
        let u = (w >> 29) & 1 != 0;
        let size = ((w >> 22) & 3) as usize;
        let op = (w >> 12) & 15;
        let q = (w >> 30) & 1 != 0;
        if size == 3 || op > 14 || (op == 14 && (u || size != 0)) {
            if !(op == 14 && !u && size == 3) {
                return None;
            }
            return None; // PMULL .1q handled in exec_crypto
        }
        if (matches!(op, 9 | 11 | 13)) && (u || size == 0) {
            return None;
        }
        let (rd, rn, rm) = (
            (w & 31) as usize,
            ((w >> 5) & 31) as usize,
            ((w >> 16) & 31) as usize,
        );
        let (n, m, d) = (self.get_q(rn), self.get_q(rm), self.get_q(rd));
        let e = 8 << size; // narrow element width
        let wide = 2 * e;
        let lanes = 64 / e;
        let half = if q { 64 } else { 0 };
        let signed = !u;
        let narrow = |v: u128, i: usize| val(get(v >> half, i, e), e, signed);
        let widel = |v: u128, i: usize| val(get(v, i, wide), wide, signed);
        let mut out = 0u128;
        if op == 4 || op == 6 {
            // ADDHN/SUBHN (+R): wide sources, narrow result in low/high half.
            for i in 0..lanes {
                let (a, b) = (get(n, i, wide) as i128, get(m, i, wide) as i128);
                let mut r = if op == 4 { a + b } else { a - b };
                if u {
                    r += 1i128 << (e - 1);
                }
                out |= trunc(r >> e, e) << (i * e);
            }
            let result = if q { (d & mask(64)) | (out << 64) } else { out };
            self.set_q(rd, result);
            return Some(());
        }
        if op == 14 {
            // PMULL 8b -> 8h.
            for i in 0..lanes {
                let (a, b) = (get(n >> half, i, 8) as u16, get(m >> half, i, 8) as u16);
                let mut r = 0u16;
                for k in 0..8 {
                    if b >> k & 1 != 0 {
                        r ^= a << k;
                    }
                }
                out |= (r as u128) << (i * 16);
            }
            self.set_q(rd, out);
            return Some(());
        }
        for i in 0..lanes {
            let acc = get(d, i, wide);
            let accs = val(acc, wide, true);
            let r: u128 = match op {
                0 => trunc(narrow(n, i) + narrow(m, i), wide),
                1 => trunc(widel(n, i) + narrow(m, i), wide),
                2 => trunc(narrow(n, i) - narrow(m, i), wide),
                3 => trunc(widel(n, i) - narrow(m, i), wide),
                5 => trunc(acc as i128 + (narrow(n, i) - narrow(m, i)).abs(), wide),
                7 => trunc((narrow(n, i) - narrow(m, i)).abs(), wide),
                8 => trunc(acc as i128 + narrow(n, i) * narrow(m, i), wide),
                10 => trunc(acc as i128 - narrow(n, i) * narrow(m, i), wide),
                12 => trunc(narrow(n, i) * narrow(m, i), wide),
                9 => trunc(
                    sat_s(accs + sat_s(2 * narrow(n, i) * narrow(m, i), wide), wide),
                    wide,
                ),
                11 => trunc(
                    sat_s(accs - sat_s(2 * narrow(n, i) * narrow(m, i), wide), wide),
                    wide,
                ),
                _ => trunc(sat_s(2 * narrow(n, i) * narrow(m, i), wide), wide), // 13
            };
            out |= r << (i * wide);
        }
        self.set_q(rd, out);
        Some(())
    }

    // ---- two-register miscellaneous -----------------------------------------
    fn neon_two_reg(&mut self, w: u32) -> Option<()> {
        let scalar = w & 0xdf3e_0c00 == 0x5e20_0800;
        if !scalar && w & 0x9f3e_0c00 != 0x0e20_0800 {
            return None;
        }
        let u = (w >> 29) & 1 != 0;
        let size = ((w >> 22) & 3) as usize;
        let op = (w >> 12) & 31;
        let q = !scalar && (w >> 30) & 1 != 0;
        let (rd, rn) = ((w & 31) as usize, ((w >> 5) & 31) as usize);
        let (n, d) = (self.get_q(rn), self.get_q(rd));
        let bits = 8 << size;
        match op {
            // SADDLP/UADDLP, SADALP/UADALP
            2 | 6 => {
                if size == 3 || scalar {
                    return None;
                }
                let lanes = (64 << q as usize) / (2 * bits);
                let mut out = 0u128;
                for i in 0..lanes {
                    let s =
                        val(get(n, 2 * i, bits), bits, !u) + val(get(n, 2 * i + 1, bits), bits, !u);
                    let acc = if op == 6 {
                        get(d, i, 2 * bits) as i128
                    } else {
                        0
                    };
                    out |= trunc(s + acc, 2 * bits) << (i * 2 * bits);
                }
                self.put_vec(rd, out, q);
            }
            // SUQADD / USQADD
            3 => {
                if scalar && false {
                    return None;
                }
                if !scalar && size == 3 && !q {
                    return None;
                }
                let lanes = if scalar { 1 } else { (64 << q as usize) / bits };
                let mut out = 0u128;
                for i in 0..lanes {
                    let (a, c) = (get(d, i, bits), get(n, i, bits));
                    let r = if u {
                        // USQADD: unsigned accumulator + signed addend, unsigned sat.
                        sat_u(a as i128 + sx(c, bits), bits)
                    } else {
                        sat_s(sx(a, bits) + c as i128, bits)
                    };
                    out |= trunc(r, bits) << (i * bits);
                }
                self.put_vec(rd, out, q);
            }
            // CLS / CLZ
            4 => {
                if scalar || size == 3 {
                    return None;
                }
                let lanes = (64 << q as usize) / bits;
                let mut out = 0u128;
                for i in 0..lanes {
                    let a = get(n, i, bits);
                    let r = if u {
                        (a << (128 - bits)).leading_zeros().min(bits as u32) as u128
                    } else {
                        let sv = sx(a, bits);
                        let v = (if sv < 0 { !sv } else { sv }) as u128 & mask(bits);
                        (v.leading_zeros() - (128 - bits as u32) - 1) as u128
                    };
                    out |= r << (i * bits);
                }
                self.put_vec(rd, out, q);
            }
            // SQABS / SQNEG
            7 => {
                if !scalar && size == 3 && !q {
                    return None;
                }
                let lanes = if scalar { 1 } else { (64 << q as usize) / bits };
                let mut out = 0u128;
                for i in 0..lanes {
                    let s = sx(get(n, i, bits), bits);
                    let r = if u { -s } else { s.abs() };
                    out |= trunc(sat_s(r, bits), bits) << (i * bits);
                }
                self.put_vec(rd, out, q);
            }
            // compares against zero, ABS, NEG
            8..=11 => {
                if !scalar && size == 3 && !q {
                    return None;
                }
                if scalar && size != 3 {
                    return None;
                }
                let lanes = if scalar { 1 } else { (64 << q as usize) / bits };
                let mut out = 0u128;
                for i in 0..lanes {
                    let a = get(n, i, bits);
                    let s = sx(a, bits);
                    let t = |c: bool| if c { mask(bits) } else { 0 };
                    let r = match (op, u) {
                        (8, false) => t(s > 0),
                        (8, true) => t(s >= 0),
                        (9, false) => t(s == 0),
                        (9, true) => t(s <= 0),
                        (10, false) => t(s < 0),
                        (10, true) => return None,
                        (11, false) => trunc(s.abs(), bits),
                        _ => trunc(-s, bits),
                    };
                    out |= r << (i * bits);
                }
                self.put_vec(rd, out, q);
            }
            // XTN/SQXTUN, SQXTN/UQXTN: narrow into low (or upper if Q) half.
            0x12 | 0x14 => {
                if size == 3 {
                    return None;
                }
                let wide = 2 * bits;
                let lanes = if scalar { 1 } else { 64 / bits };
                let mut out = 0u128;
                for i in 0..lanes {
                    let a = get(n, i, wide);
                    let r = match (op, u) {
                        (0x12, false) => a & mask(bits),
                        (0x12, true) => trunc(sat_u(sx(a, wide), bits), bits),
                        (_, false) => trunc(sat_s(sx(a, wide), bits), bits),
                        (_, true) => trunc(sat_u(a as i128, bits), bits),
                    };
                    out |= r << (i * bits);
                }
                if scalar {
                    if op == 0x12 && !u {
                        return None;
                    }
                    self.set_q(rd, out);
                } else if q {
                    self.set_q(rd, (d & mask(64)) | (out << 64));
                } else {
                    self.set_q(rd, out);
                }
            }
            // SHLL/SHLL2: shift left by element size, widening.
            0x13 => {
                if !u || scalar || size == 3 {
                    return None;
                }
                let lanes = 64 / bits;
                let half = if q { 64 } else { 0 };
                let mut out = 0u128;
                for i in 0..lanes {
                    out |= (get(n >> half, i, bits) << bits) << (i * 2 * bits);
                }
                self.set_q(rd, out);
            }
            _ => return None,
        }
        Some(())
    }

    // ---- across lanes ---------------------------------------------------------
    fn neon_across(&mut self, w: u32) -> Option<()> {
        if w & 0x9f3e_0c00 != 0x0e30_0800 || (w >> 12) & 31 != 3 {
            return None;
        }
        // SADDLV / UADDLV
        let u = (w >> 29) & 1 != 0;
        let size = ((w >> 22) & 3) as usize;
        let q = (w >> 30) & 1 != 0;
        if size == 3 || (size == 2 && !q) {
            return None;
        }
        let bits = 8 << size;
        let lanes = (64 << q as usize) / bits;
        let n = self.get_q(((w >> 5) & 31) as usize);
        let mut sum = 0i128;
        for i in 0..lanes {
            sum += val(get(n, i, bits), bits, !u);
        }
        self.set_q((w & 31) as usize, trunc(sum, 2 * bits));
        Some(())
    }

    // ---- shifts by immediate ----------------------------------------------------
    fn neon_shift_imm(&mut self, w: u32) -> Option<()> {
        let scalar = w & 0xdf80_0400 == 0x5f00_0400;
        if !scalar && w & 0x9f80_0400 != 0x0f00_0400 {
            return None;
        }
        let immh = (w >> 19) & 15;
        if immh == 0 {
            return None;
        }
        let u = (w >> 29) & 1 != 0;
        let op = (w >> 11) & 31;
        let q = !scalar && (w >> 30) & 1 != 0;
        let immhb = (w >> 16) & 0x7f;
        let (rd, rn) = ((w & 31) as usize, ((w >> 5) & 31) as usize);
        let (n, d) = (self.get_q(rn), self.get_q(rd));
        let hi = 31 - immh.leading_zeros(); // 0..=3
        let bits = 8usize << hi;
        let right = (2 * bits as u32 - immhb) as i32;
        let left = (immhb - bits as u32) as i32;
        let lanes = if scalar { 1 } else { (64 << q as usize) / bits };
        let mut out = 0u128;
        match op {
            0 | 2 | 4 | 6 | 8 | 10 | 12 | 14 => {
                if !scalar && bits == 64 && !q {
                    return None;
                }
                if scalar && bits != 64 && !(op == 14 || op == 12) {
                    return None;
                }
                if op == 8 && !u || op == 12 && !u {
                    return None;
                }
                for i in 0..lanes {
                    let a = get(n, i, bits);
                    let c = get(d, i, bits);
                    let x = val(a, bits, !u);
                    let r = match op {
                        0 => shift_lane(x, -right, bits, false, false, !u),
                        2 => trunc(
                            c as i128
                                + val(shift_lane(x, -right, bits, false, false, !u), bits, !u),
                            bits,
                        ),
                        4 => shift_lane(x, -right, bits, true, false, !u),
                        6 => trunc(
                            c as i128 + val(shift_lane(x, -right, bits, true, false, !u), bits, !u),
                            bits,
                        ),
                        8 => {
                            // SRI: keep top `right` bits of the destination.
                            let keep = if right as usize >= bits {
                                mask(bits)
                            } else {
                                !(mask(bits) >> right) & mask(bits)
                            };
                            let sh = if right as usize >= bits {
                                0
                            } else {
                                a >> right
                            };
                            (c & keep) | sh
                        }
                        10 => {
                            if u {
                                // SLI: keep low `left` bits of the destination.
                                let keep = mask(left as usize);
                                ((a << left) & mask(bits)) | (c & keep)
                            } else {
                                (a << left) & mask(bits)
                            }
                        }
                        12 => trunc(sat_u(sx(a, bits) << left, bits), bits), // SQSHLU
                        _ => shift_lane(x, left, bits, false, true, !u),     // SQSHL/UQSHL
                    };
                    out |= r << (i * bits);
                }
                self.put_vec(rd, out, q);
                Some(())
            }
            // narrowing right shifts
            16..=19 => {
                if hi == 3 {
                    return None;
                }
                let wide = 2 * bits;
                let round = op & 1 != 0;
                let lanes = if scalar { 1 } else { 64 / bits };
                let sh = (2 * bits as u32 - immhb) as i32;
                if op >= 18 && scalar == false && false {
                    return None;
                }
                for i in 0..lanes {
                    let a = get(n, i, wide);
                    let r = match (op, u) {
                        (16 | 17, false) => {
                            // SHRN / RSHRN
                            shift_lane(a as i128, -sh, bits, round, false, false)
                        }
                        (16 | 17, true) => {
                            // SQSHRUN / SQRSHRUN: signed source, unsigned saturation
                            let v = shift_lane_wide(sx(a, wide), sh, round);
                            trunc(sat_u(v, bits), bits)
                        }
                        (_, false) => {
                            trunc(sat_s(shift_lane_wide(sx(a, wide), sh, round), bits), bits)
                        }
                        (_, true) => {
                            trunc(sat_u(shift_lane_wide(a as i128, sh, round), bits), bits)
                        }
                    };
                    out |= r << (i * bits);
                }
                if scalar {
                    if op < 18 && !u {
                        return None;
                    }
                    self.set_q(rd, out);
                } else if q {
                    self.set_q(rd, (d & mask(64)) | (out << 64));
                } else {
                    self.set_q(rd, out);
                }
                Some(())
            }
            // SSHLL / USHLL
            20 => {
                if scalar || hi == 3 {
                    return None;
                }
                let half = if q { 64 } else { 0 };
                let lanes = 64 / bits;
                let sh = (immhb - bits as u32) as i32;
                for i in 0..lanes {
                    let x = val(get(n >> half, i, bits), bits, !u);
                    out |= trunc(x << sh, 2 * bits) << (i * 2 * bits);
                }
                self.set_q(rd, out);
                Some(())
            }
            _ => None,
        }
    }

    // ---- vector x indexed element -----------------------------------------------
    fn neon_by_element(&mut self, w: u32) -> Option<()> {
        let scalar = w & 0xdf00_0400 == 0x5f00_0000;
        if !scalar && w & 0x9f00_0400 != 0x0f00_0000 {
            return None;
        }
        let u = (w >> 29) & 1 != 0;
        let size = ((w >> 22) & 3) as usize;
        let op = (w >> 12) & 15;
        let q = !scalar && (w >> 30) & 1 != 0;
        let (l, m, h) = ((w >> 21) & 1, (w >> 20) & 1, (w >> 11) & 1);
        let (idx, rm) = match size {
            1 => ((h << 2 | l << 1 | m) as usize, ((w >> 16) & 15) as usize),
            2 => ((h << 1 | l) as usize, ((w >> 16) & 31) as usize),
            _ => return None,
        };
        let bits = 8 << size;
        let (rd, rn) = ((w & 31) as usize, ((w >> 5) & 31) as usize);
        let (n, d) = (self.get_q(rn), self.get_q(rd));
        let e = get(self.get_q(rm), idx, bits);
        let es = sx(e, bits);
        match op {
            // MLA/MLS/MUL, SQDMULH, SQRDMULH, SQRDMLAH/SQRDMLSH
            0 | 4 | 8 | 12 | 13 | 15 => {
                if (op == 0 || op == 4) && (!u || scalar) {
                    return None;
                }
                if op == 8 && (u || scalar) {
                    return None;
                }
                if (op == 12 || op == 15) && u == (op == 12) {
                    return None;
                }
                let lanes = if scalar { 1 } else { (64 << q as usize) / bits };
                let mut out = 0u128;
                for i in 0..lanes {
                    let a = get(n, i, bits);
                    let c = get(d, i, bits);
                    let r = match (op, u) {
                        (0, _) => c.wrapping_add(a * e) & mask(bits),
                        (4, _) => c.wrapping_sub(a * e) & mask(bits),
                        (8, _) => (a * e) & mask(bits),
                        (12, _) => trunc(sat_s((2 * sx(a, bits) * es) >> bits, bits), bits),
                        (13, false) => trunc(
                            sat_s((2 * sx(a, bits) * es + (1i128 << (bits - 1))) >> bits, bits),
                            bits,
                        ),
                        (13, true) => {
                            let p = (sx(c, bits) << bits)
                                + 2 * sx(a, bits) * es
                                + (1i128 << (bits - 1));
                            trunc(sat_s(p >> bits, bits), bits)
                        }
                        _ => {
                            let p = (sx(c, bits) << bits) - 2 * sx(a, bits) * es
                                + (1i128 << (bits - 1));
                            trunc(sat_s(p >> bits, bits), bits)
                        }
                    };
                    out |= r << (i * bits);
                }
                self.put_vec(rd, out, q);
                Some(())
            }
            // SDOT / UDOT by element: 4 x 8-bit groups against one 32-bit group.
            14 if size == 2 && !scalar => {
                let lanes = if q { 4 } else { 2 };
                let group = get(self.get_q(rm), idx, 32);
                let mut out = 0u128;
                for i in 0..lanes {
                    let mut acc = sx(get(d, i, 32), 32);
                    for k in 0..4 {
                        acc += val(get(n, 4 * i + k, 8), 8, !u) * val(get(group, k, 8), 8, !u);
                    }
                    out |= trunc(acc, 32) << (32 * i);
                }
                self.put_vec(rd, out, q);
                Some(())
            }
            // widening multiply(-accumulate) by element
            2 | 6 | 10 | 3 | 7 | 11 => {
                if scalar && !matches!(op, 3 | 7 | 11) {
                    return None;
                }
                if matches!(op, 3 | 7 | 11) && u {
                    return None;
                }
                let lanes = if scalar { 1 } else { 64 / bits };
                let half = if q { 64 } else { 0 };
                let wide = 2 * bits;
                let mut out = 0u128;
                let ev = val(e, bits, !u);
                for i in 0..lanes {
                    let a = val(get(n >> half, i, bits), bits, !u);
                    let acc = get(d, i, wide);
                    let accs = sx(acc, wide);
                    let r = match op {
                        2 => trunc(acc as i128 + a * ev, wide),
                        6 => trunc(acc as i128 - a * ev, wide),
                        10 => trunc(a * ev, wide),
                        3 => trunc(sat_s(accs + sat_s(2 * a * es, wide), wide), wide),
                        7 => trunc(sat_s(accs - sat_s(2 * a * es, wide), wide), wide),
                        _ => trunc(sat_s(2 * a * es, wide), wide),
                    };
                    out |= r << (i * wide);
                }
                if scalar {
                    self.set_q(rd, out);
                } else {
                    self.set_q(rd, out);
                }
                Some(())
            }
            _ => None,
        }
    }

    // ---- three-same "extra" class: SQRDMLAH/SQRDMLSH, SDOT/UDOT --------------------
    fn neon_three_same_extra(&mut self, w: u32) -> Option<()> {
        // 0 Q U 01110 size 0 Rm 1 opcode(4) 1 Rn Rd
        if w & 0x9f20_8400 != 0x0e00_8400 && w & 0xdf20_8400 != 0x5e00_8400 {
            return None;
        }
        let scalar = w & 0xdf20_8400 == 0x5e00_8400;
        let u = (w >> 29) & 1 != 0;
        let size = ((w >> 22) & 3) as usize;
        let op = (w >> 11) & 15;
        let q = !scalar && (w >> 30) & 1 != 0;
        let (rd, rn, rm) = (
            (w & 31) as usize,
            ((w >> 5) & 31) as usize,
            ((w >> 16) & 31) as usize,
        );
        let (n, m, d) = (self.get_q(rn), self.get_q(rm), self.get_q(rd));
        match (u, op) {
            (true, 0) | (true, 1) => {
                // SQRDMLAH (0) / SQRDMLSH (1)
                if size != 1 && size != 2 {
                    return None;
                }
                let bits = 8 << size;
                let lanes = if scalar { 1 } else { (64 << q as usize) / bits };
                let mut out = 0u128;
                for i in 0..lanes {
                    let (a, b, c) = (
                        sx(get(n, i, bits), bits),
                        sx(get(m, i, bits), bits),
                        sx(get(d, i, bits), bits),
                    );
                    let p = (c << bits)
                        + if op == 0 { 2 * a * b } else { -2 * a * b }
                        + (1i128 << (bits - 1));
                    out |= trunc(sat_s(p >> bits, bits), bits) << (i * bits);
                }
                self.put_vec(rd, out, q);
                Some(())
            }
            (_, 2) if !scalar && size == 2 => {
                // SDOT/UDOT (vector)
                let lanes = if q { 4 } else { 2 };
                let mut out = 0u128;
                for i in 0..lanes {
                    let mut acc = sx(get(d, i, 32), 32);
                    for k in 0..4 {
                        acc += val(get(n, 4 * i + k, 8), 8, !u) * val(get(m, 4 * i + k, 8), 8, !u);
                    }
                    out |= trunc(acc, 32) << (32 * i);
                }
                self.put_vec(rd, out, q);
                Some(())
            }
            _ => None,
        }
    }

    // ---- copy class extras: SMOV; FMOV Vd.D[1]/Xd,Vn.D[1] ------------------------
    fn neon_copy_extra(&mut self, w: u32) -> Option<()> {
        // SMOV Wd/Xd, Vn.<T>[idx]: 0 Q 001110000 imm5 0 0101 1 Rn Rd
        if w & 0xbfe0_fc00 == 0x0e00_2c00 {
            let q = (w >> 30) & 1 != 0;
            let imm5 = (w >> 16) & 31;
            let n = self.get_q(((w >> 5) & 31) as usize);
            let (bits, idx) = if imm5 & 1 != 0 {
                (8, imm5 >> 1)
            } else if imm5 & 2 != 0 {
                (16, imm5 >> 2)
            } else if imm5 & 4 != 0 && q {
                (32, imm5 >> 3)
            } else {
                return None;
            };
            let s = sx(get(n, idx as usize, bits), bits);
            self.write(w & 31, if q { s as u64 } else { s as u32 as u64 });
            return Some(());
        }
        // FMOV Vd.D[1], Xn / FMOV Xd, Vn.D[1]
        if w & 0xffff_fc00 == 0x9eaf_0000 {
            let rd = (w & 31) as usize;
            let v = self.read((w >> 5) & 31);
            self.fp_hi[rd] = v;
            return Some(());
        }
        if w & 0xffff_fc00 == 0x9eae_0000 {
            let v = self.fp_hi[((w >> 5) & 31) as usize];
            self.write(w & 31, v);
            return Some(());
        }
        None
    }
}

/// Right shift with optional rounding used by the narrowing shifts.
fn shift_lane_wide(x: i128, sh: i32, round: bool) -> i128 {
    let s = (sh as u32).min(120);
    if round {
        (x + (1i128 << (s - 1))) >> s
    } else {
        x >> s
    }
}
