//! Tiny AArch64 interpreter subset — enough for the phase-1 hello fixture
//! and small hand-written test programs. This is a spike, not Dynarmic:
//! see docs/ARCHITECTURE.md for the documented migration path.

use crate::memory::{GuestMemory, MemoryError};
use crate::stubs::{ResolvedImport, StubOutcome, StubRegistry};
use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecError {
    Memory(MemoryError),
    UnknownImport {
        name: String,
        library: Option<String>,
        call_site: u64,
    },
    UnsupportedInstruction {
        pc: u64,
        word: u32,
    },
    StepLimit {
        max_steps: u64,
    },
    BadPc {
        pc: u64,
    },
}
impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory(e) => write!(f, "{e}"),
            Self::UnknownImport { name, library, call_site } => write!(
                f,
                "unknown import '{name}'{} called from 0x{call_site:x}: no stub registered (phase 1 fails loudly, see docs/COMPATIBILITY.md)",
                library.as_ref().map(|l| format!(" (from {l})")).unwrap_or_default()
            ),
            Self::UnsupportedInstruction { pc, word } => {
                write!(f, "unsupported AArch64 instruction 0x{word:08x} at pc=0x{pc:x} (interpreter subset; Dynarmic migration documented)")
            }
            Self::StepLimit { max_steps } => write!(f, "step limit {max_steps} exceeded (possible guest infinite loop)"),
            Self::BadPc { pc } => write!(f, "guest pc reached unmapped/sentinel address 0x{pc:x}"),
        }
    }
}
impl std::error::Error for ExecError {}
impl From<MemoryError> for ExecError {
    fn from(e: MemoryError) -> Self {
        Self::Memory(e)
    }
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub exit_code: i64,
    pub steps: u64,
    pub stdout: String,
    pub stub_log: Vec<crate::stubs::StubCall>,
    pub missing_imports: Vec<String>,
}

#[derive(Debug, Default, Clone)]
pub struct CpuState {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v: bool,
}
impl CpuState {
    pub fn new(pc: u64, sp: u64) -> Self {
        let mut s = Self::default();
        s.pc = pc;
        s.sp = sp;
        s
    }
    fn read(&self, n: u32) -> u64 {
        if n == 31 {
            0
        } else {
            self.x[n as usize]
        }
    }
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
    fn set_flags_sub(&mut self, a: u64, b: u64, r: u64, width: u32) {
        let mask: u64 = if width == 64 { u64::MAX } else { 0xFFFF_FFFF };
        let a = a & mask;
        let b = b & mask;
        let r = r & mask;
        self.z = r == 0;
        self.n = (r >> (width - 1)) & 1 == 1;
        self.c = a >= b;
        let sign_a = (a >> (width - 1)) & 1;
        let sign_b = (b >> (width - 1)) & 1;
        let sign_r = (r >> (width - 1)) & 1;
        self.v = sign_a != sign_b && sign_r != sign_a;
    }
    fn cond(&self, cond: u32) -> bool {
        match cond & 0xF {
            0x0 => self.z,                      // EQ
            0x1 => !self.z,                     // NE
            0x2 => self.c && !self.z,           // CS/HS
            0x3 => !self.c,                     // CC/LO
            0x4 => self.n,                      // MI
            0x5 => !self.n,                     // PL
            0x6 => self.v,                      // VS
            0x7 => !self.v,                     // VC
            0x8 => !self.z && self.n == self.v, // HI
            0x9 => self.z || self.n != self.v,  // LS
            0xA => self.n == self.v,            // GE
            0xB => self.n != self.v,            // LT
            0xC => !self.z && self.n == self.v, // GT (same calc as HI for our purposes)
            0xD => self.z || self.n != self.v,  // LE
            0xE => true,                        // AL
            _ => true,
        }
    }
}

pub const EXIT_SENTINEL: u64 = 0x7FFF_FFF0;

pub struct Machine {
    pub cpu: CpuState,
    pub memory: GuestMemory,
    pub stubs: StubRegistry,
    stub_map: BTreeMap<u64, ResolvedImport>,
    pub steps: u64,
}

impl Machine {
    pub fn new(
        cpu: CpuState,
        memory: GuestMemory,
        stubs: StubRegistry,
        resolved: Vec<ResolvedImport>,
    ) -> Self {
        let stub_map = resolved.into_iter().map(|r| (r.stub_addr, r)).collect();
        Self {
            cpu,
            memory,
            stubs,
            stub_map,
            steps: 0,
        }
    }

