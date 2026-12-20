//! Tiny AArch64 interpreter subset — enough for the phase-1 hello fixture
//! and small hand-written test programs. This is a spike, not Dynarmic:
//! see docs/ARCHITECTURE.md for the documented migration path.

#[cfg(test)]
mod block_cache;
mod diagnostic_markers;
mod exec_atomics;
mod exec_crypto;
mod exec_extra;
mod exec_neon_fp;
mod exec_neon_int;
mod exec_structs;
mod exec_system;
mod fp_environment;
#[cfg(test)]
mod hotloop_bench_tests;
mod int_bitops;
#[cfg(test)]
mod memory_perf_tests;
mod performance;
mod pthreads;
mod scalar_fp_route;
mod scalar_lane;
mod stub_callbacks;
mod tlv;
// Verification models: hand-computed vectors plus, in-crate only, a differential
// test against the decoder they model. Test-only, because nothing in the exec path
// calls a model — the model is the independent second opinion for it.
#[cfg(test)]
mod isa_mrs_cntvct_el0_monotonicity;
#[cfg(test)]
mod isa_mrs_tpidr_el0_per_thread;
#[cfg(test)]
mod isa_neon_saddl_saddl2;
#[cfg(test)]
mod isa_neon_tbl_tbx;
#[cfg(test)]
mod isa_sm3_sm4;
#[cfg(test)]
mod isa_xpac_variants;
pub use tlv::{
    MachoTlvImage, MACHO_TLV_DESCRIPTOR_SIZE, MACHO_TLV_MAX_ALIGNMENT, MACHO_TLV_MAX_DESCRIPTORS,
    MACHO_TLV_MAX_TEMPLATE,
};
mod vector_arithmetic;
mod vector_compare;
mod vector_fp_convert;
mod vector_fp_minmax;
mod vector_int_convert;
mod vector_minmax;
mod vector_misc;
mod vector_mul;
mod vector_narrow;
mod vector_pair_arith;
mod vector_permute;
mod vector_reduce;
mod vector_replicate;
mod vector_round;
mod vector_shift;
mod vector_table;
mod vector_widen;

use crate::memory::{GuestMemory, MemoryError};
use crate::stubs::{ResolvedImport, StubOutcome, StubRegistry};
use std::fmt;
use std::time::{Duration, Instant};

const SLICE_CAP: u32 = 1024;

