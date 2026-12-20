//! AdvSIMD load/store single structure: LD1..LD4 / ST1..ST4 to one lane and
//! LD1R..LD4R, with optional post-index.
use super::{ExecError, Machine};

impl Machine {
    pub(super) fn exec_structs(&mut self, w: u32) -> Option<Result<(), ExecError>> {
        if w & 0xbf00_0000 != 0x0d00_0000 {
            return None;
        }
        let load = w & (1 << 22) != 0;
        let r = (w >> 21) & 1;
        let opcode = (w >> 13) & 7;
        let s = (w >> 12) & 1;
        let size = (w >> 10) & 3;
        let q = (w >> 30) & 1;
        let selem = (((opcode & 1) << 1) | r) as usize + 1;
        let rt = (w & 31) as usize;
        let ebytes: usize;
        let mut lane = 0usize;
        let mut replicate = false;
        match opcode >> 1 {
            0 => {
                ebytes = 1;
                lane = ((q << 3) | (s << 2) | size) as usize;
            }
            1 => {
                if size & 1 != 0 {
                    return None;
                }
                ebytes = 2;
                lane = ((q << 2) | (s << 1) | (size >> 1)) as usize;
            }
            2 => {
                if size == 0 {
                    ebytes = 4;
                    lane = ((q << 1) | s) as usize;
                } else if size == 1 && s == 0 {
                    ebytes = 8;
                    lane = q as usize;
                } else {
                    return None;
                }
            }
            _ => {
                // LDnR: load only, S must be 0.
                if !load || s != 0 {
                    return None;
                }
                ebytes = 1 << size;
                replicate = true;
            }
        }
        let rn = (w >> 5) & 31;
        let addr = self.cpu.read_sp(rn);
        let result = (|| -> Result<(), ExecError> {
            for i in 0..selem {
                let reg = (rt + i) & 31;
                let at = addr.wrapping_add((i * ebytes) as u64);
                if replicate {
                    let v = self.memory.read_scalar(at, ebytes)? as u128;
                    let bits = ebytes * 8;
                    let total = if q == 1 { 128 } else { 64 };
                    let mut out = 0u128;
                    for sh in (0..total).step_by(bits) {
                        out |= v << sh;
                    }
                    self.cpu.set_q(reg, out);
                } else if load {
                    let v = self.memory.read_scalar(at, ebytes)? as u128;
                    let sh = lane * ebytes * 8;
                    let mask = ((1u128 << (ebytes * 8)) - 1) << sh;
                    let old = self.cpu.get_q(reg);
                    self.cpu.set_q(reg, (old & !mask) | (v << sh));
                } else {
                    let v = self.cpu.get_q(reg).to_le_bytes();
                    self.memory
                        .write_bytes(at, &v[lane * ebytes..(lane + 1) * ebytes])?;
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            return Some(Err(e));
        }
        if w & (1 << 23) != 0 {
            let rm = (w >> 16) & 31;
            let inc = if rm == 31 {
                (selem * ebytes) as u64
            } else {
                self.cpu.read(rm)
            };
            self.cpu.write_sp(rn, addr.wrapping_add(inc));
        }
        Some(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::exec_extra::testkit::*;
    const A: u64 = 0x10_0200;

    #[test]
    fn ld2_lane_s1_replaces_only_that_lane_of_both_registers() {
        let mut m = machine();
        m.memory.write_bytes(A, &[1, 0, 0, 0, 2, 0, 0, 0]).unwrap();
        m.cpu.x[0] = A;
        set_q(&mut m, 0, s4([10, 11, 12, 13]));
        set_q(&mut m, 1, s4([20, 21, 22, 23]));
        run(&mut m, 0x0d60_9000); // LD2 {V0.S, V1.S}[1], [X0]
        assert_eq!(q(&m, 0), s4([10, 1, 12, 13]));
        assert_eq!(q(&m, 1), s4([20, 2, 22, 23]));
        assert_eq!(m.cpu.x[0], A);
    }

    #[test]
    fn ld4_lane_and_st2_lane_d1() {
        let mut m = machine();
        let data: Vec<u8> = (1..=16).collect();
        m.memory.write_bytes(A, &data).unwrap();
        m.cpu.x[0] = A;
        run(&mut m, 0x0d60_b000 | 1 << 12); // LD4 {V0.S..V3.S}[1] (S=1 -> lane 1)
        assert_eq!(q(&m, 0) >> 32 & 0xffff_ffff, 0x0403_0201);
        assert_eq!(q(&m, 3) >> 32 & 0xffff_ffff, 0x100f_0e0d);
        // ST2 {V0.D, V1.D}[1], [X0] -> upper halves of v0 then v1
        set_q(&mut m, 0, d2([1, 0x1111]));
        set_q(&mut m, 1, d2([2, 0x2222]));
        m.cpu.x[0] = A + 0x40;
        run(&mut m, 0x4d20_8400); // st2 {v0.d, v1.d}[1], [x0]
        assert_eq!(m.memory.read_u64(A + 0x40).unwrap(), 0x1111);
        assert_eq!(m.memory.read_u64(A + 0x48).unwrap(), 0x2222);
    }

    #[test]
    fn ldnr_replicates_and_post_index_advances() {
        let mut m = machine();
        m.memory
            .write_bytes(A, &[1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0])
            .unwrap();
        m.cpu.x[0] = A;
        run(&mut m, 0x4d40_e800); // LD3R {V0.4S, V1.4S, V2.4S}, [X0]
        assert_eq!(q(&m, 0), s4([1; 4]));
        assert_eq!(q(&m, 1), s4([2; 4]));
        assert_eq!(q(&m, 2), s4([3; 4]));
        m.cpu.x[0] = A;
        m.memory
            .write_bytes(
                A,
                &[
                    0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0, 0, 0, 0, 0, 0,
                ],
            )
            .unwrap();
        run(&mut m, 0x4d60_ec00); // LD4R {V0.2D..V3.2D}, [X0]: needs 32 bytes
        assert_eq!(q(&m, 0), d2([0x8877_6655_4433_2211; 2]));
        // LD2R {V0.4S,V1.4S},[X0] post-indexed by 8 (immediate form, Rm=31).
        m.cpu.x[0] = A;
        run(&mut m, 0x4dff_c800); // ld2r {v0.4s, v1.4s}, [x0], #8
        assert_eq!(m.cpu.x[0], A + 8);
    }
}