    pub fn stub_for_addr(&self, addr: u64) -> Option<&ResolvedImport> {
        self.stub_map.get(&addr)
    }

    pub fn run(&mut self, max_steps: u64) -> Result<RunOutcome, ExecError> {
        loop {
            if let Some(code) = self.step()? {
                let missing: Vec<String> = self
                    .stub_map
                    .values()
                    .filter(|r| !r.known)
                    .map(|r| r.name.clone())
                    .collect();
                return Ok(RunOutcome {
                    exit_code: code,
                    steps: self.steps,
                    stdout: String::from_utf8_lossy(&self.stubs.stdout).into_owned(),
                    stub_log: self.stubs.log.clone(),
                    missing_imports: missing,
                });
            }
            if self.steps >= max_steps {
                return Err(ExecError::StepLimit { max_steps });
            }
        }
    }

    /// Returns Some(exit_code) when the guest exits, None to continue.
    fn step(&mut self) -> Result<Option<i64>, ExecError> {
        let pc = self.cpu.pc;
        if pc == EXIT_SENTINEL {
            return Ok(Some(self.cpu.x[0] as i64));
        }
        if let Some(res) = self.stub_for_addr(pc).cloned() {
            let call_site = self.cpu.x[30];
            let args: [u64; 8] = self.cpu.x[0..8].try_into().unwrap();
            match self
                .stubs
                .dispatch(&res.name, args, call_site, pc, &mut self.memory)
            {
                Some(StubOutcome::Return(v)) => {
                    self.cpu.x[0] = v;
                    self.cpu.pc = call_site;
                    return Ok(None);
                }
                Some(StubOutcome::Exit(code)) => return Ok(Some(code)),
                None => {
                    return Err(ExecError::UnknownImport {
                        name: res.name.clone(),
                        library: res.library.clone(),
                        call_site,
                    });
                }
            }
        }
        let word = self.memory.read_u32(pc)?;
        self.steps += 1;
        let next = pc.wrapping_add(4);
        self.cpu.pc = next;
        self.execute(word, pc, next)?;
        Ok(None)
    }