pub use performance::SlowCallbackReport;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecError {
    GuestAssertion {
        function: String,
        file: String,
        line: u32,
        expression: String,
    },
    Memory(MemoryError),
    GuestMemoryFault {
        pc: u64,
        lr: u64,
        error: MemoryError,
    },
    GuestNullControlTransfer {
        source_pc: u64,
        word: Option<u32>,
        error: Box<ExecError>,
    },
    GuestWorkerFault {
        thread: u64,
        entry: u64,
        error: Box<ExecError>,
    },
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
        pc: u64,
    },
    CallbackDeadline {
        timeout: Duration,
        pc: u64,
    },
    BadPc {
        pc: u64,
    },
    Pthread(&'static str),
    Tlv(&'static str),
    GuestCallback {
        pc: u64,
        reason: &'static str,
    },
}
impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GuestAssertion {
                function,
                file,
                line,
                expression,
            } => write!(
                f,
                "guest assertion failed in {function} ({file}:{line}): {expression}"
            ),
            Self::Memory(e) => write!(f, "{e}"),
            Self::GuestMemoryFault { pc, lr, error } => write!(f, "{error} at guest pc {pc:#x} return={lr:#x}"),
            Self::GuestNullControlTransfer { source_pc, word, error } => {
                write!(f, "{error}; null control transfer source={source_pc:#x}")?;
                if let Some(word) = word {
                    write!(f, " word=0x{word:08x}")?;
                }
                Ok(())
            }
            Self::GuestWorkerFault { thread, entry, error } => {
                write!(f, "guest pthread {thread} (entry={entry:#x}) failed: {error}")
            }
            Self::UnknownImport {
                name,
                library,
                call_site,
            } => write!(
                f,
                "unknown import '{name}'{} called from 0x{call_site:x}: no stub registered (phase 1 fails loudly, see docs/COMPATIBILITY.md)",
                library
                    .as_ref()
                    .map(|l| format!(" (from {l})"))
                    .unwrap_or_default()
            ),
            Self::UnsupportedInstruction { pc, word } => {
                write!(
                    f,
                    "unsupported AArch64 instruction 0x{word:08x} at pc=0x{pc:x} (interpreter subset; Dynarmic migration documented)"
                )
            }
            Self::StepLimit { max_steps, pc } => write!(
                f,
                "step limit {max_steps} exceeded at {pc:#x}"
            ),
            Self::CallbackDeadline { timeout, pc } => write!(
                f, "callback exceeded its {} ms time budget at {pc:#x}", timeout.as_millis()
            ),
            Self::BadPc { pc } => write!(f, "guest pc reached unmapped/sentinel address 0x{pc:x}"),
            Self::Pthread(reason) => write!(f, "guest pthread: {reason}"),
            Self::Tlv(reason) => write!(f, "guest Darwin TLV: {reason}"),
            Self::GuestCallback { pc, reason } => {
                write!(f, "guest stub callback at {pc:#x}: {reason}")
            }
        }
    }
}
impl std::error::Error for ExecError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::GuestNullControlTransfer { error, .. } | Self::GuestWorkerFault { error, .. } => {
                Some(error.as_ref())
            }
            Self::GuestMemoryFault { error, .. } | Self::Memory(error) => Some(error),
            _ => None,
        }
    }
}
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
    pub stub_calls_total: u64,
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
    fp_environment: fp_environment::FpEnvironment,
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
    #[inline(always)]
    fn flags_addsub(&mut self, a: u64, b: u64, r: u64, sub: bool, sf64: bool) {
        if sf64 {
            self.z = r == 0;
            self.n = (r as i64) < 0;
            if sub {
                self.c = a >= b;
                self.v = ((a ^ b) & (a ^ r)) >> 63 != 0;
            } else {
                self.c = r < a;
                self.v = (!(a ^ b) & (a ^ r)) >> 63 != 0;
            }
        } else {
            let (a, b, r) = (a as u32, b as u32, r as u32);
            self.z = r == 0;
            self.n = (r as i32) < 0;
            if sub {
                self.c = a >= b;
                self.v = ((a ^ b) & (a ^ r)) >> 31 != 0;
            } else {
                self.c = u64::from(a) + u64::from(b) > u64::from(u32::MAX);
                self.v = (!(a ^ b) & (a ^ r)) >> 31 != 0;
            }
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

type InstructionObserver = fn(&CpuState, &GuestMemory);
type GuestPairObserver = fn(u64, u32, &CpuState, &GuestMemory);

#[derive(Clone, Copy)]
enum InstructionObservation {
    Plain(InstructionObserver),
    GuestCallPair {
        call_pc: u64,
        return_pc: u64,
        previous: Option<InstructionObserver>,
        observer: GuestPairObserver,
    },
}

pub struct Machine {
    pub cpu: CpuState,
    pub memory: GuestMemory,
    pub stubs: StubRegistry,
    stub_range: std::ops::RangeInclusive<u64>,
    stub_map: std::collections::HashMap<u64, std::sync::Arc<ResolvedImport>>,
    pub steps: u64,
    /// When true, log every executed instruction (debugging aid).
    pub trace: bool,
    instruction_observer: Option<InstructionObservation>,
    display_profile: Option<Box<performance::Profile>>,
    diagnostic_markers: diagnostic_markers::DiagnosticMarkers,
    sorting: bool,
    threads: pthreads::Threads,
    guest_callbacks: stub_callbacks::GuestCallbacks,
    tlv: tlv::ThreadLocals,
    next_thread_slice: u64,
    fast_pair_probe: bool,
    fast_scalar_fp_memory: bool,
    fast_instruction_slice: bool,
}

impl Machine {
    pub fn new(
        cpu: CpuState,
        memory: GuestMemory,
        stubs: StubRegistry,
        resolved: Vec<ResolvedImport>,
    ) -> Self {
        let stub_map: std::collections::HashMap<_, _> = resolved
            .into_iter()
            .map(|r| (r.stub_addr, std::sync::Arc::new(r)))
            .collect();
        let stub_lo = stub_map.keys().copied().min().unwrap_or(u64::MAX);
        let stub_hi = stub_map.keys().copied().max().unwrap_or(0);
        Self {
            cpu,
            memory,
            stubs,
            stub_range: stub_lo..=stub_hi,
            stub_map,
            steps: 0,
            trace: false,
            instruction_observer: None,
            display_profile: None,
            diagnostic_markers: diagnostic_markers::DiagnosticMarkers::default(),
            sorting: false,
            threads: pthreads::Threads::default(),
            guest_callbacks: stub_callbacks::GuestCallbacks::default(),
            tlv: tlv::ThreadLocals::default(),
            next_thread_slice: 2048,
            // These paths have differential coverage against the scalar
            // implementations. They are the default interpreter paths; set the
            // corresponding variable to "0" to force the reference path.
            fast_pair_probe: std::env::var_os("WINEGLASS_FAST_PAIR_PROBE").as_deref()
                != Some(std::ffi::OsStr::new("0")),
            fast_instruction_slice: std::env::var_os("WINEGLASS_FAST_INSTRUCTION_SLICE").as_deref()
                != Some(std::ffi::OsStr::new("0")),
            fast_scalar_fp_memory: std::env::var_os("WINEGLASS_FAST_SCALAR_FP_MEMORY").as_deref()
                != Some(std::ffi::OsStr::new("0")),
        }
    }

    pub fn set_instruction_observer(&mut self, observer: Option<InstructionObserver>) {
        self.instruction_observer = observer.map(InstructionObservation::Plain);
    }

    /// Read-only, worker-only observation of two caller PCs. Check the PCs
    /// before querying the virtual pthread identity or invoking the observer.
    /// The word passed here has already been fetched for normal execution.
    pub fn set_guest_call_pair_observer(
        &mut self,
        call_pc: u64,
        return_pc: u64,
        previous: Option<InstructionObserver>,
        observer: GuestPairObserver,
    ) {
        self.instruction_observer = Some(InstructionObservation::GuestCallPair {
            call_pc,
            return_pc,
            previous,
            observer,
        });
    }

    /// Enable bounded performance profiling for explicitly marked display
    /// callback batches. Off by default; unrelated guest calls are not sampled.
    pub fn set_display_callback_profiling(&mut self, enabled: bool) {
        self.display_profile = enabled.then(|| Box::new(performance::Profile::default()));
    }

    pub fn begin_display_callback_profile(&mut self) {
        if let Some(p) = &mut self.display_profile {
            p.begin(self.steps);
        }
    }

    pub fn end_display_callback_profile(
        &mut self,
        elapsed: Duration,
    ) -> Option<SlowCallbackReport> {
        self.display_profile.as_mut()?.finish(elapsed, self.steps)
    }

    pub fn stub_for_addr(&self, addr: u64) -> Option<&ResolvedImport> {
        if !self.stub_range.contains(&addr) {
            return None;
        }
        self.stub_map.get(&addr).map(std::sync::Arc::as_ref)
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
        let code = self.call_guest_callback(fn_addr, args, fp_args, max_steps)?;
        Ok(self.outcome(code))
    }

    /// Like call_guest without copying the cumulative debug log on every frame.
    pub fn call_guest_callback(
        &mut self,
        fn_addr: u64,
        args: &[u64],
        fp_args: &[f64],
        max_steps: u64,
    ) -> Result<i64, ExecError> {
        self.call_guest_callback_with_budget(fn_addr, args, fp_args, Some(max_steps), None)
    }

    /// Use a wall-clock watchdog instead of an instruction count for the outer callback.
    /// This does not preempt a synchronous host operation that has not returned.
    pub fn call_guest_callback_with_timeout(
        &mut self,
        fn_addr: u64,
        args: &[u64],
        fp_args: &[f64],
        timeout: Duration,
    ) -> Result<i64, ExecError> {
        self.call_guest_callback_with_budget(fn_addr, args, fp_args, None, Some(timeout))
    }

    fn call_guest_callback_with_budget(
        &mut self,
        fn_addr: u64,
        args: &[u64],
        fp_args: &[f64],
        max_steps: Option<u64>,
        timeout: Option<Duration>,
    ) -> Result<i64, ExecError> {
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
        let result = self.run_to_exit_with_budget(
            max_steps.map(|limit| start_steps.saturating_add(limit)),
            timeout,
        );
        let fp_environment = self.cpu.fp_environment;
        self.cpu = saved;
        self.cpu.fp_environment = fp_environment;
        result
    }

    pub fn run(&mut self, max_steps: u64) -> Result<RunOutcome, ExecError> {
        let start_steps = self.steps;
        let code = self.run_to_exit(start_steps.saturating_add(max_steps))?;
        Ok(self.outcome(code))
    }

    fn outcome(&self, code: i64) -> RunOutcome {
        let missing_imports = self
            .stub_map
            .values()
            .filter(|r| !r.known)
            .map(|r| r.name.clone())
            .collect();
        RunOutcome {
            exit_code: code,
            steps: self.steps,
            stdout: String::from_utf8_lossy(&self.stubs.stdout).into_owned(),
            stub_log: self.stubs.log.snapshot(),
            stub_calls_total: self.stubs.log.total(),
            missing_imports,
        }
    }

    fn run_to_exit(&mut self, step_limit: u64) -> Result<i64, ExecError> {
        self.run_to_exit_with_budget(Some(step_limit), None)
    }

    fn run_to_exit_with_budget(
        &mut self,
        step_limit: Option<u64>,
        timeout: Option<Duration>,
    ) -> Result<i64, ExecError> {
        let result =
            self.run_to_exit_inner(step_limit, timeout.map(|limit| (Instant::now(), limit)));
        if result.is_err() {
            self.unwind_active_guest_callbacks();
        }
        result
    }

    // Fuse a compiler-generated zero-fill loop. Match every instruction and
    // register dependency; never match guest addresses or a game identity.
    fn try_bulk_zero_loop(&mut self, budget: u64) {
        let _ = self.bulk_zero_loop(budget);
    }

    fn bulk_zero_loop(&mut self, budget: u64) -> Option<()> {
        const BRANCH: u32 = 0x54ff_ff81; // B.NE -16
        static ZERO: [u8; 4096 * 8] = [0; 4096 * 8];
        if budget < 40
            || self.trace
            || self.instruction_observer.is_some()
            || self.display_profile.is_some()
            || self.active_has_guest_callback()
        {
            return None;
        }
        let pc = self.cpu.pc;
        let code_end = pc.checked_add(20)?;
        if self.memory.instruction(pc + 16).ok()? != BRANCH
            || (0..5).any(|i| self.stub_for_addr(pc + i * 4).is_some())
        {
            return None;
        }
        let load = self.memory.instruction(pc).ok()?;
        let store = self.memory.instruction(pc + 4).ok()?;
        let add = self.memory.instruction(pc + 8).ok()?;
        let cmp = self.memory.instruction(pc + 12).ok()?;
        if load & 0xffc0_03e0 != 0xf940_03e0 // LDR Xbase,[SP,#imm]
            || store & 0xffe0_fc1f != 0xf820_781f // STR XZR,[Xbase,Xindex,LSL #3]
            || add & 0xffff_fc00 != 0x9100_0400 // ADD Xindex,Xindex,#1
            || cmp & 0xffc0_001f != 0xf100_001f
        // CMP Xindex,#imm
        {
            return None;
        }
        let base_r = load & 31;
        let index_r = add & 31;
        if base_r == 31
            || index_r == 31
            || base_r == index_r
            || (store >> 5) & 31 != base_r
            || (store >> 16) & 31 != index_r
            || (add >> 5) & 31 != index_r
            || (cmp >> 5) & 31 != index_r
        {
            return None;
        }
        let index = self.cpu.x[index_r as usize];
        let limit = u64::from((cmp >> 10) & 4095);
        let count = limit.checked_sub(index)?.min(budget / 5);
        if count < 8 {
            return None;
        }
        let slot = self
            .cpu
            .sp
            .checked_add(u64::from((load >> 10) & 4095) * 8)?;
        let slot_end = slot.checked_add(8)?;
        let base = self.memory.read_u64(slot).ok()?;
        let start = base.checked_add(index * 8)?;
        let end = start.checked_add(count * 8)?;
        // A store that changes the pointer or the loop instructions needs
        // scalar execution. Likewise, leave individual memory faults to it.
        if (start < slot_end && slot < end) || (start < code_end && pc < end) {
            return None;
        }
        self.memory
            .write_bytes(start, &ZERO[..(count * 8) as usize])
            .ok()?;
        let next = index + count;
        self.cpu.x[base_r as usize] = base;
        self.cpu.x[index_r as usize] = next;
        self.cpu
            .set_flags_sub(next, limit, next.wrapping_sub(limit), 64);
        self.cpu.pc = if next == limit { code_end } else { pc };
        self.steps += count * 5;
        Some(())
    }

    // Fuse only complete nonmatching iterations of this ordinary compiler
    // loop. Execute the actual matching iteration with the interpreter.
    fn bulk_byte_scan(&mut self, budget: u64) -> Option<()> {
        if budget < 48
            || self.trace
            || self.instruction_observer.is_some()
            || self.display_profile.is_some()
            || self.active_has_guest_callback()
        {
            return None;
        }
        let pc = self.cpu.pc;
        let done = pc.checked_add(24)?;
        if self.memory.instruction(pc + 20).ok()? != 0x54ff_ff61
            || self.memory.instruction(pc + 8).ok()? != 0x5400_00a0
            || (0..6).any(|i| self.stub_for_addr(pc + i * 4).is_some())
        {
            return None;
        }
        let load = self.memory.instruction(pc).ok()?;
        let cmp = self.memory.instruction(pc + 4).ok()?;
        let add = self.memory.instruction(pc + 12).ok()?;
        let sub = self.memory.instruction(pc + 16).ok()?;
        if load & 0xffff_fc00 != 0x3940_0000 // LDRB Wbyte,[Xptr]
            || cmp & 0xffc0_001f != 0x7100_001f // CMP Wbyte,#imm
            || add & 0xffff_fc00 != 0x9100_0400 // ADD Xptr,Xptr,#1
            || sub & 0xffff_fc00 != 0xf100_0400
        // SUBS Xcount,Xcount,#1
        {
            return None;
        }
        let byte_r = load & 31;
        let ptr_r = (load >> 5) & 31;
        let count_r = sub & 31;
        if byte_r == 31
            || ptr_r == 31
            || count_r == 31
            || byte_r == ptr_r
            || byte_r == count_r
            || ptr_r == count_r
            || (cmp >> 5) & 31 != byte_r
            || (sub >> 5) & 31 != count_r
            || add & 31 != ptr_r
            || (add >> 5) & 31 != ptr_r
        {
            return None;
        }
        let needle = u8::try_from((cmp >> 10) & 4095).ok()?;
        let ptr = self.cpu.x[ptr_r as usize];
        let count = self.cpu.x[count_r as usize];
        let limit = count.min(budget / 6);
        if limit < 8 {
            return None;
        }
        let scanned = self
            .memory
            .find_byte(ptr, limit, 0, needle)
            .ok()?
            .unwrap_or(limit);
        if scanned < 8 {
            return None;
        }
        let next_ptr = ptr.checked_add(scanned)?;
        self.cpu.x[byte_r as usize] = u64::from(self.memory.read_u8(next_ptr - 1).ok()?);
        self.cpu.x[ptr_r as usize] = next_ptr;
        let remaining = count - scanned;
        self.cpu.x[count_r as usize] = remaining;
        self.cpu.set_flags_sub(remaining + 1, 1, remaining, 64);
        self.cpu.pc = if remaining == 0 { done } else { pc };
        self.steps += scanned * 6;
        Some(())
    }

    // In a diagnostic-free slice, thread callbacks and imports exit to the
    // scalar loop. Keep the same decoder, memory checks and fresh fetches.
    #[inline(never)]
    fn try_unobserved_slice(&mut self, max_count: u32) -> Result<u32, ExecError> {
        if self.trace
            || self.instruction_observer.is_some()
            || self.display_profile.is_some()
            || !self.guest_callbacks.is_empty()
        {
            return Ok(0);
        }
        let mut done = 0;
        while done < max_count {
            let pc = self.cpu.pc;
            if pc == EXIT_SENTINEL
                || pc == stub_callbacks::CALLBACK_RETURN
                || self.stub_range.contains(&pc)
            {
                break;
            }
            let lr = self.cpu.x[30];
            let word = self
                .memory
                .instruction(pc)
                .map_err(|error| ExecError::GuestMemoryFault { pc, lr, error })?;
            // Existing bulk-loop fusions must retain their original bounds.
            if matches!(word, 0x54ff_ff81 | 0x54ff_ff61) {
                break;
            }
            self.steps += 1;
            let next = pc.wrapping_add(4);
            self.cpu.pc = next;
            if let Err(e) = self.execute(word, pc, next) {
                return Err(match e {
                    ExecError::Memory(error) => ExecError::GuestMemoryFault { pc, lr, error },
                    other => other,
                });
            }
            if self.cpu.pc == 0
                && pc != 0
                && !self.memory.is_mapped(0, 4)
                && self.stub_for_addr(0).is_none()
            {
                return Err(ExecError::GuestNullControlTransfer {
                    source_pc: pc,
                    word: self.memory.instruction(pc).ok(),
                    error: Box::new(ExecError::GuestMemoryFault {
                        pc: 0,
                        lr: self.cpu.x[30],
                        error: MemoryError::Unmapped { addr: 0, len: 4 },
                    }),
                });
            }
            done += 1;
        }
        Ok(done)
    }

    fn run_to_exit_inner(
        &mut self,
        step_limit: Option<u64>,
        watchdog: Option<(Instant, Duration)>,
    ) -> Result<i64, ExecError> {
        let mut iterations = 0u32;
        loop {
            if let Some((started, timeout)) = watchdog {
                if iterations % 1024 == 0 && started.elapsed() >= timeout {
                    return Err(ExecError::CallbackDeadline {
                        timeout,
                        pc: self.cpu.pc,
                    });
                }
                iterations = iterations.wrapping_add(1);
            }
            let mut waiting = self.threads.main_waiting();
            if waiting || self.steps >= self.next_thread_slice {
                self.pump_pthreads()?;
                self.next_thread_slice = self.steps.saturating_add(2048);
                waiting = self.threads.main_waiting();
            }
            if let Some(max_steps) = step_limit.filter(|&limit| self.steps >= limit) {
                return Err(ExecError::StepLimit {
                    max_steps,
                    pc: self.cpu.pc,
                });
            }
            if waiting {
                continue;
            }
            if self.fast_instruction_slice {
                // Stop at the same watchdog, scheduler, and explicit budget boundaries.
                let watchdog_room = if watchdog.is_some() {
                    1024 - (iterations.wrapping_sub(1) & 1023)
                } else {
                    SLICE_CAP
                };
                let until = self.next_thread_slice.min(step_limit.unwrap_or(u64::MAX));
                let count = u64::from(watchdog_room.min(SLICE_CAP))
                    .min(until.saturating_sub(self.steps)) as u32;
                let done = self.try_unobserved_slice(count)?;
                if done != 0 {
                    if watchdog.is_some() {
                        iterations = iterations.wrapping_add(done - 1);
                    }
                    if let Some(max_steps) = step_limit.filter(|&limit| self.steps >= limit) {
                        return Err(ExecError::StepLimit {
                            max_steps,
                            pc: self.cpu.pc,
                        });
                    }
                    continue;
                }
            }
            let previous_pc = self.cpu.pc;
            if let Some(code) = self.step_with_memory_fault_pc()? {
                if let Some((started, timeout)) = watchdog {
                    if started.elapsed() >= timeout {
                        return Err(ExecError::CallbackDeadline {
                            timeout,
                            pc: self.cpu.pc,
                        });
                    }
                }
                return Ok(code);
            }
            if self.cpu.pc.checked_add(16) == Some(previous_pc) {
                let ceiling = step_limit.unwrap_or(u64::MAX).min(self.next_thread_slice);
                self.try_bulk_zero_loop(ceiling.saturating_sub(self.steps));
            } else if self.cpu.pc.checked_add(20) == Some(previous_pc) {
                let ceiling = step_limit.unwrap_or(u64::MAX).min(self.next_thread_slice);
                self.bulk_byte_scan(ceiling.saturating_sub(self.steps));
            }
            if let Some(max_steps) = step_limit.filter(|&limit| self.steps >= limit) {
                return Err(ExecError::StepLimit {
                    max_steps,
                    pc: self.cpu.pc,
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
                                return Err(ExecError::StepLimit {
                                    max_steps: end,
                                    pc: self.cpu.pc,
                                });
                            }
                            if let Some(code) = self.step_with_memory_fault_pc()? {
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

    fn step_with_memory_fault_pc(&mut self) -> Result<Option<i64>, ExecError> {
        let pc = self.cpu.pc;
        let lr = self.cpu.x[30];
        let result = self.step().map_err(|error| match error {
            ExecError::Memory(error) => ExecError::GuestMemoryFault { pc, lr, error },
            other => other,
        })?;
        if result.is_none()
            && self.cpu.pc == 0
            && pc != 0
            && !self.memory.is_mapped(0, 4)
            && self.stub_for_addr(0).is_none()
        {
            // Fail exactly as on the next instruction fetch, but keep the
            // source of the control transfer instead of only printing zeroes.
            let word = if self.stub_for_addr(pc).is_none() {
                self.memory.instruction(pc).ok()
            } else {
                None
            };
            let error = ExecError::GuestMemoryFault {
                pc: 0,
                lr: self.cpu.x[30],
                error: MemoryError::Unmapped { addr: 0, len: 4 },
            };
            self.unwind_active_guest_callbacks();
            return Err(ExecError::GuestNullControlTransfer {
                source_pc: pc,
                word,
                error: Box::new(error),
            });
        }
        Ok(result)
    }
    /// Returns Some(exit_code) when the guest exits, None to continue.
    fn step_instruction(&mut self) -> Result<Option<i64>, ExecError> {
        let pc = self.cpu.pc;
        if pc == EXIT_SENTINEL {
            return Ok(Some(self.cpu.x[0] as i64));
        }
        if let Some(res) = self
            .stub_range
            .contains(&pc)
            .then(|| self.stub_map.get(&pc).cloned())
            .flatten()
        {
            let call_site = self.cpu.x[30];
            // dispatch_fp records arguments even on a miss. A proven and
            // unhandled diagnostic marker must never take that path.
            if self.skip_certified_gl_marker(pc, &res.name, call_site) {
                return Ok(None);
            }
            let args: [u64; 8] = self.cpu.x[0..8].try_into().unwrap();
            let fp_args: [u64; 8] = self.cpu.fp[0..8].try_into().unwrap();
            let dispatch_probe = self
                .display_profile
                .as_mut()
                .and_then(|p| p.start_dispatch(&res.name));
            self.stubs.on_main_thread = self.threads.on_main_thread();
            let dispatch = self.stubs.dispatch_fp(
                &res.name,
                args,
                fp_args,
                call_site,
                pc,
                self.cpu.sp,
                self.cpu.x,
                &mut self.memory,
            );
            if let Some(probe) = dispatch_probe {
                if let Some(p) = &mut self.display_profile {
                    p.finish_dispatch(probe);
                }
            }
            match dispatch {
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
                Some(StubOutcome::ReturnFloatWithErrno { bits, errno }) => {
                    let ptr = self.pthread_errno_address()?;
                    self.memory.write_u32(ptr, errno)?;
                    self.cpu.fp[0] = bits;
                    self.cpu.fp_hi[0] = 0;
                    self.cpu.pc = call_site;
                    return Ok(None);
                }
                Some(StubOutcome::GuestWait(request)) => {
                    self.park_guest_stub_wait(request, call_site)?;
                    return Ok(None);
                }
                Some(StubOutcome::GuestCallback(request)) => {
                    self.begin_guest_callback(request, call_site)?;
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
                Some(StubOutcome::ReturnWithErrno { value, errno }) => {
                    let ptr = self.pthread_errno_address()?;
                    self.memory.write_u32(ptr, errno)?;
                    self.cpu.x[0] = value;
                    self.cpu.pc = call_site;
                    return Ok(None);
                }
                Some(StubOutcome::CxxThreadKey) => {
                    self.cpu.x[0] = self.libcpp_thread_key_address()?;
                    self.cpu.pc = call_site;
                    return Ok(None);
                }
                Some(StubOutcome::JumpBuffer(restore)) => {
                    // Opaque guest buffer for the AAPCS64 nonvolatile registers, LR and SP.
                    let mut data = [0u8; 168];
                    if restore {
                        data.copy_from_slice(&self.memory.read_bytes(args[0], 168)?);
                    }
                    let cpu = &mut self.cpu;
                    let saved = cpu.x[19..31]
                        .iter_mut()
                        .chain([&mut cpu.sp])
                        .chain(&mut cpu.fp[8..16]);
                    for (word, reg) in data.chunks_exact_mut(8).zip(saved) {
                        if restore {
                            *reg = u64::from_le_bytes(word.try_into().unwrap());
                        } else {
                            word.copy_from_slice(&reg.to_le_bytes());
                        }
                    }
                    if !restore {
                        self.memory.write_bytes(args[0], &data)?;
                    }
                    cpu.x[0] = if !restore {
                        0
                    } else if args[1] as u32 == 0 {
                        1
                    } else {
                        args[1] as u32 as u64
                    };
                    cpu.pc = cpu.x[30];
                    return Ok(None);
                }
                Some(StubOutcome::TlvBootstrap) => {
                    self.cpu.x[0] = self.macho_tlv_address(args[0])?;
                    self.cpu.pc = call_site;
                    return Ok(None);
                }
                Some(StubOutcome::TlvAtExit) => {
                    self.register_macho_tlv_exit(args[0], args[1])?;
                    self.cpu.pc = call_site;
                    return Ok(None);
                }
                Some(StubOutcome::ErrnoAddress) => {
                    self.cpu.x[0] = self.pthread_errno_address()?;
                    self.cpu.pc = call_site;
                    return Ok(None);
                }
                Some(StubOutcome::Pthread) => {
                    self.pthread_call(res.name.trim_start_matches('_'), args, call_site)?;
                    return Ok(None);
                }
                Some(StubOutcome::Sort) => {
                    if self.active_has_guest_callback() {
                        return Err(ExecError::GuestCallback {
                            pc,
                            reason: "legacy sort trampoline cannot run inside a continuation",
                        });
                    }
                    if self.sorting {
                        return Err(ExecError::StepLimit {
                            max_steps: self.steps,
                            pc: self.cpu.pc,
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
        if self.steps & (performance::STRIDE - 1) == 0 {
            if let Some(p) = &mut self.display_profile {
                p.sample_pc(pc);
            }
        }
        match self.instruction_observer {
            Some(InstructionObservation::Plain(observer)) => observer(&self.cpu, &self.memory),
            Some(InstructionObservation::GuestCallPair {
                call_pc,
                return_pc,
                previous,
                observer,
            }) => {
                if (pc == call_pc || pc == return_pc) && !self.threads.on_main_thread() {
                    observer(self.threads.current_id(), word, &self.cpu, &self.memory);
                }
                if let Some(previous) = previous {
                    previous(&self.cpu, &self.memory);
                }
            }
            None => {}
        }
        if self.trace {
            eprintln!(
                "[wineglass:trace] pc=0x{pc:x} word=0x{word:08x} x0=0x{:x} x19=0x{:x} x30=0x{:x} sp=0x{:x}",
                self.cpu.x[0], self.cpu.x[19], self.cpu.x[30], self.cpu.sp
            );
        }
        self.steps += 1;
        let next = pc.wrapping_add(4);
        self.cpu.pc = next;
        self.execute(word, pc, next)?;
        Ok(None)
    }

    #[inline]
    fn execute(&mut self, w: u32, pc: u64, next: u64) -> Result<(), ExecError> {
        if self.execute_hot(w, pc, next) {
            return Ok(());
        }
        if w & 0x3e00_0000 == 0x3800_0000 {
            if Self::is_extra_integer_memory(w) {
                return self
                    .exec_extra(w, pc)
                    .unwrap_or(Err(ExecError::UnsupportedInstruction { pc, word: w }));
            }
            return self.execute_integer_memory(w);
        }
        if w & 0x3e00_0000 == 0x2800_0000 && self.fast_pair_probe {
            return self.execute_integer_pair(w);
        }
        if w & 0xbe80_0000 == 0xbc00_0000
            && self.fast_scalar_fp_memory
            && Self::canonical_scalar_fp_memory(w)
        {
            return self.execute_fp_memory(w);
        }
        use scalar_fp_route::ScalarFpRoute;
        match scalar_fp_route::scalar_fp_route(w) {
            ScalarFpRoute::Scalar => self.execute_fp(w, pc),
            ScalarFpRoute::Fused => self.execute_fp_fused(w, pc),
            ScalarFpRoute::Fallback => self.execute_legacy(w, pc, next),
        }
    }

    /// Fast decode for the most common integer/branch encodings. Each arm is
    /// a verbatim copy of the semantics in `execute_legacy`; anything unusual
    /// (reserved encodings, errors) returns false and takes the general path.
    #[inline(always)]
    fn execute_hot(&mut self, w: u32, pc: u64, next: u64) -> bool {
        let cpu = &mut self.cpu;
        match (w >> 25) & 0xF {
            // Data processing, immediate (100x)
            0b1000 | 0b1001 => {
                match (w >> 23) & 0x7 {
                    // ADD/SUB immediate
                    0b010 | 0b011 => {
                        let sf64 = w >> 31 != 0;
                        let sub = (w >> 30) & 1 != 0;
                        let setflags = (w >> 29) & 1 != 0;
                        let mut imm = u64::from((w >> 10) & 0xFFF);
                        if (w >> 22) & 1 != 0 {
                            imm <<= 12;
                        }
                        let a = cpu.read_sp((w >> 5) & 0x1F);
                        let rd = w & 0x1F;
                        let r = if sub {
                            a.wrapping_sub(imm)
                        } else {
                            a.wrapping_add(imm)
                        };
                        if setflags {
                            cpu.flags_addsub(a, imm, r, sub, sf64);
                            cpu.write(rd, if sf64 { r } else { u64::from(r as u32) });
                        } else {
                            cpu.write_sp(rd, if sf64 { r } else { u64::from(r as u32) });
                        }
                        true
                    }
                    // MOVN/MOVZ/MOVK
                    0b101 => {
                        let opc = (w >> 29) & 0x3;
                        if opc == 0b01 {
                            return false;
                        }
                        let shift = ((w >> 21) & 0x3) * 16;
                        let imm16 = u64::from((w >> 5) & 0xFFFF);
                        let rd = w & 0x1F;
                        let val = match opc {
                            0b00 => !(imm16 << shift),
                            0b10 => imm16 << shift,
                            _ => (cpu.read(rd) & !(0xFFFFu64 << shift)) | (imm16 << shift),
                        };
                        cpu.write(
                            rd,
                            if w >> 31 != 0 {
                                val
                            } else {
                                u64::from(val as u32)
                            },
                        );
                        true
                    }
                    // Logical immediate
                    0b100 => {
                        let n_bit = (w >> 22) & 1;
                        let immr = (w >> 16) & 0x3F;
                        let imms = (w >> 10) & 0x3F;
                        let Some(imm) = decode_bitmask(n_bit, immr, imms) else {
                            return false;
                        };
                        let opc = (w >> 29) & 0x3;
                        let a = cpu.read((w >> 5) & 0x1F);
                        let r = match opc {
                            0b00 => a & imm,
                            0b01 => a | imm,
                            0b10 => a ^ imm,
                            _ => a & imm,
                        };
                        let sf64 = w >> 31 != 0;
                        let r = if sf64 { r } else { u64::from(r as u32) };
                        let rd = w & 0x1F;
                        if opc == 0b11 {
                            cpu.z = r == 0;
                            cpu.n = if sf64 {
                                r >> 63 != 0
                            } else {
                                (r >> 31) & 1 != 0
                            };
                            cpu.c = false;
                            cpu.v = false;
                            cpu.write(rd, r);
                        } else {
                            cpu.write_sp(rd, r);
                        }
                        true
                    }
                    // Bitfield (SBFM/BFM/UBFM)
                    0b110 => {
                        let opc = (w >> 29) & 0x3;
                        let immr = (w >> 16) & 0x3F;
                        let imms = (w >> 10) & 0x3F;
                        let sf64 = w >> 31 != 0;
                        let datasize: u32 = if sf64 { 64 } else { 32 };
                        if immr >= datasize || imms >= datasize || opc == 3 {
                            return false;
                        }
                        let rd = w & 0x1F;
                        let src = cpu.read((w >> 5) & 0x1F);
                        let src = if sf64 { src } else { u64::from(src as u32) };
                        let r = bitfield_move(opc, datasize, src, cpu.read(rd), immr, imms);
                        cpu.write(rd, if sf64 { r } else { u64::from(r as u32) });
                        true
                    }
                    _ => false,
                }
            }
            // Branches (101x)
            0b1010 | 0b1011 => {
                if w & 0x7C00_0000 == 0x1400_0000 {
                    // B / BL
                    let imm = sign_extend(i64::from(w & 0x03FF_FFFF), 26) << 2;
                    if w >> 31 != 0 {
                        cpu.x[30] = next;
                    }
                    cpu.pc = pc.wrapping_add(imm as u64);
                    true
                } else if w & 0xFF00_0010 == 0x5400_0000 {
                    // B.cond
                    if cpu.cond(w & 0xF) {
                        let imm = sign_extend(i64::from((w >> 5) & 0x7_FFFF), 19) << 2;
                        cpu.pc = pc.wrapping_add(imm as u64);
                    }
                    true
                } else if w & 0x7E00_0000 == 0x3400_0000 {
                    // CBZ / CBNZ
                    let v = cpu.read(w & 0x1F);
                    let is_zero = if w >> 31 != 0 { v == 0 } else { v as u32 == 0 };
                    if is_zero != ((w >> 24) & 1 != 0) {
                        let imm = sign_extend(i64::from((w >> 5) & 0x7_FFFF), 19) << 2;
                        cpu.pc = pc.wrapping_add(imm as u64);
                    }
                    true
                } else if w & 0x7E00_0000 == 0x3600_0000 {
                    // TBZ / TBNZ
                    let bit = ((w >> 31) << 5) | ((w >> 19) & 0x1F);
                    let set = (cpu.read(w & 0x1F) >> bit) & 1 == 1;
                    if set == ((w >> 24) & 1 != 0) {
                        let imm = sign_extend(i64::from((w >> 5) & 0x3FFF), 14) << 2;
                        cpu.pc = pc.wrapping_add(imm as u64);
                    }
                    true
                } else if w & 0xFFFF_FC1F == 0xD65F_0000 {
                    // RET
                    let rn = (w >> 5) & 0x1F;
                    cpu.pc = if rn == 30 { cpu.x[30] } else { cpu.read(rn) };
                    true
                } else {
                    false
                }
            }
            // Data processing, register (x101)
            0b0101 | 0b1101 => {
                match (w >> 24) & 0x1F {
                    // ADD/SUB shifted register (not extended)
                    0x0B if (w >> 21) & 1 == 0 => {
                        let sf64 = w >> 31 != 0;
                        let sub = (w >> 30) & 1 != 0;
                        let b = shift_val(
                            cpu.read((w >> 16) & 0x1F),
                            (w >> 22) & 0x3,
                            (w >> 10) & 0x3F,
                            w >> 31,
                        );
                        let a = cpu.read((w >> 5) & 0x1F);
                        let r = if sub {
                            a.wrapping_sub(b)
                        } else {
                            a.wrapping_add(b)
                        };
                        if (w >> 29) & 1 != 0 {
                            cpu.flags_addsub(a, b, r, sub, sf64);
                        }
                        cpu.write(w & 0x1F, if sf64 { r } else { u64::from(r as u32) });
                        true
                    }
                    // Logical shifted register
                    0x0A => {
                        let sf64 = w >> 31 != 0;
                        let opc = (w >> 29) & 0x3;
                        let mut b = shift_val(
                            cpu.read((w >> 16) & 0x1F),
                            (w >> 22) & 0x3,
                            (w >> 10) & 0x3F,
                            w >> 31,
                        );
                        if (w >> 21) & 1 != 0 {
                            b = !b;
                        }
                        let a = cpu.read((w >> 5) & 0x1F);
                        let r = match opc {
                            0b00 => a & b,
                            0b01 => a | b,
                            0b10 => a ^ b,
                            _ => a & b,
                        };
                        let out = if sf64 { r } else { u64::from(r as u32) };
                        if opc == 0b11 {
                            cpu.z = out == 0;
                            cpu.n = if sf64 {
                                (r >> 63) & 1 == 1
                            } else {
                                (r >> 31) & 1 == 1
                            };
                            cpu.c = false;
                            cpu.v = false;
                        }
                        cpu.write(w & 0x1F, out);
                        true
                    }
                    // Conditional select (CSEL/CSINC/CSINV/CSNEG)
                    0x1A if w & 0x3FE0_0800 == 0x1A80_0000 && (w >> 11) & 1 == 0 => {
                        let op = (w >> 30) & 1;
                        let op2 = (w >> 10) & 0x3;
                        if op2 > 1 {
                            return false;
                        }
                        let a = cpu.read((w >> 5) & 0x1F);
                        let b = cpu.read((w >> 16) & 0x1F);
                        let r = if cpu.cond((w >> 12) & 0xF) {
                            a
                        } else {
                            match (op, op2) {
                                (0, 0) => b,
                                (0, _) => b.wrapping_add(1),
                                (_, 0) => !b,
                                _ => b.wrapping_neg(),
                            }
                        };
                        cpu.write(w & 0x1F, if w >> 31 != 0 { r } else { u64::from(r as u32) });
                        true
                    }
                    // MADD / MSUB
                    0x1B if (w >> 29) & 0x3 == 0 && (w >> 21) & 0x7 == 0 => {
                        let a = cpu.read((w >> 5) & 0x1F);
                        let b = cpu.read((w >> 16) & 0x1F);
                        let acc = cpu.read((w >> 10) & 0x1F);
                        let prod = a.wrapping_mul(b);
                        let r = if (w >> 15) & 1 == 0 {
                            prod.wrapping_add(acc)
                        } else {
                            acc.wrapping_sub(prod)
                        };
                        cpu.write(w & 0x1F, if w >> 31 != 0 { r } else { u64::from(r as u32) });
                        true
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn execute_integer_pair(&mut self, w: u32) -> Result<(), ExecError> {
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
            // Only a fully validated combined read may skip the scalar pair.
            // Otherwise retain exact fault address/width and ordered behavior.
            let combined = if self.fast_pair_probe && matches!(opc, 0 | 2) {
                if scale == 8 {
                    self.memory.read_array::<16>(addr).ok().map(|bytes| {
                        let packed = u128::from_le_bytes(bytes);
                        (packed as u64, (packed >> 64) as u64)
                    })
                } else {
                    self.memory.read_array::<8>(addr).ok().map(|bytes| {
                        let packed = u64::from_le_bytes(bytes);
                        (u64::from(packed as u32), packed >> 32)
                    })
                }
            } else {
                None
            };
            let (v1, v2) = match combined {
                Some(pair) => pair,
                None => (
                    self.read_pair(addr, scale)?,
                    self.read_pair(addr.wrapping_add(scale as u64), scale)?,
                ),
            };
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
            let combined = if self.fast_pair_probe && matches!(opc, 0 | 2) {
                if scale == 8 {
                    let packed = u128::from(v1) | (u128::from(v2) << 64);
                    self.memory.write_bytes(addr, &packed.to_le_bytes()).is_ok()
                } else {
                    let packed = u64::from(v1 as u32) | (u64::from(v2 as u32) << 32);
                    self.memory.write_bytes(addr, &packed.to_le_bytes()).is_ok()
                }
            } else {
                false
            };
            // A rejected span wrote nothing. Scalar stores still commit the
            // first lane even if the second lane faults on a separate mapping.
            if !combined {
                self.write_pair(addr, scale, v1)?;
                self.write_pair(addr.wrapping_add(scale as u64), scale, v2)?;
            }
            if mode == 0b01 {
                self.cpu.write_sp(rn, base.wrapping_add(offset as u64));
            } else if mode == 0b11 {
                self.cpu.write_sp(rn, addr);
            }
        }
        Ok(())
    }

    fn execute_integer_memory(&mut self, w: u32) -> Result<(), ExecError> {
        // LDR/STR register offset & unscaled/pre/post immediate:
        // bits 29..24 = 111000 (bit21 distinguishes register-offset form)
        if (w & 0x0100_0000) == 0 {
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
            Ok(())
        } else {
            let size_bits = (w >> 30) & 0x3;
            let opc = (w >> 22) & 0x3;
            let imm12 = ((w >> 10) & 0xFFF) as u64;
            let rn = (w >> 5) & 0x1F;
            let rt = w & 0x1F;
            let addr = self.cpu.read_sp(rn).wrapping_add(imm12 << size_bits);
            let width_bytes = 1usize << size_bits;
            self.load_or_store(addr, width_bytes, opc, rt)?;
            Ok(())
        }
    }

    #[inline]
    fn canonical_scalar_fp_memory(w: u32) -> bool {
        // Caller distinguishes the S/D single-register family with op=00/01.
        w & 0x0100_0000 != 0 // unsigned immediate
            || if w & 0x0020_0000 != 0 {
                // Register offset requires mode 10 and a defined extension.
                w & 0x4c00 == 0x4800
            } else {
                // Unscaled, post-index, or pre-index; mode 10 is reserved.
                w & 0x0c00 != 0x0800
            }
    }

    #[inline]
    fn execute_fp_memory(&mut self, w: u32) -> Result<(), ExecError> {
        // LDR/STR FP/SIMD unsigned immediate (B/H/S/D): bits 29..24 = 111101
        if ((w >> 24) & 0x3F) == 0x3D {
            let size_bits = (w >> 30) & 0x3;
            let opc = (w >> 22) & 0x3;
            let imm12 = ((w >> 10) & 0xFFF) as u64;
            let rn = (w >> 5) & 0x1F;
            let rt = (w & 0x1F) as usize;
            let width_bytes = if size_bits == 0 && (opc & 0b10) != 0 {
                16 // Full Q register
            } else {
                1usize << size_bits
            };
            let shift = if width_bytes == 16 { 4 } else { size_bits };
            let addr = self.cpu.read_sp(rn).wrapping_add(imm12 << shift);
            self.load_or_store_fp(addr, width_bytes, (opc & 1) == 1, rt)?;
            return Ok(());
        }
        // LDR/STR FP/SIMD reg/unscaled/pre/post: bits 29..24 = 111100
        {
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
            self.load_or_store_fp(addr, width_bytes, (opc & 1) == 1, rt)?;
            if ((w >> 21) & 1) == 0 {
                let mode = (w >> 10) & 0x3;
                if mode == 0b01 || mode == 0b11 {
                    let imm9 = sign_extend(((w >> 12) & 0x1FF) as i64, 9);
                    self.cpu.write_sp(rn, base.wrapping_add(imm9 as u64));
                }
            }
            return Ok(());
        }
    }

    fn execute_legacy(&mut self, w: u32, pc: u64, next: u64) -> Result<(), ExecError> {
        // Branch/system encodings all have bits 28:26 == 0b101; skip those
        // tests entirely for data-processing and other groups.
        'branches: {
            if (w >> 26) & 7 != 0b101 {
                break 'branches;
            }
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
                // N/Z from result, C/V cleared â€” adjust:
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
            let r = if sf == 1 { r } else { u64::from(r as u32) };
            if opc == 0b11 {
                let width = if sf == 1 { 64 } else { 32 };
                self.cpu.z = r == 0;
                self.cpu.n = (r >> (width - 1)) & 1 == 1;
                self.cpu.c = false;
                self.cpu.v = false;
                self.cpu.write(rd, r); // ANDS/TST use XZR for Rd=31.
            } else {
                // AND/ORR/EOR immediate use SP/WSP for Rd=31, but their
                // source Rn=31 is always XZR/WZR.
                self.cpu.write_sp(rd, r);
            }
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
        if (w & 0x3FE0_0410) == 0x3A40_0000 {
            let sf = (w >> 31) & 1;
            let op_is_sub = ((w >> 30) & 1) == 1;
            let rm_or_imm5 = (w >> 16) & 0x1F;
            let cond = (w >> 12) & 0xF;
            let is_imm = w & (1 << 11) != 0;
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
        if (w & 0x3FE0_0800) == 0x1A80_0000 {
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
        // EL0 NZCV accesses expose only the current CPU's four condition flags.
        if w & 0xffdf_ffe0 == 0xd51b_4200 {
            let rt = w & 31;
            if w & (1 << 21) != 0 {
                let flags = (u64::from(self.cpu.n) << 31)
                    | (u64::from(self.cpu.z) << 30)
                    | (u64::from(self.cpu.c) << 29)
                    | (u64::from(self.cpu.v) << 28);
                self.cpu.write(rt, flags);
            } else {
                let flags = self.cpu.read(rt);
                self.cpu.n = flags & (1 << 31) != 0;
                self.cpu.z = flags & (1 << 30) != 0;
                self.cpu.c = flags & (1 << 29) != 0;
                self.cpu.v = flags & (1 << 28) != 0;
            }
            return Ok(());
        }
        if w & 0xffdf_ffc0 == 0xd51b_4400 && self.cpu.fp_system_register(w).is_some() {
            return Ok(());
        }
        if self.cpu.int_bitops(w).is_some() {
            return Ok(());
        }
        if w & 0x3e00_0000 == 0x3800_0000 {
            return self.execute_integer_memory(w);
        }
        // LDXP/LDAXP and STXP/STLXP for pairs of 64-bit registers.
        if w & 0xffff_0000 == 0xc87f_0000 || w & 0xffe0_0000 == 0xc820_0000 {
            let addr = self.cpu.read_sp((w >> 5) & 31);
            let (lo, hi) = (w & 31, (w >> 10) & 31);
            if w & (1 << 22) != 0 {
                let value = self.memory.read_u128(addr)?;
                self.cpu.write(lo, value as u64);
                self.cpu.write(hi, (value >> 64) as u64);
                self.memory.reservation = Some((addr, 16));
            } else {
                let ok = self.memory.reservation.take() == Some((addr, 16));
                if ok {
                    let value =
                        u128::from(self.cpu.read(lo)) | (u128::from(self.cpu.read(hi)) << 64);
                    self.memory.write_bytes(addr, &value.to_le_bytes())?;
                }
                self.cpu.write((w >> 16) & 31, (!ok) as u64);
            }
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
                let value = self.memory.read_scalar(addr, width)?;
                self.cpu.write(w & 31, value);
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
                let value = self.memory.read_scalar(addr, width)?;
                self.cpu.write(rt, value);
            } else {
                self.memory
                    .write_bytes(addr, &self.cpu.read(rt).to_le_bytes()[..width])?;
            }
            return Ok(());
        }
        // STP / LDP (pair): bits 29..25 = 10100
        if w & 0x3e00_0000 == 0x2800_0000 {
            return self.execute_integer_pair(w);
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
        // LDR literal FP/SIMD (S/D/Q): opc 011100 imm19 Rt
        if (w & 0x3F00_0000) == 0x1C00_0000 {
            let opc = (w >> 30) & 0x3;
            let imm19 = sign_extend(((w >> 5) & 0x7_FFFF) as i64, 19) << 2;
            let rt = (w & 0x1F) as usize;
            let addr = pc.wrapping_add(imm19 as u64);
            match opc {
                0b00 => self.cpu.fp[rt] = self.memory.read_u32(addr)? as u64,
                0b01 => self.cpu.fp[rt] = self.memory.read_u64(addr)?,
                0b10 => self.cpu.set_q(rt, self.memory.read_u128(addr)?),
                _ => return Err(ExecError::UnsupportedInstruction { pc, word: w }),
            }
            return Ok(());
        }
        if w & 0x3e00_0000 == 0x3c00_0000 {
            return self.execute_fp_memory(w);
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
                        self.cpu.set_q(reg, self.memory.read_u128(a)?);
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
        if let Some(result) = self.vector_replicate(w) {
            return result;
        }
        if self.cpu.extra_vector_op(w) {
            return Ok(());
        }
        if self.cpu.vector_permute(w).is_some()
            || self.cpu.vector_widen(w).is_some()
            || self.cpu.vector_pair_arith(w).is_some()
            || self.cpu.vector_fp_convert(w).is_some()
            || self.cpu.vector_fp_minmax(w).is_some()
            || self.cpu.fp_vector_unary(w).is_some()
            || self.cpu.vector_misc(w).is_some()
            || self.cpu.vector_round(w).is_some()
            || self.cpu.vector_mul(w).is_some()
            || self.cpu.vector_narrow(w).is_some()
            || self.cpu.vector_compare(w).is_some()
            || self.cpu.vector_int_convert(w).is_some()
            || self.cpu.vector_reduce(w).is_some()
            || self.cpu.vector_minmax(w).is_some()
            || self.cpu.vector_shift(w).is_some()
            || self.cpu.scalar_lane(w).is_some()
            || self.cpu.scalar_mul_by_element(w).is_some()
            || self.cpu.vector_table(w).is_some()
        {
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
        // MOVI/MVNI or ORR/BIC: 16-bit and 32-bit lanes with a byte shift.
        if w & 0x9ff8_0c00 == 0x0f00_0400 && (w >> 12) & 15 < 12 {
            let cmode = (w >> 12) & 15;
            let imm = ((w >> 16) & 7) << 5 | ((w >> 5) & 31);
            let lane = imm << ((cmode >> 1 & 3) * 8);
            let value = if cmode & 8 != 0 {
                (lane as u64) * 0x0001_0001_0001_0001
            } else {
                (lane as u64) * 0x0000_0001_0000_0001
            };
            let rd = (w & 31) as usize;
            let immediate = u128::from(value) | (u128::from(value) << 64);
            let invert = w & (1 << 29) != 0;
            let result = match (cmode & 1 != 0, invert) {
                (false, false) => immediate,
                (false, true) => !immediate,
                (true, false) => self.cpu.get_q(rd) | immediate,
                (true, true) => self.cpu.get_q(rd) & !immediate,
            };
            let mask = if w & (1 << 30) != 0 {
                u128::MAX
            } else {
                u128::from(u64::MAX)
            };
            self.cpu.set_q(rd, result & mask);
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
        // Double-precision 2D FADD/FSUB; Q=0 is reserved.
        match w & 0xffe0_fc00 {
            op @ (0x4e60_d400 | 0x4ee0_d400) => {
                let left = self.cpu.get_q(((w >> 5) & 31) as usize);
                let right = self.cpu.get_q(((w >> 16) & 31) as usize);
                let mut out = 0u128;
                for shift in [0, 64] {
                    let a = f64::from_bits((left >> shift) as u64);
                    let b = f64::from_bits((right >> shift) as u64);
                    let lane = if op == 0x4e60_d400 { a + b } else { a - b };
                    out |= u128::from(lane.to_bits()) << shift;
                }
                self.cpu.set_q((w & 31) as usize, out);
                return Ok(());
            }
            _ => {}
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
        // Do not mistake Advanced SIMD prefixes for scalar fused FP.
        if w & 0xff00_0000 == 0x1f00_0000 {
            return self.execute_fp_fused(w, pc);
        }

        if let Some(result) = self.exec_extra(w, pc) {
            return result;
        }
        Err(ExecError::UnsupportedInstruction { pc, word: w })
    }

    fn execute_fp_fused(&mut self, w: u32, pc: u64) -> Result<(), ExecError> {
        let ftype = (w >> 22) & 0x3;
        if ftype > 1 {
            return Err(ExecError::UnsupportedInstruction { pc, word: w });
        }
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
        Ok(())
    }

    fn execute_fp(&mut self, w: u32, pc: u64) -> Result<(), ExecError> {
        if self.cpu.scalar_frint_dynamic(w).is_some() {
            return Ok(());
        }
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

        // Fixed-point FCVTZS/FCVTZU: scale by 2^fbits, then truncate/saturate.
        if w & 0x7fbe_0000 == 0x1e18_0000 {
            let frac = 64 - ((w >> 10) & 63);
            if ftype > 1 || (sf == 0 && frac > 32) {
                return Err(ExecError::UnsupportedInstruction { pc, word: w });
            }
            let scaled = read_fp(&self.cpu, rn, is_double) * 2f64.powi(frac as i32);
            let out = match (sf, (w >> 16) & 1) {
                (0, 0) => scaled as i32 as u32 as u64,
                (0, _) => scaled as u32 as u64,
                (_, 0) => scaled as i64 as u64,
                _ => scaled as u64,
            };
            self.cpu.write(rd as u32, out);
            return Ok(());
        }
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
                (0, 4 | 5) => {
                    if ftype > 1 {
                        return Err(ExecError::UnsupportedInstruction { pc, word: w });
                    }
                    let rounded = read_fp(&self.cpu, rn, is_double).round();
                    let out = match (sf, opcode & 1) {
                        (0, 0) => rounded as i32 as u32 as u64,
                        (0, _) => rounded as u32 as u64,
                        (_, 0) => rounded as i64 as u64,
                        _ => rounded as u64,
                    };
                    self.cpu.write(rd as u32, out);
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
            if (4..=7).contains(&op) {
                if ftype > 1 || sf != 0 {
                    return Err(ExecError::UnsupportedInstruction { pc, word: w });
                }
                let out = vector_fp_minmax::fp_minmax_bits(
                    self.cpu.fp[rn],
                    self.cpu.fp[rm],
                    is_double,
                    op & 1 != 0,
                    op >= 6,
                );
                self.cpu.fp[rd] = out;
                self.cpu.fp_hi[rd] = 0;
                return Ok(());
            }
            let a = read_fp(&self.cpu, rn, is_double);
            let b = read_fp(&self.cpu, rm, is_double);
            let r = match op {
                0b0000 => a * b,
                0b0001 => a / b,
                0b0010 => a + b,
                0b0011 => a - b,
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
                // FRINTA S/D, round ties away. The guest currently uses the default FP environment.
                0b001100 if w & 0xff3f_fc00 == 0x1e26_4000 && ftype <= 1 => {
                    let bits = if is_double {
                        let raw = self.cpu.fp[rn];
                        let value = f64::from_bits(raw);
                        if value.is_nan() {
                            raw | 0x0008_0000_0000_0000
                        } else {
                            value.round().to_bits()
                        }
                    } else {
                        let raw = self.cpu.fp[rn] as u32;
                        let value = f32::from_bits(raw);
                        u64::from(if value.is_nan() {
                            raw | 0x0040_0000
                        } else {
                            value.round().to_bits()
                        })
                    };
                    self.cpu.set_q(rd, u128::from(bits));
                }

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
            self.memory
                .write_bytes(addr, &self.cpu.read(rt).to_le_bytes()[..width_bytes])?;
        } else {
            let v = self.memory.read_scalar(addr, width_bytes)?;
            let out = match opc {
                0b01 => v, // zero-extend (LDR/LDRB/LDRH)
                0b10 => sign_extend(v as i64, (width_bytes * 8) as u32) as u64, // sign-extend to 64b
                _ => (sign_extend(v as i64, (width_bytes * 8) as u32) as u32) as u64, // sign-extend to 32b
            };
            self.cpu.write(rt, out);
        }
        Ok(())
    }

    #[inline]
    fn load_or_store_fp(
        &mut self,
        addr: u64,
        width: usize,
        load: bool,
        rt: usize,
    ) -> Result<(), ExecError> {
        if width == 16 {
            if load {
                self.cpu.set_q(rt, self.memory.read_u128(addr)?);
            } else {
                self.memory
                    .write_bytes(addr, &self.cpu.get_q(rt).to_le_bytes())?;
            }
        } else if load {
            self.cpu.fp[rt] = self.memory.read_scalar(addr, width)?;
        } else {
            self.memory
                .write_bytes(addr, &self.cpu.fp[rt].to_le_bytes()[..width])?;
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

    #[test]
    fn fast_pair_probe_matches_unsigned_lanes_faults_and_writeback() {
        for program in [
            vec![0xa9000c22, 0xa9401424], // STP X2,X3,[X1]; LDP X4,X5,[X1]
            vec![0x29000c22, 0x29401424], // STP W2,W3,[X1]; LDP W4,W5,[X1]
            vec![0xa8810c22, 0xa9ff1424], // STP post +16; LDP pre -16
        ] {
            for (base, regions) in [
                (0x2200, [(0x2000, 0x1000), (0x3000, 0x1000)]),
                (0x2ffc, [(0x2000, 0x2000), (0, 0)]), // legal unaligned cross-page
                (0x2ff8, [(0x2000, 0x1000), (0x3000, 0x1000)]), // per-lane mappings
                (0x2ff8, [(0x2000, 0x1000), (0, 0)]), // partial store fault
                (0x2ffc, [(0x2000, 0x1000), (0, 0)]), // first-lane fault
            ] {
                let setup = |fast| {
                    let mut memory = GuestMemory::new();
                    memory.map_region(0x1000, 0x1000);
                    for (at, size) in regions {
                        memory.map_region(at, size)
                    }
                    for (i, &word) in program.iter().enumerate() {
                        memory.write_u32(0x1000 + 4 * i as u64, word).unwrap()
                    }
                    let mut m = Machine::new(
                        CpuState::new(0x1000, 0),
                        memory,
                        StubRegistry::new(),
                        vec![],
                    );
                    m.fast_pair_probe = fast;
                    m.cpu.x[1] = base;
                    m.cpu.x[2] = 0x1234_5678_89ab_cdef;
                    m.cpu.x[3] = 0x8776_6554_4332_2110;
                    m.cpu.x[4] = u64::MAX;
                    m.cpu.x[5] = u64::MAX;
                    m.memory.reservation = Some((base + 8, 8));
                    m
                };
                let (mut a, mut b) = (setup(false), setup(true));
                for _ in 0..program.len() {
                    let ra = a.step_with_memory_fault_pc();
                    let rb = b.step_with_memory_fault_pc();
                    assert_eq!(ra, rb, "base={base:#x} program={program:x?}");
                    assert_eq!(a.cpu.x, b.cpu.x);
                    assert_eq!(a.cpu.pc, b.cpu.pc);
                    assert_eq!(a.steps, b.steps);
                    assert_eq!(a.memory.reservation, b.memory.reservation);
                    for (at, size) in regions {
                        assert_eq!(
                            a.memory.read_bytes(at, size as usize),
                            b.memory.read_bytes(at, size as usize)
                        );
                    }
                    if ra.is_err() {
                        break;
                    }
                }
            }
        }
        // On second-lane load failure, both destination registers must stay unchanged.
        let mut a = machine_with_code(&[0xa9401424], 0x1000);
        let mut b = machine_with_code(&[0xa9401424], 0x1000);
        for m in [&mut a, &mut b] {
            m.memory.map_region(0x100000, 8);
            m.memory.write_u64(0x100000, 3).unwrap();
            m.cpu.x[1] = 0x100000;
            m.cpu.x[4] = 9;
            m.cpu.x[5] = 11;
        }
        a.fast_pair_probe = false;
        b.fast_pair_probe = true;
        assert_eq!(a.step_with_memory_fault_pc(), b.step_with_memory_fault_pc());
        assert_eq!(b.cpu.x[4..6], [9, 11]);
    }

    #[test]
    fn fast_scalar_fp_memory_preserves_full_step_and_fault_state() {
        for size in [0u32, 1, 2, 3] {
            for op in [0u32, 1, 2, 3] {
                for addr_bits in [
                    0x100_1c00, 0x000_0000, 0x01f_f400, 0x000_8c00, 0x000_8800, 0x026_c800,
                    0x026_e800, 0x026_d800, 0x026_5800, 0x026_2000,
                ] {
                    for base in [0x2ffc, 0x10ffc, 0x11000] {
                        for rn in [1u32, 31] {
                            let word =
                                0x3c00_0000 | size << 30 | op << 22 | addr_bits | rn << 5 | 7;
                            let setup = |enabled| {
                                let mut m = machine_with_code(&[word, 0xd65f03c0], 0x1000);
                                m.fast_scalar_fp_memory = enabled;
                                m.cpu.x[1] = base;
                                m.cpu.sp = base;
                                m.cpu.x[6] = 4;
                                m.cpu.fp[7] = 0xfedcb_a98765_43210;
                                m.cpu.fp_hi[7] = 0x7654_3210_89ab_cdef;
                                m.memory.write_bytes(0x2fd0, &[0x35; 96]).unwrap();
                                m.memory.write_bytes(0x10fd0, &[0x51; 48]).unwrap();
                                m
                            };
                            let mut a = setup(false);
                            let mut b = setup(true);
                            assert_eq!(
                                format!("{:?}", a.step_with_memory_fault_pc()),
                                format!("{:?}", b.step_with_memory_fault_pc()),
                                "{word:#010x}"
                            );
                            assert_eq!(
                                format!("{:?}", a.cpu),
                                format!("{:?}", b.cpu),
                                "{word:#010x}"
                            );
                            assert_eq!(a.steps, b.steps, "{word:#010x}");
                            for (addr, len) in [(0x2fd0, 96), (0x10fd0, 48)] {
                                assert_eq!(
                                    a.memory.read_bytes(addr, len).unwrap(),
                                    b.memory.read_bytes(addr, len).unwrap(),
                                    "{word:#010x}"
                                );
                            }
                        }
                    }
                }
            }
        }
        assert!(Machine::canonical_scalar_fp_memory(0xbc40_4520));
        assert!(Machine::canonical_scalar_fp_memory(0xbc6c_6961));
        assert!(!Machine::canonical_scalar_fp_memory(0xbc00_8800));
    }

    #[test]
    fn bulk_byte_scan_stops_before_match_and_preserves_flags() {
        let code = [
            0x3940014c, 0x7100ed9f, 0x540000a0, 0x9100054a, 0xf100056b, 0x54ffff61, 0xd65f03c0,
            0xd65f03c0,
        ];
        let setup = || {
            let mut m = machine_with_code(&code, 0x1000);
            let mut data = [b'x'; 128];
            data[23] = b';';
            m.memory.write_bytes(0x2ff0, &data).unwrap();
            m.cpu.x[10] = 0x2ff0;
            m.cpu.x[11] = data.len() as u64;
            m
        };
        let mut fast = setup();
        let mut scalar = setup();
        for _ in 0..60 {
            scalar.step().unwrap();
        }
        fast.bulk_byte_scan(65);
        assert_eq!(fast.steps, 60);
        assert_eq!(fast.cpu.x, scalar.cpu.x);
        assert_eq!(fast.cpu.pc, scalar.cpu.pc);
        assert_eq!(
            (fast.cpu.n, fast.cpu.z, fast.cpu.c, fast.cpu.v),
            (scalar.cpu.n, scalar.cpu.z, scalar.cpu.c, scalar.cpu.v)
        );
        fast.bulk_byte_scan(800);
        for _ in 60..138 {
            scalar.step().unwrap();
        }
        assert_eq!(fast.steps, 138);
        assert_eq!(fast.cpu.x, scalar.cpu.x);
        assert_eq!(fast.cpu.pc, 0x1000);
        for _ in 0..3 {
            fast.step().unwrap();
            scalar.step().unwrap();
        }
        assert_eq!(fast.cpu.x, scalar.cpu.x);
        assert_eq!(fast.cpu.pc, 0x101c);
        assert!(fast.cpu.z);
    }

    #[test]
    fn bulk_zero_loop_matches_scalar_and_honors_budget() {
        let code = [
            0xf94027ea, 0xf829795f, 0x91000529, 0xf104013f, 0x54ffff81, 0xd65f03c0,
        ];
        let setup = || {
            let mut m = machine_with_code(&code, 0x1000);
            m.cpu.sp = 0x2100;
            m.memory.write_u64(0x2148, 0x2600).unwrap();
            m.memory.write_bytes(0x2600, &[0xab; 2048]).unwrap();
            m
        };
        let mut fast = setup();
        let mut scalar = setup();
        fast.try_bulk_zero_loop(51);
        assert_eq!(fast.steps, 50, "only complete iterations may be batched");
        for _ in 0..50 {
            scalar.step().unwrap();
        }
        assert_eq!(fast.cpu.pc, scalar.cpu.pc);
        assert_eq!(fast.cpu.x, scalar.cpu.x);
        assert_eq!(fast.cpu.n, scalar.cpu.n);
        assert_eq!(fast.cpu.z, scalar.cpu.z);
        assert_eq!(fast.cpu.c, scalar.cpu.c);
        assert_eq!(fast.cpu.v, scalar.cpu.v);
        assert_eq!(
            fast.memory.read_bytes(0x2600, 2048).unwrap(),
            scalar.memory.read_bytes(0x2600, 2048).unwrap()
        );
        fast.try_bulk_zero_loop(1230);
        assert_eq!(fast.steps, 1280);
        assert_eq!(fast.cpu.pc, 0x1014);
        assert!(fast.cpu.z);
        assert_eq!(fast.memory.read_bytes(0x2600, 2048).unwrap(), vec![0; 2048]);
    }

    #[test]
    fn bulk_zero_loop_preserves_exact_step_limit() {
        let mut m = machine_with_code(
            &[
                0xf94027ea, 0xf829795f, 0x91000529, 0xf104013f, 0x54ffff81, 0xd65f03c0,
            ],
            0x1000,
        );
        m.cpu.sp = 0x2100;
        m.memory.write_u64(0x2148, 0x2600).unwrap();
        m.memory.write_bytes(0x2600, &[0xab; 2048]).unwrap();
        assert!(matches!(
            m.run_to_exit(63),
            Err(ExecError::StepLimit {
                max_steps: 63,
                pc: 0x100c
            })
        ));
        assert_eq!(m.steps, 63);
        assert_eq!(m.cpu.x[9], 13);
        assert_eq!(m.memory.read_u64(0x2600 + 12 * 8).unwrap(), 0);
        assert_eq!(
            m.memory.read_u64(0x2600 + 13 * 8).unwrap(),
            0xabab_abab_abab_abab
        );
    }

    #[test]
    fn bulk_zero_loop_declines_aliases_unmapped_buffers_and_mutated_code() {
        let mut m = machine_with_code(
            &[
                0xf94027ea, 0xf829795f, 0x91000529, 0xf104013f, 0x54ffff81, 0xd65f03c0,
            ],
            0x1000,
        );
        m.cpu.sp = 0x2100;
        for base in [0x1000, 0x2100, 0xffff_ffff_ffff_fb00, 0x10f00] {
            m.memory.write_u64(0x2148, base).unwrap();
            assert!(m.bulk_zero_loop(1280).is_none());
            assert_eq!(m.steps, 0);
            assert_eq!(m.cpu.pc, 0x1000);
            assert_eq!(m.memory.read_u64(0x2148).unwrap(), base);
        }
        m.memory.write_u64(0x2148, 0x2600).unwrap();
        m.memory.write_u32(0x1004, 0xf829795e).unwrap(); // STR X30 instead of XZR
        assert!(m.bulk_zero_loop(1280).is_none());
        assert_eq!(m.steps, 0);
    }

    #[test]
    fn callback_time_budget_stops_a_guest_loop_and_restores_caller() {
        let mut m = machine_with_code(&[0x1400_0000, 0xd65f_03c0], 0x1000);
        let pc = m.cpu.pc;
        let timeout = Duration::from_millis(2);
        assert!(matches!(
            m.call_guest_callback_with_timeout(0x1000, &[], &[], timeout),
            Err(ExecError::CallbackDeadline { pc: 0x1000, .. })
        ));
        assert_eq!(m.cpu.pc, pc);
        assert_eq!(
            m.call_guest_callback_with_timeout(0x1004, &[7], &[], Duration::from_secs(1))
                .unwrap(),
            7
        );
        assert!(matches!(
            m.call_guest_callback(0x1000, &[], &[], 4),
            Err(ExecError::StepLimit { .. })
        ));
    }

    #[test]
    fn guest_nonlocal_jump_restores_registers_and_returns_nonzero() {
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x3000);
        let stubs = [("_setjmp", 0x5000), ("_longjmp", 0x5010)]
            .into_iter()
            .map(|(name, stub_addr)| ResolvedImport {
                name: name.into(),
                stub_addr,
                known: true,
                library: None,
            })
            .collect();
        let mut m = Machine::new(
            CpuState::new(0x5000, 0x3900),
            mem,
            StubRegistry::with_builtins(),
            stubs,
        );
        m.cpu.x[0] = 0x2000;
        m.cpu.x[19] = 123;
        m.cpu.x[30] = 0x1100;
        m.cpu.fp[8] = 42;
        assert_eq!(m.step_instruction().unwrap(), None);
        assert_eq!(m.cpu.x[0], 0);
        assert_eq!(m.cpu.pc, 0x1100);
        m.cpu.pc = 0x5010;
        m.cpu.x[0] = 0x2000;
        m.cpu.x[1] = 0;
        m.cpu.x[19] = 0;
        m.cpu.x[30] = 0x1200;
        m.cpu.sp = 0x3200;
        m.cpu.fp[8] = 0;
        assert_eq!(m.step_instruction().unwrap(), None);
        assert_eq!(m.cpu.x[0], 1);
        assert_eq!(m.cpu.x[19], 123);
        assert_eq!(m.cpu.x[30], 0x1100);
        assert_eq!(m.cpu.pc, 0x1100);
        assert_eq!(m.cpu.sp, 0x3900);
        assert_eq!(m.cpu.fp[8], 42);
    }

    #[test]
    fn exclusive_pairs_preserve_and_consume_the_reservation() {
        let mut m = machine_with_code(&[0xc87f2748, 0xc82a2748, 0xc82a2748, 0xd65f03c0], 0x1000);
        m.cpu.x[26] = 0x2000;
        m.memory.write_u64(0x2000, 3).unwrap();
        m.memory.write_u64(0x2008, 9).unwrap();
        m.run(8).unwrap();
        assert_eq!(&m.cpu.x[8..11], &[3, 9, 1]);
    }

    #[test]
    fn vector_conversion_and_widening_have_correct_lanes() {
        let mut m = machine_with_code(&[0x4ee1b820, 0xd65f03c0], 0x1000);
        m.cpu.fp[1] = (-4.8_f64).to_bits();
        m.cpu.fp_hi[1] = 3.9_f64.to_bits();
        m.run(5).unwrap();
        assert_eq!(m.cpu.fp[0] as i64, -4);
        assert_eq!(m.cpu.fp_hi[0], 3);
        let mut m = machine_with_code(&[0x2e61c000, 0xd65f03c0], 0x1000);
        m.cpu.fp[0] = 0x0004000300020001;
        m.cpu.fp[1] = 0x0002000200020002;
        m.run(5).unwrap();
        assert_eq!(m.cpu.get_q(0), 0x00000008000000060000000400000002);
    }

    #[test]
    fn ccmn_sets_flags_for_register_and_immediate() {
        // CCMN x8,#1,#4,NE; CCMN w8,w1,#4,NE; CCMP x8,#1,#4,NE
        let mut m = machine_with_code(
            &[0xba41_1904, 0x3a41_1104, 0xfa41_1904, 0xba41_1914],
            0x1000,
        );
        m.cpu.x[8] = i64::MAX as u64;
        m.step().unwrap();
        assert!(m.cpu.n && !m.cpu.z && !m.cpu.c && m.cpu.v);
        assert_eq!(m.cpu.x[8], i64::MAX as u64);
        m.cpu.x[8] = u32::MAX as u64;
        m.cpu.x[1] = 1;
        m.step().unwrap();
        assert!(!m.cpu.n && m.cpu.z && m.cpu.c && !m.cpu.v);
        m.step().unwrap(); // NE is false: select the immediate NZCV=0100
        assert!(!m.cpu.n && m.cpu.z && !m.cpu.c && !m.cpu.v);
        assert!(matches!(
            m.step(),
            Err(ExecError::UnsupportedInstruction { .. })
        ));
    }
    #[test]
    fn float_minmax_number_preserves_arm_nan_rules() {
        // FMAXNM d0,d0,d4 (destination aliases first source);
        // FMINNM s0,s0,s10; FMAX d0,d0,d4.
        let mut m = machine_with_code(
            &[
                0x1e64_6800,
                0x1e64_6800,
                0x1e2a_7800,
                0x1e2a_7800,
                0x1e64_4800,
            ],
            0x1000,
        );
        let qnan = 0x7ff8_0000_0000_1234;
        m.cpu.fp[0] = qnan;
        m.cpu.fp[4] = 3.5f64.to_bits();
        m.cpu.fp_hi[0] = u64::MAX;
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), u128::from(3.5f64.to_bits()));
        m.cpu.fp[0] = 0x7ff0_0000_0000_1234;
        m.step().unwrap();
        assert_eq!(m.cpu.fp[0], qnan);
        m.cpu.set_q(0, u128::MAX << 32);
        m.cpu.fp[10] = u64::from((-0.0f32).to_bits());
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), u128::from((-0.0f32).to_bits()));
        m.cpu.fp[0] = 0x7fc0_0001;
        m.cpu.fp[10] = 0x7fc0_0002;
        m.step().unwrap();
        assert_eq!(m.cpu.fp[0], 0x7fc0_0001);
        m.cpu.fp[0] = qnan;
        m.step().unwrap();
        assert_eq!(m.cpu.fp[0], qnan);
    }
    #[test]
    fn fp_conversions_scale_truncate_and_round_ties_away() {
        // FCVTZS w8,d0,#2; FCVTZU x2,d0,#32; FCVTAS w1,s0; FCVTAU x2,d0.
        let mut m = machine_with_code(
            &[
                0x1e58_f808,
                0x9e59_8002,
                0x1e24_0001,
                0x9e65_0002,
                0x1e58_7c08,
            ],
            0x1000,
        );
        m.cpu.fp[0] = (-0.875f64).to_bits();
        m.cpu.x[8] = u64::MAX;
        m.step().unwrap();
        assert_eq!(m.cpu.x[8], u64::from((-3i32) as u32));
        m.cpu.fp[0] = 1.5f64.to_bits();
        m.step().unwrap();
        assert_eq!(m.cpu.x[2], 0x1_8000_0000);
        m.cpu.fp[0] = u64::from((-2.5f32).to_bits());
        m.step().unwrap();
        assert_eq!(m.cpu.x[1], u64::from((-3i32) as u32));
        m.cpu.fp[0] = 2.5f64.to_bits();
        m.step().unwrap();
        assert_eq!(m.cpu.x[2], 3);
        assert!(matches!(
            m.step(),
            Err(ExecError::UnsupportedInstruction { .. })
        ));
    }
    #[test]
    fn double_vector_arithmetic_keeps_both_lanes_and_aliases() {
        // FADD v0.2d,v1.2d,v0.2d (observed), FSUB v0.2d,v1.2d,v0.2d,
        // followed by the reserved Q=0 double-vector FADD form.
        let mut m = machine_with_code(&[0x4e60_d420, 0x4ee0_d420, 0x0e60_d420], 0x1000);
        let x = 1.0f64 + 2.0f64.powi(-45);
        m.cpu.set_q(
            0,
            u128::from(x.to_bits()) | (u128::from(2.0f64.to_bits()) << 64),
        );
        m.cpu.set_q(
            1,
            u128::from(0.5f64.to_bits()) | (u128::from((-6.0f64).to_bits()) << 64),
        );
        m.step().unwrap();
        assert_eq!(m.cpu.fp[0], (x + 0.5).to_bits());
        assert_eq!(m.cpu.fp_hi[0], (-4.0f64).to_bits());
        m.step().unwrap();
        assert_eq!(m.cpu.fp[0], (-x).to_bits());
        assert_eq!(m.cpu.fp_hi[0], (-2.0f64).to_bits());
        assert!(matches!(
            m.step(),
            Err(ExecError::UnsupportedInstruction { .. })
        ));
    }
    #[test]
    fn indexed_scalar_simd_affine_determinant_uses_its_lane_not_an_addend() {
        let mut m = machine_with_code(
            &[
                0x5f80_9821, // FMUL S1, S1, V0.S[2]
                0x1f02_0401, // FMADD S1, S0, S2, S1
                0x1e2e_1002, // FMOV S2, #1.0
                0x1e21_1841, // FDIV S1, S2, S1
            ],
            0x1000,
        );
        let a = 1.0f32;
        let b = 0.0f32;
        let c = 0.0f32;
        let d = 1.0f32;
        let lanes = [a, b, c, d]
            .into_iter()
            .enumerate()
            .fold(0u128, |v, (i, n)| v | (u128::from(n.to_bits()) << (32 * i)));
        m.cpu.set_q(0, lanes);
        m.cpu
            .set_q(1, (u128::MAX << 32) | u128::from((-b).to_bits()));
        m.cpu.set_q(2, u128::from(d.to_bits()));
        m.cpu.set_q(6, u128::from(1f32.to_bits())); // deliberately unrelated
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(1), u128::from(((-b) * c).to_bits()));
        for _ in 0..3 {
            m.step().unwrap();
        }
        let reciprocal = (a * d - b * c).recip();
        assert_eq!(m.cpu.get_q(1), u128::from(reciprocal.to_bits()));
    }

    #[test]
    fn indexed_scalar_simd_fused_multiply_uses_the_preexisting_destination() {
        let mut m = machine_with_code(
            &[
                0x5f82_1001, // FMLA S1, S0, V2.S[0]
                0x5f82_5001, // FMLS S1, S0, V2.S[0]
                0x5fe2_9001, // Unallocated scalar double FMUL, L=1.
            ],
            0x1000,
        );
        m.cpu.set_q(0, u128::from(2f32.to_bits()));
        m.cpu.set_q(1, u128::MAX << 32 | u128::from(7f32.to_bits()));
        m.cpu.set_q(2, u128::from(3f32.to_bits()));
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(1), u128::from(2f32.mul_add(3.0, 7.0).to_bits()));
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(1), u128::from(7f32.to_bits()));
        assert!(matches!(
            m.step(),
            Err(ExecError::UnsupportedInstruction {
                word: 0x5fe2_9001,
                ..
            })
        ));
    }

    #[test]
    fn frinta_rounds_scalar_ties_away_and_clears_upper_lanes() {
        let mut m = machine_with_code(
            &[0x1e26_4000, 0x1e26_4020, 0x1e66_4042, 0x1ee6_4000],
            0x1000,
        );
        m.cpu
            .set_q(0, (u128::MAX << 32) | (-2.5f32).to_bits() as u128);
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), (-3.0f32).to_bits() as u128);

        m.cpu.set_q(1, (-0.25f32).to_bits() as u128);
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), (-0.0f32).to_bits() as u128);
        m.cpu.set_q(2, (u128::MAX << 64) | 2.5f64.to_bits() as u128);
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(2), 3.0f64.to_bits() as u128);
        assert!(matches!(
            m.step(),
            Err(ExecError::UnsupportedInstruction {
                word: 0x1ee6_4000,
                ..
            })
        ));
    }

    #[test]
    fn exact_audio_nzcv_save_and_restore_recover_the_original_branch_decision() {
        let mut m = machine_with_code(
            &[
                0x7100_06ff, // CMP W23,#1
                0x7a43_1ae4, // CCMP W23,#3,#4,NE
                0xd53b_4209, // MRS X9,NZCV
                0x7100_02ff, // CMP W23,#0, clobbering Z
                0xd51b_4209, // MSR NZCV,X9
                0x5400_0040, // B.EQ +8
                0x5280_0020, // MOV W0,#1, must be skipped
                0x5280_0540, // MOV W0,#42
            ],
            0x1000,
        );
        m.cpu.x[23] = 3;
        m.cpu.x[9] = u64::MAX;
        for _ in 0..3 {
            m.step().unwrap();
        }
        assert_eq!(m.cpu.x[9], 0x6000_0000);
        assert!(m.cpu.z && m.cpu.c);
        m.step().unwrap();
        assert!(!m.cpu.z && m.cpu.c);
        m.step().unwrap();
        assert!(m.cpu.z && m.cpu.c);
        m.step().unwrap();
        assert_eq!(m.cpu.pc, 0x101c);
        m.step().unwrap();
        assert_eq!(m.cpu.x[0], 42);
    }

    #[test]
    fn nzcv_reads_and_writes_only_four_flag_bits_and_respects_xzr() {
        for flags in 0u64..16 {
            let mut m = machine_with_code(
                &[
                    0xd51b_4202, // MSR NZCV,X2
                    0xd53b_421f, // MRS XZR,NZCV
                    0xd53b_4203, // MRS X3,NZCV
                    0xd51b_421f, // MSR NZCV,XZR
                    0xd53b_4204, // MRS X4,NZCV
                ],
                0x1000,
            );
            let source = 0xffff_ffff_0fff_ffff | (flags << 28);
            m.cpu.x[2] = source;
            m.cpu.sp = 0x7777_7777;
            m.cpu.set_q(4, u128::MAX);
            m.step().unwrap();
            assert_eq!(
                (m.cpu.n, m.cpu.z, m.cpu.c, m.cpu.v),
                (
                    flags & 8 != 0,
                    flags & 4 != 0,
                    flags & 2 != 0,
                    flags & 1 != 0
                )
            );
            for _ in 0..4 {
                m.step().unwrap();
            }
            assert_eq!(m.cpu.x[3], flags << 28);
            assert_eq!(m.cpu.x[4], 0);
            assert_eq!(m.cpu.x[2], source);
            assert_eq!(m.cpu.sp, 0x7777_7777);
            assert_eq!(m.cpu.get_q(4), u128::MAX);
        }
    }

    #[test]
    fn conditional_select_invert_and_negate() {
        let exact = 0xda9f_1108; // CSINV X8, X8, XZR, NE (destination aliases Rn)
        let inv_alias = 0x5a83_0042; // CSINV W2, W2, W3, EQ
        let neg_alias = 0xda84_14a5; // CSNEG X5, X5, X4, NE
        let mut m = machine_with_code(&[exact, exact, inv_alias, neg_alias], 0x1000);

        m.cpu.z = true;
        m.cpu.n = true;
        m.cpu.c = true;
        m.cpu.v = true;
        m.step().unwrap();
        assert_eq!(m.cpu.read(8), u64::MAX);
        assert!(m.cpu.z && m.cpu.n && m.cpu.c && m.cpu.v);

        m.cpu.z = false;
        m.cpu.write(8, 0x1234_5678);
        m.step().unwrap();
        assert_eq!(m.cpu.read(8), 0x1234_5678);
        m.cpu.write(2, u64::MAX);
        m.cpu.write(3, 0xdead_beef_0000_0001);
        m.step().unwrap();
        assert_eq!(m.cpu.read(2), 0xffff_fffe);
        m.cpu.z = true;
        m.cpu.write(4, 17);
        m.cpu.write(5, 321);
        m.step().unwrap();
        assert_eq!(m.cpu.read(5), 17u64.wrapping_neg());
    }

    #[test]
    fn fcmlt_zero_vectors() {
        let mut m = machine_with_code(
            &[0x0ea0_e822, 0x4ea0_e821, 0x4ee0_e821, 0x0ee0_e822],
            0x1000,
        );
        m.cpu.set_q(1, 0xffc0_0000_ff80_0000_8000_0000_bf80_0000);
        m.cpu.set_q(2, u128::MAX);
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(2), u32::MAX as u128);
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(1), 0x0000_0000_ffff_ffff_0000_0000_ffff_ffff);
        m.cpu.set_q(1, 0x8000_0000_0000_0001_7ff8_0000_0000_0001);
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(1), (u64::MAX as u128) << 64);
        assert!(matches!(
            m.step(),
            Err(ExecError::UnsupportedInstruction {
                word: 0x0ee0_e822,
                ..
            })
        ));
    }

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
    fn pthread_runs_guest_arm64_with_shared_memory_and_can_join() {
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x3000);
        let code = [0x5280_0541u32, 0xb900_0001, 0x5280_00e0, 0xd65f_03c0];
        for (i, word) in code.into_iter().enumerate() {
            mem.write_u32(0x1000 + (i * 4) as u64, word).unwrap();
        }
        let imports = ["_pthread_create", "_pthread_join"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| ResolvedImport {
                name: name.into(),
                library: None,
                known: true,
                stub_addr: 0x5000 + i as u64 * 16,
            })
            .collect();
        let mut machine = Machine::new(
            CpuState::new(0x1000, 0x4000),
            mem,
            StubRegistry::with_builtins(),
            imports,
        );
        assert_eq!(
            machine
                .call_guest_callback(0x5000, &[0x2000, 0, 0x1000, 0x2010], &[], 10_000)
                .unwrap(),
            0
        );
        let worker = machine.memory.read_u64(0x2000).unwrap();
        assert_ne!(worker, 0);
        assert_eq!(
            machine
                .call_guest_callback(0x5010, &[worker, 0x2008], &[], 10_000)
                .unwrap(),
            0
        );
        assert_eq!(machine.memory.read_u32(0x2010).unwrap(), 42);
        assert_eq!(machine.memory.read_u64(0x2008).unwrap(), 7);
        assert_eq!(machine.cpu.sp, 0x4000);
    }

    #[test]
    fn errno_is_lifetime_bound_to_the_actual_guest_thread() {
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x3000);
        let imports = ["___error", "_pthread_create", "_pthread_join"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| ResolvedImport {
                name: name.into(),
                library: None,
                known: true,
                stub_addr: 0x5000 + i as u64 * 16,
            })
            .collect();
        let mut machine = Machine::new(
            CpuState::new(0x1000, 0x4000),
            mem,
            StubRegistry::with_builtins(),
            imports,
        );
        let main = machine
            .call_guest_callback(0x5000, &[], &[], 10_000)
            .unwrap() as u64;
        assert_ne!(main, 0);
        assert_eq!(machine.memory.read_u32(main).unwrap(), 0);
        machine.memory.write_u32(main, 34).unwrap();
        assert_eq!(
            machine
                .call_guest_callback(0x5000, &[], &[], 10_000)
                .unwrap() as u64,
            main
        );
        assert_eq!(
            machine
                .call_guest_callback(0x5010, &[0x2000, 0, 0x5000, 0], &[], 10_000)
                .unwrap(),
            0
        );
        let worker = machine.memory.read_u64(0x2000).unwrap();
        assert_eq!(
            machine
                .call_guest_callback(0x5020, &[worker, 0x2008], &[], 10_000)
                .unwrap(),
            0
        );
        let other = machine.memory.read_u64(0x2008).unwrap();
        assert_ne!(other, main);
        assert_ne!(other, 0);
        assert!(!machine.memory.is_mapped(other, 4));
        assert_eq!(machine.memory.read_u32(main).unwrap(), 34);
    }
    #[test]
    fn pthread_tls_is_per_thread_and_guest_destructor_completes_before_join() {
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x3000);
        // Worker tail-calls pthread_setspecific(key, 0x2020).
        mem.write_u32(0x1000, 0xd284_0401).unwrap();
        mem.write_u32(0x1004, 0x1400_100b).unwrap();
        // Destructor writes 42 to its real guest pointer.
        mem.write_u32(0x1010, 0x5280_0541).unwrap();
        mem.write_u32(0x1014, 0xb900_0001).unwrap();
        mem.write_u32(0x1018, 0xd65f_03c0).unwrap();
        let imports = [
            "_pthread_key_create",
            "_pthread_create",
            "_pthread_join",
            "_pthread_setspecific",
            "_pthread_getspecific",
            "_pthread_key_delete",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, name)| ResolvedImport {
            name: name.into(),
            library: None,
            known: true,
            stub_addr: 0x5000 + i as u64 * 16,
        })
        .collect();
        let mut machine = Machine::new(
            CpuState::new(0x1000, 0x4000),
            mem,
            StubRegistry::with_builtins(),
            imports,
        );
        assert_eq!(
            machine
                .call_guest_callback(0x5000, &[0x2000, 0x1010], &[], 10_000)
                .unwrap(),
            0
        );
        let key = machine.memory.read_u64(0x2000).unwrap();
        assert_eq!(
            machine
                .call_guest_callback(0x5030, &[key, 0x2030], &[], 10_000)
                .unwrap(),
            0
        );
        assert_eq!(
            machine
                .call_guest_callback(0x5010, &[0x2008, 0, 0x1000, key], &[], 10_000)
                .unwrap(),
            0
        );
        let worker = machine.memory.read_u64(0x2008).unwrap();
        assert_eq!(
            machine
                .call_guest_callback(0x5020, &[worker, 0], &[], 10_000)
                .unwrap(),
            0
        );
        assert_eq!(machine.memory.read_u32(0x2020).unwrap(), 42);
        assert_eq!(machine.memory.read_u32(0x2030).unwrap(), 0);
        assert_eq!(
            machine
                .call_guest_callback(0x5040, &[key], &[], 10_000)
                .unwrap(),
            0x2030
        );
        assert_eq!(
            machine
                .call_guest_callback(0x5050, &[key], &[], 10_000)
                .unwrap(),
            0
        );
        assert_eq!(
            machine
                .call_guest_callback(0x5040, &[key], &[], 10_000)
                .unwrap(),
            0
        );
    }
    #[test]
    fn tiny_callbacks_do_not_starve_guest_workers() {
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x3000);
        mem.write_u32(0x1000, 0xd65f_03c0).unwrap(); // ret
        mem.write_u32(0x1010, 0xb900_0000).unwrap(); // str w0,[x0]
        mem.write_u32(0x1014, 0xd65f_03c0).unwrap(); // ret
        let stub = ResolvedImport {
            name: "_pthread_create".into(),
            library: None,
            known: true,
            stub_addr: 0x5000,
        };
        let mut machine = Machine::new(
            CpuState::new(0x1000, 0x4000),
            mem,
            StubRegistry::with_builtins(),
            vec![stub],
        );
        assert_eq!(
            machine
                .call_guest_callback(0x5000, &[0x2000, 0, 0x1010, 0x2010], &[], 10_000)
                .unwrap(),
            0
        );
        for _ in 0..2100 {
            machine.call_guest_callback(0x1000, &[], &[], 100).unwrap();
        }
        assert_eq!(machine.memory.read_u32(0x2010).unwrap(), 0x2010);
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
    fn logical_immediate_stack_alignment_keeps_the_saved_return_address() {
        let words = [
            0x6db9_23e9, // STP D9,D8,[SP,#-0x70]!
            0xa906_7bfd, // STP X29,X30,[SP,#0x60]
            0x9101_83fd, // ADD X29,SP,#0x60
            0xd140_07e9, // SUB X9,SP,#0x1000
            0xd100_c129, // SUB X9,X9,#0x30
            0x927b_e93f, // AND SP,X9,#-32 (observed audio stack allocation)
            0x9100_83e0, // ADD X0,SP,#0x20
            0x5280_2001, // MOV W1,#0x100
            0x9400_01f8, // BL _bzero
            0x5280_0540, // MOV W0,#42
            0xd101_83bf, // SUB SP,X29,#0x60
            0xa946_7bfd, // LDP X29,X30,[SP,#0x60]
            0x6cc7_23e9, // LDP D9,D8,[SP],#0x70
            0xd65f_03c0, // RET
        ];
        let mut memory = GuestMemory::new();
        memory.map_region(0x1000, 0x1000);
        memory.map_region(0x2000, 0x4000);
        for (i, word) in words.into_iter().enumerate() {
            memory.write_u32(0x1000 + i as u64 * 4, word).unwrap();
        }
        memory.write_u64(0x3f80, u64::MAX).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x5000);
        cpu.x[29] = 0x1234;
        cpu.x[30] = EXIT_SENTINEL;
        let mut m = Machine::new(
            cpu,
            memory,
            StubRegistry::with_builtins(),
            vec![ResolvedImport {
                name: "_bzero".into(),
                library: None,
                stub_addr: 0x1800,
                known: true,
            }],
        );
        assert_eq!(m.run(30).unwrap().exit_code, 42);
        assert_eq!(
            m.memory.read_u64(0x3f80).unwrap(),
            0,
            "aligned scratch was zeroed"
        );
        assert_eq!(
            m.memory.read_u64(0x4ff8).unwrap(),
            EXIT_SENTINEL,
            "saved LR survives scratch clear"
        );
        assert_eq!((m.cpu.sp, m.cpu.x[29]), (0x5000, 0x1234));
    }

    #[test]
    fn logical_immediate_register_31_distinguishes_sp_destination_from_xzr_source() {
        let mut m = machine_with_code(
            &[
                0x3200_013f, // ORR WSP,W9,#1
                0xd240_013f, // EOR SP,X9,#1
                0xf240_013f, // TST X9,#1 (ANDS XZR,X9,#1)
                0xd240_03ff, // EOR SP,XZR,#1
            ],
            0x1000,
        );
        m.cpu.sp = 0x5000;
        m.cpu.x[9] = 0x1_0000_0122;
        m.cpu.n = true;
        m.cpu.c = true;
        m.cpu.v = true;
        m.step().unwrap();
        assert_eq!(m.cpu.sp, 0x123, "WSP result is zero-extended");
        m.step().unwrap();
        assert_eq!(m.cpu.sp, 0x1_0000_0123);
        assert!(m.cpu.n && !m.cpu.z && m.cpu.c && m.cpu.v);
        m.step().unwrap();
        assert_eq!(m.cpu.sp, 0x1_0000_0123, "ANDS Rd=31 is XZR");
        assert!(!m.cpu.n && m.cpu.z && !m.cpu.c && !m.cpu.v);
        m.step().unwrap();
        assert_eq!(m.cpu.sp, 1, "Rn=31 is XZR even when Rd writes SP");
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

#[cfg(test)]
mod slice_dispatch_tests;
