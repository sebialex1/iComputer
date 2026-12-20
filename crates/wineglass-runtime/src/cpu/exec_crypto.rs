//! Cryptographic extension instructions emitted by OpenSSL/zlib-style code
//! built for iOS: AES, SHA-1, SHA-256, SHA-3 helpers, PMULL and CRC32.
use super::CpuState;

const fn xtime(a: u8) -> u8 {
    (a << 1) ^ if a & 0x80 != 0 { 0x1b } else { 0 }
}
const fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    p
}
const fn build_sbox() -> [u8; 256] {
    // multiplicative inverse followed by the AES affine transform
    let mut s = [0u8; 256];
    let mut x = 0usize;
    while x < 256 {
        let mut inv = 0u8;
        if x != 0 {
            let mut y = 1usize;
            while y < 256 {
                if gmul(x as u8, y as u8) == 1 {
                    inv = y as u8;
                    break;
                }
                y += 1;
            }
        }
        let b = inv;
        s[x] = b ^ b.rotate_left(1) ^ b.rotate_left(2) ^ b.rotate_left(3) ^ b.rotate_left(4) ^ 0x63;
        x += 1;
    }
    s
}
const SBOX: [u8; 256] = build_sbox();
const fn build_inv() -> [u8; 256] {
    let mut r = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        r[SBOX[i] as usize] = i as u8;
        i += 1;
    }
    r
}
const INV_SBOX: [u8; 256] = build_inv();

fn mix_columns(s: &mut [u8; 16], inverse: bool) {
    let m: [u8; 4] = if inverse {
        [14, 11, 13, 9]
    } else {
        [2, 3, 1, 1]
    };
    for c in 0..4 {
        let col = [s[4 * c], s[4 * c + 1], s[4 * c + 2], s[4 * c + 3]];
        for r in 0..4 {
            let mut v = 0;
            for k in 0..4 {
                v ^= gmul(col[k], m[(4 + k - r) % 4]);
            }
            s[4 * c + r] = v;
        }
    }
}

fn ror(x: u32, n: u32) -> u32 {
    x.rotate_right(n)
}
fn words(v: u128) -> [u32; 4] {
    [
        v as u32,
        (v >> 32) as u32,
        (v >> 64) as u32,
        (v >> 96) as u32,
    ]
}
fn unwords(w: [u32; 4]) -> u128 {
    w.iter()
        .enumerate()
        .fold(0, |a, (i, &x)| a | (x as u128) << (32 * i))
}

fn crc32(mut crc: u32, data: u64, bytes: usize, poly: u32) -> u32 {
    for i in 0..bytes {
        crc ^= ((data >> (8 * i)) & 0xff) as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ poly
            } else {
                crc >> 1
            };
        }
    }
    crc
}

fn clmul64(a: u64, b: u64) -> u128 {
    let mut r = 0u128;
    for i in 0..64 {
        if b >> i & 1 != 0 {
            r ^= (a as u128) << i;
        }
    }
    r
}