    fn execute(&mut self, w: u32, pc: u64, next: u64) -> Result<(), ExecError> {
        // NOP
        if w == 0xD503_201F {
            return Ok(());
        }
        // SVC
        if (w & 0xFFE0_001F) == 0xD400_0001 {
            let imm = (w >> 5) & 0xFFFF;
            // Darwin convention: SVC #0x80 with syscall number in x16 (BSD class in low bits).
            let num = self.cpu.x[16] & 0xFFFF_FFFF;
            eprintln!(
                "[wineglass:svc] svc #{imm:#x} x16={num} (x0={:#x}) at pc=0x{pc:x}",
                self.cpu.x[0]
            );
            if num == 4 || imm == 0x80 {
                // Treat as BSD write(1, x1, x2) best-effort.
                let (fd, buf, len) = (self.cpu.x[0], self.cpu.x[1], self.cpu.x[2] as usize);
                if fd == 1 || fd == 2 {
                    if let Ok(bytes) = self.memory.read_bytes(buf, len) {
                        self.stubs.stdout.extend_from_slice(&bytes);
                        self.cpu.x[0] = len as u64;
                    }
                }
            }
            return Ok(());
        }
        // RET / BR / BLR
        if (w & 0xFFFF_FC1F) == 0xD65F_0000 {
            let rn = (w >> 5) & 0x1F;
            self.cpu.pc = if rn == 30 {
                self.cpu.x[30]
            } else {
                self.cpu.read(rn)
            };
            return Ok(());
        }
        if (w & 0xFFFF_FC1F) == 0xD61F_0000 {
            let rn = (w >> 5) & 0x1F;
            self.cpu.pc = self.cpu.read(rn);
            return Ok(());
        }
        if (w & 0xFFFF_FC1F) == 0xD63F_0000 {
            let rn = (w >> 5) & 0x1F;
            self.cpu.x[30] = next;
            self.cpu.pc = self.cpu.read(rn);
            return Ok(());
        }
        // B / BL
        if (w & 0x7C00_0000) == 0x1400_0000 {
            let link = (w >> 31) & 1 == 1;
            let imm = sign_extend((w & 0x03FF_FFFF) as i64, 26) << 2;
            if link {
                self.cpu.x[30] = next;
            }
            self.cpu.pc = pc.wrapping_add(imm as u64);
            return Ok(());
        }
        // B.cond
        if (w & 0xFF00_0010) == 0x5400_0000 {
            let imm = sign_extend(((w >> 5) & 0x7_FFFF) as i64, 19) << 2;
            if self.cpu.cond(w & 0xF) {
                self.cpu.pc = pc.wrapping_add(imm as u64);
            }
            return Ok(());
        }
        // CBZ / CBNZ
        if (w & 0x7E00_0000) == 0x3400_0000 {
            let sf = (w >> 31) & 1;
            let nz = (w >> 24) & 1 == 1;
            let rt = w & 0x1F;
            let v = self.cpu.read(rt);
            let is_zero = if sf == 1 { v == 0 } else { (v as u32) == 0 };
            if is_zero != nz {
                let imm = sign_extend(((w >> 5) & 0x7_FFFF) as i64, 19) << 2;
                self.cpu.pc = pc.wrapping_add(imm as u64);
            }
            return Ok(());
        }
        // ADRP / ADR
        if (w & 0x9F00_0000) == 0x9000_0000 || (w & 0x9F00_0000) == 0x1000_0000 {
            let op = (w >> 31) & 1;
            let immlo = ((w >> 29) & 0x3) as i64;
            let immhi = sign_extend(((w >> 5) & 0x7_FFFF) as i64, 19);
            let imm = (immhi << 2) | immlo;
            let rd = w & 0x1F;
            let base = if op == 1 { pc & !0xFFF } else { pc };
            let shift = if op == 1 { 12 } else { 0 };
            self.cpu.write(rd, base.wrapping_add((imm << shift) as u64));
            return Ok(());
        }
        // MOV wide: MOVN/MOVZ/MOVK (bits 28..23 = 100101)
        if ((w >> 23) & 0x3F) == 0b100_101 {
            let opc = (w >> 29) & 0x3;
            let hw = ((w >> 21) & 0x3) as u32;
            let imm16 = ((w >> 5) & 0xFFFF) as u64;
            let rd = w & 0x1F;
            let sf = (w >> 31) & 1;
            let shift = hw * 16;
            let cur = self.cpu.read(rd);
            let val = match opc {
                0b00 => !(imm16 << shift),                                // MOVN
                0b10 => imm16 << shift,                                   // MOVZ
                0b11 => (cur & !(0xFFFFu64 << shift)) | (imm16 << shift), // MOVK
                _ => return Err(ExecError::UnsupportedInstruction { pc, word: w }),
            };
            self.cpu
                .write(rd, if sf == 1 { val } else { (val as u32) as u64 });
            return Ok(());
        }
        // ADD/SUB immediate (bits 28..24 = 10001)
        if ((w >> 24) & 0x1F) == 0x11 {
            let sf = (w >> 31) & 1;
            let sub = (w >> 30) & 1 == 1;
            let setflags = (w >> 29) & 1 == 1;
            let sh = (w >> 22) & 1;
            let mut imm = ((w >> 10) & 0xFFF) as u64;
            if sh == 1 {
                imm <<= 12;
            }
            let rn = (w >> 5) & 0x1F;
            let rd = w & 0x1F;
            let a = self.cpu.read_sp(rn);
            let (r, flags_a, flags_b) = if sub {
                (a.wrapping_sub(imm), a, imm)
            } else {
                (a.wrapping_add(imm), a, (!imm).wrapping_add(1))
            };
            let _ = flags_b;
            if setflags {
                let width = if sf == 1 { 64 } else { 32 };
                if sub {
                    self.cpu.set_flags_sub(a, imm, r, width);
                } else {
                    // carry for ADD: b' = ~imm+1 trick approximated via u128 full sum
                    let full = (a as u128) + (imm as u128);
                    self.cpu.c = if sf == 1 {
                        full > u64::MAX as u128
                    } else {
                        full > u32::MAX as u128
                    };
                    let rr = if sf == 1 { r } else { (r as u32) as u64 };
                    self.cpu.z = (rr & if sf == 1 { u64::MAX } else { 0xFFFF_FFFF }) == 0;
                    self.cpu.n = (rr >> (if sf == 1 { 63 } else { 31 })) & 1 == 1;
                    self.cpu.v = false;
                    let _ = flags_a;
                }
            }
            self.cpu
                .write_sp(rd, if sf == 1 { r } else { (r as u32) as u64 });
            return Ok(());
        }
        // ADD/SUB shifted register (bits 28..24 = 01011)
        if ((w >> 24) & 0x1F) == 0x0B {
            let sf = (w >> 31) & 1;
            let sub = (w >> 30) & 1 == 1;
            let setflags = (w >> 29) & 1 == 1;
            let shift_ty = (w >> 22) & 0x3;
            let rm = (w >> 16) & 0x1F;
            let imm6 = (w >> 10) & 0x3F;
            let rn = (w >> 5) & 0x1F;
            let rd = w & 0x1F;
            let b_raw = self.cpu.read(rm);
            let b = match shift_ty {
                0 => b_raw << imm6,
                1 => b_raw >> imm6,
                2 => ((b_raw as i64) >> imm6) as u64,
                3 => b_raw.rotate_right(imm6),
                _ => unreachable!(),
            };
            let a = self.cpu.read(rn);
            let r = if sub {
                a.wrapping_sub(b)
            } else {
                a.wrapping_add(b)
            };
            if setflags {
                let width = if sf == 1 { 64 } else { 32 };
                if sub {
                    self.cpu.set_flags_sub(a, b, r, width);
                } else {
                    self.cpu.z = (r & if sf == 1 { u64::MAX } else { 0xFFFF_FFFF }) == 0;
                    self.cpu.n = (r >> (if sf == 1 { 63 } else { 31 })) & 1 == 1;
                }
            }
            self.cpu
                .write(rd, if sf == 1 { r } else { (r as u32) as u64 });
            return Ok(());
        }
        // ORR shifted register (MOV reg alias): bits 28..24 = 01010, opc=01
        if ((w >> 24) & 0x1F) == 0x0A && ((w >> 29) & 0x3) == 0b01 {
            let sf = (w >> 31) & 1;
            let rm = (w >> 16) & 0x1F;
            let imm6 = (w >> 10) & 0x3F;
            let shift_ty = (w >> 22) & 0x3;
            let rn = (w >> 5) & 0x1F;
            let rd = w & 0x1F;
            let b_raw = self.cpu.read(rm);
            let b = match shift_ty {
                0 => b_raw << imm6,
                1 => b_raw >> imm6,
                2 => ((b_raw as i64) >> imm6) as u64,
                _ => b_raw.rotate_right(imm6),
            };
            let r = self.cpu.read(rn) | b;
            // rn == 31 (XZR) with ORR is the MOV (register) alias.
            self.cpu
                .write(rd, if sf == 1 { r } else { (r as u32) as u64 });
            return Ok(());
        }
        // LDR/STR unsigned immediate: bits 29..24 = 111001, V=0
        if ((w >> 24) & 0x3F) == 0x39 && ((w >> 26) & 1) == 0 {
            let size_bits = (w >> 30) & 0x3;
            let load = ((w >> 22) & 1) == 1;
            let imm12 = ((w >> 10) & 0xFFF) as u64;
            let rn = (w >> 5) & 0x1F;
            let rt = w & 0x1F;
            let addr = self.cpu.read_sp(rn).wrapping_add(imm12 << size_bits);
            let width_bytes = 1usize << size_bits;
            if load {
                let bytes = self.memory.read_bytes(addr, width_bytes)?;
                let mut v: u64 = 0;
                for (i, b) in bytes.iter().enumerate() {
                    v |= (*b as u64) << (8 * i);
                }
                self.cpu.write(rt, v);
            } else {
                let v = self.cpu.read(rt);
                let bytes: Vec<u8> = (0..width_bytes).map(|i| (v >> (8 * i)) as u8).collect();
                self.memory.write_bytes(addr, &bytes)?;
            }
            return Ok(());
        }
        // STP / LDP (pair): bits 29..25 = 10100
        if ((w >> 25) & 0x1F) == 0b10100 {
            let opc = (w >> 30) & 0x3; // 00 = 32-bit, 10 = 64-bit
            let mode = (w >> 23) & 0x3; // 01 post, 11 pre, 00 offset (bit24..23)
            let load = ((w >> 22) & 1) == 1;
            let imm7 = sign_extend(((w >> 15) & 0x7F) as i64, 7);
            let rt2 = (w >> 10) & 0x1F;
            let rn = (w >> 5) & 0x1F;
            let rt = w & 0x1F;
            let scale: i64 = if opc == 0b10 { 8 } else { 4 };
            let offset = imm7 * scale;
            let base = self.cpu.read_sp(rn);
            let addr = match mode {
                0b01 | 0b11 => {
                    if mode == 0b11 {
                        base.wrapping_add(offset as u64)
                    } else {
                        base
                    }
                }
                _ => base.wrapping_add(offset as u64),
            };
            if load {
                let v1 = self.read_pair(addr, scale)?;
                let v2 = self.read_pair(addr.wrapping_add(scale as u64), scale)?;
                self.cpu.write(rt, v1);
                self.cpu.write(rt2, v2);
                if mode == 0b01 {
                    self.cpu.write_sp(rn, base.wrapping_add(offset as u64));
                } else if mode == 0b11 {
                    self.cpu.write_sp(rn, addr);
                }
            } else {
                let v1 = self.cpu.read(rt);
                let v2 = self.cpu.read(rt2);
                self.write_pair(addr, scale, v1)?;
                self.write_pair(addr.wrapping_add(scale as u64), scale, v2)?;
                if mode == 0b01 {
                    self.cpu.write_sp(rn, base.wrapping_add(offset as u64));
                } else if mode == 0b11 {
                    self.cpu.write_sp(rn, addr);
                }
            }
            return Ok(());
        }
        // LDR literal (64/32): 00 011000 imm19 Rt
        if (w & 0x3F00_0000) == 0x1800_0000 {
            let opc = (w >> 30) & 0x3;
            let imm19 = sign_extend(((w >> 5) & 0x7_FFFF) as i64, 19) << 2;
            let rt = w & 0x1F;
            let addr = pc.wrapping_add(imm19 as u64);
            let v = if opc == 0b01 {
                self.memory.read_u32(addr)? as u64
            } else {
                self.memory.read_u64(addr)?
            };
            self.cpu.write(rt, v);
            return Ok(());
        }

        Err(ExecError::UnsupportedInstruction { pc, word: w })
    }

