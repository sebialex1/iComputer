//! Tiny AArch64 interpreter subset — enough for the phase-1 hello fixture
//! and small hand-written test programs. This is a spike, not Dynarmic:
//! see docs/ARCHITECTURE.md for the documented migration path.

use crate::memory::{GuestMemory, MemoryError};
use crate::stubs::{ResolvedImport, StubOutcome, StubRegistry};
use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecError {
    GuestAssertion {
        function: String,
        file: String,
        line: u32,
        expression: String,
    },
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
            Self::GuestAssertion{function,file,line,expression}=>write!(f,"guest assertion failed in {function} ({file}:{line}): {expression}"),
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
    /// Scalar FP/SIMD registers d0..d31 (raw IEEE-754 bits; single-precision
    /// ops store the 32-bit value in the low half with upper bits zeroed).
    pub fp: [u64; 32],
    /// Upper 64 bits of q0..q31 (128-bit registers are fp[lo] | fp_hi[hi]).
    pub fp_hi: [u64; 32],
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
    fn get_q(&self, idx: usize) -> u128 {
        ((self.fp_hi[idx] as u128) << 64) | (self.fp[idx] as u128)
    }
    fn set_q(&mut self, idx: usize, v: u128) {
        self.fp[idx] = v as u64;
        self.fp_hi[idx] = (v >> 64) as u64;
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
    fn set_flags_add(&mut self, a: u64, b: u64, r: u64, width: u32) {
        let mask: u64 = if width == 64 { u64::MAX } else { 0xFFFF_FFFF };
        let a = a & mask;
        let b = b & mask;
        let r = r & mask;
        self.z = r == 0;
        self.n = (r >> (width - 1)) & 1 == 1;
        self.c = (a as u128) + (b as u128) > mask as u128;
        let sign_a = (a >> (width - 1)) & 1;
        let sign_b = (b >> (width - 1)) & 1;
        let sign_r = (r >> (width - 1)) & 1;
        self.v = sign_a == sign_b && sign_r != sign_a;
    }
    fn cond(&self, cond: u32) -> bool {
        match cond & 0xF {
            0x0 => self.z,                      // EQ
            0x1 => !self.z,                     // NE
            0x2 => self.c,                      // CS/HS
            0x3 => !self.c,                     // CC/LO
            0x4 => self.n,                      // MI
            0x5 => !self.n,                     // PL
            0x6 => self.v,                      // VS
            0x7 => !self.v,                     // VC
            0x8 => self.c && !self.z,           // HI
            0x9 => !self.c || self.z,           // LS
            0xA => self.n == self.v,            // GE
            0xB => self.n != self.v,            // LT
            0xC => !self.z && self.n == self.v, // GT
            0xD => self.z || self.n != self.v,  // LE
            0xE => true,                        // AL
            _ => true,                          // NV
        }
    }
}

pub const EXIT_SENTINEL: u64 = 0x7FFF_FFF0;

pub struct Machine {
    pub cpu: CpuState,
    pub memory: GuestMemory,
    pub stubs: StubRegistry,
    stub_range: std::ops::RangeInclusive<u64>,
    stub_map: BTreeMap<u64, ResolvedImport>,
    pub steps: u64,
    /// When true, log every executed instruction (debugging aid).
    pub trace: bool,
    sorting: bool,
}

impl Machine {
    pub fn new(
        cpu: CpuState,
        memory: GuestMemory,
        stubs: StubRegistry,
        resolved: Vec<ResolvedImport>,
    ) -> Self {
        let stub_map: BTreeMap<_, _> = resolved.into_iter().map(|r| (r.stub_addr, r)).collect();
        Self {
            cpu,
            memory,
            stubs,
            stub_range: stub_map.keys().next().copied().unwrap_or(u64::MAX)
                ..=stub_map.keys().next_back().copied().unwrap_or(0),
            stub_map,
            steps: 0,
            trace: false,
            sorting: false,
        }
    }

    pub fn stub_for_addr(&self, addr: u64) -> Option<&ResolvedImport> {
        if !self.stub_range.contains(&addr) {
            return None;
        }
        self.stub_map.get(&addr)
    }

    /// Invoke a guest ARM64 function (e.g. a UIKit target-action IMP) and
    /// return when it executes `ret` to `EXIT_SENTINEL`. Saves and restores
    /// the caller's registers so this can be called repeatedly from the shell.
    pub fn call_guest(
        &mut self,
        fn_addr: u64,
        args: &[u64],
        fp_args: &[f64],
        max_steps: u64,
    ) -> Result<RunOutcome, ExecError> {
        let saved = self.cpu.clone();
        self.cpu.pc = fn_addr;
        self.cpu.x[30] = EXIT_SENTINEL;
        for (i, &v) in args.iter().take(8).enumerate() {
            self.cpu.x[i] = v;
        }
        for (i, &d) in fp_args.iter().take(8).enumerate() {
            self.cpu.fp[i] = d.to_bits();
        }
        let start_steps = self.steps;
        let result = self.run_until_limit(start_steps.saturating_add(max_steps));
        self.cpu = saved;
        result
    }

    pub fn run(&mut self, max_steps: u64) -> Result<RunOutcome, ExecError> {
        let start_steps = self.steps;
        self.run_until_limit(start_steps.saturating_add(max_steps))
    }

    fn run_until_limit(&mut self, step_limit: u64) -> Result<RunOutcome, ExecError> {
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
            if self.steps >= step_limit {
                return Err(ExecError::StepLimit {
                    max_steps: step_limit,
                });
            }
        }
    }

    // Sort indices first so the guest comparator always sees valid element pointers.
    fn guest_sort(&mut self, base: u64, n: u64, size: u64, cmp: u64) -> Result<(), ExecError> {
        if n < 2 || size == 0 {
            return Ok(());
        }
        let len = n
            .checked_mul(size)
            .filter(|v| *v <= 0x1000000 && n <= 1_000_000)
            .ok_or(MemoryError::Overflow { addr: base })?;
        let source = self.memory.read_bytes(base, len as usize)?;
        let mut order: Vec<u64> = (0..n).map(|i| i * size).collect();
        let mut temp = order.clone();
        let mut width = 1;
        let end = self.steps.saturating_add(5_000_000);
        let saved = self.cpu.clone();
        while width < order.len() {
            for (input, output) in order.chunks(width * 2).zip(temp.chunks_mut(width * 2)) {
                let (mut left, mut right) = input.split_at(width.min(input.len()));
                for slot in output {
                    let take_left = if right.is_empty() {
                        true
                    } else if left.is_empty() {
                        false
                    } else {
                        self.cpu = saved.clone();
                        self.cpu.pc = cmp;
                        self.cpu.x[30] = EXIT_SENTINEL;
                        self.cpu.x[0] = base + left[0];
                        self.cpu.x[1] = base + right[0];
                        loop {
                            if self.steps >= end {
                                return Err(ExecError::StepLimit { max_steps: end });
                            }
                            if let Some(code) = self.step()? {
                                break code as i32 <= 0;
                            }
                        }
                    };
                    if take_left {
                        *slot = left[0];
                        left = &left[1..]
                    } else {
                        *slot = right[0];
                        right = &right[1..]
                    }
                }
            }
            std::mem::swap(&mut order, &mut temp);
            width *= 2;
        }
        for (i, offset) in order.into_iter().enumerate() {
            self.memory.write_bytes(
                base + i as u64 * size,
                &source[offset as usize..(offset + size) as usize],
            )?;
        }
        Ok(())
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
            let fp_args: [u64; 8] = self.cpu.fp[0..8].try_into().unwrap();
            match self.stubs.dispatch_fp(
                &res.name,
                args,
                fp_args,
                call_site,
                pc,
                self.cpu.sp,
                self.cpu.x,
                &mut self.memory,
            ) {
                Some(StubOutcome::Return(v)) => {
                    self.cpu.x[0] = v;
                    self.cpu.pc = call_site;
                    return Ok(None);
                }
                Some(StubOutcome::Return2(v0, v1)) => {
                    self.cpu.x[0] = v0;
                    self.cpu.x[1] = v1;
                    self.cpu.pc = call_site;
                    return Ok(None);
                }
                Some(StubOutcome::ReturnRect(bits)) => {
                    for i in 0..4 {
                        self.cpu.fp[i] = bits[i];
                        self.cpu.fp_hi[i] = 0;
                    }
                    self.cpu.pc = call_site;
                    return Ok(None);
                }
                Some(StubOutcome::Return3(v0, v1, v2)) => {
                    self.cpu.x[0] = v0;
                    self.cpu.x[1] = v1;
                    self.cpu.x[2] = v2;
                    self.cpu.pc = call_site;
                    return Ok(None);
                }
                Some(StubOutcome::ReturnFloat(bits)) => {
                    self.cpu.fp[0] = bits;
                    self.cpu.pc = call_site;
                    return Ok(None);
                }
                Some(StubOutcome::CallGuestWithArgs(addr, args)) => {
                    self.cpu.x[0..8].copy_from_slice(&args);
                    self.cpu.pc = addr;
                    return Ok(None);
                }
                Some(StubOutcome::CallGuest(addr)) => {
                    // Preserve x0..x7, fp0..fp7, and x30 so the guest IMP
                    // returns straight back to the caller.
                    self.cpu.pc = addr;
                    return Ok(None);
                }
                Some(StubOutcome::Sort) => {
                    if self.sorting {
                        return Err(ExecError::StepLimit {
                            max_steps: self.steps,
                        });
                    }
                    let saved = self.cpu.clone();
                    self.sorting = true;
                    let result = self.guest_sort(args[0], args[1], args[2], args[3]);
                    self.sorting = false;
                    self.cpu = saved;
                    result?;
                    self.cpu.pc = call_site;
                    return Ok(None);
                }
                Some(StubOutcome::Exit(code)) => return Ok(Some(code)),
                None if res.name == "___assert_rtn" => {
                    let string = |i: usize| {
                        self.memory
                            .read_cstring(self.cpu.x[i], 1024)
                            .unwrap_or_default()
                    };
                    return Err(ExecError::GuestAssertion {
                        function: string(0),
                        file: string(1),
                        line: self.cpu.x[2] as u32,
                        expression: string(3),
                    });
                }
                None => {
                    return Err(ExecError::UnknownImport {
                        name: res.name.clone(),
                        library: res.library.clone(),
                        call_site,
                    });
                }
            }
        }
        let word = self.memory.instruction(pc)?;
        if self.trace {
            eprintln!("[wineglass:trace] pc=0x{pc:x} word=0x{word:08x} x0=0x{:x} x19=0x{:x} x30=0x{:x} sp=0x{:x}",
                self.cpu.x[0], self.cpu.x[19], self.cpu.x[30], self.cpu.sp);
        }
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
        // TBZ / TBNZ
        if (w & 0x7E00_0000) == 0x3600_0000 {
            let b5 = (w >> 31) & 1;
            let nz = (w >> 24) & 1 == 1;
            let b40 = (w >> 19) & 0x1F;
            let bit = (b5 << 5) | b40;
            let imm = sign_extend(((w >> 5) & 0x3FFF) as i64, 14) << 2;
            let rt = w & 0x1F;
            let set = ((self.cpu.read(rt) >> bit) & 1) == 1;
            if set == nz {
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
            let r = if sub {
                a.wrapping_sub(imm)
            } else {
                a.wrapping_add(imm)
            };
            if setflags {
                let width = if sf == 1 { 64 } else { 32 };
                if sub {
                    self.cpu.set_flags_sub(a, imm, r, width);
                } else {
                    self.cpu.set_flags_add(a, imm, r, width);
                }
            }
            // Rd=31 is SP only for the non-flag-setting form; with S=1 (CMP/
            // ADDS/SUBS) register 31 is XZR and the result is discarded.
            if setflags {
                self.cpu
                    .write(rd, if sf == 1 { r } else { (r as u32) as u64 });
            } else {
                self.cpu
                    .write_sp(rd, if sf == 1 { r } else { (r as u32) as u64 });
            }
            return Ok(());
        }
        // ADD/SUB shifted or extended register (bits 28..24 = 01011)
        if ((w >> 24) & 0x1F) == 0x0B {
            let sf = (w >> 31) & 1;
            let sub = (w >> 30) & 1 == 1;
            let setflags = (w >> 29) & 1 == 1;
            let is_ext = ((w >> 21) & 1) == 1;
            let rm = (w >> 16) & 0x1F;
            let rn = (w >> 5) & 0x1F;
            let rd = w & 0x1F;
            let b_raw = self.cpu.read(rm);
            let b = if is_ext {
                // Extended register: option bits 15..13, imm3 bits 12..10.
                let option = (w >> 13) & 0x7;
                let imm3 = (w >> 10) & 0x7;
                let ext = extend_reg(b_raw, option, sf);
                ext << imm3
            } else {
                let shift_ty = (w >> 22) & 0x3;
                let imm6 = (w >> 10) & 0x3F;
                shift_val(b_raw, shift_ty, imm6, sf)
            };
            let a = if is_ext {
                self.cpu.read_sp(rn)
            } else {
                self.cpu.read(rn)
            };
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
                    self.cpu.set_flags_add(a, b, r, width);
                }
            }
            let out = if sf == 1 { r } else { (r as u32) as u64 };
            if is_ext && !setflags {
                self.cpu.write_sp(rd, out);
            } else {
                self.cpu.write(rd, out);
            }
            return Ok(());
        }
        // Logical shifted register: AND/ORR/EOR/ANDS (+ BIC/ORN/EON via bit21)
        if ((w >> 24) & 0x1F) == 0x0A {
            let sf = (w >> 31) & 1;
            let opc = (w >> 29) & 0x3;
            let invert = ((w >> 21) & 1) == 1;
            let rm = (w >> 16) & 0x1F;
            let imm6 = (w >> 10) & 0x3F;
            let shift_ty = (w >> 22) & 0x3;
            let rn = (w >> 5) & 0x1F;
            let rd = w & 0x1F;
            let b_raw = self.cpu.read(rm);
            let mut b = shift_val(b_raw, shift_ty, imm6, sf);
            if invert {
                b = !b;
            }
            let a = self.cpu.read(rn);
            let r = match opc {
                0b00 => a & b,
                0b01 => a | b,
                0b10 => a ^ b,
                _ => a & b, // ANDS
            };
            if opc == 0b11 {
                let width = if sf == 1 { 64 } else { 32 };
                self.cpu.set_flags_sub(a, 0, r, width);
                // set_flags_sub(a,0) gives C=1; correct for ANDS-style NZCV is
                // N/Z from result, C/V cleared — adjust:
                self.cpu.c = false;
                self.cpu.v = false;
            }
            self.cpu
                .write(rd, if sf == 1 { r } else { (r as u32) as u64 });
            return Ok(());
        }
        // Logical immediate (AND/ORR/EOR/ANDS imm): bits 28..23 = 100100
        if ((w >> 23) & 0x3F) == 0b100_100 {
            let sf = (w >> 31) & 1;
            let opc = (w >> 29) & 0x3;
            let n_bit = ((w >> 22) & 1) as u32;
            let immr = ((w >> 16) & 0x3F) as u32;
            let imms = ((w >> 10) & 0x3F) as u32;
            let rn = (w >> 5) & 0x1F;
            let rd = w & 0x1F;
            let imm = decode_bitmask(n_bit, immr, imms)
                .ok_or(ExecError::UnsupportedInstruction { pc, word: w })?;
            let a = self.cpu.read(rn);
            let r = match opc {
                0b00 => a & imm,
                0b01 => a | imm,
                0b10 => a ^ imm,
                _ => a & imm,
            };
            if opc == 0b11 {
                let width = if sf == 1 { 64 } else { 32 };
                self.cpu.z = (r & if width == 64 { u64::MAX } else { 0xFFFF_FFFF }) == 0;
                self.cpu.n = (r >> (width - 1)) & 1 == 1;
                self.cpu.c = false;
                self.cpu.v = false;
            }
            self.cpu
                .write(rd, if sf == 1 { r } else { (r as u32) as u64 });
            return Ok(());
        }
        // Bitfield: SBFM/BFM/UBFM (bits 28..23 = 100110)
        if ((w >> 23) & 0x3F) == 0b100_110 {
            let sf = (w >> 31) & 1;
            let opc = (w >> 29) & 0x3;
            let immr = ((w >> 16) & 0x3F) as u32;
            let imms = ((w >> 10) & 0x3F) as u32;
            let rn = (w >> 5) & 0x1F;
            let rd = w & 0x1F;
            let datasize: u32 = if sf == 1 { 64 } else { 32 };
            let src = if sf == 1 {
                self.cpu.read(rn)
            } else {
                (self.cpu.read(rn) as u32) as u64
            };
            if immr >= datasize || imms >= datasize || opc == 3 {
                return Err(ExecError::UnsupportedInstruction { pc, word: w });
            }
            let r = bitfield_move(opc, datasize, src, self.cpu.read(rd), immr, imms);
            self.cpu
                .write(rd, if sf == 1 { r } else { (r as u32) as u64 });
            return Ok(());
        }
        // Data-processing 3-source: MADD/MSUB/SMADDL/UMADDL/SMULH/UMULH
        if ((w >> 29) & 0x3) == 0 && ((w >> 24) & 0x1F) == 0x1B {
            let sf = (w >> 31) & 1;
            let op31 = (w >> 21) & 0x7;
            let rm = (w >> 16) & 0x1F;
            let o0 = ((w >> 15) & 1) == 1;
            let ra = (w >> 10) & 0x1F;
            let rn = (w >> 5) & 0x1F;
            let rd = w & 0x1F;
            let a = self.cpu.read(rn);
            let b = self.cpu.read(rm);
            let acc = self.cpu.read(ra);
            let r: u64 = match (op31, o0) {
                (0b000, false) => a.wrapping_mul(b).wrapping_add(acc),
                (0b000, true) => acc.wrapping_sub(a.wrapping_mul(b)),
                (0b001, false) => {
                    ((a as i32 as i64).wrapping_mul(b as i32 as i64) as u64).wrapping_add(acc)
                }
                (0b001, true) => {
                    acc.wrapping_sub((a as i32 as i64).wrapping_mul(b as i32 as i64) as u64)
                }
                (0b101, false) => {
                    ((a as u32 as u64).wrapping_mul(b as u32 as u64)).wrapping_add(acc)
                }
                (0b101, true) => acc.wrapping_sub((a as u32 as u64).wrapping_mul(b as u32 as u64)),
                (0b010, _) => (((a as i64 as i128).wrapping_mul(b as i64 as i128)) >> 64) as u64, // SMULH
                (0b110, _) => (((a as u128).wrapping_mul(b as u128)) >> 64) as u64, // UMULH
                _ => return Err(ExecError::UnsupportedInstruction { pc, word: w }),
            };
            self.cpu.write(
                rd,
                if sf == 1 || op31 != 0 {
                    r
                } else {
                    (r as u32) as u64
                },
            );
            return Ok(());
        }
        // Conditional compare: CCMP/CCMN (register and immediate forms)
        if (w & 0x7FE0_0000) == 0x7A40_0000 && ((w >> 10) & 0x3) != 0b01 {
            let sf = (w >> 31) & 1;
            let op_is_sub = ((w >> 30) & 1) == 1;
            let rm_or_imm5 = (w >> 16) & 0x1F;
            let cond = (w >> 12) & 0xF;
            let is_imm = ((w >> 10) & 0x3) == 0b10;
            let rn = (w >> 5) & 0x1F;
            let nzcv = w & 0xF;
            if self.cpu.cond(cond) {
                let a = self.cpu.read(rn);
                let b = if is_imm {
                    rm_or_imm5 as u64
                } else {
                    self.cpu.read(rm_or_imm5)
                };
                let width = if sf == 1 { 64 } else { 32 };
                if op_is_sub {
                    let r = a.wrapping_sub(b);
                    self.cpu.set_flags_sub(a, b, r, width);
                } else {
                    let r = a.wrapping_add(b);
                    self.cpu.set_flags_add(a, b, r, width);
                }
            } else {
                self.cpu.n = (nzcv >> 3) & 1 == 1;
                self.cpu.z = (nzcv >> 2) & 1 == 1;
                self.cpu.c = (nzcv >> 1) & 1 == 1;
                self.cpu.v = nzcv & 1 == 1;
            }
            return Ok(());
        }
        // Data-processing 2-source: UDIV/SDIV/LSLV/LSRV/ASRV/RORV
        if (w & 0x7FE0_0000) == 0x1AC0_0000 {
            let sf = (w >> 31) & 1;
            let rm = (w >> 16) & 0x1F;
            let opcode = (w >> 10) & 0x3F;
            let rn = (w >> 5) & 0x1F;
            let rd = w & 0x1F;
            let a = self.cpu.read(rn);
            let b = self.cpu.read(rm);
            let r: u64 = match opcode {
                0b000010 => {
                    if sf == 1 {
                        if b == 0 {
                            0
                        } else {
                            a / b
                        }
                    } else {
                        let (a32, b32) = (a as u32, b as u32);
                        if b32 == 0 {
                            0
                        } else {
                            (a32 / b32) as u64
                        }
                    }
                }
                0b000011 => {
                    if sf == 1 {
                        let (ai, bi) = (a as i64, b as i64);
                        if bi == 0 {
                            0
                        } else {
                            ai.wrapping_div(bi) as u64
                        }
                    } else {
                        let (ai, bi) = (a as u32 as i32, b as u32 as i32);
                        if bi == 0 {
                            0
                        } else {
                            ai.wrapping_div(bi) as u32 as u64
                        }
                    }
                }
                0b001000 => shift_val(
                    a,
                    0,
                    if sf == 1 {
                        b as u32 & 63
                    } else {
                        b as u32 & 31
                    },
                    sf,
                ),
                0b001001 => shift_val(
                    a,
                    1,
                    if sf == 1 {
                        b as u32 & 63
                    } else {
                        b as u32 & 31
                    },
                    sf,
                ),
                0b001010 => shift_val(
                    a,
                    2,
                    if sf == 1 {
                        b as u32 & 63
                    } else {
                        b as u32 & 31
                    },
                    sf,
                ),
                0b001011 => shift_val(
                    a,
                    3,
                    if sf == 1 {
                        b as u32 & 63
                    } else {
                        b as u32 & 31
                    },
                    sf,
                ),
                _ => return Err(ExecError::UnsupportedInstruction { pc, word: w }),
            };
            self.cpu
                .write(rd, if sf == 1 { r } else { (r as u32) as u64 });
            return Ok(());
        }
        // ADC / SBC (add/subtract with carry, incl. ADCS/SBCS/NGC aliases):
        // bits 28..21 = 11010000, shift bits 23..22 = 00
        if ((w >> 21) & 0xFF) == 0xD0 && ((w >> 22) & 0x3) == 0 {
            let sf = (w >> 31) & 1;
            let sub = ((w >> 30) & 1) == 1;
            let setflags = ((w >> 29) & 1) == 1;
            let rm = (w >> 16) & 0x1F;
            let rn = (w >> 5) & 0x1F;
            let rd = w & 0x1F;
            let a = self.cpu.read(rn);
            let b = self.cpu.read(rm);
            let carry = self.cpu.c as u64;
            let width = if sf == 1 { 64 } else { 32 };
            let mask: u64 = if width == 64 { u64::MAX } else { 0xFFFF_FFFF };
            let r_full: u128 = if sub {
                (a as u128)
                    .wrapping_sub(b as u128)
                    .wrapping_sub((1 - carry) as u128)
            } else {
                (a as u128) + (b as u128) + (carry as u128)
            };
            let r = (r_full as u64) & mask;
            if setflags {
                self.cpu.c = if sub {
                    (a as u128) >= (b as u128) + ((1 - carry) as u128)
                } else {
                    r_full > (mask as u128)
                };
                self.cpu.z = r == 0;
                self.cpu.n = (r >> (width - 1)) & 1 == 1;
                let sa = (a >> (width - 1)) & 1;
                let sb = (b >> (width - 1)) & 1;
                let sr = (r >> (width - 1)) & 1;
                self.cpu.v = if sub {
                    sa != sb && sr != sa
                } else {
                    sa == sb && sr != sa
                };
            }
            self.cpu.write(rd, r);
            return Ok(());
        }
        // Conditional select: CSEL/CSINC/CSINV/CSNEG
        if (w & 0x7FE0_0000) == 0x1A80_0000 {
            let sf = (w >> 31) & 1;
            let op = ((w >> 30) & 1) as u32;
            let rm = (w >> 16) & 0x1F;
            let cond = (w >> 12) & 0xF;
            let op2 = (w >> 10) & 0x3;
            let rn = (w >> 5) & 0x1F;
            let rd = w & 0x1F;
            let a = self.cpu.read(rn);
            let b = self.cpu.read(rm);
            let holds = self.cpu.cond(cond);
            let r: u64 = match (op, op2) {
                (0, 0b00) => {
                    if holds {
                        a
                    } else {
                        b
                    }
                }
                (0, 0b01) => {
                    if holds {
                        a
                    } else {
                        b.wrapping_add(1)
                    }
                }
                (1, 0b00) => {
                    if holds {
                        a
                    } else {
                        !b
                    }
                }
                (1, 0b01) => {
                    if holds {
                        a
                    } else {
                        b.wrapping_neg()
                    }
                }
                _ => return Err(ExecError::UnsupportedInstruction { pc, word: w }),
            };
            self.cpu
                .write(rd, if sf == 1 { r } else { (r as u32) as u64 });
            return Ok(());
        }
        // Data-processing 1-source: REV (and friends share the pattern)
        if (w & 0x7FE0_FC00) == 0x5AC0_0000 {
            let sf = (w >> 31) & 1;
            let opcode = (w >> 10) & 0x3F;
            let rn = (w >> 5) & 0x1F;
            let rd = w & 0x1F;
            let a = self.cpu.read(rn);
            let r = match opcode {
                0b000011 => {
                    if sf == 1 {
                        a.swap_bytes()
                    } else {
                        (a as u32).swap_bytes() as u64
                    }
                }
                0b000100 => a.leading_zeros() as u64, // CLZ (width-adjusted below for 32b)
                0b000101 => a.trailing_zeros() as u64, // CLS-in-name-only slot kept precise below
                _ => return Err(ExecError::UnsupportedInstruction { pc, word: w }),
            };
            let r = if sf == 0 && opcode == 0b000100 {
                ((a as u32).leading_zeros()) as u64
            } else {
                r
            };
            let r = if sf == 0 && opcode == 0b000101 {
                ((a as u32).trailing_zeros()) as u64
            } else {
                r
            };
            self.cpu.write(rd, r);
            return Ok(());
        }
        // LDR/STR register offset & unscaled/pre/post immediate:
        // bits 29..24 = 111000 (bit21 distinguishes register-offset form)
        if ((w >> 24) & 0x3F) == 0x38 && ((w >> 26) & 1) == 0 {
            let size_bits = (w >> 30) & 0x3;
            let opc = (w >> 22) & 0x3;
            let rn = (w >> 5) & 0x1F;
            let rt = w & 0x1F;
            let width_bytes = 1usize << size_bits;
            let base = self.cpu.read_sp(rn);
            let addr = if ((w >> 21) & 1) == 1 {
                let rm = (w >> 16) & 0x1F;
                let option = (w >> 13) & 0x7;
                let shift_amt = if ((w >> 12) & 1) == 1 { size_bits } else { 0 };
                let idx = extend_reg(self.cpu.read(rm), option, 1) << shift_amt;
                base.wrapping_add(idx)
            } else {
                let imm9 = sign_extend(((w >> 12) & 0x1FF) as i64, 9);
                let mode = (w >> 10) & 0x3;
                match mode {
                    0b11 => base.wrapping_add(imm9 as u64), // pre-index
                    0b01 => base,                           // post-index
                    _ => base.wrapping_add(imm9 as u64),    // unscaled
                }
            };
            self.load_or_store(addr, width_bytes, opc, rt)?;
            if ((w >> 21) & 1) == 0 {
                let mode = (w >> 10) & 0x3;
                if mode == 0b01 || mode == 0b11 {
                    let imm9 = sign_extend(((w >> 12) & 0x1FF) as i64, 9);
                    self.cpu.write_sp(rn, base.wrapping_add(imm9 as u64));
                }
            }
            return Ok(());
        }
        // LDR/STR unsigned immediate: bits 29..24 = 111001, V=0
        if ((w >> 24) & 0x3F) == 0x39 && ((w >> 26) & 1) == 0 {
            let size_bits = (w >> 30) & 0x3;
            let opc = (w >> 22) & 0x3;
            let imm12 = ((w >> 10) & 0xFFF) as u64;
            let rn = (w >> 5) & 0x1F;
            let rt = w & 0x1F;
            let addr = self.cpu.read_sp(rn).wrapping_add(imm12 << size_bits);
            let width_bytes = 1usize << size_bits;
            self.load_or_store(addr, width_bytes, opc, rt)?;
            return Ok(());
        }
        // Exclusive operations in the single-threaded guest memory model.
        if w & 0xffff_f0ff == 0xd503_305f {
            self.memory.reservation = None;
            return Ok(());
        }
        if w & 0x3fa0_7c00 == 0x0800_7c00 {
            let width = 1usize << (w >> 30);
            let addr = self.cpu.read_sp((w >> 5) & 31);
            if w & (1 << 22) != 0 {
                let mut bytes = [0; 8];
                bytes[..width].copy_from_slice(&self.memory.read_bytes(addr, width)?);
                self.cpu.write(w & 31, u64::from_le_bytes(bytes));
                self.memory.reservation = Some((addr, width));
            } else {
                let ok = self.memory.reservation.take() == Some((addr, width));
                if ok {
                    self.memory
                        .write_bytes(addr, &self.cpu.read(w & 31).to_le_bytes()[..width])?;
                }
                self.cpu.write((w >> 16) & 31, (!ok) as u64);
            }
            return Ok(());
        }
        // LDAR / STLR single register (load-acquire / store-release):
        // size 0010001 L Rs=11111 o3=111111 Rn Rt
        if ((w >> 23) & 0x7F) == 0b001_0001
            && ((w >> 16) & 0x1F) == 0x1F
            && ((w >> 10) & 0x3F) == 0x3F
        {
            let size_bits = (w >> 30) & 0x3;
            let load = ((w >> 22) & 1) == 1;
            let rn = (w >> 5) & 0x1F;
            let rt = w & 0x1F;
            let addr = self.cpu.read_sp(rn);
            let width = 1usize << size_bits;
            if load {
                let bytes = self.memory.read_bytes(addr, width)?;
                let mut v: u64 = 0;
                for (i, b) in bytes.iter().enumerate() {
                    v |= (*b as u64) << (8 * i);
                }
                self.cpu.write(rt, v);
            } else {
                let v = self.cpu.read(rt);
                let bytes: Vec<u8> = (0..width).map(|i| (v >> (8 * i)) as u8).collect();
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
            let v = match opc {
                0b00 => self.memory.read_u32(addr)? as u64,
                0b01 => self.memory.read_u64(addr)?,
                0b10 => self.memory.read_u32(addr)? as u32 as i32 as i64 as u64, // LDRSW
                _ => return Err(ExecError::UnsupportedInstruction { pc, word: w }),
            };
            self.cpu.write(rt, v);
            return Ok(());
        }
        // LDR literal FP/SIMD (S/D): opc 011100 imm19 Rt
        if (w & 0x3F00_0000) == 0x1C00_0000 {
            let opc = (w >> 30) & 0x3;
            let imm19 = sign_extend(((w >> 5) & 0x7_FFFF) as i64, 19) << 2;
            let rt = (w & 0x1F) as usize;
            let addr = pc.wrapping_add(imm19 as u64);
            match opc {
                0b00 => self.cpu.fp[rt] = self.memory.read_u32(addr)? as u64,
                0b01 => self.cpu.fp[rt] = self.memory.read_u64(addr)?,
                0b10 => {
                    let b = self.memory.read_bytes(addr, 16)?;
                    let lo = u64::from_le_bytes(b[0..8].try_into().unwrap());
                    let hi = u64::from_le_bytes(b[8..16].try_into().unwrap());
                    self.cpu.set_q(rt, ((hi as u128) << 64) | (lo as u128));
                }
                _ => return Err(ExecError::UnsupportedInstruction { pc, word: w }),
            }
            return Ok(());
        }
        // LDR/STR FP/SIMD unsigned immediate (B/H/S/D): bits 29..24 = 111101
        if ((w >> 24) & 0x3F) == 0x3D {
            let size_bits = (w >> 30) & 0x3;
            let opc = (w >> 22) & 0x3;
            let imm12 = ((w >> 10) & 0xFFF) as u64;
            let rn = (w >> 5) & 0x1F;
            let rt = (w & 0x1F) as usize;
            let width_bytes = if size_bits == 0 && (opc & 0b10) != 0 {
                16 // Q-reg not modeled beyond low 64 bits
            } else {
                1usize << size_bits
            };
            let shift = if width_bytes == 16 { 4 } else { size_bits };
            let addr = self.cpu.read_sp(rn).wrapping_add(imm12 << shift);
            let load = (opc & 1) == 1;
            if width_bytes == 16 {
                if load {
                    let b = self.memory.read_bytes(addr, 16)?;
                    let lo = u64::from_le_bytes(b[0..8].try_into().unwrap());
                    let hi = u64::from_le_bytes(b[8..16].try_into().unwrap());
                    self.cpu.set_q(rt, ((hi as u128) << 64) | (lo as u128));
                } else {
                    let v = self.cpu.get_q(rt);
                    self.memory.write_bytes(addr, &v.to_le_bytes())?;
                }
                return Ok(());
            }
            let read_len = width_bytes.min(8);
            if load {
                let bytes = self.memory.read_bytes(addr, read_len)?;
                let mut v = 0u64;
                for (i, b) in bytes.iter().enumerate() {
                    v |= (*b as u64) << (8 * i);
                }
                self.cpu.fp[rt] = v;
            } else {
                let v = self.cpu.fp[rt];
                let bytes: Vec<u8> = (0..read_len).map(|i| (v >> (8 * i)) as u8).collect();
                self.memory.write_bytes(addr, &bytes)?;
            }
            return Ok(());
        }
        // LDR/STR FP/SIMD reg/unscaled/pre/post: bits 29..24 = 111100
        if ((w >> 24) & 0x3F) == 0x3C {
            let size_bits = (w >> 30) & 0x3;
            let opc = (w >> 22) & 0x3;
            let rn = (w >> 5) & 0x1F;
            let rt = (w & 0x1F) as usize;
            let width_bytes = if size_bits == 0 && (opc & 0b10) != 0 {
                16
            } else {
                1usize << size_bits
            };
            let scale_shift = if width_bytes == 16 { 4 } else { size_bits };
            let base = self.cpu.read_sp(rn);
            let addr = if ((w >> 21) & 1) == 1 {
                let rm = (w >> 16) & 0x1F;
                let option = (w >> 13) & 0x7;
                let shift_amt = if ((w >> 12) & 1) == 1 { scale_shift } else { 0 };
                let idx = extend_reg(self.cpu.read(rm), option, 1) << shift_amt;
                base.wrapping_add(idx)
            } else {
                let imm9 = sign_extend(((w >> 12) & 0x1FF) as i64, 9);
                let mode = (w >> 10) & 0x3;
                match mode {
                    0b01 => base,
                    _ => base.wrapping_add(imm9 as u64),
                }
            };
            let load = (opc & 1) == 1;
            if width_bytes == 16 {
                if load {
                    let b = self.memory.read_bytes(addr, 16)?;
                    let lo = u64::from_le_bytes(b[0..8].try_into().unwrap());
                    let hi = u64::from_le_bytes(b[8..16].try_into().unwrap());
                    self.cpu.set_q(rt, ((hi as u128) << 64) | (lo as u128));
                } else {
                    let v = self.cpu.get_q(rt);
                    self.memory.write_bytes(addr, &v.to_le_bytes())?;
                }
                if ((w >> 21) & 1) == 0 {
                    let mode = (w >> 10) & 0x3;
                    if mode == 0b01 || mode == 0b11 {
                        let imm9 = sign_extend(((w >> 12) & 0x1FF) as i64, 9);
                        self.cpu.write_sp(rn, base.wrapping_add(imm9 as u64));
                    }
                }
                return Ok(());
            }
            let read_len = width_bytes.min(8);
            if load {
                let bytes = self.memory.read_bytes(addr, read_len)?;
                let mut v = 0u64;
                for (i, b) in bytes.iter().enumerate() {
                    v |= (*b as u64) << (8 * i);
                }
                self.cpu.fp[rt] = v;
            } else {
                let v = self.cpu.fp[rt];
                let bytes: Vec<u8> = (0..read_len).map(|i| (v >> (8 * i)) as u8).collect();
                self.memory.write_bytes(addr, &bytes)?;
            }
            if ((w >> 21) & 1) == 0 {
                let mode = (w >> 10) & 0x3;
                if mode == 0b01 || mode == 0b11 {
                    let imm9 = sign_extend(((w >> 12) & 0x1FF) as i64, 9);
                    self.cpu.write_sp(rn, base.wrapping_add(imm9 as u64));
                }
            }
            return Ok(());
        }
        // LDP / STP FP/SIMD (S/D pairs): bits 29..25 = 10110
        if ((w >> 25) & 0x1F) == 0b10110 {
            let opc = (w >> 30) & 0x3; // 00=S(4), 01=D(8), 10=Q(16)
            let mode = (w >> 23) & 0x3;
            let load = ((w >> 22) & 1) == 1;
            let imm7 = sign_extend(((w >> 15) & 0x7F) as i64, 7);
            let rt2 = ((w >> 10) & 0x1F) as usize;
            let rn = (w >> 5) & 0x1F;
            let rt = (w & 0x1F) as usize;
            let scale: i64 = match opc {
                0b00 => 4,
                0b01 => 8,
                0b10 => 16,
                _ => return Err(ExecError::UnsupportedInstruction { pc, word: w }),
            };
            let offset = imm7 * scale;
            let base = self.cpu.read_sp(rn);
            let addr = if mode == 0b01 {
                base
            } else {
                base.wrapping_add(offset as u64)
            };
            if opc == 0b10 {
                if load {
                    for (reg, a) in [(rt, addr), (rt2, addr.wrapping_add(16))] {
                        let b = self.memory.read_bytes(a, 16)?;
                        let lo = u64::from_le_bytes(b[0..8].try_into().unwrap());
                        let hi = u64::from_le_bytes(b[8..16].try_into().unwrap());
                        self.cpu.set_q(reg, ((hi as u128) << 64) | (lo as u128));
                    }
                } else {
                    for (reg, a) in [(rt, addr), (rt2, addr.wrapping_add(16))] {
                        let v = self.cpu.get_q(reg);
                        self.memory.write_bytes(a, &v.to_le_bytes())?;
                    }
                }
            } else if load {
                self.cpu.fp[rt] = self.read_pair(addr, scale)?;
                self.cpu.fp[rt2] = self.read_pair(addr.wrapping_add(scale as u64), scale)?;
            } else {
                let v1 = self.cpu.fp[rt];
                let v2 = self.cpu.fp[rt2];
                self.write_pair(addr, scale, v1)?;
                self.write_pair(addr.wrapping_add(scale as u64), scale, v2)?;
            }
            if mode == 0b01 {
                self.cpu.write_sp(rn, base.wrapping_add(offset as u64));
            } else if mode == 0b11 {
                self.cpu.write_sp(rn, addr);
            }
            return Ok(());
        }
        // NEON scalar FCVTZS / FCVTZU / SCVTF (clang emits these for double<->i64;
        // shares bits 28..24 = 0x1E with scalar FP so match before execute_fp).
        if (w & 0xFFBF_FC00) == 0x5EA1_B800 {
            let is_double = ((w >> 22) & 1) == 1;
            let rn = ((w >> 5) & 0x1F) as usize;
            let rd = (w & 0x1F) as usize;
            self.cpu.fp[rd] = if is_double {
                f64::from_bits(self.cpu.fp[rn]) as i64 as u64
            } else {
                f32::from_bits(self.cpu.fp[rn] as u32) as i32 as u32 as u64
            };
            return Ok(());
        }
        if (w & 0xFFBF_FC00) == 0x7EA1_B800 {
            let is_double = ((w >> 22) & 1) == 1;
            let rn = ((w >> 5) & 0x1F) as usize;
            let rd = (w & 0x1F) as usize;
            self.cpu.fp[rd] = if is_double {
                f64::from_bits(self.cpu.fp[rn]) as u64
            } else {
                f32::from_bits(self.cpu.fp[rn] as u32) as u32 as u64
            };
            return Ok(());
        }
        if (w & 0xFFBF_FC00) == 0x5E21_D800 {
            let is_double = ((w >> 22) & 1) == 1;
            let rn = ((w >> 5) & 0x1F) as usize;
            let rd = (w & 0x1F) as usize;
            self.cpu.fp[rd] = if is_double {
                (self.cpu.fp[rn] as i64 as f64).to_bits()
            } else {
                (self.cpu.fp[rn] as u32 as i32 as f32).to_bits() as u64
            };
            return Ok(());
        }
        if w & 0xffbf_fc00 == 0x7e21_d800 {
            let x = self.cpu.fp[((w >> 5) & 31) as usize];
            let out = if w & (1 << 22) == 0 {
                (x as u32 as f32).to_bits() as u64
            } else {
                (x as f64).to_bits()
            };
            self.cpu.set_q((w & 31) as usize, out as u128);
            return Ok(());
        }
        // FABD scalar.
        if w & 0xffa0_fc00 == 0x7ea0_d400 {
            let a = self.cpu.fp[((w >> 5) & 31) as usize];
            let b = self.cpu.fp[((w >> 16) & 31) as usize];
            let result = if w & (1 << 22) == 0 {
                (f32::from_bits(a as u32) - f32::from_bits(b as u32))
                    .abs()
                    .to_bits() as u64
            } else {
                (f64::from_bits(a) - f64::from_bits(b)).abs().to_bits()
            };
            self.cpu.set_q((w & 31) as usize, result as u128);
            return Ok(());
        }
        // Scalar floating-point instructions: bits 28..24 = 11110 (0x1E)
        if ((w >> 24) & 0x1F) == 0x1E {
            return self.execute_fp(w, pc);
        }
        // FMOV vector immediate.
        if w & 0x9ff8_fc00 == 0x0f00_f400 && (w & (1 << 29) == 0 || w & (1 << 30) != 0) {
            let imm = (((w >> 16) & 7) << 5 | ((w >> 5) & 31)) as u8;
            let f = decode_fp_imm8(imm);
            let value = if w & (1 << 29) != 0 {
                f.to_bits()
            } else {
                ((f as f32).to_bits() as u64) * 0x100000001
            };
            let rd = (w & 31) as usize;
            self.cpu.fp[rd] = value;
            self.cpu.fp_hi[rd] = if w & (1 << 30) != 0 { value } else { 0 };
            return Ok(());
        }
        // MOVI/MVNI 16-bit and 32-bit lanes with a byte shift.
        if w & 0x9ff8_1c00 == 0x0f00_0400 && (w >> 12) & 15 < 12 {
            let cmode = (w >> 12) & 15;
            let imm = ((w >> 16) & 7) << 5 | ((w >> 5) & 31);
            let lane = imm << ((cmode >> 1 & 3) * 8);
            let mut value = if cmode & 8 != 0 {
                (lane as u64) * 0x0001_0001_0001_0001
            } else {
                (lane as u64) * 0x0000_0001_0000_0001
            };
            if w & (1 << 29) != 0 {
                value = !value;
            }
            let rd = (w & 31) as usize;
            self.cpu.fp[rd] = value;
            self.cpu.fp_hi[rd] = if w & (1 << 30) != 0 { value } else { 0 };
            return Ok(());
        }
        // MOVI Dd / Vd.2D expands each immediate bit to a full byte.
        if w & 0xbff8_fc00 == 0x2f00_e400 {
            let mask = ((w >> 16) & 7) << 5 | ((w >> 5) & 31);
            let rd = (w & 31) as usize;
            self.cpu.fp[rd] = u64::from_le_bytes(std::array::from_fn(|i| {
                if mask & (1 << i) != 0 {
                    255
                } else {
                    0
                }
            }));
            self.cpu.fp_hi[rd] = if w & (1 << 30) != 0 {
                self.cpu.fp[rd]
            } else {
                0
            };
            return Ok(());
        }
        // MOVI Vd.8B/16B, #imm8 (abc:defgh).
        if w & 0xbff8_fc00 == 0x0f00_e400 {
            let byte = (((w >> 16) & 7) << 5 | ((w >> 5) & 31)) as u8;
            let rd = (w & 31) as usize;
            self.cpu.fp[rd] = u64::from_le_bytes([byte; 8]);
            self.cpu.fp_hi[rd] = if w & (1 << 30) != 0 {
                self.cpu.fp[rd]
            } else {
                0
            };
            return Ok(());
        }
        // Integer vector ADD/SUB, wrapping each lane independently.
        if w & 0x9f20_fc00 == 0x0e20_8400 {
            let width = 8 << ((w >> 22) & 3);
            let bits = if w & (1 << 30) != 0 { 128 } else { 64 };
            if width == 64 && bits == 64 {
                return Err(ExecError::UnsupportedInstruction { pc, word: w });
            }
            let mask = (1u128 << width) - 1;
            let a = self.cpu.get_q(((w >> 5) & 31) as usize);
            let b = self.cpu.get_q(((w >> 16) & 31) as usize);
            let mut result = 0;
            for shift in (0..bits).step_by(width) {
                let x = a >> shift;
                let y = b >> shift;
                let sum = if w & (1 << 29) == 0 {
                    x.wrapping_add(y)
                } else {
                    x.wrapping_sub(y)
                };
                result |= (sum & mask) << shift;
            }
            self.cpu.set_q((w & 31) as usize, result);
            return Ok(());
        }
        // INS (element), with element size encoded by the lowest set bit.
        if w & 0xffe0_8400 == 0x6e00_0400 {
            let imm5 = (w >> 16) & 31;
            let size = imm5.trailing_zeros();
            if size > 3 {
                return Err(ExecError::UnsupportedInstruction { pc, word: w });
            }
            let width = 8 << size;
            let dst = (imm5 >> (size + 1)) * width;
            let src = (((w >> 11) & 15) >> size) * width;
            let mask = (1u128 << width) - 1;
            let rd = (w & 31) as usize;
            let lane = (self.cpu.get_q(((w >> 5) & 31) as usize) >> src) & mask;
            self.cpu
                .set_q(rd, (self.cpu.get_q(rd) & !(mask << dst)) | (lane << dst));
            return Ok(());
        }
        // Count leading zeros, W or X form.
        if w & 0x7fff_fc00 == 0x5ac0_1000 {
            let value = self.cpu.read((w >> 5) & 31);
            let n = if w >> 31 == 0 {
                (value as u32).leading_zeros()
            } else {
                value.leading_zeros()
            };
            let rd = (w & 31) as usize;
            if rd != 31 {
                self.cpu.x[rd] = n as u64;
            }
            return Ok(());
        }
        // CNT byte population counts and ADDV byte reduction.
        if matches!(w & 0xbfff_fc00, 0x0e20_5800 | 0x0e31_b800) {
            let mut bytes = self.cpu.get_q(((w >> 5) & 31) as usize).to_le_bytes();
            if w & (1 << 30) == 0 {
                bytes[8..].fill(0);
            }
            let value = if w & 0x0010_0000 == 0 {
                u128::from_le_bytes(bytes.map(|v| v.count_ones() as u8))
            } else {
                bytes.into_iter().fold(0u8, u8::wrapping_add) as u128
            };
            self.cpu.set_q((w & 31) as usize, value);
            return Ok(());
        }
        // UADDLV across unsigned byte lanes.
        if w & 0xbfff_fc00 == 0x2e30_3800 {
            let bytes = self.cpu.get_q(((w >> 5) & 31) as usize).to_le_bytes();
            let n = if w & (1 << 30) == 0 { 8 } else { 16 };
            let sum = bytes[..n].iter().map(|&v| v as u128).sum();
            self.cpu.set_q((w & 31) as usize, sum);
            return Ok(());
        }
        // UMOV from a byte, halfword, word or doubleword lane.
        if w & 0xbfe0_fc00 == 0x0e00_3c00 {
            let imm = (w >> 16) & 31;
            let size = imm.trailing_zeros();
            if size > 3 || (size == 3) != (w & (1 << 30) != 0) {
                return Err(ExecError::UnsupportedInstruction { pc, word: w });
            }
            let width = 8 << size;
            let shift = (imm >> (size + 1)) * width;
            let value = self.cpu.get_q(((w >> 5) & 31) as usize) >> shift;
            self.cpu
                .write(w & 31, (value & ((1u128 << width) - 1)) as u64);
            return Ok(());
        }
        // Single-precision NEON arithmetic for matrix/vector transforms.
        let indexed = w & 0xbfc0_f400;
        let vector = w & 0xbfe0_fc00;
        if matches!(indexed, 0x0f80_9000 | 0x0f80_1000 | 0x0f80_5000)
            || matches!(
                vector,
                0x0e20_d400 | 0x0ea0_d400 | 0x2e20_dc00 | 0x2e20_fc00 | 0x0e20_cc00 | 0x0ea0_cc00
            )
        {
            let rd = (w & 31) as usize;
            let x = self.cpu.get_q(((w >> 5) & 31) as usize);
            let y = self.cpu.get_q(((w >> 16) & 31) as usize);
            let z = self.cpu.get_q(rd);
            let lane = |v: u128, i: u32| f32::from_bits((v >> (i * 32)) as u32);
            let mut out = 0u128;
            for i in 0..if w & (1 << 30) == 0 { 2 } else { 4 } {
                let a = lane(x, i);
                let b = lane(
                    y,
                    if w & (1 << 24) != 0 {
                        ((w >> 10) & 2) | ((w >> 21) & 1)
                    } else {
                        i
                    },
                );
                let value = match if w & (1 << 24) != 0 { indexed } else { vector } {
                    0x0e20_d400 => a + b,
                    0x0ea0_d400 => a - b,
                    0x2e20_fc00 => a / b,
                    0x0f80_1000 | 0x0e20_cc00 => a.mul_add(b, lane(z, i)),
                    0x0f80_5000 | 0x0ea0_cc00 => (-a).mul_add(b, lane(z, i)),
                    _ => a * b,
                };
                out |= (value.to_bits() as u128) << (32 * i);
            }
            self.cpu.set_q(rd, out);
            return Ok(());
        }
        // DUP (element and general register).
        if matches!(w & 0xbfe0_fc00, 0x0e00_0400 | 0x0e00_0c00) {
            let imm = (w >> 16) & 31;
            let size = imm.trailing_zeros();
            if size > 3 || (size == 3 && w & (1 << 30) == 0) {
                return Err(ExecError::UnsupportedInstruction { pc, word: w });
            }
            let width = 8 << size;
            let mask = (1u128 << width) - 1;
            let rn = (w >> 5) & 31;
            let element = if w & 0x800 != 0 {
                self.cpu.read(rn) as u128
            } else {
                self.cpu.get_q(rn as usize) >> ((imm >> (size + 1)) * width)
            };
            let repeated = (element & mask) * (u128::MAX / mask);
            self.cpu.set_q(
                (w & 31) as usize,
                if w & (1 << 30) != 0 {
                    repeated
                } else {
                    repeated as u64 as u128
                },
            );
            return Ok(());
        }
        // FNEG / FABS vector forms preserve NaN payloads.
        if w & 0x9fbf_fc00 == 0x0ea0_f800 {
            let value = self.cpu.get_q(((w >> 5) & 31) as usize);
            let signs = if w & (1 << 22) == 0 {
                0x80000000800000008000000080000000u128
            } else {
                0x80000000000000008000000000000000
            };
            let v = if w & (1 << 29) != 0 {
                value ^ signs
            } else {
                value & !signs
            };
            self.cpu.set_q(
                (w & 31) as usize,
                if w & (1 << 30) != 0 {
                    v
                } else {
                    v as u64 as u128
                },
            );
            return Ok(());
        }
        // FCMEQ, FCMGE and FCMGT on packed single-precision lanes.
        if matches!(w & 0xbfe0_fc00, 0x0e20_e400 | 0x2e20_e400 | 0x2ea0_e400) {
            let mut out = 0;
            let x = self.cpu.get_q(((w >> 5) & 31) as usize);
            let y = self.cpu.get_q(((w >> 16) & 31) as usize);
            for shift in (0..if w & (1 << 30) == 0 { 64 } else { 128 }).step_by(32) {
                let a = f32::from_bits((x >> shift) as u32);
                let b = f32::from_bits((y >> shift) as u32);
                let pass = if w & (1 << 29) == 0 {
                    a == b
                } else if w & (1 << 23) != 0 {
                    a > b
                } else {
                    a >= b
                };
                if pass {
                    out |= 0xffffffffu128 << shift;
                }
            }
            self.cpu.set_q((w & 31) as usize, out);
            return Ok(());
        }
        // REV64 reverses elements independently in each 64-bit half.
        if w & 0xbf3f_fc00 == 0x0e20_0800 && (w >> 22) & 3 < 3 {
            let width = 1usize << ((w >> 22) & 3);
            let mut data = self.cpu.get_q(((w >> 5) & 31) as usize).to_le_bytes();
            for half in data.chunks_mut(8) {
                half.reverse();
                for lane in half.chunks_mut(width) {
                    lane.reverse();
                }
            }
            if w & (1 << 30) == 0 {
                data[8..].fill(0)
            }
            self.cpu.set_q((w & 31) as usize, u128::from_le_bytes(data));
            return Ok(());
        }
        // Single-structure LD1/ST1 lane, with optional post-index.
        if w & 0xbf20_2000 == 0x0d00_0000 && (w >> 14) & 3 < 3 {
            let size = match (w >> 14) & 3 {
                0 => 1,
                1 => 2,
                _ => 4 << ((w >> 10) & 1),
            };
            let offset = (((w >> 27) & 8) | ((w >> 10) & 7)) as usize & !(size - 1);
            let rn = (w >> 5) & 31;
            let addr = self.cpu.read_sp(rn);
            let rt = (w & 31) as usize;
            let mut data = self.cpu.get_q(rt).to_le_bytes();
            if w & (1 << 22) == 0 {
                self.memory
                    .write_bytes(addr, &data[offset..offset + size])?
            } else {
                data[offset..offset + size].copy_from_slice(&self.memory.read_bytes(addr, size)?);
                self.cpu.set_q(rt, u128::from_le_bytes(data));
            }
            if w & (1 << 23) != 0 {
                let rm = (w >> 16) & 31;
                let inc = if rm == 31 {
                    size as u64
                } else {
                    self.cpu.read(rm)
                };
                self.cpu.write_sp(rn, addr.wrapping_add(inc));
            }
            return Ok(());
        }
        // INS (general register).
        if w & 0xffe0_fc00 == 0x4e00_1c00 {
            let imm = (w >> 16) & 31;
            let size = imm.trailing_zeros();
            if size > 3 {
                return Err(ExecError::UnsupportedInstruction { pc, word: w });
            }
            let width = 8 << size;
            let shift = (imm >> (size + 1)) * width;
            let mask = (1u128 << width) - 1;
            let rd = (w & 31) as usize;
            let lane = self.cpu.read((w >> 5) & 31) as u128 & mask;
            self.cpu.set_q(
                rd,
                (self.cpu.get_q(rd) & !(mask << shift)) | (lane << shift),
            );
            return Ok(());
        }
        // LD1..4 and ST1..4 with sequential or interleaved structure lanes.
        if w & 0xbf20_0000 == 0x0c00_0000 {
            let (regs, group) = match (w >> 12) & 15 {
                0 => (4, 4),
                2 => (4, 1),
                4 => (3, 3),
                6 => (3, 1),
                7 => (1, 1),
                8 => (2, 2),
                10 => (2, 1),
                _ => return Err(ExecError::UnsupportedInstruction { pc, word: w }),
            };
            let bytes = if w & (1 << 30) == 0 { 8 } else { 16 };
            let size = 1 << ((w >> 10) & 3);
            let rn = (w >> 5) & 31;
            let ptr = self.cpu.read_sp(rn);
            let load = w & (1 << 22) != 0;
            let mut data = if load {
                self.memory.read_bytes(ptr, regs * bytes)?
            } else {
                vec![0; regs * bytes]
            };
            for i in 0..regs {
                let r = (w as usize + i) & 31;
                let mut v = if load {
                    [0; 16]
                } else {
                    self.cpu.get_q(r).to_le_bytes()
                };
                for j in (0..bytes).step_by(size) {
                    let pos = if group == 1 {
                        i * bytes + j
                    } else {
                        j * group + i * size
                    };
                    if load {
                        v[j..j + size].copy_from_slice(&data[pos..pos + size]);
                    } else {
                        data[pos..pos + size].copy_from_slice(&v[j..j + size]);
                    }
                }
                if load {
                    self.cpu.set_q(r, u128::from_le_bytes(v));
                }
            }
            if !load {
                self.memory.write_bytes(ptr, &data)?;
            }
            if w & (1 << 23) != 0 {
                let rm = (w >> 16) & 31;
                let inc = if rm == 31 {
                    data.len() as u64
                } else {
                    self.cpu.read(rm)
                };
                self.cpu.write_sp(rn, ptr.wrapping_add(inc));
            }
            return Ok(());
        }
        // Convert packed f32 to integer lanes (toward zero) and back.
        if matches!(w & 0x9fff_fc00, 0x0ea1_b800 | 0x0e21_d800) {
            let mut out = 0u128;
            let v = self.cpu.get_q(((w >> 5) & 31) as usize);
            for shift in (0..if w & (1 << 30) == 0 { 64 } else { 128 }).step_by(32) {
                let x = (v >> shift) as u32;
                let val = match (w & (1 << 29) != 0, w & (1 << 23) != 0) {
                    (true, true) => f32::from_bits(x) as u32,
                    (false, true) => f32::from_bits(x) as i32 as u32,
                    (true, false) => (x as f32).to_bits(),
                    (false, false) => (x as i32 as f32).to_bits(),
                };
                out |= (val as u128) << shift;
            }
            self.cpu.set_q((w & 31) as usize, out);
            return Ok(());
        }
        // USHR/SSHR and SHL per lane.
        if matches!(w & 0x9f80_fc00, 0x0f00_0400 | 0x0f00_5400) && w & 0x780000 != 0 {
            let imm = (w >> 16) & 127;
            let bits = 1 << (31 - imm.leading_zeros());
            let mut out = 0u128;
            let v = self.cpu.get_q(((w >> 5) & 31) as usize);
            let mask = (1u128 << bits) - 1;
            for shift in (0..if w & (1 << 30) == 0 { 64 } else { 128 }).step_by(bits as usize) {
                let x = (v >> shift) & mask;
                let val = if w & 0x5000 != 0 {
                    x << (imm - bits)
                } else if w & (1 << 29) != 0 {
                    x >> (bits * 2 - imm)
                } else {
                    ((sign_extend(x as i64, bits) as i128) >> (bits * 2 - imm)) as u128
                };
                out |= (val & mask) << shift;
            }
            self.cpu.set_q((w & 31) as usize, out);
            return Ok(());
        }
        // ADDV on halfword and word lanes.
        if w & 0xbf3f_fc00 == 0x0e31_b800 && (w >> 22) & 3 < 3 {
            let bits = 8 << ((w >> 22) & 3);
            let mask = (1u128 << bits) - 1;
            let v = self.cpu.get_q(((w >> 5) & 31) as usize);
            let sum = (0..if w & (1 << 30) == 0 { 64 } else { 128 })
                .step_by(bits)
                .map(|i| (v >> i) & mask)
                .sum::<u128>();
            self.cpu.set_q((w & 31) as usize, sum & mask);
            return Ok(());
        }
        // EXTR (including ROR immediate).
        if w & 0x7fa0_0000 == 0x1380_0000 {
            let width = if w >> 31 != 0 { 64 } else { 32 };
            let shift = (w >> 10) & 63;
            if shift >= width {
                return Err(ExecError::UnsupportedInstruction { pc, word: w });
            }
            let hi = self.cpu.read((w >> 5) & 31) as u128;
            let lo = self.cpu.read((w >> 16) & 31) as u128;
            let mask = (1u128 << width) - 1;
            self.cpu.write(
                w & 31,
                ((((hi << width) | (lo & mask)) >> shift) & mask) as u64,
            );
            return Ok(());
        }
        // NEON register logic including masks selected by the destination.
        if w & 0x9f20_fc00 == 0x0e20_1c00 {
            let d = (w & 31) as usize;
            let x = self.cpu.get_q(((w >> 5) & 31) as usize);
            let y = self.cpu.get_q(((w >> 16) & 31) as usize);
            let z = self.cpu.get_q(d);
            let v = match ((w >> 27) & 4) | ((w >> 22) & 3) {
                0 => x & y,
                1 => x & !y,
                2 => x | y,
                3 => x | !y,
                4 => x ^ y,
                5 => (z & x) | (!z & y),
                6 => (y & x) | (!y & z),
                _ => (!y & x) | (y & z),
            };
            self.cpu.set_q(
                d,
                if w & (1 << 30) != 0 {
                    v
                } else {
                    v as u64 as u128
                },
            );
            return Ok(());
        }
        // Scalar FP 3-source: FMADD/FMSUB/FNMADD/FNMSUB (bits 28..24 = 11111)
        if ((w >> 24) & 0x1F) == 0x1F {
            let ftype = (w >> 22) & 0x3;
            let o1 = ((w >> 21) & 1) == 1;
            let rm = ((w >> 16) & 0x1F) as usize;
            let o0 = ((w >> 15) & 1) == 1;
            let ra = ((w >> 10) & 0x1F) as usize;
            let rn = ((w >> 5) & 0x1F) as usize;
            let rd = (w & 0x1F) as usize;
            let is_double = ftype == 1;
            let rd_f = |s: &CpuState, r: usize| -> f64 {
                if is_double {
                    f64::from_bits(s.fp[r])
                } else {
                    f32::from_bits(s.fp[r] as u32) as f64
                }
            };
            let a = rd_f(&self.cpu, rn);
            let b = rd_f(&self.cpu, rm);
            let c = rd_f(&self.cpu, ra);
            let res = match (o1, o0) {
                (false, false) => a.mul_add(b, c),    // FMADD
                (false, true) => (-a).mul_add(b, c),  // FMSUB
                (true, false) => (-a).mul_add(b, -c), // FNMADD
                (true, true) => a.mul_add(b, -c),     // FNMSUB
            };
            self.cpu.fp[rd] = if is_double {
                res.to_bits()
            } else {
                (res as f32).to_bits() as u64
            };
            return Ok(());
        }

        Err(ExecError::UnsupportedInstruction { pc, word: w })
    }

    fn execute_fp(&mut self, w: u32, pc: u64) -> Result<(), ExecError> {
        let sf = (w >> 31) & 1;
        let ftype = (w >> 22) & 0x3; // 00=S(f32), 01=D(f64)
        let is_double = ftype == 1;
        let rn = ((w >> 5) & 0x1F) as usize;
        let rd = (w & 0x1F) as usize;
        let rm = ((w >> 16) & 0x1F) as usize;

        let read_fp = |s: &CpuState, r: usize, dbl: bool| -> f64 {
            if dbl {
                f64::from_bits(s.fp[r])
            } else {
                f32::from_bits(s.fp[r] as u32) as f64
            }
        };
        let write_fp = |s: &mut CpuState, r: usize, dbl: bool, val: f64| {
            if dbl {
                s.fp[r] = val.to_bits();
            } else {
                s.fp[r] = (val as f32).to_bits() as u64;
            }
        };

        // Fixed-point SCVTF/UCVTF. scale encodes 64 minus the fraction bits.
        if w & 0x7fbe_0000 == 0x1e02_0000 {
            let frac = 64 - ((w >> 10) & 63);
            if sf == 0 && frac > 32 {
                return Err(ExecError::UnsupportedInstruction { pc, word: w });
            }
            let raw = self.cpu.read(rn as u32);
            let val = match (sf, (w >> 16) & 1) {
                (0, 0) => raw as i32 as f64,
                (0, _) => raw as u32 as f64,
                (_, 0) => raw as i64 as f64,
                _ => raw as f64,
            };
            write_fp(
                &mut self.cpu,
                rd,
                is_double,
                val * 2f64.powi(-(frac as i32)),
            );
            self.cpu.fp_hi[rd] = 0;
            return Ok(());
        }
        // FP <-> integer conversion & FMOV GPR: bit21 = 1, bits 15..10 = 000000
        if ((w >> 21) & 1) == 1 && ((w >> 10) & 0x3F) == 0 {
            let rmode = (w >> 19) & 0x3;
            let opcode = (w >> 16) & 0x7;
            match (rmode, opcode) {
                (0b00, 0b010) => {
                    // SCVTF d/s, w/x
                    let val = if sf == 1 {
                        self.cpu.read(rn as u32) as i64 as f64
                    } else {
                        self.cpu.read(rn as u32) as u32 as i32 as f64
                    };
                    write_fp(&mut self.cpu, rd, is_double, val);
                    return Ok(());
                }
                (0b00, 0b011) => {
                    // UCVTF d/s, w/x
                    let val = if sf == 1 {
                        self.cpu.read(rn as u32) as f64
                    } else {
                        self.cpu.read(rn as u32) as u32 as f64
                    };
                    write_fp(&mut self.cpu, rd, is_double, val);
                    return Ok(());
                }
                (_, 0 | 1) => {
                    // FCVTN/P/M/Z (signed or unsigned), saturating on overflow.
                    let v = read_fp(&self.cpu, rn, is_double);
                    let rounded = match rmode {
                        0 => v.round_ties_even(),
                        1 => v.ceil(),
                        2 => v.floor(),
                        _ => v.trunc(),
                    };
                    let out = match (sf, opcode) {
                        (0, 0) => rounded as i32 as u32 as u64,
                        (0, _) => rounded as u32 as u64,
                        (_, 0) => rounded as i64 as u64,
                        _ => rounded as u64,
                    };
                    self.cpu.write(rd as u32, out);
                    return Ok(());
                }
                (0b00, 0b110) => {
                    // FMOV w/x, s/d (FP -> GPR)
                    let bits = if is_double {
                        self.cpu.fp[rn]
                    } else {
                        self.cpu.fp[rn] as u32 as u64
                    };
                    self.cpu.write(rd as u32, bits);
                    return Ok(());
                }
                (0b00, 0b111) => {
                    // FMOV s/d, w/x (GPR -> FP)
                    let bits = if is_double {
                        self.cpu.read(rn as u32)
                    } else {
                        self.cpu.read(rn as u32) as u32 as u64
                    };
                    self.cpu.fp[rd] = bits;
                    return Ok(());
                }
                _ => {}
            }
        }

        // FMOV immediate: bits 21=1, bits 12..10 = 100, bits 9..5 = 0
        if ((w >> 21) & 1) == 1 && ((w >> 10) & 0x7) == 0b100 && ((w >> 5) & 0x1F) == 0 {
            let imm8 = ((w >> 13) & 0xFF) as u8;
            let val = decode_fp_imm8(imm8);
            write_fp(&mut self.cpu, rd, is_double, val);
            return Ok(());
        }

        // FCCMP/FCCMPE use immediate NZCV when the condition fails.
        if w & 0xffa0_0c00 == 0x1e20_0400 {
            if self.cpu.cond((w >> 12) & 15) {
                return self.execute_fp((w & 0xffff_03e0) | 0x2000, pc);
            }
            self.cpu.n = w & 8 != 0;
            self.cpu.z = w & 4 != 0;
            self.cpu.c = w & 2 != 0;
            self.cpu.v = w & 1 != 0;
            return Ok(());
        }
        // FCMP / FCMPE: bit21=1, bits 13..10 = 1000
        if ((w >> 21) & 1) == 1 && ((w >> 10) & 0xF) == 0b1000 {
            let with_zero = ((w >> 3) & 1) == 1;
            let a = read_fp(&self.cpu, rn, is_double);
            let b = if with_zero {
                0.0
            } else {
                read_fp(&self.cpu, rm, is_double)
            };
            if a.is_nan() || b.is_nan() {
                self.cpu.n = false;
                self.cpu.z = false;
                self.cpu.c = true;
                self.cpu.v = true;
            } else if a == b {
                self.cpu.n = false;
                self.cpu.z = true;
                self.cpu.c = true;
                self.cpu.v = false;
            } else if a < b {
                self.cpu.n = true;
                self.cpu.z = false;
                self.cpu.c = false;
                self.cpu.v = false;
            } else {
                self.cpu.n = false;
                self.cpu.z = false;
                self.cpu.c = true;
                self.cpu.v = false;
            }
            return Ok(());
        }

        // FCSEL: bit21=1, bits 11..10 = 11
        if ((w >> 21) & 1) == 1 && ((w >> 10) & 0x3) == 0b11 {
            let cond = (w >> 12) & 0xF;
            self.cpu.fp[rd] = if self.cpu.cond(cond) {
                self.cpu.fp[rn]
            } else {
                self.cpu.fp[rm]
            };
            return Ok(());
        }

        // FP 2-source: bit21=1, bits 11..10 = 10 (FMUL/FDIV/FADD/FSUB/FMAX/FMIN/FNMUL)
        if ((w >> 21) & 1) == 1 && ((w >> 10) & 0x3) == 0b10 {
            let op = (w >> 12) & 0xF;
            let a = read_fp(&self.cpu, rn, is_double);
            let b = read_fp(&self.cpu, rm, is_double);
            let r = match op {
                0b0000 => a * b,
                0b0001 => a / b,
                0b0010 => a + b,
                0b0011 => a - b,
                0b0100 => a.max(b),
                0b0101 => a.min(b),
                0b1000 => -(a * b),
                _ => return Err(ExecError::UnsupportedInstruction { pc, word: w }),
            };
            write_fp(&mut self.cpu, rd, is_double, r);
            return Ok(());
        }

        // FP 1-source: bit21=1, bits 20..15 = 0, bits 14..10 = opcode (FMOV/FABS/FNEG/FSQRT/FCVT/FRINT*)
        if ((w >> 21) & 1) == 1 && ((w >> 10) & 0x1F) == 0b10000 && ((w >> 15) & 0x3F) <= 0b001111 {
            let opc = (w >> 15) & 0x3F;
            let a = read_fp(&self.cpu, rn, is_double);
            match opc {
                0b000000 => {
                    self.cpu.fp[rd] = self.cpu.fp[rn];
                }
                0b000001 => write_fp(&mut self.cpu, rd, is_double, a.abs()),
                0b000010 => write_fp(&mut self.cpu, rd, is_double, -a),
                0b000011 => write_fp(&mut self.cpu, rd, is_double, a.sqrt()),
                0b000100 => {
                    // FCVT s <- d
                    self.cpu.fp[rd] = (a as f32).to_bits() as u64;
                }
                0b000101 => {
                    // FCVT d <- s
                    self.cpu.fp[rd] = (f32::from_bits(self.cpu.fp[rn] as u32) as f64).to_bits();
                }
                0b001000 => write_fp(&mut self.cpu, rd, is_double, a.round_ties_even()),
                0b001001 => write_fp(&mut self.cpu, rd, is_double, a.ceil()),
                0b001010 => write_fp(&mut self.cpu, rd, is_double, a.floor()),
                0b001011 => write_fp(&mut self.cpu, rd, is_double, a.trunc()),
                _ => return Err(ExecError::UnsupportedInstruction { pc, word: w }),
            }
            return Ok(());
        }

        Err(ExecError::UnsupportedInstruction { pc, word: w })
    }

    fn load_or_store(
        &mut self,
        addr: u64,
        width_bytes: usize,
        opc: u32,
        rt: u32,
    ) -> Result<(), ExecError> {
        if opc == 0b00 {
            let v = self.cpu.read(rt);
            let bytes: Vec<u8> = (0..width_bytes).map(|i| (v >> (8 * i)) as u8).collect();
            self.memory.write_bytes(addr, &bytes)?;
        } else {
            let bytes = self.memory.read_bytes(addr, width_bytes)?;
            let mut v: u64 = 0;
            for (i, b) in bytes.iter().enumerate() {
                v |= (*b as u64) << (8 * i);
            }
            let out = match opc {
                0b01 => v, // zero-extend (LDR/LDRB/LDRH)
                0b10 => sign_extend(v as i64, (width_bytes * 8) as u32) as u64, // sign-extend to 64b
                _ => (sign_extend(v as i64, (width_bytes * 8) as u32) as u32) as u64, // sign-extend to 32b
            };
            self.cpu.write(rt, out);
        }
        Ok(())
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

/// Decode AArch64 8-bit floating-point immediate (`VFPExpandImm`).
fn decode_fp_imm8(imm8: u8) -> f64 {
    let sign = ((imm8 >> 7) & 1) as u64;
    let b6 = ((imm8 >> 6) & 1) as u64;
    let not_b6 = b6 ^ 1;
    let exp =
        (not_b6 << 10) | (if b6 == 1 { 0xFFu64 } else { 0u64 } << 2) | (((imm8 >> 4) & 0x3) as u64);
    let frac = ((imm8 & 0xF) as u64) << 48;
    f64::from_bits((sign << 63) | (exp << 52) | frac)
}

fn shift_val(val: u64, shift_ty: u32, amt: u32, sf: u32) -> u64 {
    if sf == 1 {
        let amt = amt & 63;
        match shift_ty {
            0 => val << amt,
            1 => val >> amt,
            2 => ((val as i64) >> amt) as u64,
            _ => val.rotate_right(amt),
        }
    } else {
        let v = val as u32;
        let amt = amt & 31;
        let r = match shift_ty {
            0 => v << amt,
            1 => v >> amt,
            2 => ((v as i32) >> amt) as u32,
            _ => v.rotate_right(amt),
        };
        r as u64
    }
}

/// Extend a register operand per the AArch64 "option" field (UXTB..SXTX).
fn extend_reg(v: u64, option: u32, _sf: u32) -> u64 {
    match option {
        0b000 => v & 0xFF,
        0b001 => v & 0xFFFF,
        0b010 => v & 0xFFFF_FFFF,
        0b011 => v, // UXTX / LSL
        0b100 => (v as u8 as i8 as i64) as u64,
        0b101 => (v as u16 as i16 as i64) as u64,
        0b110 => (v as u32 as i32 as i64) as u64,
        _ => v, // SXTX
    }
}

/// Decode a logical-immediate bitmask (ARM "DecodeBitMasks").
fn decode_bitmask(n_bit: u32, immr: u32, imms: u32) -> Option<u64> {
    let combined = ((n_bit as u32) << 6) | ((!imms) & 0x3F);
    if combined == 0 {
        return None;
    }
    let len = 31 - combined.leading_zeros();
    let esize: u32 = 1 << len;
    if esize > 64 {
        return None;
    }
    let levels = esize - 1;
    let s = imms & levels;
    let r = immr & levels;
    let mut welem: u64 = if s + 1 >= 64 {
        u64::MAX
    } else {
        (1u64 << (s + 1)) - 1
    };
    if esize < 64 {
        // rotate right within esize bits
        let rot = r % esize;
        let mask: u64 = if esize == 64 {
            u64::MAX
        } else {
            (1u64 << esize) - 1
        };
        welem &= mask;
        if rot != 0 {
            welem = ((welem >> rot) | (welem << (esize - rot))) & mask;
        }
    } else if r != 0 {
        welem = welem.rotate_right(r);
    }
    // replicate across 64 bits
    let mut result: u64 = 0;
    let mut shift = 0;
    while shift < 64 {
        result |= welem << shift;
        shift += esize;
    }
    Some(result)
}

fn bitfield_move(opc: u32, datasize: u32, rn_val: u64, rd_old: u64, immr: u32, imms: u32) -> u64 {
    let mask_all: u64 = if datasize == 64 {
        u64::MAX
    } else {
        0xFFFF_FFFF
    };
    let (shift, start, width) = if imms >= immr {
        (0, immr, imms - immr + 1)
    } else {
        (datasize - immr, 0, imms + 1)
    };
    let field = (u64::MAX >> (64 - width)) << shift;
    let value = ((rn_val >> start) << shift) & field;
    let result = match opc {
        0 => sign_extend(value as i64, width + shift) as u64,
        1 => (rd_old & !field) | value,
        _ => value,
    };
    result & mask_all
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
    fn sort_calls_arm64_comparator() {
        // ldr w0,[x0]; ldr w1,[x1]; sub w0,w0,w1; ret
        let mut m = machine_with_code(&[0xb9400000, 0xb9400021, 0x4b010000, 0xd65f03c0], 0x1000);
        for (i, v) in [5, 1, 3].into_iter().enumerate() {
            m.memory.write_u32(0x2000 + i as u64 * 4, v).unwrap();
        }
        m.guest_sort(0x2000, 3, 4, 0x1000).unwrap();
        assert_eq!(m.memory.read_u32(0x2000).unwrap(), 1);
        assert_eq!(m.memory.read_u32(0x2008).unwrap(), 5);
    }

    #[test]
    fn signed_insert_does_not_merge_old_index() {
        assert_eq!(bitfield_move(0, 64, 1, 1, 61, 31), 8);
        assert_eq!(
            bitfield_move(0, 64, u32::MAX as u64, 1, 61, 31),
            (-8i64) as u64
        );
        assert_eq!(bitfield_move(1, 64, 1, 1, 61, 31), 9);
        assert_eq!(bitfield_move(1, 32, 0xab00, 0xff00, 8, 15), 0xffab);
    }

    #[test]
    fn movi_byte_lanes() {
        let mut m = machine_with_code(&[0x4f05_e545, 0x0f00_e405, 0xd65f03c0], 0x1000);
        m.step().unwrap();
        assert_eq!(m.cpu.fp_hi[5], u64::from_le_bytes([0xaa; 8]));
        m.step().unwrap();
        assert_eq!((m.cpu.fp[5], m.cpu.fp_hi[5]), (0, 0));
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

    #[test]
    fn cmp_does_not_clobber_sp_and_csinc_works() {
        // mov w8, #7        ; 0x528000E8
        // cmp w8, #7        ; 0x71001D1F  (SUBS wzr, w8, #7 -> Z=1, C=1, SP untouched)
        // csinc w0, w8, wzr, eq ; 0x1A9F0500  (EQ holds -> w0 = w8 = 7, NOT 8!)
        // ret               ; 0xD65F03C0
        let mut m = machine_with_code(
            &[0x5280_00E8, 0x7100_1D1F, 0x1A9F_0500, 0xD65F_03C0],
            0x1_0000_4000,
        );
        let orig_sp = m.cpu.sp;
        let out = m.run(1000).unwrap();
        assert_eq!(m.cpu.sp, orig_sp, "CMP (SUBS Rd=31) must not clobber SP");
        assert_eq!(out.exit_code, 7, "CSINC with holds=true must return Rn");

        // Now test holds=false: cmp w8, #6 -> Z=0 -> csinc w0, w8, wzr, eq -> wzr + 1 = 1
        let mut m2 = machine_with_code(
            &[0x5280_00E8, 0x7100_191F, 0x1A9F_0500, 0xD65F_03C0],
            0x1_0000_4000,
        );
        let out2 = m2.run(1000).unwrap();
        assert_eq!(out2.exit_code, 1, "CSINC with holds=false must return Rm+1");
    }

    #[test]
    fn unsigned_and_signed_cond_flags() {
        let mut cpu = CpuState::default();
        // Equal (a=5, b=5): Z=1, C=1, N=0, V=0
        cpu.set_flags_sub(5, 5, 0, 32);
        assert!(cpu.cond(0x0)); // EQ
        assert!(cpu.cond(0x2)); // CS/HS (C=1 even when Z=1!)
        assert!(!cpu.cond(0x8)); // HI (needs C=1 && Z=0)
        assert!(cpu.cond(0x9)); // LS (C=0 || Z=1)

        // Signed overflow: 0x7FFF_FFFF + 1 -> 0x8000_0000 (N=1, Z=0, C=0, V=1)
        cpu.set_flags_add(0x7FFF_FFFF, 1, 0x8000_0000, 32);
        assert!(cpu.cond(0x6)); // VS
        assert!(cpu.cond(0xA)); // GE (N=1, V=1 -> N == V)
        assert!(!cpu.cond(0xB)); // LT (N != V is false)
        assert!(cpu.cond(0x8) == false); // C=0 -> HI is false
        assert!(cpu.cond(0x9)); // C=0 -> LS is true
    }

    #[test]
    fn tbz_tbnz_and_signed_loads() {
        // Test LDRSB x0, [sp] (size=0, opc=10, imm12=0, rn=31, rt=0) -> 0x398003E0
        //      TBZ x0, #7, +8 (skip next) -> 0x36380040
        //      MOV x0, #1 -> 0xD2800020
        //      RET -> 0xD65F03C0
        let mut m = machine_with_code(
            &[0x3980_03E0, 0x3638_0040, 0xD280_0020, 0xD65F_03C0],
            0x1_0000_4000,
        );
        m.memory.write_bytes(m.cpu.sp, &[0xFE]).unwrap(); // -2 signed
        let out = m.run(100).unwrap();
        assert_eq!(out.exit_code, 1, "bit 7 is set so TBZ must NOT jump");
        assert_eq!(m.cpu.x[0], 1);

        // With 0xFE loaded and no branch: verify exact sign-extension to -2
        let mut m2 = machine_with_code(&[0x3980_03E0, 0xD65F_03C0], 0x1_0000_4000);
        m2.memory.write_bytes(m2.cpu.sp, &[0xFE]).unwrap();
        let out2 = m2.run(100).unwrap();
        assert_eq!(out2.exit_code, -2);
    }
}