impl CpuState {
    pub(super) fn exec_crypto(&mut self, w: u32) -> Option<()> {
        let (rd, rn, rm) = (
            (w & 31) as usize,
            ((w >> 5) & 31) as usize,
            ((w >> 16) & 31) as usize,
        );
        // AESE/AESD/AESMC/AESIMC
        if w & 0xffff_cc00 == 0x4e28_4800 {
            let op = (w >> 12) & 3;
            let mut s = self.get_q(rd).to_le_bytes();
            if op < 2 {
                let k = self.get_q(rn).to_le_bytes();
                for i in 0..16 {
                    s[i] ^= k[i];
                }
                let old = s;
                for i in 0..16 {
                    let (c, r) = (i / 4, i % 4);
                    let src = if op == 0 {
                        4 * ((c + r) % 4) + r
                    } else {
                        4 * ((c + 4 - r) % 4) + r
                    };
                    s[i] = if op == 0 {
                        SBOX[old[src] as usize]
                    } else {
                        INV_SBOX[old[src] as usize]
                    };
                }
            } else {
                let mut t = self.get_q(rn).to_le_bytes();
                mix_columns(&mut t, op == 3);
                s = t;
            }
            self.set_q(rd, u128::from_le_bytes(s));
            return Some(());
        }
        // SHA1C/P/M Qd, Sn, Vm.4S ; SHA1SU0 ; SHA256H/H2/SU1
        if w & 0xffe0_8c00 == 0x5e00_0000 {
            let op = (w >> 12) & 7;
            let d = self.get_q(rd);
            let n = self.get_q(rn);
            let m = self.get_q(rm);
            match op {
                0..=2 => {
                    let mut x = words(d);
                    let mut y = n as u32;
                    let wv = words(m);
                    for e in 0..4 {
                        let t = match op {
                            0 => (x[1] & x[2]) ^ (!x[1] & x[3]),
                            1 => x[1] ^ x[2] ^ x[3],
                            _ => (x[1] & x[2]) ^ (x[1] & x[3]) ^ (x[2] & x[3]),
                        };
                        y = y
                            .wrapping_add(x[0].rotate_left(5))
                            .wrapping_add(t)
                            .wrapping_add(wv[e]);
                        x[1] = x[1].rotate_left(30);
                        let out = x[3];
                        x = [y, x[0], x[1], x[2]];
                        y = out;
                    }
                    self.set_q(rd, unwords(x));
                }
                3 => {
                    // SHA1SU0
                    let t = (((n as u64) as u128) << 64) | (d >> 64);
                    self.set_q(rd, t ^ d ^ m);
                }
                4 | 5 => {
                    // SHA256H / SHA256H2
                    let (mut x, mut y) = if op == 4 {
                        (words(d), words(n))
                    } else {
                        (words(n), words(d))
                    };
                    let wv = words(m);
                    for e in 0..4 {
                        let chs = (y[0] & y[1]) ^ (!y[0] & y[2]);
                        let maj = (x[0] & x[1]) ^ (x[0] & x[2]) ^ (x[1] & x[2]);
                        let t = y[3]
                            .wrapping_add(ror(y[0], 6) ^ ror(y[0], 11) ^ ror(y[0], 25))
                            .wrapping_add(chs)
                            .wrapping_add(wv[e]);
                        x[3] = t.wrapping_add(x[3]);
                        y[3] = t
                            .wrapping_add(ror(x[0], 2) ^ ror(x[0], 13) ^ ror(x[0], 22))
                            .wrapping_add(maj);
                        // rotate the 256-bit Y:X left by 32 bits
                        let all = [x[0], x[1], x[2], x[3], y[0], y[1], y[2], y[3]];
                        let mut rot = [0u32; 8];
                        for i in 0..8 {
                            rot[(i + 1) % 8] = all[i];
                        }
                        x = [rot[0], rot[1], rot[2], rot[3]];
                        y = [rot[4], rot[5], rot[6], rot[7]];
                    }
                    self.set_q(rd, unwords(if op == 4 { x } else { y }));
                }
                6 => {
                    // SHA256SU1
                    let dv = words(d);
                    let nv = words(n);
                    let mv = words(m);
                    let t0 = [nv[1], nv[2], nv[3], mv[0]];
                    let sig1 = |e: u32| ror(e, 17) ^ ror(e, 19) ^ (e >> 10);
                    let mut r = [0u32; 4];
                    r[0] = sig1(mv[2]).wrapping_add(dv[0]).wrapping_add(t0[0]);
                    r[1] = sig1(mv[3]).wrapping_add(dv[1]).wrapping_add(t0[1]);
                    r[2] = sig1(r[0]).wrapping_add(dv[2]).wrapping_add(t0[2]);
                    r[3] = sig1(r[1]).wrapping_add(dv[3]).wrapping_add(t0[3]);
                    self.set_q(rd, unwords(r));
                }
                _ => return None,
            }
            return Some(());
        }
        // SHA1H Sd,Sn ; SHA1SU1 ; SHA256SU0
        if w & 0xffff_cc00 == 0x5e28_0800 {
            let n = self.get_q(rn);
            match (w >> 12) & 3 {
                0 => self.set_q(rd, u128::from((n as u32).rotate_left(30))),
                1 => {
                    let d = self.get_q(rd);
                    let t = words(d ^ (n >> 32));
                    let r = [
                        t[0].rotate_left(1),
                        t[1].rotate_left(1),
                        t[2].rotate_left(1),
                        t[3].rotate_left(1) ^ t[0].rotate_left(2),
                    ];
                    self.set_q(rd, unwords(r));
                }
                2 => {
                    let d = self.get_q(rd);
                    let dv = words(d);
                    let nv = words(n);
                    let t = [dv[1], dv[2], dv[3], nv[0]];
                    let mut r = [0u32; 4];
                    for e in 0..4 {
                        let x = t[e];
                        r[e] = dv[e].wrapping_add(ror(x, 7) ^ ror(x, 18) ^ (x >> 3));
                    }
                    self.set_q(rd, unwords(r));
                }
                _ => return None,
            }
            return Some(());
        }
        // PMULL / PMULL2 (1q <- 1d/2d)
        if w & 0xbfe0_fc00 == 0x0ee0_e000 {
            let (a, b) = if w & (1 << 30) != 0 {
                ((self.get_q(rn) >> 64) as u64, (self.get_q(rm) >> 64) as u64)
            } else {
                (self.get_q(rn) as u64, self.get_q(rm) as u64)
            };
            self.set_q(rd, clmul64(a, b));
            return Some(());
        }
        // CRC32{B,H,W,X} / CRC32C{B,H,W,X}
        if w & 0x7fe0_e000 == 0x1ac0_4000 {
            let sz = (w >> 10) & 3;
            if (w >> 31) != u32::from(sz == 3) {
                return None;
            }
            let poly = if w & (1 << 12) != 0 {
                0x82f6_3b78
            } else {
                0xedb8_8320
            };
            let r = crc32(
                self.read((w >> 5) & 31) as u32,
                self.read((w >> 16) & 31),
                1 << sz,
                poly,
            );
            self.write(w & 31, u64::from(r));
            return Some(());
        }
        // EOR3 / BCAX / RAX1 / XAR
        if w & 0xffc0_8000 == 0xce00_0000 {
            let ra = ((w >> 10) & 31) as usize;
            let (n, m, a) = (self.get_q(rn), self.get_q(rm), self.get_q(ra));
            let r = if w & (1 << 21) == 0 {
                n ^ m ^ a
            } else {
                n ^ (m & !a)
            };
            self.set_q(rd, r);
            return Some(());
        }
        if w & 0xffe0_fc00 == 0xce60_8c00 {
            let (n, m) = (self.get_q(rn), self.get_q(rm));
            let lo = (n as u64) ^ (m as u64).rotate_left(1);
            let hi = ((n >> 64) as u64) ^ ((m >> 64) as u64).rotate_left(1);
            self.set_q(rd, lo as u128 | (hi as u128) << 64);
            return Some(());
        }
        if w & 0xffe0_0000 == 0xce80_0000 {
            let sh = (w >> 10) & 63;
            let x = self.get_q(rn) ^ self.get_q(rm);
            let lo = (x as u64).rotate_right(sh);
            let hi = ((x >> 64) as u64).rotate_right(sh);
            self.set_q(rd, lo as u128 | (hi as u128) << 64);
            return Some(());
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::exec_extra::testkit::*;

    #[test]
    fn exec_crypto_aes_fips197_round1() {
        let mut m = machine();
        let state: [u8; 16] = [
            0x32, 0x43, 0xf6, 0xa8, 0x88, 0x5a, 0x30, 0x8d, 0x31, 0x31, 0x98, 0xa2, 0xe0, 0x37,
            0x07, 0x34,
        ];
        let key: [u8; 16] = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        set_q(&mut m, 0, b16(state));
        set_q(&mut m, 1, b16(key));
        run(&mut m, 0x4e28_4820); // aese v0.16b, v1.16b
        let sr = [
            0xd4, 0xbf, 0x5d, 0x30, 0xe0, 0xb4, 0x52, 0xae, 0xb8, 0x41, 0x11, 0xf1, 0x1e, 0x27,
            0x98, 0xe5,
        ];
        assert_eq!(q(&m, 0), b16(sr));
        run(&mut m, 0x4e28_6800); // aesmc v0.16b, v0.16b
        let mc = [
            0x04, 0x66, 0x81, 0xe5, 0xe0, 0xcb, 0x19, 0x9a, 0x48, 0xf8, 0xd3, 0x7a, 0x28, 0x06,
            0x26, 0x4c,
        ];
        assert_eq!(q(&m, 0), b16(mc));
        run(&mut m, 0x4e28_7800); // aesimc v0.16b, v0.16b
        assert_eq!(q(&m, 0), b16(sr));
    }

    #[test]
    fn exec_crypto_crc32_check_value() {
        let mut m = machine();
        let mut crc = 0xffff_ffffu64;
        for b in b"123456789" {
            m.cpu.x[0] = crc;
            m.cpu.x[1] = u64::from(*b);
            run(&mut m, 0x1ac1_4000); // crc32b w0, w0, w1
            crc = m.cpu.x[0];
        }
        assert_eq!(crc as u32 ^ 0xffff_ffff, 0xcbf4_3926);
        let mut crc = 0xffff_ffffu64;
        for b in b"123456789" {
            m.cpu.x[0] = crc;
            m.cpu.x[1] = u64::from(*b);
            run(&mut m, 0x1ac1_5000); // crc32cb w0, w0, w1
            crc = m.cpu.x[0];
        }
        assert_eq!(crc as u32 ^ 0xffff_ffff, 0xe306_9283);
    }

    #[test]
    fn exec_crypto_pmull_1q() {
        let mut m = machine();
        set_q(&mut m, 1, d2([0b11, 0]));
        set_q(&mut m, 2, d2([0b101, 0]));
        run(&mut m, 0x0ee2_e020); // pmull v0.1q, v1.1d, v2.1d
        assert_eq!(q(&m, 0), 0b1111); // (x+1)(x^2+1) = x^3+x^2+x+1
        set_q(&mut m, 1, d2([0, 1 << 63]));
        set_q(&mut m, 2, d2([0, 2]));
        run(&mut m, 0x4ee2_e020); // pmull2
        assert_eq!(q(&m, 0), 1u128 << 64);
    }
}