    fn read_pair(&self, addr: u64, scale: i64) -> Result<u64, ExecError> {
        if scale == 8 {
            Ok(self.memory.read_u64(addr)?)
        } else {
            Ok(self.memory.read_u32(addr)? as u64)
        }
    }
    fn write_pair(&mut self, addr: u64, scale: i64, v: u64) -> Result<(), ExecError> {
        if scale == 8 {
            self.memory.write_u64(addr, v)?;
        } else {
            self.memory.write_u32(addr, v as u32)?;
        }
        Ok(())
    }
}

fn sign_extend(v: i64, bits: u32) -> i64 {
    let shift = 64 - bits;
    (v << shift) >> shift
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stubs::StubRegistry;

    fn machine_with_code(code: &[u32], base: u64) -> Machine {
        let mut mem = GuestMemory::new();
        mem.map_region(base, 0x10000);
        mem.map_region(0x7FFF_0000, 0x1_0000);
        let mut bytes = Vec::new();
        for c in code {
            bytes.extend_from_slice(&c.to_le_bytes());
        }
        mem.write_bytes(base, &bytes).unwrap();
        let mut cpu = CpuState::new(base, 0x7FFF_F000);
        cpu.x[30] = EXIT_SENTINEL;
        Machine::new(cpu, mem, StubRegistry::with_builtins(), vec![])
    }

    #[test]
    fn mov_and_ret_exit_code() {
        // mov x0, #42 ; ret
        let m = machine_with_code(&[0xD280_0540, 0xD65F_03C0], 0x1_0000_4000);
        let mut m = m;
        let out = m.run(1000).unwrap();
        assert_eq!(out.exit_code, 42);
    }

    #[test]
    fn unsupported_instruction_is_precise() {
        let mut m = machine_with_code(&[0xFFFF_FFFF], 0x1_0000_4000);
        let err = m.run(100).unwrap_err();
        assert!(
            matches!(err, ExecError::UnsupportedInstruction { .. }),
            "{err}"
        );
    }
}
